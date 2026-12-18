//! End-to-end process acceptance tests for `tm serve` graceful shutdown on Unix (`SIGTERM` /
//! `SIGINT`), open HTTP/SSE stream closure, worker draining/bounding, and state persistence across
//! restart.
//!
//! Uses only `std::net::TcpStream` for HTTP/1.1 + raw chunked SSE (no extra dev-dependencies),
//! isolated tempdirs (`TM_HOME`, project dir, `GIT_CONFIG_GLOBAL=/dev/null`), offline mock
//! providers (`TM_TEST_MOCK_PROVIDER=1`), background stdout/stderr drain threads, and an RAII
//! `ChildGuard` that `SIGKILL`s and reaps ONLY its own spawned child on drop.

#![cfg(unix)]

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const SHUTDOWN_BOUND: Duration = Duration::from_secs(5);
const EVENT_TIMEOUT: Duration = Duration::from_secs(20);

/// Base `tm` command with fully isolated test environment variables.
fn tm_command(root: &Path, tm_home: &Path, block_mock: bool) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tm"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", tm_home)
        .env("TM_HOME", tm_home)
        .env("USER", "serve-shutdown-test")
        .env("NO_COLOR", "1")
        .env("TM_EMBEDDER", "hash")
        .env("TM_EMBEDDER_DOWNLOAD", "0")
        .env("TM_NOTIFY", "0")
        .env("TM_TEST_MOCK_PROVIDER", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .arg("--project")
        .arg(root);
    if block_mock {
        cmd.env("TM_TEST_MOCK_PROVIDER_BLOCK", "1");
    }
    cmd
}

/// Initialize a fresh git repository with one commit and a fresh `.tm` project inside a tempdir.
fn init_test_project() -> (TempDir, TempDir) {
    let project = tempfile::tempdir().expect("create project tempdir");
    let tm_home = tempfile::tempdir().expect("create TM_HOME tempdir");
    let root = project.path();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", tm_home.path())
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: stdout={}, stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "--quiet", "--initial-branch=main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Serve Shutdown Test"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("README.md"), "# serve shutdown test\n").expect("write README");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "--quiet", "-m", "initial commit"]);

    let init = tm_command(root, tm_home.path(), false)
        .args(["init", "--fresh", "--no-index"])
        .output()
        .expect("run `tm init`");
    assert!(
        init.status.success(),
        "`tm init` failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    (project, tm_home)
}

/// Verify `tm doctor --skip-computer-probe --json` exits 0 with clean invariants and hash chain.
fn assert_doctor_ok(root: &Path, tm_home: &Path) {
    let out = tm_command(root, tm_home, false)
        .args(["doctor", "--skip-computer-probe", "--json"])
        .output()
        .expect("run `tm doctor`");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "`tm doctor --skip-computer-probe` failed (status={:?}): stdout={stdout}, stderr={stderr}",
        out.status
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("doctor JSON output");
    let checks = report["checks"].as_array().expect("doctor checks array");
    for required in ["invariants", "hash-chain"] {
        let ok = checks
            .iter()
            .find(|c| c["name"].as_str() == Some(required))
            .and_then(|c| c["ok"].as_bool());
        assert_eq!(
            ok,
            Some(true),
            "doctor check `{required}` must pass; checks={checks:?}"
        );
    }
}

