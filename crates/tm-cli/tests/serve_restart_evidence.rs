//! Real-process unexpected-restart (`SIGKILL`) persistence, auth, ID-collision, and HTTP/SSE
//! reconnect restoration regression test for `tm serve`.
//!
//! Spawns real `tm serve` subprocesses on private loopback `127.0.0.1:0` with `--no-workers` and
//! `--token-file`, drives real HTTP/1.1 + SSE traffic over `tokio::net::TcpStream` with zero
//! model calls or external network access, kills run #1 with `Child::kill()` (`SIGKILL` on Unix),
//! advances the WAL offline with a real `tm ticket new` subprocess, restarts `tm serve` #2, and
//! asserts durable artifact bytes, submission-vs-adjacent evidence separation, auth enforcement,
//! gap-free/dupe-free SSE reconnect restoration, and collision-free post-restart leases/artifacts.

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write as _};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tm_core::artifact::{hash_bytes, ArtifactStorage, INLINE_LIMIT_BYTES};
use tm_core::Store;
use tm_types::ArtifactId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

fn tm_command(project: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tm"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", home)
        .env("TM_HOME", home)
        .env("USER", "restart-fixture")
        .env("TM_EMBEDDER", "hash")
        .env("TM_NOTIFY", "0")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .arg("--project")
        .arg(project);
    cmd
}

fn run_tm_init(project: &Path, home: &Path) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tm"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    let output = cmd
        .env("HOME", home)
        .env("TM_HOME", home)
        .env("USER", "restart-fixture")
        .env("TM_EMBEDDER", "hash")
        .env("TM_NOTIFY", "0")
        .env("NO_COLOR", "1")
        .current_dir(home)
        .args(["init", "--fresh", "--no-index"])
        .arg(project)
        .output()
        .expect("run `tm init`");
    assert!(
        output.status.success(),
        "`tm init` failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_tm_offline_ticket_new(project: &Path, home: &Path, objective: &str) {
    let output = tm_command(project, home)
        .args(["ticket", "new", objective])
        .output()
        .expect("run offline `tm ticket new`");
    assert!(
        output.status.success(),
        "offline `tm ticket new` failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_fixed_token_file(path: &Path, token: &str) {
    let _ = std::fs::remove_file(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).expect("create fixed token file");
    file.write_all(token.as_bytes())
        .expect("write fixed token file");
}

/// RAII guard for a spawned `tm serve` child process. Always kills and reaps only its own child.
struct ServeChild {
    child: Option<Child>,
    addr: SocketAddr,
    stderr_lines: Arc<Mutex<Vec<String>>>,
}

impl ServeChild {
    fn spawn(project: &Path, home: &Path, token_file: &Path) -> Self {
        let mut child = tm_command(project, home)
            .args([
                "serve",
                "--addr",
                "127.0.0.1:0",
                "--no-workers",
                "--token-file",
            ])
            .arg(token_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn `tm serve`");

        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let stderr_sink = Arc::clone(&stderr_lines);
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if let Ok(mut guard) = stderr_sink.lock() {
                    guard.push(line);
                }
            }
        });

        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let _ = tx.send(line);
            }
        });

        let mut guard = ServeChild {
            child: Some(child),
            addr: "127.0.0.1:0".parse().expect("placeholder addr"),
            stderr_lines,
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        let mut seen_stdout = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "`tm serve` did not announce bind address in time; stdout={seen_stdout:?}; stderr={}",
                    guard.stderr_snapshot()
                );
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(250))) {
                Ok(line) => {
                    if let Some(addr) = parse_serving_addr(&line) {
                        assert!(
                            addr.ip().is_loopback(),
                            "expected loopback bind, got {addr}"
                        );
                        guard.addr = addr;
                        return guard;
                    }
                    seen_stdout.push(line);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(child) = guard.child.as_mut() {
                        if let Some(status) = child.try_wait().expect("poll `tm serve`") {
                            panic!(
                                "`tm serve` exited prematurely ({status:?}); stdout={seen_stdout:?}; stderr={}",
                                guard.stderr_snapshot()
                            );
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "`tm serve` closed stdout before announcing address; stdout={seen_stdout:?}; stderr={}",
                        guard.stderr_snapshot()
                    );
                }
            }
        }
    }

    fn addr(&self) -> SocketAddr {
        self.addr
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_lines
            .lock()
            .map(|lines| lines.join("\n"))
            .unwrap_or_default()
    }

    fn kill_unexpectedly(mut self) -> ExitStatus {
        let mut child = self
            .child
            .take()
            .expect("spawned `tm serve` child should still be active");
        child
            .kill()
            .expect("deliver unexpected kill to spawned `tm serve`");
        child.wait().expect("reap killed `tm serve`")
    }
}

