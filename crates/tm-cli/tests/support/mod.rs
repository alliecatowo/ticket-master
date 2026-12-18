//! A minimal real-pty test harness for `tm-cli`'s own integration tests.
//!
//! `tm-tui::testing::PtyHarness` is `#[cfg(test)]`-gated (see that module's docs) and therefore
//! unreachable from this crate's `tests/*.rs`, which link the *non*-`cfg(test)` build of `tm-tui`
//! even though this whole crate is a `[dev-dependencies]` context. This is the same helper shape
//! (`portable-pty` to spawn, a background reader thread, `vt100::Parser` for a real screen) built
//! directly against the compiled `tm` binary instead, per that module's own suggestion for
//! exactly this situation.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, PtyPair, PtySize};

/// A real terminal session driving a spawned `tm` child process.
pub struct Pty {
    /// Never read directly (the reader/writer halves taken from it in `spawn` are what this type
    /// actually uses) but held for the whole `Pty`'s lifetime regardless: dropping `PtyPair`
    /// closes its master/slave file descriptors, which would tear down the pty out from under
    /// the still-running child.
    #[allow(dead_code)]
    pair: PtyPair,
    #[cfg(unix)]
    #[allow(dead_code)]
    initial_local_flags: Option<u128>,
    child: Box<dyn Child + Send + Sync>,
    output: Arc<Mutex<Vec<u8>>>,
    consumed: usize,
    parser: vt100::Parser,
    /// Taken once, in `spawn`, and reused by every [`Pty::write`] call: `portable_pty`'s
    /// `MasterPty::take_writer` hands over ownership of the writer handle and cannot be called a
    /// second time (it errors "cannot take writer more than once"), so a test that types more
    /// than once — a prompt, then Enter, then a quit key, as a real chat interaction does — needs
    /// this cached rather than re-taken per call.
    writer: Box<dyn Write + Send>,
}

