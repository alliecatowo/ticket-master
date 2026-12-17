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

fn pending() -> MutexGuard<'static, Option<Pending>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) struct Writer;

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Keep the routing lock through a direct write. Otherwise a worker
        // could choose stderr, pause, then write after the UI has entered.
        let mut route = pending();
        match route.as_mut() {
            Some(log) => {
                log.record(bytes);
                Ok(bytes.len())
            }
            None => io::stderr().write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

pub(super) struct Restore;

/// Hold this guard outside the TUI future, so Runtime drops the alternate
/// screen before diagnostics are replayed, including on an early return.
pub(super) fn defer() -> Option<Restore> {
    if !io::stderr().is_terminal() {
        return None;
    }
    *pending() = Some(Pending::default());
    Some(Restore)
}

impl Drop for Restore {
    fn drop(&mut self) {
        let log = pending().take();
        if let Some(log) = log {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(&log.bytes);
            if log.truncated {
                let _ = writeln!(
                    stderr,
                    "tm: terminal logs exceeded 64 KiB. Redirect stderr to capture the full trace."
                );
            }
        }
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
}