/// RAII wrapper around a spawned `tm serve` child process. Always kills (SIGKILL) and reaps its
/// own child on drop so panics or assertion failures can never leave orphan server processes.
struct ChildGuard {
    child: Option<Child>,
    pid: u32,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl ChildGuard {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn stdout_snapshot(&self) -> String {
        self.stdout_buf
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_buf
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Send a Unix signal (`"TERM"` or `"INT"`) strictly to the child PID spawned by this guard.
    fn send_signal(&self, sig: &str) {
        let status = Command::new("kill")
            .args([&format!("-{sig}"), &self.pid.to_string()])
            .status()
            .expect("invoke `kill`");
        assert!(
            status.success(),
            "`kill -{sig} {}` failed (status={status:?}); stdout={}, stderr={}",
            self.pid,
            self.stdout_snapshot(),
            self.stderr_snapshot()
        );
    }

    /// Wait for the child to exit within `timeout`, reaping it and joining stdio drain threads.
    fn wait_for_exit(&mut self, timeout: Duration) -> (ExitStatus, Duration, String, String) {
        let started = Instant::now();
        let deadline = started + timeout;
        let child = self.child.as_mut().expect("child already reaped");
        let status = loop {
            match child.try_wait().expect("try_wait on tm serve") {
                Some(status) => break status,
                None => {
                    assert!(
                        Instant::now() < deadline,
                        "tm serve (pid {}) did not exit within {timeout:?}; stdout={}, stderr={}",
                        self.pid,
                        self.stdout_snapshot(),
                        self.stderr_snapshot()
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let elapsed = started.elapsed();
        self.child = None;
        self.join_io_threads();
        (
            status,
            elapsed,
            self.stdout_snapshot(),
            self.stderr_snapshot(),
        )
    }

    fn join_io_threads(&mut self) {
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.join_io_threads();
    }
}

/// A running `tm serve` child process with its bound loopback address and bearer token.
struct RunningServer {
    guard: ChildGuard,
    addr: SocketAddr,
    token: String,
}

impl RunningServer {
    fn spawn(root: &Path, tm_home: &Path, no_workers: bool, block_mock: bool) -> Self {
        let mut cmd = tm_command(root, tm_home, block_mock);
        cmd.args(["serve", "--addr", "127.0.0.1:0"]);
        if no_workers {
            cmd.arg("--no-workers");
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn `tm serve`");
        let pid = child.id();

        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let stdout_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let (line_tx, line_rx) = mpsc::channel::<String>();

        let stdout_buf_clone = Arc::clone(&stdout_buf);
        let stdout_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        stdout_buf_clone
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push_str(&line);
                        let _ = line_tx.send(line.clone());
                    }
                    Err(_) => break,
                }
            }
        });

        let stderr_buf_clone = Arc::clone(&stderr_buf);
        let stderr_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&chunk[..n]);
                        stderr_buf_clone
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .push_str(&text);
                    }
                    Err(_) => break,
                }
            }
        });

        let guard = ChildGuard {
            child: Some(child),
            pid,
            stdout_buf,
            stderr_buf,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        };

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let addr = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "`tm serve` never printed its bound URL within {STARTUP_TIMEOUT:?}; stdout={}, stderr={}",
                guard.stdout_snapshot(),
                guard.stderr_snapshot()
            );
            match line_rx.recv_timeout(remaining) {
                Ok(line) => {
                    if let Some(rest) = line.trim().strip_prefix("Serving the API at http://") {
                        break rest.parse::<SocketAddr>().unwrap_or_else(|e| {
                            panic!("failed to parse bound addr from `{line}`: {e}")
                        });
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!(
                        "timed out waiting for `tm serve` ready line; stdout={}, stderr={}",
                        guard.stdout_snapshot(),
                        guard.stderr_snapshot()
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "`tm serve` exited before printing its bound URL; stdout={}, stderr={}",
                        guard.stdout_snapshot(),
                        guard.stderr_snapshot()
                    );
                }
            }
        };

        let token_path: PathBuf = root.join(".tm").join("serve.token");
        let token = std::fs::read_to_string(&token_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", token_path.display()))
            .trim()
            .to_string();
        assert!(!token.is_empty(), "serve.token must be non-empty");

        RunningServer { guard, addr, token }
    }

    fn http_json(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        http_json_request(self.addr, &self.token, method, path, body)
    }

    fn open_sse(&self, path: &str) -> SseClient {
        SseClient::connect(self.addr, &self.token, path)
    }

    fn shutdown_and_assert_clean(&mut self, signal: &str) -> (Duration, String) {
        let signal_label = match signal {
            "TERM" => "SIGTERM",
            "INT" => "SIGINT",
            other => other,
        };
        let started = Instant::now();
        self.guard.send_signal(signal);
        let (status, wait_elapsed, stdout, stderr) = self.guard.wait_for_exit(SHUTDOWN_BOUND);
        let total = started.elapsed();
        assert_eq!(
            status.code(),
            Some(0),
            "tm serve (pid {}) must exit 0 on {signal_label}, got status={status:?} (signal={:?}); stdout={stdout}, stderr={stderr}",
            self.guard.pid(),
            status.signal()
        );
        assert_eq!(
            status.signal(),
            None,
            "tm serve must not be terminated by unhandled signal; stdout={stdout}, stderr={stderr}"
        );
        assert!(
            total < SHUTDOWN_BOUND && wait_elapsed < SHUTDOWN_BOUND,
            "tm serve took too long to exit on {signal_label}: total={total:?}, wait={wait_elapsed:?}"
        );
        assert!(
            stdout.contains(&format!("Received {signal_label}; shutting down")),
            "expected shutdown note for {signal_label} on stdout, got: {stdout:?}"
        );
        (total, stdout)
    }
}

