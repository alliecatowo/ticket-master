# Ticketmaster for VS Code

Editor surface for Ticketmaster (SPEC.md section 18.4): a tree view of
milestones → tickets → children with state badges, editor decorations that
show when the open file is covered by an active path lease, a CodeLens for
decisions affecting the open file, and commands to set server credentials and
open/review/claim/submit/record against a running `tm-server`.

## Connect to Ticketmaster

Set `ticketmaster.serverUrl` to the server URL, including the reverse-proxy
path if one is in use. The default is
`http://127.0.0.1:4180`. Use HTTPS for remote servers. Run **Ticketmaster:
Set Server Token** and enter the bearer token issued by that server. Use the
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
  `ticketmaster.runOnSelection` (sends the selection to a `tm` terminal — this
  shells out to the `tm` CLI from SPEC.md 15, it does not call `tm-server`
  directly), and `ticketmaster.refresh`.
- **Activity bar view + `package.json` contributes**: a "Ticketmaster"
  activity bar container with the milestones tree view, the commands
  above, context-menu wiring (open/claim on tree items, run-on-selection on
  editor selections), and a `ticketmaster.serverUrl` setting.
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

Run **Ticketmaster: Review Ticket** from the Command Palette and select a
submitted ticket. The preview shows the latest submission summary and the
evidence for that submission. Choose **Accept** and optionally add a note,
or choose **Send Back** and enter what the next attempt should fix. Cancelling
a prompt leaves the ticket unchanged. Your decision uses your authenticated server identity. If the submission changes
before your decision reaches the server, reopen **Review Ticket** to review
the new submission.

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
- Error handling beyond activation warnings, credential errors, and review
  command errors; other commands still let failures propagate as unhandled
  rejections.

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

## Building and testing

```bash
# Type-check and bundle out/extension.js
pnpm run build

# Run Vitest unit + loopback activation tests (uses mocked vscode / SecretStorage)
pnpm test

# Run the live activation fixture against a real `tm serve` binary
# (requires `out/extension.js` from `pnpm run build` and `target/debug/tm`,
# or set TM_BIN=/path/to/tm)
pnpm run test:live
```

`pnpm run test:live` creates a disposable temporary git/Ticketmaster repo,
starts `tm serve --no-workers --token-file` with an isolated `HOME` and `0600`
token file, and verifies the built `out/extension.js` bundle over both direct
loopback and an in-process `/isolated/ticketmaster` reverse proxy (missing
token, masked cancel, `401` recovery, origin and sibling-prefix isolation,
adjacent-evidence exclusion, Accept/Send Back, stale `409` conflict without
replay, zero token leakage, and final `tm --json ticket show` states).

Native Electron VS Code extension host and OS keychain-backed `SecretStorage`
acceptance remain separate and unverified by these automated Node tests.