impl Drop for ServeChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn parse_serving_addr(line: &str) -> Option<SocketAddr> {
    let rest = line.trim().strip_prefix("Serving the API at ")?;
    let host_port = rest.strip_prefix("http://")?;
    host_port.parse::<SocketAddr>().ok()
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

impl HttpResponse {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!(
                "expected JSON response body (status {}): {err}; raw={}",
                self.status,
                self.text()
            )
        })
    }
}

fn parse_status_and_headers(head_bytes: &[u8]) -> (u16, HashMap<String, String>) {
    let head = String::from_utf8_lossy(head_bytes);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("HTTP status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid HTTP status line: {status_line:?}"));

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    (status, headers)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkState {
    SizeLine,
    Data(usize),
    DataCrlf,
    Trailers,
    Done,
}

struct ChunkDecoder {
    state: ChunkState,
}

impl ChunkDecoder {
    fn new() -> Self {
        Self {
            state: ChunkState::SizeLine,
        }
    }

    fn is_done(&self) -> bool {
        self.state == ChunkState::Done
    }

    fn decode(&mut self, raw: &mut Vec<u8>, out: &mut Vec<u8>) {
        loop {
            match self.state {
                ChunkState::SizeLine => {
                    let Some(pos) = find_subslice(raw, b"\r\n") else {
                        break;
                    };
                    let size_line = String::from_utf8_lossy(&raw[..pos]).into_owned();
                    raw.drain(..pos + 2);
                    let hex = size_line.split(';').next().unwrap_or("").trim();
                    let size = usize::from_str_radix(hex, 16)
                        .unwrap_or_else(|err| panic!("invalid chunk size {size_line:?}: {err}"));
                    if size == 0 {
                        self.state = ChunkState::Trailers;
                    } else {
                        self.state = ChunkState::Data(size);
                    }
                }
                ChunkState::Data(remaining) => {
                    let take = raw.len().min(remaining);
                    if take == 0 {
                        break;
                    }
                    out.extend(raw.drain(..take));
                    if take == remaining {
                        self.state = ChunkState::DataCrlf;
                    } else {
                        self.state = ChunkState::Data(remaining - take);
                    }
                }
                ChunkState::DataCrlf => {
                    if raw.len() < 2 {
                        break;
                    }
                    assert_eq!(&raw[..2], b"\r\n", "missing CRLF after chunk payload");
                    raw.drain(..2);
                    self.state = ChunkState::SizeLine;
                }
                ChunkState::Trailers => {
                    let Some(pos) = find_subslice(raw, b"\r\n") else {
                        break;
                    };
                    raw.drain(..pos + 2);
                    if pos == 0 {
                        self.state = ChunkState::Done;
                        break;
                    }
                }
                ChunkState::Done => break,
            }
        }
    }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> HttpResponse {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let mut stream = TcpStream::connect(addr)
            .await
            .unwrap_or_else(|err| panic!("connect to {addr} for {method} {path}: {err}"));

        let body_bytes = body.map(|v| serde_json::to_vec(v).expect("serialize JSON request body"));
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(tok) = token {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        if let Some(bytes) = &body_bytes {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
        }
        req.push_str("\r\n");

        stream
            .write_all(req.as_bytes())
            .await
            .expect("write HTTP request headers");
        if let Some(bytes) = &body_bytes {
            stream
                .write_all(bytes)
                .await
                .expect("write HTTP request body");
        }
        stream.flush().await.expect("flush HTTP request");

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut tmp).await.expect("read HTTP headers");
            assert!(
                n > 0,
                "unexpected EOF while reading headers for {method} {path}"
            );
            buf.extend_from_slice(&tmp[..n]);
        };

        let (status, headers) = parse_status_and_headers(&buf[..header_end]);
        let mut raw_body = buf.split_off(header_end + 4);

        let is_chunked = headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

        let decoded_body = if is_chunked {
            let mut decoder = ChunkDecoder::new();
            let mut decoded = Vec::new();
            decoder.decode(&mut raw_body, &mut decoded);
            while !decoder.is_done() {
                let n = stream.read(&mut tmp).await.expect("read chunked HTTP body");
                assert!(n > 0, "unexpected EOF in chunked body for {method} {path}");
                raw_body.extend_from_slice(&tmp[..n]);
                decoder.decode(&mut raw_body, &mut decoded);
            }
            decoded
        } else if let Some(len) = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
        {
            while raw_body.len() < len {
                let n = stream.read(&mut tmp).await.expect("read HTTP body");
                assert!(
                    n > 0,
                    "unexpected EOF before Content-Length ({len}) for {method} {path}"
                );
                raw_body.extend_from_slice(&tmp[..n]);
            }
            raw_body.truncate(len);
            raw_body
        } else {
            loop {
                let n = stream.read(&mut tmp).await.expect("read HTTP body to EOF");
                if n == 0 {
                    break;
                }
                raw_body.extend_from_slice(&tmp[..n]);
            }
            raw_body
        };