/// Minimal HTTP/1.1 client over `std::net::TcpStream` supporting both `Content-Length` and
/// `Transfer-Encoding: chunked` JSON responses.
fn http_json_request(
    addr: SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect HTTP");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    let payload = body.map(|v| serde_json::to_vec(v).expect("serialize JSON body"));
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n"
    );
    if let Some(ref bytes) = payload {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).expect("write request");
    if let Some(ref bytes) = payload {
        stream.write_all(bytes).expect("write body");
    }
    stream.flush().expect("flush HTTP request");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .expect("read HTTP status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("malformed HTTP status line: {status_line:?}"))
        .parse()
        .unwrap_or_else(|e| panic!("bad HTTP status code in `{status_line}`: {e}"));

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read header line");
        assert!(n > 0, "EOF while reading HTTP headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let lower = name.trim().to_ascii_lowercase();
            let val = value.trim();
            if lower == "content-length" {
                content_length = val.parse::<usize>().ok();
            } else if lower == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }

    let raw_body = if chunked {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            let n = reader
                .read_line(&mut size_line)
                .expect("read chunk size line");
            assert!(n > 0, "unexpected EOF reading chunked JSON body");
            let size_hex = size_line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_hex, 16)
                .unwrap_or_else(|e| panic!("invalid chunk size `{size_line:?}`: {e}"));
            if size == 0 {
                // Consume trailer lines through final CRLF.
                loop {
                    let mut trailer = String::new();
                    reader.read_line(&mut trailer).expect("read chunk trailer");
                    if trailer == "\r\n" || trailer == "\n" || trailer.is_empty() {
                        break;
                    }
                }
                break;
            }
            let mut chunk = vec![0u8; size];
            reader.read_exact(&mut chunk).expect("read chunk payload");
            out.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).expect("read chunk CRLF");
        }
        out
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).expect("read fixed HTTP body");
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).expect("read HTTP body to EOF");
        buf
    };

    let json = if raw_body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw_body).unwrap_or_else(|e| {
            panic!(
                "invalid JSON response (status={status}, path={path}): {e}; body={}",
                String::from_utf8_lossy(&raw_body)
            )
        })
    };
    (status, json)
}

#[derive(Debug, Clone)]
struct SseMessage {
    id: Option<u64>,
    event: Option<String>,
    data: String,
}

impl SseMessage {
    fn data_json(&self) -> Value {
        serde_json::from_str(&self.data)
            .unwrap_or_else(|e| panic!("invalid JSON in SSE data {:?}: {e}", self.data))
    }
}

/// Raw HTTP/1.1 chunked SSE client over `std::net::TcpStream` that verifies exact `0\r\n\r\n`
/// chunked termination on shutdown rather than tolerating premature TCP resets/EOFs.
struct SseClient {
    reader: BufReader<TcpStream>,
    buffer: String,
    clean_chunked_eof: bool,
}

