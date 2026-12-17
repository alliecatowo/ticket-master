//! Offline PTY regression test for Ticketmaster #67: suspending the TUI with `SIGTSTP`,
//! verifying terminal restoration, resuming with `SIGCONT`, and proving the resumed TUI repaints
//! and handles the next keypress without exiting or wedging stdin.

mod support;

#[cfg(unix)]
mod unix_tests {
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use portable_pty::CommandBuilder;

    use crate::support;

    const WAIT: Duration = Duration::from_secs(10);
    const SHORT_WAIT: Duration = Duration::from_secs(5);

    /// Ensures a stopped child process is never leaked if an assertion panics mid-test.
    struct ChildCleanupGuard {
        pid: Option<u32>,
    }

    impl ChildCleanupGuard {
        fn new(pid: u32) -> Self {
            Self { pid: Some(pid) }
        }

        fn disarm(&mut self) {
            self.pid = None;
        }
    }

    impl Drop for ChildCleanupGuard {
        fn drop(&mut self) {
            if let Some(pid) = self.pid {
                let _ = Command::new("kill")
                    .args(["-s", "KILL", &pid.to_string()])
                    .status();
            }
        }
    }

    fn init_project() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("tempdir");
        tm_core::Store::open(tmp.path()).expect("open (and thereby create) a fresh .tm project");
        tmp
    }

    fn send_signal(sig_name: &str, pid: u32) {
        let status = Command::new("kill")
            .args(["-s", sig_name, &pid.to_string()])
            .status()
            .expect("`kill` must run to deliver a real signal in this test");
        assert!(status.success(), "kill -s {sig_name} {pid} failed");
    }

    fn is_stopped(pid: u32) -> bool {
        let output = Command::new("ps")
            .args(["-o", "state=", "-p", &pid.to_string()])
            .output()
            .expect("`ps` must run to inspect kernel process state");
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .starts_with('T')
    }

    fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn has(screen: &[String], needle: &str) -> bool {
        screen.iter().any(|line| line.contains(needle))
    }

    #[test]
    fn tui_suspend_restores_terminal_resumes_and_handles_next_keypress() {
        let project = init_project();
        let tm_home = tempfile::tempdir().expect("tempdir");

        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_tm"));
        cmd.arg("--project");
        cmd.arg(project.path());
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TM_TEST_MOCK_PROVIDER", "1");
        cmd.env("TM_HOME", tm_home.path());
        cmd.env("TM_NOTIFY", "0");

        let mut pty = support::Pty::spawn(cmd, 100, 30).expect("spawn `tm` inside a pty");
        let pid = pty.pid().expect("spawned pty child must expose a pid");
        let mut guard = ChildCleanupGuard::new(pid);

        // 1. Verify startup: TUI renders and enables alternate screen, bracketed paste, and mouse capture.
        let screen = pty.wait_for("Ask tm anything", WAIT);
        assert!(
            has(&screen, "Ask tm anything"),
            "TUI must render initial prompt box, got: {screen:?}"
        );
        assert!(pty.is_running(), "TUI must remain running after startup");
        assert!(
            pty.alternate_screen(),
            "TUI must enter alternate screen on startup"
        );
        assert!(
            pty.bracketed_paste(),
            "TUI must enable bracketed paste on startup"
        );
        assert!(
            pty.mouse_capture(),
            "TUI must enable mouse capture on startup"
        );

        assert!(!pty.local_modes_restored(), "TUI must change tty modes");

        // 2. Suspend (SIGTSTP) + Restore: child stops and terminal modes are restored.
        send_signal("TSTP", pid);
        assert!(
            wait_until(SHORT_WAIT, || is_stopped(pid)),
            "child process {pid} must enter kernel stopped state after SIGTSTP"
        );
        assert!(
            wait_until(Duration::from_secs(2), || !pty.alternate_screen()),
            "SIGTSTP handler must leave alternate screen before stopping"
        );
        let _ = pty.settle(Duration::from_millis(100), Duration::from_millis(500));
        assert!(
            !pty.alternate_screen(),
            "alternate screen must be disabled while suspended"
        );
        assert!(
            !pty.bracketed_paste(),
            "bracketed paste must be disabled while suspended"
        );
        assert!(
            !pty.mouse_capture(),
            "mouse capture must be disabled while suspended"
        );
        assert!(
            pty.is_running(),
            "suspended child must be stopped, not exited"
        );

        assert!(pty.local_modes_restored(), "suspend must restore tty modes");

        // 3. Resume (SIGCONT): child leaves stopped state and re-enters TUI modes + repaints.
        send_signal("CONT", pid);
        assert!(
            wait_until(SHORT_WAIT, || !is_stopped(pid)),
            "child process {pid} must leave stopped state after SIGCONT"
        );
        assert!(
            wait_until(SHORT_WAIT, || pty.alternate_screen()),
            "SIGCONT resume must re-enter alternate screen (child running={})",
            pty.is_running()
        );
        let screen = pty.wait_for("Ask tm anything", SHORT_WAIT);
        assert!(
            has(&screen, "Ask tm anything"),
            "resumed TUI must repaint the chat prompt box, got: {screen:?}"
        );
        assert!(
            pty.is_running(),
            "resumed TUI must stay alive after SIGCONT"
        );
        assert!(
            pty.alternate_screen(),
            "alternate screen must be active after resume"
        );
        assert!(
            pty.bracketed_paste(),
            "bracketed paste must be re-enabled after resume"
        );
        assert!(
            pty.mouse_capture(),
            "mouse capture must be re-enabled after resume"
        );

        assert!(!pty.local_modes_restored(), "resume must re-enter raw mode");

        // 4. Next keypress: typing immediately after resume reaches the chat prompt without \r.
        pty.write(b"resumed-ok")
            .expect("write keypresses after resume");
        let screen = pty.wait_for("resumed-ok", SHORT_WAIT);
        assert!(
            has(&screen, "resumed-ok"),
            "next keypresses after SIGCONT resume must reach the prompt, got: {screen:?}"
        );

        // Clear the prompt and exit cleanly with Ctrl+U then Ctrl+D.
        pty.write(&[0x15]).expect("ctrl-u to clear prompt");
        pty.write(&[0x04]).expect("ctrl-d to quit cleanly");
        let exited_cleanly = pty.wait(WAIT).expect("wait for clean exit after ctrl-d");
        guard.disarm();
        assert!(
            exited_cleanly,
            "`tm` must exit 0 cleanly on ctrl-d after suspend/resume"
        );
        assert!(
            wait_until(Duration::from_secs(1), || !pty.alternate_screen()),
            "clean exit must leave alternate screen"
        );
        assert!(
            !pty.alternate_screen(),
            "alternate screen must be disabled after exit"
        );
        assert!(
            !pty.bracketed_paste(),
            "bracketed paste must be disabled after exit"
        );
        assert!(
            !pty.mouse_capture(),
            "mouse capture must be disabled after exit"
        );

        assert!(pty.local_modes_restored(), "exit must restore tty modes");
    }
}