        HttpResponse {
            status,
            body: decoded_body,
        }
    })
    .await
    .unwrap_or_else(|_| panic!("HTTP request timed out: {method} {path}"))
}

#[derive(Debug)]
struct SseFrame {
    id: u64,
    event: String,
    data: Value,
}

/// Cancellation-safe raw HTTP/1.1 SSE client over `TcpStream` supporting chunked encoding.
struct SseClient {
    stream: TcpStream,
    chunked: bool,
    decoder: ChunkDecoder,
    raw_buf: Vec<u8>,
    decoded_bytes: Vec<u8>,
    eof: bool,
}

impl SseClient {
    async fn connect(
        addr: SocketAddr,
        path: &str,
        token: &str,
        last_event_id: Option<u64>,
    ) -> Self {
        tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut stream = TcpStream::connect(addr)
                .await
                .unwrap_or_else(|err| panic!("connect SSE {addr}{path}: {err}"));

            let mut req = format!(
                "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nAuthorization: Bearer {token}\r\n"
            );
            if let Some(id) = last_event_id {
                req.push_str(&format!("Last-Event-ID: {id}\r\n"));
            }
            req.push_str("\r\n");

            stream
                .write_all(req.as_bytes())
                .await
                .expect("write SSE request");
            stream.flush().await.expect("flush SSE request");

            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let header_end = loop {
                if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                    break pos;
                }
                let n = stream.read(&mut tmp).await.expect("read SSE response headers");
                assert!(n > 0, "unexpected EOF while reading SSE headers for {path}");
                buf.extend_from_slice(&tmp[..n]);
            };

            let (status, headers) = parse_status_and_headers(&buf[..header_end]);
            assert_eq!(status, 200, "SSE {path} returned HTTP {status}");
            let content_type = headers
                .get("content-type")
                .map(String::as_str)
                .unwrap_or("");
            assert!(
                content_type.contains("text/event-stream"),
                "expected text/event-stream for {path}, got {content_type:?}"
            );
            let chunked = headers
                .get("transfer-encoding")
                .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

