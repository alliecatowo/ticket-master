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

    fn tm_command(
        project: &std::path::Path,
        home: &std::path::Path,
        path: Option<&std::ffi::OsStr>,
    ) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_tm"));
        cmd.arg("--project");
        cmd.arg(project);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TM_TEST_MOCK_PROVIDER", "1");
        cmd.env("TM_HOME", home);
        cmd.env("TM_NOTIFY", "0");
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        cmd
    }

    /// Both Unicode and ASCII locales draw a prompt ending just above the status footer.
    /// Check both borders at full width so a stale, clipped or shifted frame cannot pass.
    fn has_fresh_layout(screen: &[String], cols: usize, rows: usize) -> bool {
        if screen.len() != rows || rows < 4 || cols < 2 {
            return false;
        }
        let top = &screen[rows - 4];
        let bottom = &screen[rows - 2];
        let ascii = format!("+{}+", "-".repeat(cols - 2));
        let line = "─".repeat(cols - 2);
        ((top == &ascii && bottom == &ascii)
            || (top == &format!("╭{line}╮") && bottom == &format!("╰{line}╯")))
            && screen[rows - 1].contains("mock/m1")
    }

    fn check_fullscreen(pty: &mut support::Pty, cols: usize, rows: usize) {
        assert!(
            wait_until(WAIT, || {
                pty.alternate_screen()
                    && pty.bracketed_paste()
                    && pty.mouse_capture()
                    && !pty.local_modes_restored()
                    && has_fresh_layout(&pty.screen(), cols, rows)
            }),
            "expected fullscreen at {cols}x{rows}, got {:#?}",
            pty.screen()
        );
    }

    fn start_draft(pty: &mut support::Pty) {
        pty.write(b"draft-").unwrap();
        assert!(has(&pty.wait_for("draft-", SHORT_WAIT), "draft-"));
    }

    fn finish_draft(pty: &mut support::Pty, suffix: &str) {
        pty.write(suffix.as_bytes()).unwrap();
        let text = &format!("draft-{suffix}");
        assert!(has(&pty.wait_for(text, SHORT_WAIT), text));
        pty.write(&[0x15]).unwrap(); // Ctrl-U
        assert!(!has(&pty.wait_until_gone(text, SHORT_WAIT), text));
    }

    fn quit_and_check_shell(pty: &mut support::Pty, guard: &mut ChildCleanupGuard) {
        pty.write(&[0x04]).unwrap(); // Ctrl-D
        let ok = pty.wait(WAIT).unwrap();
        guard.disarm();
        assert!(ok, "tm must exit successfully");
        assert!(wait_until(SHORT_WAIT, || !pty.alternate_screen()
            && !pty.bracketed_paste()
            && !pty.mouse_capture()));
        assert!(pty.local_modes_restored());
    }

    #[test]
    fn tui_suspend_twice_with_resizes_while_stopped_repaints_fresh_geometry() {
        let project = init_project();
        let home = tempfile::tempdir().unwrap();
        let cmd = tm_command(project.path(), home.path(), None);
        let mut pty = support::Pty::spawn(cmd, 100, 30).unwrap();
        let pid = pty.pid().unwrap();
        let mut guard = ChildCleanupGuard::new(pid);
        check_fullscreen(&mut pty, 100, 30);
        for (cols, rows, text) in [(60, 20, "cycle1-ok"), (120, 36, "cycle2-ok")] {
            start_draft(&mut pty);
            send_signal("TSTP", pid);
            assert!(wait_until(SHORT_WAIT, || is_stopped(pid)));
            assert!(wait_until(SHORT_WAIT, || !pty.alternate_screen()
                && !pty.bracketed_paste()
                && !pty.mouse_capture()));
            assert!(pty.is_running() && pty.local_modes_restored());
            pty.resize(cols, rows);
            send_signal("CONT", pid);
            assert!(wait_until(SHORT_WAIT, || !is_stopped(pid)));
            check_fullscreen(&mut pty, usize::from(cols), usize::from(rows));
            finish_draft(&mut pty, text);
        }
        quit_and_check_shell(&mut pty, &mut guard);
    }

    #[test]
    fn tui_suspend_delivery_failure_reenters_fullscreen_and_keeps_running() {
        use std::os::unix::fs::PermissionsExt;

        // Only the child sees this failing kill command. The parent delivers a real SIGTSTP.
        let project = init_project();
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let shim = bin.path().join("kill");
        std::fs::write(&shim, "#!/bin/sh\necho refusing-stop-for-$2 >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = bin.path().as_os_str().to_owned();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let cmd = tm_command(project.path(), home.path(), Some(&path));
        let mut pty = support::Pty::spawn(cmd, 100, 30).unwrap();
        let pid = pty.pid().unwrap();
        let mut guard = ChildCleanupGuard::new(pid);
        check_fullscreen(&mut pty, 100, 30);
        start_draft(&mut pty);
        send_signal("TSTP", pid);
        assert!(
            wait_until(SHORT_WAIT, || {
                let output = pty.transcript();
                let Some((_, after_exit)) = output.split_once("\x1b[?1049l") else {
                    return false;
                };
                let Some((error, _)) = after_exit.split_once("\x1b[?1049h") else {
                    return false;
                };
                error.contains(&format!("refusing-stop-for-{pid}"))
                    && error.contains("couldn't suspend")
            }),
            "expected exit, failed stop and re-entry in that order"
        );
        assert!(pty.is_running() && !is_stopped(pid));
        check_fullscreen(&mut pty, 100, 30);
        finish_draft(&mut pty, "still-here");
        quit_and_check_shell(&mut pty, &mut guard);
    }
}