impl SseClient {
    fn connect(addr: SocketAddr, token: &str, path: &str) -> Self {
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect SSE");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set SSE read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set SSE write timeout");

        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nAccept: text/event-stream\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).expect("write SSE request");
        stream.flush().expect("flush SSE request");

        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader
            .read_line(&mut status_line)
            .expect("read SSE status line");
        assert!(
            status_line.starts_with("HTTP/1.1 200"),
            "expected HTTP/1.1 200 for SSE, got {status_line:?}"
        );

        let mut is_event_stream = false;
        let mut is_chunked = false;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).expect("read SSE header");
            assert!(n > 0, "EOF before end of SSE headers");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                let lower = name.trim().to_ascii_lowercase();
                let val_lower = value.trim().to_ascii_lowercase();
                if lower == "content-type" && val_lower.contains("text/event-stream") {
                    is_event_stream = true;
                } else if lower == "transfer-encoding" && val_lower.contains("chunked") {
                    is_chunked = true;
                }
            }
        }
        assert!(is_event_stream, "SSE response missing text/event-stream");
        assert!(
            is_chunked,
            "SSE response must use HTTP/1.1 chunked framing so clean `0\\r\\n\\r\\n` EOF is observable"
        );

        SseClient {
            reader,
            buffer: String::new(),
            clean_chunked_eof: false,
        }
    }

    /// Pop the next complete SSE frame already buffered, ignoring comment-only blocks (keep-alive).
    fn pop_buffered_event(&mut self) -> Option<SseMessage> {
        loop {
            let pos = self.buffer.find("\n\n")?;
            let block = self.buffer[..pos].to_string();
            self.buffer.drain(..pos + 2);

            let mut id = None;
            let mut event = None;
            let mut data_lines = Vec::new();
            for line in block.lines() {
                if line.starts_with(':') || line.is_empty() {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("id:") {
                    id = rest.trim().parse::<u64>().ok();
                } else if let Some(rest) = line.strip_prefix("event:") {
                    event = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                }
            }
            if id.is_some() || event.is_some() || !data_lines.is_empty() {
                return Some(SseMessage {
                    id,
                    event,
                    data: data_lines.join("\n"),
                });
            }
        }
    }

    fn set_deadline_timeout(&self, deadline: Instant) -> Result<(), String> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("timed out waiting on SSE stream".to_string());
        }
        self.reader
            .get_ref()
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))
            .map_err(|e| format!("failed to set SSE read timeout: {e}"))
    }

    fn read_line_until(&mut self, deadline: Instant) -> Result<String, String> {
        let mut line = String::new();
        loop {
            self.set_deadline_timeout(deadline)?;
            match self.reader.read_line(&mut line) {
                Ok(0) => {
                    return Err(
                        "unexpected premature TCP EOF before HTTP/1.1 chunked terminator `0\\r\\n\\r\\n`"
                            .to_string(),
                    );
                }
                Ok(_) => return Ok(line),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return Err("timed out waiting for SSE chunk".to_string());
                    }
                }
                Err(e) => return Err(format!("SSE socket read error: {e}")),
            }
        }
    }

    fn read_exact_until(&mut self, buf: &mut [u8], deadline: Instant) -> Result<(), String> {
        let mut filled = 0;
        while filled < buf.len() {
            self.set_deadline_timeout(deadline)?;
            match self.reader.read(&mut buf[filled..]) {
                Ok(0) => {
                    return Err("unexpected premature TCP EOF mid-chunk on SSE stream".to_string());
                }
                Ok(n) => filled += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        return Err("timed out reading SSE chunk bytes".to_string());
                    }
                }
                Err(e) => return Err(format!("SSE socket read error mid-chunk: {e}")),
            }
        }
        Ok(())
    }

    /// Read one HTTP/1.1 chunk into `self.buffer`. Returns `Ok(true)` when a non-empty chunk was
    /// appended, or `Ok(false)` when the clean `0\r\n\r\n` end-of-stream terminator arrived.
    fn read_next_chunk(&mut self, deadline: Instant) -> Result<bool, String> {
        if self.clean_chunked_eof {
            return Ok(false);
        }
        let size_line = self.read_line_until(deadline)?;
        let size_hex = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| format!("invalid HTTP chunk size `{size_line:?}`: {e}"))?;
        if size == 0 {
            if !size_line.ends_with("\r\n") {
                return Err(format!(
                    "zero chunk line missing CRLF terminator: {size_line:?}"
                ));
            }
            // Read optional trailers until the empty terminating `\r\n` (completing `0\r\n\r\n`).
            loop {
                let trailer = self.read_line_until(deadline)?;
                if trailer == "\r\n" {
                    break;
                }
            }
            self.clean_chunked_eof = true;
            return Ok(false);
        }

        let mut payload = vec![0u8; size];
        self.read_exact_until(&mut payload, deadline)?;
        let mut crlf = [0u8; 2];
        self.read_exact_until(&mut crlf, deadline)?;
        if crlf != *b"\r\n" {
            return Err(format!("chunk payload missing trailing CRLF: {crlf:?}"));
        }

        let text = String::from_utf8_lossy(&payload).replace("\r\n", "\n");
        self.buffer.push_str(&text);
        Ok(true)
    }

    fn next_event(&mut self, deadline: Instant) -> Result<Option<SseMessage>, String> {
        loop {
            if let Some(msg) = self.pop_buffered_event() {
                return Ok(Some(msg));
            }
            if !self.read_next_chunk(deadline)? {
                return Ok(None);
            }
        }
    }

    /// Wait until an SSE event satisfying `predicate` arrives before `timeout`.
    fn wait_for_event<F>(&mut self, timeout: Duration, mut predicate: F) -> SseMessage
    where
        F: FnMut(&SseMessage) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            match self.next_event(deadline) {
                Ok(Some(msg)) => {
                    if predicate(&msg) {
                        return msg;
                    }
                    seen.push(msg);
                }
                Ok(None) => {
                    panic!(
                        "SSE stream reached clean EOF before expected event arrived; seen={seen:?}"
                    );
                }
                Err(err) => {
                    panic!("SSE failed while waiting for expected event: {err}; seen={seen:?}");
                }
            }
        }
    }

    /// Wait for the open SSE stream to close with a clean HTTP/1.1 `0\r\n\r\n` terminator.
    fn wait_for_clean_eof(&mut self, timeout: Duration) -> Duration {
        let started = Instant::now();
        let deadline = started + timeout;
        loop {
            match self.next_event(deadline) {
                Ok(Some(_trailing)) => continue,
                Ok(None) => {
                    assert!(
                        self.clean_chunked_eof,
                        "expected clean `0\\r\\n\\r\\n` chunked EOF"
                    );
                    return started.elapsed();
                }
                Err(err) => {
                    panic!("expected clean SSE EOF (`0\\r\\n\\r\\n`) on shutdown, got: {err}");
                }
            }
        }
    }
}