            let raw_buf = buf.split_off(header_end + 4);
            let mut client = SseClient {
                stream,
                chunked,
                decoder: ChunkDecoder::new(),
                raw_buf,
                decoded_bytes: Vec::new(),
                eof: false,
            };
            client.drain_raw();
            client
        })
        .await
        .unwrap_or_else(|_| panic!("SSE connect timed out for {path}"))
    }

    fn drain_raw(&mut self) {
        if self.chunked {
            self.decoder
                .decode(&mut self.raw_buf, &mut self.decoded_bytes);
            if self.decoder.is_done() {
                self.eof = true;
            }
        } else if !self.raw_buf.is_empty() {
            self.decoded_bytes.append(&mut self.raw_buf);
        }
    }

    fn find_frame_boundary(&self) -> Option<(usize, usize)> {
        let bytes = &self.decoded_bytes;
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] == b'\n' && bytes[i + 1] == b'\n' {
                return Some((i, 2));
            }
            if i + 3 < bytes.len()
                && bytes[i] == b'\r'
                && bytes[i + 1] == b'\n'
                && bytes[i + 2] == b'\r'
                && bytes[i + 3] == b'\n'
            {
                return Some((i, 4));
            }
            i += 1;
        }
        None
    }

    fn try_pop_frame(&mut self) -> Option<SseFrame> {
        while let Some((pos, delim_len)) = self.find_frame_boundary() {
            let block_bytes: Vec<u8> = self.decoded_bytes.drain(..pos).collect();
            self.decoded_bytes.drain(..delim_len);
            let block = String::from_utf8(block_bytes).expect("valid UTF-8 SSE frame");

            let mut id: Option<u64> = None;
            let mut event = String::new();
            let mut data_lines = Vec::new();
            for raw_line in block.lines() {
                let line = raw_line.trim_end_matches('\r');
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("id:") {
                    id = rest.trim().parse::<u64>().ok();
                } else if let Some(rest) = line.strip_prefix("event:") {
                    event = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data_lines.push(rest.trim_start());
                }
            }
            if data_lines.is_empty() {
                continue;
            }
            let data_raw = data_lines.join("\n");
            let data: Value = serde_json::from_str(&data_raw)
                .unwrap_or_else(|err| panic!("invalid SSE JSON data {data_raw:?}: {err}"));
            let id = id.unwrap_or_else(|| {
                data["seq"]
                    .as_u64()
                    .expect("SSE event carries numeric id or seq")
            });
            return Some(SseFrame { id, event, data });
        }
        None
    }

    async fn next_event(&mut self, timeout: Duration) -> Result<Option<SseFrame>, &'static str> {
        if let Some(frame) = self.try_pop_frame() {
            return Ok(Some(frame));
        }
        if self.eof {
            return Ok(None);
        }

        let deadline = tokio::time::Instant::now() + timeout;
        let mut tmp = [0u8; 4096];
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for SSE event");
            }
            match tokio::time::timeout(remaining, self.stream.read(&mut tmp)).await {
                Ok(Ok(0)) => {
                    self.eof = true;
                    return Ok(self.try_pop_frame());
                }
                Ok(Ok(n)) => {
                    self.raw_buf.extend_from_slice(&tmp[..n]);
                    self.drain_raw();
                    if let Some(frame) = self.try_pop_frame() {
                        return Ok(Some(frame));
                    }
                    if self.eof {
                        return Ok(None);
                    }
                }
                Ok(Err(err))
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    self.eof = true;
                    return Ok(self.try_pop_frame());
                }
                Ok(Err(err)) => panic!("unexpected SSE socket read error: {err}"),
                Err(_) => return Err("timed out waiting for SSE event"),
            }
        }
    }

    async fn read_exact_events(
        &mut self,
        count: usize,
        per_event_timeout: Duration,
    ) -> Vec<SseFrame> {
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            match self.next_event(per_event_timeout).await {
                Ok(Some(frame)) => out.push(frame),
                Ok(None) => panic!("SSE stream reached EOF after {idx}/{count} expected events"),
                Err(msg) => panic!("{msg} (got {idx}/{count} events: {out:?})"),
            }
        }
        out
    }

    async fn expect_no_event_for(&mut self, quiet: Duration) {
        match self.next_event(quiet).await {
            Err(_) => {}
            Ok(None) => panic!("SSE stream closed unexpectedly during quiet check"),
            Ok(Some(extra)) => panic!("unexpected extra SSE event during quiet window: {extra:?}"),
        }
    }

    async fn expect_closed(&mut self, timeout: Duration) {
        match self.next_event(timeout).await {
            Ok(None) => {}
            Ok(Some(frame)) => {
                panic!("unexpected SSE event after server SIGKILL: {frame:?}");
            }
            Err(_) => panic!("open SSE stream did not terminate after server SIGKILL"),
        }
    }
}

fn assert_contiguous_seqs(frames: &[SseFrame], start: u64, end: u64, label: &str) {
    let expected: Vec<u64> = (start..=end).collect();
    let actual_ids: Vec<u64> = frames.iter().map(|f| f.id).collect();
    let actual_data_seqs: Vec<u64> = frames
        .iter()
        .map(|f| f.data["seq"].as_u64().expect("event data.seq"))
        .collect();
    assert_eq!(
        actual_ids, expected,
        "{label}: expected contiguous SSE ids {start}..={end} with zero gaps/dupes"
    );
    assert_eq!(
        actual_data_seqs, expected,
        "{label}: expected data.seq to match SSE id {start}..={end}"
    );
}

