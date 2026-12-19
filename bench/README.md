# `bench/` — Ticketmaster's own benchmark suite

This directory is repository-local benchmark state, read by `tm-harness`'s `bench` module and by
`crates/xtask/src/bench_cross.rs`. Nothing here calls a real provider or the network on its own —
every mode that does is opt-in and named below.

- **`tasks/*.toml`** — one `BenchTask` per file (`tm_harness::bench::BenchTask::parse`): an `id`,
  a `task` instruction, a `fixture` (path under `fixtures/`, description, optional
  `test_command`/`setup_commands`), a `scoring` weight table, and an `expected` outcome
  (predicate plus cost/latency/tool-call/context ceilings). `tm bench list` prints every task
  found here.
- **`fixtures/<id>/`** — the starting-state files for task `<id>`. Copied into a fresh scratch
  directory before any run ever touches them — nothing in `fixtures/` is ever edited in place.
- **`solutions/<id>.patch`** — a reference fix for a hermetic bug-fix task, applied only by
  `tools/check-fixtures.sh`, never by a benchmark run itself (an agent under test never sees
  these). Kept outside `fixtures/` for exactly that reason.
- **`tools/check-fixtures.sh`** / **`tools/PROVENANCE.md`** — for each hermetic bug-fix task:
  copies the fixture to a fresh `mktemp` dir, asserts `test_command` fails before the patch and
  passes after it, and records that task's upstream provenance/license. Run by hand:
  `bash bench/tools/check-fixtures.sh`.

## Running the suite

- **`tm bench run`** — the default, deterministic path: replays each task's scripted transcript
  (`FixtureScriptProvider`) with no network call and no live model, scoring against the same
  fixture every time. A task whose fixture only sets `test_command` (no scripted steps) is
  "live-only" and silently skipped here — see `live-smoke.toml`'s own comment.
- **`tm bench run --live`** — drives each matched task through a real ticket run instead (D-032):
  copies the fixture into a scratch project, creates and activates a real worker ticket, runs it
  through the same dispatcher `tm run` uses, then scores by actually running `test_command`. Real
  cost/tool-calls/tokens replace the scripted path's byte-length proxy. Slower and
  non-deterministic; a real provider call unless `TM_TEST_MOCK_PROVIDER=1` is set; never part of
  `mise run verify`.
- **`tm bench report <report.json> [--out FILE]`** — renders a saved `BenchmarkReport` (from
  either mode's `--out`) as a markdown table.
- **`tm bench compare <a.json> <b.json>`** — the promotion-facing epoch-to-epoch comparison.

## Cross-tool comparison

**`cargo xtask bench-cross [--tools tm,opencode,codex,claude] [--task <filter>] [--out <dir>]
[--model <provider/model>] [--task-timeout <secs>] [--max-cost-usd <amount>]
[--tm-binary <path>] [--real-claude-auth] [--help|-h]`** (`mise run bench:cross` is the alias; see
`docs/decisions/D-033-cross-tool-benchmark.md`) runs this same task set identically through `tm`'s
own live path and through one or more external coding CLIs, and reports pass/fail, score, cost,
tool calls and wall time for every `(tool, task)` pair side by side. Also opt-in, also never part
of `mise run verify`/`hygiene`.

- `--tools` defaults to `tm` alone. Add `opencode`/`codex` freely — both already default to
  reading their own `OPENAI_API_KEY`-shaped credential from the environment for their normal use,
  so there's no extra credential wiring here.
- `claude` additionally requires `--real-claude-auth` — without it, `bench-cross` refuses to run
  rather than silently reaching a real, metered Anthropic API or an interactive Claude Code
  session by default.
- Requires the requested tools' own binaries (`opencode`, `codex`, `claude`) to already be
  installed and authenticated on `$PATH`; `bench-cross` does not install or configure any of them.
  `tm` is the exception: since a normal from-source dev workflow never installs this workspace's
  own compiled `tm` onto `$PATH`, the `tm` adapter resolves its binary itself rather than trusting
  a bare `tm` name — `--tm-binary <path>` overrides it explicitly when it exists (a mistyped or
  stale `--tm-binary` warns on stderr and falls through instead); if the flag is absent or not a
  real file it looks for a `tm`/`tm.exe` next to this `xtask` binary's own `current_exe()` (the
  common case, since `xtask` and `tm` are built into the same `target/<profile>/` directory),
  falling back to a `$PATH` search only if neither resolves to a real file.
- Every non-`tm` adapter now runs under a real edit/bash permission posture instead of a headless
  no-op: `claude -p --permission-mode bypassPermissions`, `codex exec --sandbox workspace-write`,
  `opencode run --auto`. `tm` needs no such flag — it always runs the ticket loop directly inside
  the scratch working dir. Each tool's actual posture is printed in the report header.
- `--model <provider/model>` (e.g. `anthropic/claude-sonnet-5`) pins every requested tool to the
  same model rather than each tool's own default/last-configured one — `--model` for
  claude/codex/opencode, and for `tm` a scratch `providers.toml` `coder.fast` role candidate
  written right after `tm init`.
- `--task-timeout <secs>` bounds each adapter's own subprocess work; a call that runs past it is
  killed (whole process group, not just the direct child) and the pair is reported as `TIMEOUT`
  rather than `pass`/`fail`.