fn create_and_activate_ticket(server: &RunningServer, objective: &str) -> String {
    let (status, created) = server.http_json(
        "POST",
        "/tickets",
        Some(&json!({
            "kind": "work",
            "objective": objective,
            "actor": "human:operator",
        })),
    );
    assert_eq!(status, 201, "POST /tickets failed: {created}");
    let ticket_id = created["ticket"]["id"]
        .as_str()
        .expect("ticket id")
        .to_string();

    let (act_status, act_body) = server.http_json(
        "POST",
        &format!("/tickets/{ticket_id}/transition"),
        Some(&json!({"activate": {"actor": "human:operator"}})),
    );
    assert_eq!(act_status, 200, "activate failed: {act_body}");
    ticket_id
}

fn run_no_workers_open_sse_shutdown_case(signal: &str) {
    let (project, tm_home) = init_test_project();
    let root = project.path();

    let mut server = RunningServer::spawn(root, tm_home.path(), true, false);

    let (health_status, health) = server.http_json("GET", "/health", None);
    assert_eq!(health_status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["workers"], false);

    let (create_status, created) = server.http_json(
        "POST",
        "/tickets",
        Some(&json!({
            "kind": "work",
            "objective": format!("verify {signal} graceful shutdown"),
            "actor": "human:operator",
        })),
    );
    assert_eq!(create_status, 201, "POST /tickets failed: {created}");
    let ticket_id = created["ticket"]["id"]
        .as_str()
        .expect("created ticket id")
        .to_string();

    // Open SSE and verify replay of `ticket.created`, then live delivery of `activate`.
    let mut sse = server.open_sse("/events?from=0");
    let created_evt = sse.wait_for_event(EVENT_TIMEOUT, |msg| {
        msg.event.as_deref() == Some("ticket.created")
            && msg.data_json()["subject"].as_str() == Some(ticket_id.as_str())
    });
    assert!(created_evt.id.is_some());

    let (act_status, act_body) = server.http_json(
        "POST",
        &format!("/tickets/{ticket_id}/transition"),
        Some(&json!({"activate": {"actor": "human:operator"}})),
    );
    assert_eq!(act_status, 200, "activate failed: {act_body}");

    let activated_evt = sse.wait_for_event(EVENT_TIMEOUT, |msg| {
        if msg.event.as_deref() != Some("ticket.state_changed") {
            return false;
        }
        let data = msg.data_json();
        data["subject"].as_str() == Some(ticket_id.as_str())
            && data["payload"]["to"].as_str() == Some("ready")
    });
    assert!(activated_evt.id.unwrap_or(0) > created_evt.id.unwrap_or(0));

    let (state_status, state_before) = server.http_json("GET", "/state", None);
    assert_eq!(state_status, 200);
    let head_before = state_before["head"].as_u64().expect("head before shutdown");
    assert!(head_before >= activated_evt.id.unwrap_or(1));

    // Signal shutdown while the SSE connection is actively open and streaming.
    let signal_started = Instant::now();
    server.guard.send_signal(signal);

    let sse_eof_elapsed = sse.wait_for_clean_eof(SHUTDOWN_BOUND);
    let (exit_status, wait_elapsed, stdout, stderr) = server.guard.wait_for_exit(SHUTDOWN_BOUND);
    let total_elapsed = signal_started.elapsed();
    let signal_label = if signal == "TERM" {
        "SIGTERM"
    } else {
        "SIGINT"
    };

    assert_eq!(
        exit_status.code(),
        Some(0),
        "tm serve must exit 0 on {signal_label}, got {exit_status:?}; stdout={stdout}, stderr={stderr}"
    );
    assert_eq!(exit_status.signal(), None);
    assert!(
        total_elapsed < SHUTDOWN_BOUND && wait_elapsed < SHUTDOWN_BOUND,
        "shutdown exceeded bound: total={total_elapsed:?}, sse_eof={sse_eof_elapsed:?}"
    );
    assert!(
        stdout.contains(&format!("Received {signal_label}; shutting down")),
        "missing shutdown banner on stdout: {stdout:?}"
    );
    eprintln!(
        "[{signal_label} no-workers] sse_eof={sse_eof_elapsed:?} total_exit={total_elapsed:?}"
    );

    // Restart server and verify durable state (identical ticket_id + head).
    let mut restarted = RunningServer::spawn(root, tm_home.path(), true, false);
    let (restart_state_status, state_after) = restarted.http_json("GET", "/state", None);
    assert_eq!(restart_state_status, 200);
    assert_eq!(
        state_after["head"].as_u64(),
        Some(head_before),
        "event head must persist identically across restart"
    );
    let tickets = state_after["tickets"]
        .as_array()
        .expect("tickets array after restart");
    let persisted = tickets
        .iter()
        .find(|t| t["id"].as_str() == Some(ticket_id.as_str()))
        .expect("ticket must persist across restart");
    assert_eq!(persisted["state"], "ready");
    restarted.shutdown_and_assert_clean("TERM");

    assert_doctor_ok(root, tm_home.path());
}

