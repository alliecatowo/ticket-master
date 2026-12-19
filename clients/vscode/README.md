# Ticketmaster for VS Code

Editor surface for Ticketmaster (SPEC.md section 18.4): a tree view of
milestones → tickets → children with state badges, editor decorations that
show when the open file is covered by an active path lease, a CodeLens for
decisions affecting the open file, and commands to set server credentials and
open/review/claim/submit/record against a running `tm-server`.

## Connect to Ticketmaster

Set `ticketmaster.serverUrl` to the server URL, including the reverse-proxy
path if one is in use. The default is
`http://127.0.0.1:4180`; `tm serve` picks a random port unless told otherwise, so start
it with `tm serve --addr 127.0.0.1:4180`. Use HTTPS for remote servers. Run **Ticketmaster:
Set Server Token** and enter that server's bearer token (`.tm/serve.token` in the project). Use the
same command to replace an expired or rejected token.

VS Code stores the token in SecretStorage for that server origin and path. The prompt masks
the token, and cancelling leaves the existing credential alone. After changing
the server URL, run **Developer: Reload Window** before connecting. The
extension uses a separately saved token for the new destination if one exists.
Server authentication determines the actor for review decisions.

Network requests go through the shared `@ticketmaster/client` in `clients/ts`.
The extension refreshes state on demand and on editor events.

## What is built

- **Tree view** (`src/tree/`): `treeModel.ts` is pure logic that builds a
  milestones → tickets → child-tickets tree from flat `Ticket[]` /
  `Milestone[]` arrays, with a state → badge (icon + text) mapping for all
  14 `TicketState` values from SPEC.md 4.3. Handles tickets with no
  milestone (grouped under a synthetic "Unassigned" node), dangling child
  references, and same-ticket cycles defensively. `ticketTreeProvider.ts`
  adapts this onto `vscode.TreeDataProvider`.
