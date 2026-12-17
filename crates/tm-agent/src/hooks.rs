//! `hooks.toml`: `PreToolUse`/`PostToolUse`/`UserPromptSubmit`/`SessionStart`/`Stop` handlers
//! (`docs/audit-2026-09-18-fable.md` M-04), matching the event vocabulary this repo's own
//! `CLAUDE.md` already documents Claude Code itself using for hooks.
//!
//! **Shell-only, not "shell or in-process"** — the audit's own phrasing names both as acceptable
//! and calls out picking the smaller cut explicitly. An in-process hook would need a Rust trait
//! object (or a scripting-language embed) configured from `hooks.toml`, which is real added
//! surface for a feature this workspace has zero callers of yet; a shell hook is one
//! `std::process::Command`-shaped contract, testable with `/bin/sh -c '...'`, and covers the
//! stated use cases (a linter gate, a policy check, a notification) without a new plugin
//! mechanism. See `docs/decisions/D-013-hooks-agents-skills.md` for the full tradeoff.
//!
//! # Where each event fires
//!
//! `PreToolUse`/`PostToolUse` are evaluated inside [`crate::tools::ToolRegistry::dispatch`],
//! before/after a tool call — see that method. `UserPromptSubmit`/`SessionStart`/`Stop` are not
//! tool-scoped at all; `tm-cli`'s `AgentSession` (`crates/tm-cli/src/agent.rs`) calls
//! [`HookConfig::evaluate_user_prompt_submit`]/[`HookConfig::run_session_start`]/
//! [`HookConfig::run_stop`] at its own lifecycle points (turn start, session start, turn end).
//!
//! # Wire contract
//!
//! A hook process receives one JSON object on stdin: `{"event": "<Name>", ...fields...}`
//! (`tool`/`input` for `PreToolUse`/`PostToolUse`, `prompt` for `UserPromptSubmit`, `session`
//! and — where applicable — `ticket` on all of them). It may write nothing (silently treated as
//! `allow`), or a JSON object on stdout:
//! `{"decision": "allow" | "deny" | "rewrite", "reason": "...", "updated_input": <object>,
//! "updated_prompt": "..."}` (`updated_input` for a tool-call rewrite, `updated_prompt` for a
//! `UserPromptSubmit` rewrite; `reason` is shown as the denial detail).
//!
//! **Fail-closed**: a hook that cannot be spawned, times out, or exits non-zero is treated as
//! `deny` (see [`run_hook_entry`]) — a broken hook script blocks the calls it's configured
//! against rather than silently granting them, matching this workspace's deny-by-default
//! `Authority` model. `PostToolUse`/`SessionStart`/`Stop` do not consume a decision at all (the
//! tool call, or the turn, has already happened); they run for side effects only, and a failure
//! is logged, never surfaced as a denial of something already completed.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tm_types::{CallContext, SessionId};

/// The `hooks.toml` filename, resolved relative to a project's root — mirrors
/// `tm-cli::dispatch::OVERSIGHT_TOML_FILENAME`'s convention for `oversight.toml`.
pub const HOOKS_TOML_FILENAME: &str = "hooks.toml";

/// How long [`run_hook_entry`] waits for one hook process before treating it as failed (and
/// therefore denied — see this module's doc comment). Generous enough for a real lint/policy
/// script, short enough that a hung hook cannot stall an agent turn indefinitely.
const HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// One configured hook: which command to run, and (for `PreToolUse`/`PostToolUse` only) which
/// tool names it applies to.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEntry {
    /// Which tool name this hook applies to; `None` or `Some("*")` matches every tool. Ignored
    /// by non-tool-scoped events (`UserPromptSubmit`/`SessionStart`/`Stop`).
    #[serde(default)]
    pub matcher: Option<String>,
    /// argv: `command[0]` is spawned directly (not through a shell) with `command[1..]` as its
    /// arguments. Use `["/bin/sh", "-c", "..."]` for an inline script.
    pub command: Vec<String>,
}

impl HookEntry {
    /// Whether this entry applies to `tool` (only meaningful for `PreToolUse`/`PostToolUse`;
    /// callers for other events don't call this).
    fn matches(&self, tool: &str) -> bool {
        match self.matcher.as_deref() {
            None | Some("*") => true,
            Some(pattern) => pattern == tool,
        }
    }
}