#[test]
fn sigterm_no_workers_closes_open_sse_exits_zero_and_persists_state() {
    run_no_workers_open_sse_shutdown_case("TERM");
}

#[test]
fn sigint_no_workers_closes_open_sse_exits_zero_and_persists_state() {
    run_no_workers_open_sse_shutdown_case("INT");
}

#[test]
fn sigterm_with_workers_after_submission_exits_zero_and_preserves_state() {
    let (project, tm_home) = init_test_project();
    let root = project.path();

    let mut server = RunningServer::spawn(root, tm_home.path(), false, false);

    let (health_status, health) = server.http_json("GET", "/health", None);
    assert_eq!(health_status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["workers"], true);

    let mut sse = server.open_sse("/events?from=0");
    let ticket_id = create_and_activate_ticket(&server, "complete work before SIGTERM");

    // Wait for the background worker to complete the scripted mock turn and emit `ticket.submitted`.
    let submitted_evt = sse.wait_for_event(EVENT_TIMEOUT, |msg| {
        msg.event.as_deref() == Some("ticket.submitted")
            && msg.data_json()["subject"].as_str() == Some(ticket_id.as_str())
    });
    let submitted_event_seq = submitted_evt
        .id
        .expect("ticket.submitted event must carry an SSE id");

    // Also wait for `session.ended` so the mock worker's session finishes cleanly before
    // snapshotting `head_before` (without hardcoding a trailing `ticket.updated`, keeping this
    // compatible with post-submit deduplication).
    let session_ended_evt = sse.wait_for_event(EVENT_TIMEOUT, |msg| {
        msg.event.as_deref() == Some("session.ended")
    });
    let session_ended_seq = session_ended_evt
        .id
        .expect("session.ended event must carry an SSE id");
    assert!(
        session_ended_seq > submitted_event_seq,
        "expected session.ended (seq={session_ended_seq}) after ticket.submitted (seq={submitted_event_seq})"
    );

    let (review_status, review_before) =
        server.http_json("GET", &format!("/tickets/{ticket_id}/review"), None);
    assert_eq!(review_status, 200);
    assert_eq!(review_before["ticket"]["state"], "submitted");
    assert_eq!(
        review_before["submission"]["seq"].as_u64(),
        Some(submitted_event_seq)
    );
    let summary_before = review_before["submission"]["summary"]
        .as_str()
        .expect("submission summary")
        .to_string();
    assert!(
        summary_before.contains("mock provider: scripted reply"),
        "unexpected submission summary: {summary_before:?}"
    );
    let evidence_before = review_before["submission"]["evidence"]
        .as_array()
        .expect("submission evidence array")
        .clone();
    assert!(
        !evidence_before.is_empty(),
        "submitted ticket must carry submission evidence"
    );

    let (state_status, state_before) = server.http_json("GET", "/state", None);
    assert_eq!(state_status, 200);
    let head_before = state_before["head"].as_u64().expect("head before shutdown");
    assert!(
        head_before >= session_ended_seq && head_before >= submitted_event_seq,
        "head before shutdown ({head_before}) must be >= session.ended ({session_ended_seq}) and ticket.submitted ({submitted_event_seq})"
    );

    // Send SIGTERM while SSE is still open.
    let signal_started = Instant::now();
    server.guard.send_signal("TERM");

    let sse_eof_elapsed = sse.wait_for_clean_eof(SHUTDOWN_BOUND);
    let (exit_status, wait_elapsed, stdout, stderr) = server.guard.wait_for_exit(SHUTDOWN_BOUND);
    let total_elapsed = signal_started.elapsed();

    assert_eq!(
        exit_status.code(),
        Some(0),
        "tm serve with workers must exit 0 on SIGTERM, got {exit_status:?}; stdout={stdout}, stderr={stderr}"
    );
    assert_eq!(exit_status.signal(), None);
    assert!(
        total_elapsed < SHUTDOWN_BOUND && wait_elapsed < SHUTDOWN_BOUND,
        "shutdown exceeded bound: total={total_elapsed:?}, sse_eof={sse_eof_elapsed:?}"
    );
    assert!(
        stdout.contains("Received SIGTERM; shutting down"),
        "missing shutdown banner on stdout: {stdout:?}"
    );
    eprintln!(
        "[SIGTERM workers-after-submission] sse_eof={sse_eof_elapsed:?} total_exit={total_elapsed:?}"
    );

    // Restart and confirm `submitted` state, submission evidence, and monotonic durable event head.
    let mut restarted = RunningServer::spawn(root, tm_home.path(), true, false);
    let (restart_review_status, review_after) =
        restarted.http_json("GET", &format!("/tickets/{ticket_id}/review"), None);
    assert_eq!(restart_review_status, 200);
    assert_eq!(review_after["ticket"]["state"], "submitted");
    assert_eq!(
        review_after["submission"]["seq"].as_u64(),
        Some(submitted_event_seq)
    );
    assert_eq!(
        review_after["submission"]["summary"].as_str(),
        Some(summary_before.as_str())
    );
    assert_eq!(
        review_after["submission"]["evidence"].as_array(),
        Some(&evidence_before)
    );
    let (restart_state_status, state_after) = restarted.http_json("GET", "/state", None);
    assert_eq!(restart_state_status, 200);
    let head_after = state_after["head"].as_u64().expect("head after restart");
    assert!(
        head_after >= head_before,
        "durable event head regressed across restart: before={head_before}, after={head_after}, state={state_after}"
    );
    restarted.shutdown_and_assert_clean("TERM");

    assert_doctor_ok(root, tm_home.path());
}

