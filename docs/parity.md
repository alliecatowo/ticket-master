# Surface parity: known gaps

Documented or expected behavior that the code does not deliver yet (#66, audited against 0.2.1).
Delete a row when it is fixed.

| Gap | Evidence |
| --- | --- |
| VS Code **Submit With Evidence** fails after **Claim Ticket**: a claimed ticket is `leased`, and `submit` from `leased` returns 409. | `clients/vscode/src/commands/commands.ts` |
| VS Code never heartbeats or releases a claim, so it expires after 10 minutes. | same file |
| VS Code has no live updates; it re-reads state on demand. | `clients/vscode/src/extension.ts` |
| Web has no way to enter a server token other than the URL fragment. | `clients/web/src/hooks/useTicketmaster.tsx` |
| Web Graph, Rooms, Decisions and Providers pages are placeholders. | `clients/web/src/views/NotBuilt.tsx` |
| Web replays the whole event log on every load instead of paging `/tickets/{id}/events`. | `clients/web/src/api/live.ts` |
| macOS app's only mutation is activate, and it does not reconnect its event stream. | `clients/macos/README.md` |
| Plain chat lacks most slash commands, including `/bg`, `/model` and `/level`. | `crates/tm-cli/src/agent.rs` (`parse_command`) |
| `GET /schema` is partial, so most TS client types are hand-written with no drift check. | `clients/ts/README.md` |