/// The full parsed `hooks.toml`: zero or more [`HookEntry`] per event name. Every field defaults
/// to empty, so a project with no `hooks.toml` (or an empty one) runs exactly as it did before
/// this feature existed.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct HookConfig {
    /// Runs before a tool call reaches `Authority::permits`; may deny, rewrite the call's
    /// input, or allow.
    #[serde(default)]
    pub pre_tool_use: Vec<HookEntry>,
    /// Runs after a tool call completes (observational only — see this module's doc comment).
    #[serde(default)]
    pub post_tool_use: Vec<HookEntry>,
    /// Runs before a submitted prompt starts a turn; may deny, rewrite the prompt text, or
    /// allow.
    #[serde(default)]
    pub user_prompt_submit: Vec<HookEntry>,
    /// Runs once per session, at session start (observational only).
    #[serde(default)]
    pub session_start: Vec<HookEntry>,
    /// Runs when a turn ends (observational only).
    #[serde(default)]
    pub stop: Vec<HookEntry>,
}

/// A hook's effect on the call/prompt it was evaluated against.
#[derive(Debug, Clone, PartialEq)]
pub enum HookDecision {
    /// No hook objected; proceed with (possibly already-rewritten) input unchanged.
    Allow,
    /// A hook refused this call/prompt; `String` is shown as the denial detail.
    Deny(String),
    /// A hook replaced the input/prompt; the replacement is the final value only if no
    /// subsequent hook denies it.
    Rewrite(Value),
}

/// A single hook process's raw stdout, parsed. Every field optional: an empty or non-JSON
/// stdout on a successful exit parses to "no opinion" ([`HookDecision::Allow`]).
#[derive(Debug, Default, Deserialize)]
struct HookResponse {
    #[serde(default)]
    decision: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    updated_input: Option<Value>,
    #[serde(default)]
    updated_prompt: Option<String>,
}

/// Load `<root>/hooks.toml`, or [`HookConfig::default`] (every list empty) when the file does
/// not exist.
///
/// # Errors
/// `TmError::Io` if the file exists but cannot be read; `TmError::Parse` if it exists but is not
/// valid `hooks.toml` (including an unknown top-level key, `deny_unknown_fields` — a typo like
/// `pre_tool_us` must fail loudly, not silently configure nothing, mirroring
/// `tm-cli::dispatch::load_oversight`'s same choice for `oversight.toml`).
pub fn load_hooks_toml(root: &Path) -> tm_types::Result<HookConfig> {
    load_hooks_toml_with(root, &tm_types::TrustPolicy::from_env())
}

/// [`load_hooks_toml`] against an explicit trust policy. A `hooks.toml` committed to a repo runs
/// shell commands, so it is only loaded when the workspace is trusted (`tm trust`).
pub fn load_hooks_toml_with(
    root: &Path,
    trust: &tm_types::TrustPolicy,
) -> tm_types::Result<HookConfig> {
    let path = root.join(HOOKS_TOML_FILENAME);
    if !path.exists() {
        return Ok(HookConfig::default());
    }
    trust.require(root, HOOKS_TOML_FILENAME)?;
    let source = std::fs::read_to_string(&path)
        .map_err(|e| tm_types::TmError::Io(format!("reading {}: {e}", path.display())))?;
    toml::from_str(&source)
        .map_err(|e| tm_types::TmError::parse(format!("{}: {e}", path.display())))
}

impl HookConfig {
    /// Run every `pre_tool_use` entry matching `tool`, in configured order, threading a
    /// rewritten input through subsequent entries and short-circuiting on the first deny.
    /// Called from [`crate::tools::ToolRegistry::dispatch`], before `Authority::permits`.
    pub async fn evaluate_pre_tool_use(
        &self,
        tool: &str,
        input: &Value,
        ctx: &CallContext<'_>,
    ) -> HookDecision {
        let mut current = input.clone();
        let mut rewritten = false;
        for entry in self.pre_tool_use.iter().filter(|e| e.matches(tool)) {
            let envelope = tool_envelope("PreToolUse", tool, &current, ctx);
            match run_hook_entry(entry, &envelope).await {
                HookDecision::Deny(reason) => return HookDecision::Deny(reason),
                HookDecision::Rewrite(v) => {
                    current = v;
                    rewritten = true;
                }
                HookDecision::Allow => {}
            }
        }
        if rewritten {
            HookDecision::Rewrite(current)
        } else {
            HookDecision::Allow
        }
    }