#[tokio::test]
async fn sigkill_restart_preserves_artifacts_review_auth_sse_reconnect_and_unique_ids() {
    let project = tempfile::tempdir().expect("project tempdir");
    let home = tempfile::tempdir().expect("home tempdir");
    run_tm_init(project.path(), home.path());

    let token_path = project.path().join("fixed.token");
    write_fixed_token_file(&token_path, TEST_TOKEN);

    // -------------------------------------------------------------------------
    // Run #1: create tickets, lease T-1, persist inline + disk-spilled + adjacent
    // artifacts, submit T-1, inspect /review + /state, and open live SSE stream.
    // -------------------------------------------------------------------------
    let server1 = ServeChild::spawn(project.path(), home.path(), &token_path);
    let addr1 = server1.addr();

    let create_t1 = http_request(
        addr1,
        "POST",
        "/tickets",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "work",
            "objective": "Verify restart artifact persistence",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(create_t1.status, 201, "create T-1: {}", create_t1.text());
    assert_eq!(create_t1.json()["ticket"]["id"], "T-1");

    let create_t2 = http_request(
        addr1,
        "POST",
        "/tickets",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "work",
            "objective": "Verify post-restart lease allocation",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(create_t2.status, 201, "create T-2: {}", create_t2.text());
    assert_eq!(create_t2.json()["ticket"]["id"], "T-2");

    for ticket_id in ["T-1", "T-2"] {
        let act = http_request(
            addr1,
            "POST",
            &format!("/tickets/{ticket_id}/transition"),
            Some(TEST_TOKEN),
            Some(&json!({ "activate": { "actor": "human:operator" } })),
        )
        .await;
        assert_eq!(act.status, 200, "activate {ticket_id}: {}", act.text());
    }

    let lease_t1 = http_request(
        addr1,
        "POST",
        "/tickets/T-1/lease",
        Some(TEST_TOKEN),
        Some(&json!({
            "holder": "human:operator",
            "ttl_seconds": 300,
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(lease_t1.status, 201, "lease T-1: {}", lease_t1.text());
    let t1_lease_id = lease_t1.json()["lease"]["id"]
        .as_str()
        .expect("T-1 lease id")
        .to_string();

    let start_t1 = http_request(
        addr1,
        "POST",
        "/tickets/T-1/transition",
        Some(TEST_TOKEN),
        Some(&json!({
            "trigger": {
                "trigger": "work_started",
                "actor": "human:operator",
            }
        })),
    )
    .await;
    assert_eq!(start_t1.status, 200, "start T-1: {}", start_t1.text());

    // Inline artifact (<= 64 KiB).
    let small_bytes: Vec<u8> = b"restart-check: inline command output\nstatus=ok\n".to_vec();
    assert!(small_bytes.len() <= INLINE_LIMIT_BYTES);
    let expected_small_hash = hash_bytes(&small_bytes);

    let store_small = http_request(
        addr1,
        "POST",
        "/artifacts",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "command_output",
            "media_type": "text/plain",
            "bytes": small_bytes,
            "meta": { "source": "inline-check" },
            "ticket": "T-1",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(
        store_small.status,
        201,
        "store small artifact: {}",
        store_small.text()
    );
    let small_json = store_small.json();
    let small_id = small_json["artifact"]["id"]
        .as_str()
        .expect("small artifact id")
        .to_string();
    assert_eq!(small_json["artifact"]["hash"], expected_small_hash);
    assert_eq!(small_json["artifact"]["storage"]["kind"], "inline");

    // Large disk-spilled artifact (> 64 KiB, 72_000 bytes).
    let mut big_bytes = Vec::with_capacity(72_000);
    let mut line_idx = 0usize;
    while big_bytes.len() < 72_000 {
        let line = format!("spilled-evidence-line-{line_idx:06}: payload-check\n");
        big_bytes.extend_from_slice(line.as_bytes());
        line_idx += 1;
    }
    big_bytes.truncate(72_000);
    assert!(big_bytes.len() > INLINE_LIMIT_BYTES);
    let expected_big_hash = hash_bytes(&big_bytes);

    let store_big = http_request(
        addr1,
        "POST",
        "/artifacts",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "file",
            "media_type": "text/plain",
            "bytes": big_bytes,
            "meta": { "source": "disk-spilled-check" },
            "ticket": "T-1",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(
        store_big.status,
        201,
        "store big artifact: {}",
        store_big.text()
    );
    let big_json = store_big.json();
    let big_id = big_json["artifact"]["id"]
        .as_str()
        .expect("big artifact id")
        .to_string();
    assert_eq!(big_json["artifact"]["hash"], expected_big_hash);
    assert_eq!(big_json["artifact"]["storage"]["kind"], "disk");

    // Adjacent non-submission artifact attached directly via POST /tickets/T-1/evidence.
    let adjacent_bytes = b"adjacent diagnostic log not part of submission evidence\n".to_vec();
    let store_adjacent = http_request(
        addr1,
        "POST",
        "/artifacts",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "command_output",
            "media_type": "text/plain",
            "bytes": adjacent_bytes,
            "meta": { "source": "adjacent-check" },
            "ticket": "T-1",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(
        store_adjacent.status,
        201,
        "store adjacent artifact: {}",
        store_adjacent.text()
    );
    let adjacent_id = store_adjacent.json()["artifact"]["id"]
        .as_str()
        .expect("adjacent artifact id")
        .to_string();
    assert_ne!(adjacent_id, small_id);
    assert_ne!(adjacent_id, big_id);

    let attach_adjacent = http_request(
        addr1,
        "POST",
        "/tickets/T-1/evidence",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "review",
            "artifact": adjacent_id,
            "summary": "submission evidence",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(
        attach_adjacent.status,
        200,
        "attach adjacent evidence: {}",
        attach_adjacent.text()
    );

    // Submit T-1 with only the inline and disk-spilled submission artifacts.
    let submission_summary = "Submitted inline and disk-spilled artifacts before SIGKILL";
    let submit_t1 = http_request(
        addr1,
        "POST",
        "/tickets/T-1/transition",
        Some(TEST_TOKEN),
        Some(&json!({
            "submit": {
                "summary": submission_summary,
                "evidence": [small_id, big_id],
                "actor": "human:operator",
            }
        })),
    )
    .await;
    assert_eq!(submit_t1.status, 200, "submit T-1: {}", submit_t1.text());

    let review_before =
        http_request(addr1, "GET", "/tickets/T-1/review", Some(TEST_TOKEN), None).await;
    assert_eq!(
        review_before.status,
        200,
        "review before restart: {}",
        review_before.text()
    );
    let review_before_json = review_before.json();
    let submission_seq = review_before_json["submission"]["seq"]
        .as_u64()
        .expect("submission seq before restart");
    assert_eq!(
        review_before_json["submission"]["summary"],
        submission_summary
    );
    let expected_sub_evidence: BTreeSet<String> =
        [small_id.clone(), big_id.clone()].into_iter().collect();
    let before_sub_evidence: Vec<String> = review_before_json["submission"]["evidence"]
        .as_array()
        .expect("submission evidence array")
        .iter()
        .map(|entry| entry["artifact"].as_str().expect("artifact id").to_string())
        .collect();
    assert_eq!(before_sub_evidence.len(), 2);
    assert_eq!(
        before_sub_evidence.into_iter().collect::<BTreeSet<_>>(),
        expected_sub_evidence
    );

    let state_before = http_request(addr1, "GET", "/state", Some(TEST_TOKEN), None).await;
    assert_eq!(state_before.status, 200);
    let head_before = state_before.json()["head"].as_u64().expect("head_before");
    assert!(head_before > 0, "expected committed events before restart");

    // Open a live SSE stream on Run #1 and drain 1..=head_before.
    let mut sse_run1 = SseClient::connect(addr1, "/events?from=0", TEST_TOKEN, None).await;
    let initial_frames = sse_run1
        .read_exact_events(head_before as usize, Duration::from_secs(10))
        .await;
    assert_contiguous_seqs(&initial_frames, 1, head_before, "run #1 initial SSE");

    // -------------------------------------------------------------------------
    // Unexpected termination: SIGKILL tm serve #1 and verify the open SSE ends.
    // -------------------------------------------------------------------------
    let status = server1.kill_unexpectedly();
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "expected tm serve #1 to die from SIGKILL (signal 9), got {status:?}"
        );
    }
    sse_run1.expect_closed(Duration::from_secs(5)).await;

    // Advance the WAL offline while tm serve is dead.
    run_tm_offline_ticket_new(project.path(), home.path(), "Offline ticket during restart");

    // -------------------------------------------------------------------------
    // Run #2: restart tm serve on the same project and token file.
    // -------------------------------------------------------------------------
    let server2 = ServeChild::spawn(project.path(), home.path(), &token_path);
    let addr2 = server2.addr();

    // Auth enforcement survives restart.
    let unauth = http_request(addr2, "GET", "/state", None, None).await;
    assert_eq!(
        unauth.status,
        401,
        "unauthenticated GET /state must return 401 after restart: {}",
        unauth.text()
    );

    // Committed state, offline ticket, and deduplicated evidence survive restart.
    let state_after = http_request(addr2, "GET", "/state", Some(TEST_TOKEN), None).await;
    assert_eq!(
        state_after.status,
        200,
        "GET /state after restart: {}",
        state_after.text()
    );
    let state_after_json = state_after.json();
    let head_after_offline = state_after_json["head"]
        .as_u64()
        .expect("head after offline CLI write");
    assert!(
        head_after_offline > head_before,
        "expected offline CLI write to advance head past {head_before}, got {head_after_offline}"
    );

    let tickets = state_after_json["tickets"]
        .as_array()
        .expect("tickets array");
    let find_ticket = |id: &str| {
        tickets
            .iter()
            .find(|t| t["id"] == id)
            .unwrap_or_else(|| panic!("ticket {id} missing from /state after restart"))
    };
    assert_eq!(find_ticket("T-1")["state"], "submitted");
    assert_eq!(find_ticket("T-2")["state"], "ready");
    assert_eq!(
        find_ticket("T-3")["objective"],
        "Offline ticket during restart"
    );

    let t1_evidence: Vec<String> = state_after_json["evidence"]
        .as_array()
        .expect("evidence array")
        .iter()
        .filter(|e| e["ticket"] == "T-1")
        .map(|e| e["artifact"].as_str().expect("artifact id").to_string())
        .collect();
    assert_eq!(
        t1_evidence.len(),
        3,
        "expected exactly 3 non-duplicate evidence entries for T-1, got {t1_evidence:?}"
    );
    let expected_all_t1_evidence: BTreeSet<String> =
        [small_id.clone(), big_id.clone(), adjacent_id.clone()]
            .into_iter()
            .collect();
    assert_eq!(
        t1_evidence.into_iter().collect::<BTreeSet<_>>(),
        expected_all_t1_evidence
    );

    // GET /tickets/T-1/review keeps exact submission seq, summary, and 2 submission artifacts only.
    let review_after =
        http_request(addr2, "GET", "/tickets/T-1/review", Some(TEST_TOKEN), None).await;
    assert_eq!(review_after.status, 200);
    let review_after_json = review_after.json();
    assert_eq!(review_after_json["submission"]["seq"], submission_seq);
    assert_eq!(
        review_after_json["submission"]["summary"],
        submission_summary
    );
    let after_sub_evidence: Vec<String> = review_after_json["submission"]["evidence"]
        .as_array()
        .expect("post-restart submission evidence")
        .iter()
        .map(|entry| entry["artifact"].as_str().expect("artifact id").to_string())
        .collect();
    assert_eq!(
        after_sub_evidence.len(),
        2,
        "expected exact 2 submission artifacts without duplicates or adjacent evidence: {after_sub_evidence:?}"
    );
    assert_eq!(
        after_sub_evidence.into_iter().collect::<BTreeSet<_>>(),
        expected_sub_evidence
    );

    // GET /artifacts/{small_id} and GET /artifacts/{big_id} report storage metadata without path leaks.
    let get_small = http_request(
        addr2,
        "GET",
        &format!("/artifacts/{small_id}"),
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(get_small.status, 200);
    let get_small_json = get_small.json();
    assert_eq!(get_small_json["storage"]["kind"], "inline");
    assert_eq!(get_small_json["storage"]["len"], small_bytes.len());
    assert_eq!(get_small_json["bytes_len"], small_bytes.len());
    assert_eq!(get_small_json["hash"], expected_small_hash);

    let get_big = http_request(
        addr2,
        "GET",
        &format!("/artifacts/{big_id}"),
        Some(TEST_TOKEN),
        None,
    )
    .await;
    assert_eq!(get_big.status, 200);
    let get_big_text = get_big.text();
    let get_big_json = get_big.json();
    assert_eq!(get_big_json["storage"]["kind"], "disk");
    assert!(
        get_big_json["storage"].get("path").is_none(),
        "GET /artifacts/{{id}} must not include storage.path: {get_big_text}"
    );
    assert!(
        !get_big_text.contains(&*project.path().to_string_lossy()),
        "GET /artifacts/{{id}} leaked project root path: {get_big_text}"
    );
    assert!(
        !get_big_text.contains(".tm/artifacts"),
        "GET /artifacts/{{id}} leaked local artifact dir: {get_big_text}"
    );
    assert_eq!(get_big_json["bytes_len"], big_bytes.len());
    assert_eq!(get_big_json["hash"], expected_big_hash);

    // Direct Store::open readback verifies exact persisted bytes for both inline and disk-spilled artifacts.
    let reopened = Store::open(project.path()).expect("direct Store::open after restart");
    let view = reopened.view().expect("read materialized view");
    let small_art_id = ArtifactId::new(&small_id).expect("valid small ArtifactId");
    let big_art_id = ArtifactId::new(&big_id).expect("valid big ArtifactId");
    match &view.artifacts[&small_art_id].storage {
        ArtifactStorage::Inline(persisted) => assert_eq!(
            persisted, &small_bytes,
            "inline artifact bytes corrupted across SIGKILL restart"
        ),
        other => panic!("expected inline storage for {small_id}, got {other:?}"),
    }
    match &view.artifacts[&big_art_id].storage {
        ArtifactStorage::OnDisk(path) => {
            let persisted = std::fs::read(path).expect("read spilled artifact bytes from disk");
            assert_eq!(
                persisted, big_bytes,
                "disk-spilled artifact bytes corrupted across SIGKILL restart"
            );
        }
        other => panic!("expected on-disk storage for {big_id}, got {other:?}"),
    }

    // -------------------------------------------------------------------------
    // Real HTTP/SSE reconnect restoration:
    // 1) Last-Event-ID overrides ?from=0 and replays ONLY offline events.
    // 2) ?from=<head_before> replays offline events and then streams live writes.
    // -------------------------------------------------------------------------
    let offline_count = (head_after_offline - head_before) as usize;
    let mut sse_last_event_id =
        SseClient::connect(addr2, "/events?from=0", TEST_TOKEN, Some(head_before)).await;
    let replayed_via_header = sse_last_event_id
        .read_exact_events(offline_count, Duration::from_secs(10))
        .await;
    assert_contiguous_seqs(
        &replayed_via_header,
        head_before + 1,
        head_after_offline,
        "reconnect Last-Event-ID replay",
    );
    sse_last_event_id
        .expect_no_event_for(Duration::from_millis(250))
        .await;
    drop(sse_last_event_id);

    let mut sse_from_query = SseClient::connect(
        addr2,
        &format!("/events?from={head_before}"),
        TEST_TOKEN,
        None,
    )
    .await;
    let replayed_via_query = sse_from_query
        .read_exact_events(offline_count, Duration::from_secs(10))
        .await;
    assert_contiguous_seqs(
        &replayed_via_query,
        head_before + 1,
        head_after_offline,
        "reconnect ?from= replay",
    );

    // -------------------------------------------------------------------------
    // Post-restart writes must mint collision-free lease & artifact IDs and
    // stream live over the open SSE connection without gaps or duplicates.
    // -------------------------------------------------------------------------
    let lease_t2 = http_request(
        addr2,
        "POST",
        "/tickets/T-2/lease",
        Some(TEST_TOKEN),
        Some(&json!({
            "holder": "human:operator",
            "ttl_seconds": 300,
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(
        lease_t2.status,
        201,
        "post-restart lease T-2 collided or failed: {}",
        lease_t2.text()
    );
    let t2_lease_id = lease_t2.json()["lease"]["id"]
        .as_str()
        .expect("T-2 lease id")
        .to_string();
    assert_ne!(
        t2_lease_id, t1_lease_id,
        "post-restart lease ID collided with Run #1 lease ID"
    );

    let post_art = http_request(
        addr2,
        "POST",
        "/artifacts",
        Some(TEST_TOKEN),
        Some(&json!({
            "kind": "report",
            "media_type": "text/plain",
            "bytes": b"post-restart artifact body".to_vec(),
            "meta": { "source": "post-restart" },
            "ticket": "T-2",
            "actor": "human:operator",
        })),
    )
    .await;
    assert_eq!(
        post_art.status,
        201,
        "post-restart POST /artifacts collided or failed: {}",
        post_art.text()
    );
    let post_art_id = post_art.json()["artifact"]["id"]
        .as_str()
        .expect("post-restart artifact id")
        .to_string();
    assert_ne!(post_art_id, small_id);
    assert_ne!(post_art_id, big_id);
    assert_ne!(post_art_id, adjacent_id);

    let state_final = http_request(addr2, "GET", "/state", Some(TEST_TOKEN), None).await;
    assert_eq!(state_final.status, 200);
    let state_final_json = state_final.json();
    let head_after_writes = state_final_json["head"]
        .as_u64()
        .expect("head after post-restart writes");
    assert!(head_after_writes > head_after_offline);

    let final_tickets = state_final_json["tickets"]
        .as_array()
        .expect("final tickets");
    assert_eq!(
        final_tickets
            .iter()
            .find(|t| t["id"] == "T-2")
            .expect("T-2")["state"],
        "leased"
    );
    let final_leases = state_final_json["leases"].as_array().expect("final leases");
    assert!(
        final_leases
            .iter()
            .any(|l| l["id"] == t1_lease_id && l["ticket"] == "T-1"),
        "Run #1 lease for T-1 must remain intact after post-restart lease on T-2: {final_leases:?}"
    );
    assert!(
        final_leases
            .iter()
            .any(|l| l["id"] == t2_lease_id && l["ticket"] == "T-2"),
        "Post-restart lease for T-2 missing from /state: {final_leases:?}"
    );

    let live_count = (head_after_writes - head_after_offline) as usize;
    let live_frames = sse_from_query
        .read_exact_events(live_count, Duration::from_secs(10))
        .await;
    assert_contiguous_seqs(
        &live_frames,
        head_after_offline + 1,
        head_after_writes,
        "post-restart live SSE events",
    );
    assert!(
        live_frames
            .iter()
            .any(|f| f.event == "ticket.leased" && f.data["payload"]["lease"] == t2_lease_id),
        "live SSE stream missing ticket.leased for {t2_lease_id}: {live_frames:?}"
    );
    assert!(
        live_frames
            .iter()
            .any(|f| f.event == "artifact.created" && f.data["payload"]["artifact"] == post_art_id),
        "live SSE stream missing artifact.created for {post_art_id}: {live_frames:?}"
    );
    sse_from_query
        .expect_no_event_for(Duration::from_millis(250))
        .await;

    drop(sse_from_query);
    drop(server2);
}