- **Path-lease decorations** (`src/leases/`): `leaseDecorations.ts` is pure
  logic — `findLeasesForPath` matches a lease's `ResourceClaim` glob
  patterns (SPEC.md 2.4 `**`/`*` semantics, reimplemented in
  `src/shared/glob.ts`) against the open file's workspace-relative path, and
  `leaseToRange`/`computeLeaseDecoration` map the matching leases onto a
  whole-document range plus a human-readable message (e.g. "Leased by T-184
  (agent:claude/a81)"). `leaseDecorationProvider.ts` adapts this onto a
  `vscode.TextEditorDecorationType`, refreshed on editor switch and on
  demand.
- **Decision CodeLens** (`src/codelens/`): `decisionCodeLens.ts` is pure
  logic — filters decisions whose `affectedDocs` glob patterns match the
  open file (excluding superseded ones) and produces a CodeLens entry per
  decision, anchored at line 0 (decisions in SPEC.md 4.6 are file-scoped,
  not line-scoped). `decisionCodeLensProvider.ts` adapts this onto
  `vscode.CodeLensProvider`.
- **Commands** (`src/commands/commands.ts` and `src/extension.ts`):
  `ticketmaster.setServerToken` (masked bearer-token prompt stored per server
  origin and path in `SecretStorage`), `ticketmaster.openTicket` (quick-pick +
  JSON preview), `ticketmaster.reviewTicket` (submitted-ticket review),
  `ticketmaster.claimTicket` (acquires a lease as `human:$USER`),
  `ticketmaster.submitWithEvidence` (prompts for an evidence summary, submits a
  `HumanAttestation`), `ticketmaster.recordDecision` (prompts for
  subject/decision/reason, tags the active file as an affected doc; also used to
  show an existing decision's detail when invoked from a CodeLens),
  `ticketmaster.runOnSelection` (dispatches the selection as a ticket with
  `tm ticket dispatch` in the workspace folder, without a shell; it does not call
  `tm-server` directly), and `ticketmaster.refresh`.
- **Activity bar view + `package.json` contributes**: a "Ticketmaster"
  activity bar container with the milestones tree view, the commands
  above, context-menu wiring (open/review/claim on tree items,
  run-on-selection on editor selections), and a `ticketmaster.serverUrl`
  setting.
- **Tests**:
  - `vitest` unit suites for pure-logic modules: `src/shared/glob.test.ts`,
    `src/tree/treeModel.test.ts`, `src/leases/leaseDecorations.test.ts`, and
    `src/codelens/decisionCodeLens.test.ts`.
  - `vitest` mocked-`vscode` suites: `src/commands/commands.test.ts`,
    `src/serverCredentials.test.ts`, and `src/extension.test.ts` (invokes real
    `activate()` against a real Node loopback HTTP server, both direct and
    reverse-proxy prefixed, behind a minimal in-memory `vscode` +
    `SecretStorage` stub).
  - Real-server live activation fixture: `test/live-activation-fixture.mjs`
    (`pnpm run test:live`), which loads the built `out/extension.js` esbuild
    CommonJS bundle via a minimal `"vscode"` `Module._load` shim and exercises
    authentication, proxy-prefix isolation, and ticket review end to end
    against a real `tm serve` binary.

## Review a submitted ticket

Run **Ticketmaster: Review Ticket** from the Command Palette (or right-click a
`SUBMITTED` ticket in the Milestones view) and select a submitted ticket. The
preview shows the latest submission summary and the evidence for that
submission. Choose **Accept** and optionally add a note, or choose **Send
Back** and enter what the next attempt should fix. Cancelling a prompt leaves
the ticket unchanged. Your decision uses your authenticated server identity. If
the submission changes before your decision reaches the server (`409
Conflict`), the error notification offers **Reopen Review Ticket** to load the
new submission without replaying your stale decision. Missing or rejected
(`401`) tokens surface a **Set Server Token** action directly on the
notification.

## What is not built

- SSE subscription / live updates. The extension only ever re-fetches
  `/state`; there is no `subscribe(fromSeq)`, no reconnect-with-
  `Last-Event-ID`, no exactly-once delivery guarantee across a drop.
- `ProjectStore` materialized view.
- Presence beyond what leases already imply (no separate presence indicator
  UI; `GET /presence` is not called).
- `Lease.acquire`/`heartbeat`/`release` beyond the initial claim — the
  extension calls `POST /tickets/:id/lease` to claim a ticket but never
  heartbeats or releases it; a claimed lease will simply expire server-side.
- Native Electron VS Code Extension Test Runner / OS keychain host acceptance
  (running inside an actual Electron VS Code window with OS keychain-backed
  `SecretStorage`). Both `src/extension.test.ts` and `pnpm run test:live`
  exercise the real `activate()` entrypoint / built `out/extension.js` bundle
  over real loopback HTTP (and a live `tm serve` binary in `test:live`), but
  they use a synthetic in-memory `vscode` + `SecretStorage` shim; native
  Electron VS Code and OS keychain host acceptance remain separate and
  unverified.
- A `.vscodeignore` / packaging (`vsce package`) step, an icon, a
  changelog, or marketplace metadata.

## Layout

Network types and the REST client come from the workspace package
`@ticketmaster/client` (`../ts`) and are bundled into `out/extension.js` by
`esbuild.mjs`.

```
esbuild.mjs                    bundles src/extension.ts + @ticketmaster/client -> out/extension.js
src/
  shared/glob.ts               PathPattern glob matcher shared by leases + CodeLens (+ .test.ts)
  tree/                        treeModel.ts (pure + .test.ts) + ticketTreeProvider.ts (host)
  leases/                      leaseDecorations.ts (pure + .test.ts) + leaseDecorationProvider.ts (host)
  codelens/                    decisionCodeLens.ts (pure + .test.ts) + decisionCodeLensProvider.ts (host)
  commands/                    commands.ts (host) + commands.test.ts (mocked vscode)
  serverCredentials.ts         scoped SecretStorage + authenticated fetch (+ .test.ts)
  extension.ts                 activation: wires client, providers, credentials, commands (+ .test.ts)
test/
  live-activation-fixture.mjs  live real-server fixture against built out/extension.js + tm serve
```

## Local acceptance path

Run the full automated local acceptance checks from the repository root (reusing
a built `tm` binary via `TM_BIN`, or defaulting to `target/debug/tm`):

```bash
# 1. Build the shared TypeScript client and bundle clients/vscode/out/extension.js
pnpm -C clients/ts build
pnpm -C clients/vscode build

# 2. Run Vitest pure-logic, mocked-command, and real loopback HTTP activation tests
pnpm -C clients/vscode test

# 3. Run the live end-to-end fixture against a real `tm serve` binary
TM_BIN=/path/to/tm pnpm -C clients/vscode run test:live
```

`pnpm -C clients/vscode run test:live` creates a disposable temporary
git/Ticketmaster repo, starts `tm serve --no-workers --token-file` with an
isolated `HOME` and `0600` token file, and verifies the built
`out/extension.js` bundle over both direct loopback and an in-process
`/isolated/ticketmaster` reverse proxy (missing-token and `401` recovery via
**Set Server Token**, masked cancel, origin and sibling-prefix isolation,
tree-view `TicketNode` context-menu invocation, Command Palette submitted-only
picker, adjacent non-submitted evidence exclusion, Accept/Send Back, stale
`409` conflict both dismissed without replay and reopened via **Reopen Review
Ticket**, zero token leakage, and final `tm --json ticket show` states).

### Scope boundary and pending native extension host requirements

Both `pnpm -C clients/vscode test` and `pnpm -C clients/vscode run test:live`
run the real `activate()` entrypoint / bundled `out/extension.js` over real
loopback HTTP (and a real `tm serve` binary in `test:live`), but they execute
in plain Node behind a synthetic in-memory `"vscode"` + `SecretStorage` shim.
They do **not** prove native Electron VS Code host integration.

Genuine native extension host acceptance still requires:

- **Extension host test runner & entrypoint**: add a compiled Mocha/extension-host
  test entrypoint invoked via `@vscode/test-cli` / `@vscode/test-electron` or
  `code --extensionDevelopmentPath=<dir> --extensionTestsPath=<runner> --user-data-dir=<tmp> --extensions-dir=<tmp> --disable-extensions`
  (neither `@vscode/test-cli` nor `@vscode/test-electron` is currently
  installed in `clients/vscode/package.json`).
- **Offscreen or dedicated GUI display slot**: Electron VS Code requires a live
  window server (`xvfb-run -a` on headless Linux CI, or a dedicated idle macOS
  Aqua GUI desktop session, since macOS has no `xvfb-run` and launching `code`
  opens a desktop window).
- **Real `SecretStorage` / OS keychain policy**: verify macOS Keychain
  (`safeStorage`) or unlocked Linux `libsecret`/`gnome-keyring` persistence
  explicitly rather than relying solely on `--password-store=basic` (plaintext
  fallback does not exercise OS keychain integration).
- **Real VS Code UI & contribution wiring**: verify actual `vscode.window`
  QuickPick / password-masked InputBox / notification action buttons,
  `view/item/context` `when`-clause rendering for `ticket` vs
  `ticket.submitted`, `TextEditorDecorationType`, and `CodeLensProvider`
  inside the live VS Code UI host.