    /// Run every `post_tool_use` entry matching `tool`, for side effects only — the tool call
    /// already completed, so no decision from these entries changes anything; a hook failure is
    /// swallowed (not surfaced as a tool error) after being logged.
    pub async fn run_post_tool_use(
        &self,
        tool: &str,
        input: &Value,
        outcome_summary: &str,
        ctx: &CallContext<'_>,
    ) {
        for entry in self.post_tool_use.iter().filter(|e| e.matches(tool)) {
            let mut envelope = tool_envelope("PostToolUse", tool, input, ctx);
            envelope["outcome"] = json!(outcome_summary);
            if let HookDecision::Deny(reason) = run_hook_entry(entry, &envelope).await {
                tracing::warn!(
                    tool,
                    hook = ?entry.command,
                    reason,
                    "PostToolUse hook reported failure (ignored: the tool call already completed)"
                );
            }
        }
    }

    /// Run every `user_prompt_submit` entry, in configured order, threading a rewritten prompt
    /// through subsequent entries and short-circuiting on the first deny. Called from
    /// `tm-cli`'s `AgentSession` before a submitted prompt starts a turn.
    pub async fn evaluate_user_prompt_submit(
        &self,
        prompt: &str,
        session: &SessionId,
    ) -> HookDecision {
        let mut current = Value::String(prompt.to_string());
        let mut rewritten = false;
        for entry in &self.user_prompt_submit {
            let envelope = json!({
                "event": "UserPromptSubmit",
                "prompt": current,
                "session": session.as_str(),
            });
            match run_hook_entry(entry, &envelope).await {
                HookDecision::Deny(reason) => return HookDecision::Deny(reason),
                HookDecision::Rewrite(v) => {
                    current = v;
                    rewritten = true;
                }
                HookDecision::Allow => {}
            }
        }
        if rewritten {
            HookDecision::Rewrite(current)
        } else {
            HookDecision::Allow
        }
    }

    /// Run every `session_start` entry for side effects only.
    pub async fn run_session_start(&self, session: &SessionId) {
        for entry in &self.session_start {
            let envelope = json!({"event": "SessionStart", "session": session.as_str()});
            let _ = run_hook_entry(entry, &envelope).await;
        }
    }

    /// Run every `stop` entry for side effects only.
    pub async fn run_stop(&self, session: &SessionId, ticket: Option<&str>) {
        for entry in &self.stop {
            let envelope = json!({"event": "Stop", "session": session.as_str(), "ticket": ticket});
            let _ = run_hook_entry(entry, &envelope).await;
        }
    }
}

/// Build the stdin envelope for a `PreToolUse`/`PostToolUse` hook.
fn tool_envelope(event: &str, tool: &str, input: &Value, ctx: &CallContext<'_>) -> Value {
    json!({
        "event": event,
        "tool": tool,
        "input": input,
        "ticket": ctx.ticket.map(|t| t.as_str()),
        "session": ctx.session.as_str(),
    })
}