impl Pty {
    /// Spawn `command` inside a `cols`x`rows` pty.
    pub fn spawn(command: CommandBuilder, cols: u16, rows: u16) -> std::io::Result<Self> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| std::io::Error::other(format!("opening a pty: {e}")))?;

        #[cfg(unix)]
        let initial_local_flags = pair
            .master
            .get_termios()
            .map(|t| u128::from(t.local_flags.bits()));

        let child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| std::io::Error::other(format!("spawning the child in the pty: {e}")))?;

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| std::io::Error::other(format!("cloning the pty reader: {e}")))?;

        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        // Detached deliberately, matching `tm_tui::testing::PtyHarness`: the thread ends when
        // the child closes the pty, and a failing test should not also hang joining it.
        thread::spawn(move || {
            let mut reader = reader;
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut buf) = sink.lock() {
                            buf.extend_from_slice(&chunk[..n]);
                        } else {
                            break;
                        }
                    }
                }
            }
        });

        let writer = pair
            .master
            .take_writer()
            .map_err(|e| std::io::Error::other(format!("taking the pty writer: {e}")))?;

        Ok(Pty {
            pair,
            #[cfg(unix)]
            initial_local_flags,
            child,
            output,
            consumed: 0,
            parser: vt100::Parser::new(rows, cols, 0),
            writer,
        })
    }

    /// Resize the real PTY and its emulator while the child is suspended.
    #[allow(dead_code)]
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.screen();
        self.pair
            .master
            .resize(PtySize {
                cols,
                rows,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize PTY");
        self.parser.screen_mut().set_size(rows, cols);
    }

    /// Inspect transient escape sequences that do not survive in the final frame.
    #[allow(dead_code)]
    pub fn transcript(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().expect("PTY output")).into_owned()
    }

    /// The child's rendered screen right now, as plain text lines.
    pub fn screen(&mut self) -> Vec<String> {
        if let Ok(buf) = self.output.lock() {
            if buf.len() > self.consumed {
                self.parser.process(&buf[self.consumed..]);
                self.consumed = buf.len();
            }
        }

        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        (0..rows)
            .map(|row| {
                screen
                    .contents_between(row, 0, row, cols)
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// Write `input` to the child's terminal, as if typed. Safe to call more than once per
    /// `Pty` (see the `writer` field's docs) — a real interactive session types more than one
    /// thing.
    pub fn write(&mut self, input: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(input)?;
        self.writer.flush()
    }

    /// Wait for the child to exit, returning whether it exited successfully.
    ///
    /// Bounded rather than `Child::wait`'s unconditional block: a regression that leaves the
    /// child hung (this harness exists because of exactly one — see `tui.rs`'s `App`/`runtime.rs`
    /// doc comments on the caps-probe/`EventStream` stdin conflict) must fail this test quickly,
    /// not hang the whole suite (and, on this machine, everything else sharing its memory) for as
    /// long as it takes a human to notice and `kill -9` it by hand.
    pub fn wait(&mut self, timeout: Duration) -> std::io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .map_err(|e| std::io::Error::other(format!("polling the child: {e}")))?
            {
                return Ok(status.success());
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                return Ok(false);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether the child is still running right now — the direct way to assert "that keystroke
    /// did not quit", rather than inferring it from what happens to be on screen.
    #[allow(dead_code)]
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Compare the real tty's local modes (including echo and canonical input)
    /// with the state before the child started, independent of screen escapes.
    #[cfg(unix)]
    #[allow(dead_code)]
    pub fn local_modes_restored(&self) -> bool {
        let initial = self.initial_local_flags.expect("initial PTY flags");
        let current = self.pair.master.get_termios().expect("current PTY flags");
        u128::from(current.local_flags.bits()) == initial
    }

    /// The OS process id of the child spawned inside this PTY, if available.
    #[allow(dead_code)]
    pub fn pid(&self) -> Option<u32> {
        self.child.process_id()
    }

    /// Whether the terminal is currently showing the alternate screen (a TUI is up). After a
    /// clean exit this must be false: the TUI restored the shell's own screen.
    #[allow(dead_code)]
    pub fn alternate_screen(&mut self) -> bool {
        let _ = self.screen();
        self.parser.screen().alternate_screen()
    }

    /// Whether bracketed paste mode is currently active on the PTY screen.
    #[allow(dead_code)]
    pub fn bracketed_paste(&mut self) -> bool {
        let _ = self.screen();
        self.parser.screen().bracketed_paste()
    }

    /// Whether mouse capture protocol is currently active on the PTY screen.
    #[allow(dead_code)]
    pub fn mouse_capture(&mut self) -> bool {
        let _ = self.screen();
        !matches!(
            self.parser.screen().mouse_protocol_mode(),
            vt100::MouseProtocolMode::None
        )
    }

    /// Wait until the child has written nothing new for `quiet`, bounded by `timeout` — for
    /// asserting on what did *not* happen after a keystroke (the screen settled without it).
    #[allow(dead_code)]
    pub fn settle(&mut self, quiet: Duration, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        let mut last_len = self.output.lock().map(|b| b.len()).unwrap_or(0);
        let mut last_change = Instant::now();
        loop {
            thread::sleep(Duration::from_millis(20));
            let len = self.output.lock().map(|b| b.len()).unwrap_or(0);
            if len != last_len {
                last_len = len;
                last_change = Instant::now();
            }
            if last_change.elapsed() >= quiet || Instant::now() >= deadline {
                return self.screen();
            }
        }
    }

    /// Block until `screen()` no longer contains `pattern` or `timeout` elapses.
    #[allow(dead_code)]
    pub fn wait_until_gone(&mut self, pattern: &str, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen();
            if !screen.iter().any(|line| line.contains(pattern)) || Instant::now() >= deadline {
                return screen;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Block until `screen()` contains `pattern` or `timeout` elapses, returning the screen
    /// either way so a timeout assertion failure shows what was actually displayed.
    pub fn wait_for(&mut self, pattern: &str, timeout: Duration) -> Vec<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let screen = self.screen();
            if screen.iter().any(|line| line.contains(pattern)) {
                return screen;
            }
            if Instant::now() >= deadline {
                return screen;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}
