//! Keep tracing records off the fullscreen UI when stderr is a terminal.
//! The scheduler and UI can log from different threads, so the routing decision
//! must be process-wide. Redirected stderr (e.g. `tm 2>trace.log`) stays live.

use std::io::{self, IsTerminal, Write};
use std::sync::{Mutex, MutexGuard};

const LIMIT: usize = 64 * 1024;

#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    truncated: bool,
}

impl Pending {
    fn record(&mut self, bytes: &[u8]) {
        // tracing-subscriber writes one complete formatted event at a time.
        // Never split UTF-8 or a terminal escape sequence at the boundary.
        if bytes.len() > LIMIT - self.bytes.len() {
            self.truncated = true;
        } else if !self.truncated {
            self.bytes.extend_from_slice(bytes);
        }
    }
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

fn lock(pending: &Mutex<Option<Pending>>) -> MutexGuard<'_, Option<Pending>> {
    pending.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) struct Writer;

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        route(&PENDING, &mut io::stderr(), bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

/// Buffer `bytes` while the UI owns the terminal; otherwise write them to `live`.
fn route(
    pending: &Mutex<Option<Pending>>,
    live: &mut impl Write,
    bytes: &[u8],
) -> io::Result<usize> {
    // Keep the routing lock through a direct write. Otherwise a worker
    // could choose stderr, pause, then write after the UI has entered.
    let mut guard = lock(pending);
    match guard.as_mut() {
        Some(log) => {
            log.record(bytes);
            Ok(bytes.len())
        }
        None => live.write(bytes),
    }
}

/// Stop deferring and write the buffered records to `out`.
fn replay(pending: &Mutex<Option<Pending>>, out: &mut impl Write) {
    // Keep the routing lock until the last buffered byte is out. Otherwise a
    // worker could see live routing and write a newer record ahead of them.
    // If `out` stalls, loggers wait here, as they would on any direct write.
    let mut guard = lock(pending);
    if let Some(log) = guard.take() {
        let _ = out.write_all(&log.bytes);
        if log.truncated {
            let _ = writeln!(
                out,
                "tm: terminal logs exceeded 64 KiB. Redirect stderr to capture the full trace."
            );
        }
    }
}

pub(super) struct Restore;

/// Hold this guard outside the TUI future, so Runtime drops the alternate
/// screen before diagnostics are replayed, including on an early return.
pub(super) fn defer() -> Option<Restore> {
    if !io::stderr().is_terminal() {
        return None;
    }
    *lock(&PENDING) = Some(Pending::default());
    Some(Restore)
}

impl Drop for Restore {
    fn drop(&mut self) {
        // `io::stderr()` rather than a held `StderrLock`: live writers take the
        // routing lock first, so replay must not take the two the other way round.
        replay(&PENDING, &mut io::stderr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_keeps_a_bounded_prefix_of_whole_records() {
        let mut log = Pending::default();
        let first = vec![b'x'; LIMIT - 2];
        log.record(&first);
        assert!(!log.truncated);
        log.record("⚠\n".as_bytes());
        log.record(b"y");
        assert!(log.truncated);
        assert_eq!(log.bytes, first);
    }

    /// A stand-in terminal that has a worker log a record while the replay is
    /// in progress, at the earliest point the routing lock allows.
    struct Terminal<'scope, 'env> {
        scope: &'scope std::thread::Scope<'scope, 'env>,
        pending: &'env Mutex<Option<Pending>>,
        screen: &'env Mutex<Vec<u8>>,
        worker_ran: bool,
    }

    impl Write for Terminal<'_, '_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !std::mem::replace(&mut self.worker_ran, true) {
                let (pending, screen) = (self.pending, self.screen);
                let worker = self.scope.spawn(move || {
                    let mut live = Screen(screen);
                    route(pending, &mut live, b"live\n").unwrap();
                });
                // If routing is unlocked, the worker can get in before this
                // write, so let it. If it is locked, the worker has to wait.
                if !matches!(pending.try_lock(), Err(std::sync::TryLockError::WouldBlock)) {
                    worker.join().unwrap();
                }
            }
            Screen(self.screen).write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Screen<'a>(&'a Mutex<Vec<u8>>);

    impl Write for Screen<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_record_logged_during_replay_lands_after_the_deferred_ones() {
        let pending = Mutex::new(Some(Pending::default()));
        let screen = Mutex::new(Vec::new());
        route(&pending, &mut Screen(&screen), b"deferred\n").unwrap();
        assert!(screen.lock().unwrap().is_empty());

        std::thread::scope(|scope| {
            let mut terminal = Terminal {
                scope,
                pending: &pending,
                screen: &screen,
                worker_ran: false,
            };
            replay(&pending, &mut terminal);
        });

        assert_eq!(*screen.lock().unwrap(), b"deferred\nlive\n");
    }
}