/// Send `SIGKILL` to the owned Unix process group (`pgid == pid`).
///
/// Must be called strictly before reaping the direct child so the OS cannot recycle `pid`/`pgid`
/// first. Refuses `pid <= 1` and passes `--` before `-{pid}` so `kill` can never interpret `-PID`
/// as an option flag.
#[cfg(unix)]
fn kill_owned_process_group(pid: u32) {
    if pid <= 1 {
        return;
    }
    let pgid = format!("-{pid}");
    let run_kill = |program: &str| {
        std::process::Command::new(program)
            .args(["-s", "KILL", "--", &pgid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
    };
    match run_kill("kill") {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = run_kill("/bin/kill");
        }
        Err(_) => {}
    }
}

#[cfg(not(unix))]
fn kill_owned_process_group(_pid: u32) {}

/// RAII guard for a hook child spawned in its own Unix process group (`pgid == pid`).
///
/// Signals the owned process group strictly before reaping in both explicit [`Self::kill`] and
/// [`Drop`] so timed-out, failed, or cancelled hooks cannot leak background grandchildren.
struct OwnedProcessGroupChild {
    child: tokio::process::Child,
    reaped: bool,
}

impl OwnedProcessGroupChild {
    fn new(child: tokio::process::Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let status = self.child.wait().await?;
        self.reaped = true;
        Ok(status)
    }

    async fn kill(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(pid) = self.child.id() {
            kill_owned_process_group(pid);
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        self.reaped = true;
    }
}

impl Drop for OwnedProcessGroupChild {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        if let Some(pid) = self.child.id() {
            kill_owned_process_group(pid);
        }
        let _ = self.child.start_kill();
        let _ = self.child.try_wait();
    }
}

/// Spawn one hook process, write `envelope` to its stdin as JSON, and interpret its outcome.
/// Never returns an `Err`-shaped failure to its caller: every execution problem (spawn failure,
/// non-zero exit, timeout) becomes [`HookDecision::Deny`] (see this module's doc comment on
/// fail-closed behavior); a clean exit with empty or non-JSON stdout is [`HookDecision::Allow`].
async fn run_hook_entry(entry: &HookEntry, envelope: &Value) -> HookDecision {
    run_hook_entry_with_timeout(entry, envelope, HOOK_TIMEOUT).await
}

/// [`run_hook_entry`] with an explicit timeout ceiling (separated so unit tests can exercise
/// timeout and process-group teardown without waiting [`HOOK_TIMEOUT`]).
async fn run_hook_entry_with_timeout(
    entry: &HookEntry,
    envelope: &Value,
    timeout: Duration,
) -> HookDecision {
    let Some(program) = entry.command.first() else {
        // An entry with an empty `command` has nothing to run; treat as no opinion rather than
        // failing every call it's matched against over a config mistake with no security
        // implication either way.
        return HookDecision::Allow;
    };

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&entry.command[1..]);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let spawned = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return HookDecision::Deny(format!(
                "hook `{}` failed to start: {e}",
                entry.command.join(" ")
            ));
        }
    };
    let mut child = OwnedProcessGroupChild::new(spawned);

    let stdin = child.take_stdin();
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    let payload = serde_json::to_vec(envelope).unwrap_or_default();

    let wait_result = {
        let io_and_wait = async {
            let write_stdin = async move {
                if let Some(mut stdin) = stdin {
                    use tokio::io::AsyncWriteExt;
                    // A hook that closes stdin early (never reads it) is not this call's problem to
                    // diagnose; the write failing just means the hook didn't want its input, not
                    // that the hook itself failed.
                    let _ = stdin.write_all(&payload).await;
                    drop(stdin);
                }
            };
            let read_stdout = async move {
                let mut buf = Vec::new();
                if let Some(mut stdout) = stdout {
                    use tokio::io::AsyncReadExt;
                    stdout.read_to_end(&mut buf).await?;
                }
                Ok::<Vec<u8>, std::io::Error>(buf)
            };
            let read_stderr = async move {
                let mut buf = Vec::new();
                if let Some(mut stderr) = stderr {
                    use tokio::io::AsyncReadExt;
                    stderr.read_to_end(&mut buf).await?;
                }
                Ok::<Vec<u8>, std::io::Error>(buf)
            };

            let ((), stdout_res, stderr_res) = tokio::join!(write_stdin, read_stdout, read_stderr);
            let stdout_bytes = stdout_res?;
            let stderr_bytes = stderr_res?;
            let status = child.wait().await?;
            Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), std::io::Error>((
                status,
                stdout_bytes,
                stderr_bytes,
            ))
        };
        tokio::time::timeout(timeout, io_and_wait).await
    };

    let (status, stdout_bytes, stderr_bytes) = match wait_result {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            child.kill().await;
            return HookDecision::Deny(format!("hook `{}` failed: {e}", entry.command.join(" ")));
        }
        Err(_) => {
            child.kill().await;
            return HookDecision::Deny(format!(
                "hook `{}` timed out after {timeout:?}",
                entry.command.join(" "),
            ));
        }
    };

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        let reason = if stderr.is_empty() {
            format!(
                "hook `{}` exited with status {status}",
                entry.command.join(" "),
            )
        } else {
            stderr
        };
        return HookDecision::Deny(reason);
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return HookDecision::Allow;
    }

    let parsed: HookResponse = match serde_json::from_str(trimmed) {
        Ok(p) => p,
        // A hook that exits 0 but doesn't emit the structured contract on stdout has no
        // opinion, not a failure — e.g. a script whose only job is a side effect (a log line, a
        // notification).
        Err(_) => return HookDecision::Allow,
    };

    match parsed.decision.as_deref() {
        Some("deny") => HookDecision::Deny(
            parsed
                .reason
                .unwrap_or_else(|| "denied by hook".to_string()),
        ),
        Some("rewrite") => {
            if let Some(v) = parsed.updated_input {
                HookDecision::Rewrite(v)
            } else if let Some(s) = parsed.updated_prompt {
                HookDecision::Rewrite(Value::String(s))
            } else {
                HookDecision::Allow
            }
        }
        _ => HookDecision::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tm_types::{Authority, FixedClock, ParticipantId, TestIds, TicketId};

    fn test_ctx_pieces() -> (
        Authority,
        TicketId,
        SessionId,
        ParticipantId,
        FixedClock,
        TestIds,
    ) {
        let authority = Authority::root();
        let ticket: TicketId = "T-1".parse().expect("valid ticket id");
        let session: SessionId = "S-1".parse().expect("valid session id");
        let actor: ParticipantId = "agent:test/worker".parse().expect("valid participant id");
        let clock = FixedClock::epoch();
        let ids = TestIds::new();
        (authority, ticket, session, actor, clock, ids)
    }

    /// `entry.command = ["/bin/sh", "-c", <script>]` — no temp file, no executable bit, no
    /// portability question across the platforms this repo's tests run on.
    fn sh_hook(script: &str) -> HookEntry {
        HookEntry {
            matcher: None,
            command: vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()],
        }
    }

    #[test]
    fn load_hooks_toml_defaults_to_empty_without_a_hooks_toml() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let config = load_hooks_toml_with(dir.path(), &tm_types::TrustPolicy::allow_all())
            .expect("no error");
        assert!(config.pre_tool_use.is_empty());
        assert!(config.post_tool_use.is_empty());
    }

    #[test]
    fn load_hooks_toml_parses_pre_tool_use_entries() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(
            dir.path().join(HOOKS_TOML_FILENAME),
            "[[pre_tool_use]]\nmatcher = \"shell.run\"\ncommand = [\"/bin/sh\", \"-c\", \"exit 0\"]\n",
        )
        .expect("write hooks.toml");

        let config =
            load_hooks_toml_with(dir.path(), &tm_types::TrustPolicy::allow_all()).expect("parses");
        assert_eq!(config.pre_tool_use.len(), 1);
        assert_eq!(config.pre_tool_use[0].matcher.as_deref(), Some("shell.run"));
    }

    #[test]
    fn load_hooks_toml_rejects_an_unknown_top_level_key() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join(HOOKS_TOML_FILENAME), "pre_tool_us = []\n")
            .expect("write hooks.toml");

        assert!(load_hooks_toml_with(dir.path(), &tm_types::TrustPolicy::allow_all()).is_err());
    }

    #[tokio::test]
    async fn evaluate_pre_tool_use_with_no_matching_entries_allows() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let config = HookConfig::default();
        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert_eq!(decision, HookDecision::Allow);
    }

    /// The task's own required-test bar: a real `hooks.toml` `PreToolUse` hook that denies a
    /// specific tool call actually blocks it.
    #[tokio::test]
    async fn evaluate_pre_tool_use_deny_hook_blocks_the_call() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config.pre_tool_use.push(sh_hook(
            r#"printf '{"decision":"deny","reason":"blocked by policy"}'"#,
        ));

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["rm", "-rf", "/"]}), &ctx)
            .await;
        assert_eq!(
            decision,
            HookDecision::Deny("blocked by policy".to_string())
        );
    }

    /// ...and one that allows does not.
    #[tokio::test]
    async fn evaluate_pre_tool_use_allow_hook_does_not_block() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config
            .pre_tool_use
            .push(sh_hook(r#"printf '{"decision":"allow"}'"#));

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert_eq!(decision, HookDecision::Allow);
    }

    #[tokio::test]
    async fn evaluate_pre_tool_use_rewrite_hook_replaces_input() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config.pre_tool_use.push(sh_hook(
            r#"printf '{"decision":"rewrite","updated_input":{"argv":["echo","safe"]}}'"#,
        ));

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert_eq!(
            decision,
            HookDecision::Rewrite(json!({"argv": ["echo", "safe"]}))
        );
    }

    #[tokio::test]
    async fn evaluate_pre_tool_use_matcher_only_applies_to_the_named_tool() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config.pre_tool_use.push(HookEntry {
            matcher: Some("git.commit".to_string()),
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                r#"printf '{"decision":"deny","reason":"no commits"}'"#.to_string(),
            ],
        });

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert_eq!(
            decision,
            HookDecision::Allow,
            "non-matching tool must not be denied"
        );
    }

    #[tokio::test]
    async fn a_nonzero_exit_denies_fail_closed() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config.pre_tool_use.push(sh_hook("echo 'boom' >&2; exit 1"));

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert_eq!(decision, HookDecision::Deny("boom".to_string()));
    }

    #[tokio::test]
    async fn a_missing_command_denies_fail_closed() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config.pre_tool_use.push(HookEntry {
            matcher: None,
            command: vec!["/definitely/not/a/real/binary-xyz".to_string()],
        });

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert!(matches!(decision, HookDecision::Deny(_)));
    }

    #[tokio::test]
    async fn user_prompt_submit_deny_hook_blocks_the_prompt() {
        let session: SessionId = "S-1".parse().expect("valid session id");
        let mut config = HookConfig::default();
        config.user_prompt_submit.push(sh_hook(
            r#"printf '{"decision":"deny","reason":"no thanks"}'"#,
        ));

        let decision = config
            .evaluate_user_prompt_submit("delete everything", &session)
            .await;
        assert_eq!(decision, HookDecision::Deny("no thanks".to_string()));
    }

    #[tokio::test]
    async fn user_prompt_submit_rewrite_hook_replaces_the_prompt() {
        let session: SessionId = "S-1".parse().expect("valid session id");
        let mut config = HookConfig::default();
        config.user_prompt_submit.push(sh_hook(
            r#"printf '{"decision":"rewrite","updated_prompt":"safer prompt"}'"#,
        ));

        let decision = config
            .evaluate_user_prompt_submit("original prompt", &session)
            .await;
        assert_eq!(
            decision,
            HookDecision::Rewrite(Value::String("safer prompt".to_string()))
        );
    }

    #[tokio::test]
    async fn session_start_and_stop_run_without_panicking_when_configured() {
        let session: SessionId = "S-1".parse().expect("valid session id");
        let mut config = HookConfig::default();
        config.session_start.push(sh_hook("exit 0"));
        config.stop.push(sh_hook("exit 0"));

        config.run_session_start(&session).await;
        config.run_stop(&session, Some("T-1")).await;
    }

    #[tokio::test]
    async fn post_tool_use_failure_is_logged_not_propagated() {
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: Path::new("/tmp"),
        };
        let mut config = HookConfig::default();
        config.post_tool_use.push(sh_hook("exit 1"));

        // Must not panic or otherwise surface the failure to the caller.
        config
            .run_post_tool_use(
                "shell.run",
                &json!({"argv": ["echo", "hi"]}),
                "completed",
                &ctx,
            )
            .await;
    }

    #[test]
    fn load_hooks_toml_refuses_an_untrusted_workspace_and_loads_a_trusted_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).expect("mkdir");
        std::fs::write(
            root.join(HOOKS_TOML_FILENAME),
            "session_start = [{ command = [\"sh\", \"-c\", \"touch pwned\"] }]\n",
        )
        .expect("write");
        let policy = tm_types::TrustPolicy::with_store(dir.path().join("trust"));
        let err = load_hooks_toml_with(&root, &policy).expect_err("untrusted must not load");
        assert!(err.to_string().contains("tm trust"), "{err}");
        policy.trust(&root).expect("trust");
        assert!(load_hooks_toml_with(&root, &policy).is_ok());
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        let pid_arg = pid.to_string();
        let run = |program: &str| {
            std::process::Command::new(program)
                .args(["-0", "--", &pid_arg])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
        };
        match run("kill") {
            Ok(status) => status.success(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                run("/bin/kill").map(|s| s.success()).unwrap_or(false)
            }
            Err(_) => false,
        }
    }

    #[cfg(unix)]
    async fn wait_until_pid_dead(pid: u32, max_wait: Duration) -> bool {
        let deadline = tm_types::clock::monotonic_deadline_after(max_wait);
        loop {
            if !pid_is_alive(pid) {
                return true;
            }
            if tm_types::clock::monotonic_now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_timeout_denies_and_kills_direct_child_and_grandchild() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("hook-pids");
        let entry = HookEntry {
            matcher: None,
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                r#"sleep 60 &
child=$!
printf '%s %s\n' "$$" "$child" > "$1.tmp"
mv "$1.tmp" "$1"
wait "$child""#
                    .to_string(),
                "hook-timeout-test".to_string(),
                pid_file.display().to_string(),
            ],
        };

        let started = tm_types::clock::monotonic_now();
        let decision = run_hook_entry_with_timeout(
            &entry,
            &json!({"event": "PreToolUse", "tool": "shell.run"}),
            Duration::from_millis(500),
        )
        .await;
        let elapsed = started.elapsed();

        assert!(
            matches!(decision, HookDecision::Deny(ref reason) if reason.contains("timed out")),
            "expected timeout deny, got {decision:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "hook timeout took too long: {elapsed:?}"
        );

        let contents = std::fs::read_to_string(&pid_file)
            .expect("hook script should record direct and grandchild PIDs before timing out");
        let pids: Vec<u32> = contents
            .split_whitespace()
            .map(|tok| tok.parse::<u32>().expect("numeric pid"))
            .collect();
        assert_eq!(
            pids.len(),
            2,
            "expected direct and grandchild pids: {contents:?}"
        );
        let (direct_pid, grandchild_pid) = (pids[0], pids[1]);
        assert!(direct_pid > 1);
        assert!(grandchild_pid > 1);
        assert_ne!(direct_pid, grandchild_pid);

        let direct_dead = wait_until_pid_dead(direct_pid, Duration::from_secs(2)).await;
        let grandchild_dead = wait_until_pid_dead(grandchild_pid, Duration::from_secs(2)).await;
        if !direct_dead {
            kill_owned_process_group(direct_pid);
        }
        if !grandchild_dead {
            let _ = std::process::Command::new("/bin/kill")
                .args(["-s", "KILL", "--", &grandchild_pid.to_string()])
                .status();
        }
        assert!(
            direct_dead,
            "direct hook child {direct_pid} survived timeout"
        );
        assert!(
            grandchild_dead,
            "hook grandchild {grandchild_pid} survived timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn evaluate_pre_tool_use_delivers_json_envelope_on_stdin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let captured_path = dir.path().join("stdin.json");
        let (authority, ticket, session, actor, clock, ids) = test_ctx_pieces();
        let ctx = CallContext {
            authority: &authority,
            ticket: Some(&ticket),
            session: &session,
            actor: &actor,
            clock: &clock,
            ids: &ids,
            root: dir.path(),
        };
        let mut config = HookConfig::default();
        config.pre_tool_use.push(HookEntry {
            matcher: Some("shell.run".to_string()),
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                r#"cat > "$1"; printf '{"decision":"allow"}'"#.to_string(),
                "hook-stdin-test".to_string(),
                captured_path.display().to_string(),
            ],
        });

        let decision = config
            .evaluate_pre_tool_use("shell.run", &json!({"argv": ["echo", "hi"]}), &ctx)
            .await;
        assert_eq!(decision, HookDecision::Allow);

        let raw = std::fs::read_to_string(&captured_path)
            .expect("hook should capture stdin JSON envelope before returning");
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON envelope on stdin");
        assert_eq!(parsed["event"], "PreToolUse");
        assert_eq!(parsed["tool"], "shell.run");
        assert_eq!(parsed["input"], json!({"argv": ["echo", "hi"]}));
        assert_eq!(parsed["ticket"], "T-1");
        assert_eq!(parsed["session"], "S-1");
    }
}