#[test]
fn sigterm_with_blocked_worker_and_open_sse_exits_zero_within_bound() {
    let (project, tm_home) = init_test_project();
    let root = project.path();

    let mut server = RunningServer::spawn(root, tm_home.path(), false, true);

    let (health_status, health) = server.http_json("GET", "/health", None);
    assert_eq!(health_status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["workers"], true);

    let mut sse = server.open_sse("/events?from=0");
    let ticket_id = create_and_activate_ticket(&server, "blocked worker shutdown test");

    // Wait until the worker genuinely leases the ticket and `AgentLoop::run` emits
    // `session.started` (which happens right before `ScriptedMockProvider::complete` blocks under
    // `TM_TEST_MOCK_PROVIDER_BLOCK=1`).
    let leased_evt = sse.wait_for_event(EVENT_TIMEOUT, |msg| {
        msg.event.as_deref() == Some("ticket.leased")
            && msg.data_json()["subject"].as_str() == Some(ticket_id.as_str())
    });
    let leased_seq = leased_evt
        .id
        .expect("ticket.leased event must carry an SSE id");

    let session_started_evt = sse.wait_for_event(EVENT_TIMEOUT, |msg| {
        msg.event.as_deref() == Some("session.started")
    });
    let session_started_seq = session_started_evt
        .id
        .expect("session.started event must carry an SSE id");
    assert!(
        session_started_seq > leased_seq,
        "expected session.started (seq={session_started_seq}) after ticket.leased (seq={leased_seq})"
    );

    let (ticket_status, ticket_before) =
        server.http_json("GET", &format!("/tickets/{ticket_id}"), None);
    assert_eq!(ticket_status, 200);
    assert!(
        matches!(ticket_before["state"].as_str(), Some("leased" | "running")),
        "expected ticket to be leased or running while mock provider blocks, got {ticket_before}"
    );

    // Send SIGTERM while the worker is blocked and SSE is open.
    let signal_started = Instant::now();
    server.guard.send_signal("TERM");

    let sse_eof_elapsed = sse.wait_for_clean_eof(SHUTDOWN_BOUND);
    let (exit_status, wait_elapsed, stdout, stderr) = server.guard.wait_for_exit(SHUTDOWN_BOUND);
    let total_elapsed = signal_started.elapsed();

    assert_eq!(
        exit_status.code(),
        Some(0),
        "tm serve with blocked worker must exit 0 within bound on SIGTERM, got {exit_status:?}; stdout={stdout}, stderr={stderr}"
    );
    assert_eq!(exit_status.signal(), None);
    assert!(
        total_elapsed < SHUTDOWN_BOUND && wait_elapsed < SHUTDOWN_BOUND,
        "shutdown with blocked worker exceeded bound: total={total_elapsed:?}, sse_eof={sse_eof_elapsed:?}"
    );
    assert!(
        stdout.contains("Received SIGTERM; shutting down"),
        "missing shutdown banner on stdout: {stdout:?}"
    );
    eprintln!("[SIGTERM blocked-worker] sse_eof={sse_eof_elapsed:?} total_exit={total_elapsed:?}");

    // Restart server (`--no-workers`) and confirm graceful SIGTERM cleanly cancelled the blocked
    // worker, released its lease, returned the ticket to `ready`, and kept durable SQLite state
    // consistent.
    let mut restarted = RunningServer::spawn(root, tm_home.path(), true, false);
    let (restart_ticket_status, ticket_after) =
        restarted.http_json("GET", &format!("/tickets/{ticket_id}"), None);
    assert_eq!(restart_ticket_status, 200);
    assert_eq!(ticket_after["id"].as_str(), Some(ticket_id.as_str()));
    assert_eq!(
        ticket_after["state"].as_str(),
        Some("ready"),
        "expected graceful SIGTERM to cancel the blocked worker and return ticket to ready, got {ticket_after}"
    );
    let (restart_state_status, state_after) = restarted.http_json("GET", "/state", None);
    assert_eq!(restart_state_status, 200);
    let active_leases = state_after["leases"]
        .as_array()
        .expect("leases array after restart");
    assert!(
        !active_leases
            .iter()
            .any(|lease| lease["ticket"].as_str() == Some(ticket_id.as_str())),
        "expected no active lease for {ticket_id} after graceful SIGTERM, got {active_leases:?}"
    );
    assert!(
        state_after["head"].as_u64().unwrap_or(0) >= session_started_seq,
        "durable event head regressed: {state_after}"
    );
    restarted.shutdown_and_assert_clean("TERM");

    assert_doctor_ok(root, tm_home.path());
}