- `--max-cost-usd <amount>` stops scheduling further `(tool, task)` pairs once cumulative reported
  spend reaches it (checked between pairs, not mid-pair — a pair already running still finishes).
- The report header also lists each requested tool's own `--version` output.

Example, comparing `tm` against `opencode` on the hermetic Python fixtures only:

```sh
cargo run -p xtask -- bench-cross --tools tm,opencode --task py- --out /tmp/tm-bench-cross-demo
```

Unit tests (`cargo test -p xtask`, part of `mise run verify`) exercise the harness's own scoring
and reporting logic against a scripted `FakeAdapter` — they never spawn `tm`, `opencode`, `codex`,
or `claude`, and never touch a network.

## Offline paired evidence prefetch vs baseline (#68)

Compares a ticket run that starts with the full `tm_context::compile` pack against the same run
starting with only its `Objective` and `Budget` sections. No live provider or network is used:

```sh
cargo test -j 2 -p tm-e2e --test evidence_prefetch_e2e -- --nocapture
```

It prints a per-case table and a JSON report. Task outcome (`Submitted`) and evidence correctness
are asserted before any metric is compared.

**Configuration.** `FixedClock::epoch()`, `CounterIds::new()`, deterministic git commits, 4 rounds
per case in `ABBA` order (`B->P, P->B, P->B, B->P`), and a blake3 fingerprint assertion that both
arms start from identical fixtures. Reads, provider calls, pack bytes, context bytes and dropped
sections must be identical across rounds. Provider: `QueryBasedMockProvider`
(`crates/tm-e2e/tests/evidence_prefetch/mock.rs`), which is given the paths and symbols to report
but not their values, and takes `0ms`. "Tokens" are local estimates
(`tm_context::estimate_tokens_prose`, about 4 characters per token), not provider tokens or cost.

**Cases** (`evidence_prefetch/fixtures.rs`), with a 10,000-token pack budget except the last:

1. `small_focused_code`: single-file lookup among unrelated files.
2. `overlapping_tickets`: a closed sibling and a hard dependency touch the same file; the
   sibling's evidence must not reach the dependency section.
3. `stale_evidence_conflict`: old dependency evidence contradicts current source, so the mock
   reads the file.
4. `stale_pack_after_edit`: the file changes after the pack is compiled.
5. `large_context_multi_file` (4,000 tokens): 20 distractor modules, an oversized `AGENTS.md`, a
   recorded decision and 2 target modules.

**Results** (baseline -> prefetch). The counts and bytes are deterministic:

| Case | Reads | Provider calls | Initial pack bytes | Cumulative request bytes |
| --- | --- | --- | --- | --- |
| `small_focused_code` | 1 -> 0 | 3 -> 2 | 261 -> 1,075 | 10,819 -> 8,805 |
| `overlapping_tickets` | 2 -> 0 | 4 -> 2 | 271 -> 1,235 | 18,694 -> 9,282 |
| `stale_evidence_conflict` | 1 -> 1 | 3 -> 3 | 282 -> 1,202 | 10,615 -> 13,828 |
| `stale_pack_after_edit` | 1 -> 1 | 3 -> 3 | 265 -> 930 | 10,602 -> 13,050 |
| `large_context_multi_file` | 2 -> 0 | 4 -> 2 | 307 -> 3,806 | 15,221 -> 14,502 |
| Total | 7 -> 2 | 17 -> 12 | 1,386 -> 8,248 | 65,951 -> 59,467 |

- **Wins:** in the three fresh cases reads drop from 5 to 0, provider calls from 11 to 6, and
  cumulative request bytes from 44,734 to 32,589 (-27%).
- **Regressions:** the two stale cases save no reads and send 21,217 -> 26,878 bytes (+27%). The
  initial pack is larger in every case. Estimated tokens over all five cases: 16,492 -> 14,872.
- **Time regresses.** Compiling the pack dominates, because the mock answers instantly. In one
  debug-build run on a heavily loaded 18-core Mac (load average about 40 to 100), the sum of
  per-case median wall times was 0.48s -> 4.60s, of which 4.23s was compile. Another run at higher
  load was several times slower, so treat these only as a direction. Release builds were not
  measured. Indexing happens during setup and is not counted in either arm.

**Limits.**

- The mock reads a file only when the prompt does not settle the answer, so "reads saved" assumes
  a model that trusts prefetched content. It is an upper bound, not a measurement of model
  behavior.
- In `stale_pack_after_edit` the mock is *told* to verify the live hash. The case shows that the
  verifier rejects a stale answer (a second test drops the instruction and gets one); it does not
  show that `tm` or a model would notice the edit.
- The mock is given the dependency's ticket id and the decision's subject. The baseline can report
  the decision only because a fixture source comment repeats it.
- The pack goes straight into `AgentLoop`. `tm run` through the scheduler first renders it to text
  and wraps it as a single section, which this does not reproduce.
- Five small synthetic cases say nothing about real repositories, success rates or provider cost.

## Adding a task

Do not name a task `live-smoke` — that id is reserved for `bench-live-seeded-provider`'s own
plumbing-proof fixture (`tasks/live-smoke.toml`'s own comment explains why). For a hermetic
bug-fix task, follow `tools/PROVENANCE.md`'s existing entries and re-run
`bash bench/tools/check-fixtures.sh` before committing.
