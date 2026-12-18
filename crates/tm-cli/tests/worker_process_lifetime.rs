//! End-to-end production-path process-lifetime acceptance tests for `tm serve`:
//! 1. Bind failure (`EADDRINUSE`) does not clobber a live server's `serve.token` or lease tickets,
//!    and `SIGTERM` cleans up the owned token file.
//! 2. `SIGTERM` cancels an active external ACP worker, kills both its direct child and grandchild
//!    process group, releases its lease (`ready`), removes `serve.token`, and allows a clean
//!    restart to complete with exactly one submission.
//! 3. `SIGKILL` of an active server/worker recovers bounded by the real `<state_dir>/scheduler.toml`
//!    policy TTL at `max_in_flight_per_project = 1` without premature double-leasing or duplicate
//!    results.
//!
//! Uses only `std::net::TcpStream`, provider-free POSIX `/bin/sh` ACP fixtures, isolated tempdirs,
//! `env_clear()`, private loopback ports, and RAII `Drop` guards that only ever signal explicitly
//! owned child/fixture PIDs (`> 1`).

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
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
const WORKER_TIMEOUT: Duration = Duration::from_secs(15);

/// Base `tm` command with fully isolated environment variables and zero real provider access.
fn tm_command(root: &Path, tm_home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tm"));
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", tm_home)
        .env("TM_HOME", tm_home)
        .env("USER", "worker-lifetime-test")
        .env("NO_COLOR", "1")
        .env("TM_EMBEDDER", "hash")
        .env("TM_EMBEDDER_DOWNLOAD", "0")
        .env("TM_NOTIFY", "0")
        .env("TM_TEST_MOCK_PROVIDER", "1")
        .env("TM_TRUST_ALL", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .arg("--project")
        .arg(root);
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
    run_git(&["config", "user.name", "Worker Lifetime Test"]);
    run_git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(root.join("README.md"), "# worker lifetime test\n").expect("write README");
    run_git(&["add", "README.md"]);
    run_git(&["commit", "--quiet", "-m", "initial commit"]);

    let init = tm_command(root, tm_home.path())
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

fn run_tm_json(root: &Path, tm_home: &Path, args: &[&str]) -> Value {
    let out = tm_command(root, tm_home)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run `tm {args:?}`: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "`tm {args:?}` failed (status={:?}): stdout={stdout}, stderr={stderr}",
        out.status
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("invalid JSON from `tm {args:?}`: {e}; stdout={stdout}, stderr={stderr}")
    })
}

fn run_tm_json_stream(root: &Path, tm_home: &Path, args: &[&str]) -> Vec<Value> {
    let out = tm_command(root, tm_home)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run `tm {args:?}`: {e}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "`tm {args:?}` failed (status={:?}): stdout={stdout}, stderr={stderr}",
        out.status
    );
    serde_json::Deserializer::from_str(&stdout)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|e| {
            panic!("invalid JSON stream from `tm {args:?}`: {e}; stdout={stdout}, stderr={stderr}")
        })
}

fn assert_doctor_ok(root: &Path, tm_home: &Path) {
    let report = run_tm_json(
        root,
        tm_home,
        &["doctor", "--skip-computer-probe", "--json"],
    );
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

fn pid_is_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    Command::new("kill")
        .args(["-0", "--", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// RAII safety guard that kills ONLY explicitly recorded fixture PIDs (> 1) on drop if a test
/// panics or fails an assertion before cleanup.
struct PidCleanupGuard {
    pids: Vec<u32>,
}

impl PidCleanupGuard {
    fn new() -> Self {
        PidCleanupGuard { pids: Vec::new() }
    }

    fn track(&mut self, pid: u32) {
        if pid > 1 {
            self.pids.push(pid);
        }
    }
}

impl Drop for PidCleanupGuard {
    fn drop(&mut self) {
        for &pid in &self.pids {
            if pid > 1 && pid_is_alive(pid) {
                let _ = Command::new("kill")
                    .args(["-s", "KILL", "--", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

/// RAII wrapper around a spawned `tm serve` child process. Kills and reaps ONLY its own child on
/// drop.
struct ServeChild {
    child: Option<Child>,
    pid: u32,
    stdout_buf: Arc<Mutex<String>>,
    stderr_buf: Arc<Mutex<String>>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl ServeChild {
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

    fn send_signal(&self, sig: &str) {
        assert!(self.pid > 1, "refusing to signal pid {}", self.pid);
        let status = Command::new("kill")
            .args(["-s", sig, "--", &self.pid.to_string()])
            .status()
            .expect("invoke `kill`");
        assert!(
            status.success(),
            "`kill -s {sig} -- {}` failed (status={status:?}); stdout={}, stderr={}",
            self.pid,
            self.stdout_snapshot(),
            self.stderr_snapshot()
        );
    }

    fn sigkill_and_reap(&mut self) -> ExitStatus {
        let mut child = self.child.take().expect("child already reaped");
        child.kill().expect("SIGKILL tm serve");
        let status = child.wait().expect("reap SIGKILLed tm serve");
        self.join_io_threads();
        status
    }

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

impl Drop for ServeChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.join_io_threads();
    }
}

struct RunningServer {
    guard: ServeChild,
    addr: SocketAddr,
    token: String,
    token_path: PathBuf,
}

impl RunningServer {
    fn spawn(root: &Path, tm_home: &Path, addr: &str, no_workers: bool) -> Self {
        let mut cmd = tm_command(root, tm_home);
        cmd.args(["serve", "--addr", addr]);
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

        let guard = ServeChild {
            child: Some(child),
            pid,
            stdout_buf,
            stderr_buf,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        };

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let bound_addr = loop {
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

        let token_path = root.join(".tm").join("serve.token");
        let token = std::fs::read_to_string(&token_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", token_path.display()))
            .trim()
            .to_string();
        assert!(!token.is_empty(), "serve.token must be non-empty");

        RunningServer {
            guard,
            addr: bound_addr,
            token,
            token_path,
        }
    }

    fn http_json(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        http_json_request(self.addr, &self.token, method, path, body)
    }

    fn shutdown_sigterm_and_assert_clean(&mut self) {
        self.guard.send_signal("TERM");
        let (status, wait_elapsed, stdout, stderr) = self.guard.wait_for_exit(SHUTDOWN_BOUND);
        assert_eq!(
            status.code(),
            Some(0),
            "tm serve (pid {}) must exit 0 on SIGTERM, got status={status:?} (signal={:?}); stdout={stdout}, stderr={stderr}",
            self.guard.pid(),
            status.signal()
        );
        assert_eq!(status.signal(), None);
        assert!(
            wait_elapsed < SHUTDOWN_BOUND,
            "tm serve exceeded shutdown bound: {wait_elapsed:?}"
        );
        assert!(
            !self.token_path.exists(),
            "owned serve.token ({}) must be removed on clean SIGTERM",
            self.token_path.display()
        );
    }
}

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

fn write_executable_atomically(path: &Path, content: &str) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).expect("write fixture script");
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
        .expect("chmod +x fixture script");
    std::fs::rename(&tmp, path).expect("atomically swap fixture script");
}

fn write_acp_toml(root: &Path, script: &Path) {
    let script_escaped = script.display().to_string().replace('\\', "\\\\");
    let content = format!(
        "[agent]\ncommand = [\"{script_escaped}\"]\nrole = \"coder_fast\"\ntimeout_seconds = 30\n"
    );
    std::fs::write(root.join("acp.toml"), content).expect("write acp.toml");
}

fn blocking_acp_script_with_grandchild(marker: &Path) -> String {
    let tmp_marker = marker.with_extension("tmp");
    format!(
        "#!/bin/sh\n\
         set -eu\n\
         read_id() {{\n\
             printf '%s\\n' \"$1\" | sed -n 's/.*\"id\":[[:space:]]*\\([0-9][0-9]*\\).*/\\1/p'\n\
         }}\n\
         IFS= read -r line || exit 0\n\
         id1=$(read_id \"$line\")\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1}}}}\\n' \"${{id1:-1}}\"\n\
         IFS= read -r line || exit 0\n\
         id2=$(read_id \"$line\")\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"sessionId\":\"s-block-pgid\"}}}}\\n' \"${{id2:-2}}\"\n\
         IFS= read -r _prompt_line || exit 0\n\
         sleep 60 </dev/null >/dev/null 2>&1 &\n\
         grand_pid=$!\n\
         printf '%s %s\\n' \"$$\" \"$grand_pid\" > '{tmp}'\n\
         mv '{tmp}' '{marker}'\n\
         wait \"$grand_pid\"\n",
        tmp = tmp_marker.display(),
        marker = marker.display(),
    )
}

fn blocking_acp_script_stdin_eof(marker: &Path) -> String {
    let tmp_marker = marker.with_extension("tmp");
    format!(
        "#!/bin/sh\n\
         set -eu\n\
         read_id() {{\n\
             printf '%s\\n' \"$1\" | sed -n 's/.*\"id\":[[:space:]]*\\([0-9][0-9]*\\).*/\\1/p'\n\
         }}\n\
         IFS= read -r line || exit 0\n\
         id1=$(read_id \"$line\")\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1}}}}\\n' \"${{id1:-1}}\"\n\
         IFS= read -r line || exit 0\n\
         id2=$(read_id \"$line\")\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"sessionId\":\"s-block-eof\"}}}}\\n' \"${{id2:-2}}\"\n\
         IFS= read -r _prompt_line || exit 0\n\
         printf '%s\\n' \"$$\" > '{tmp}'\n\
         mv '{tmp}' '{marker}'\n\
         while IFS= read -r _extra; do :; done\n",
        tmp = tmp_marker.display(),
        marker = marker.display(),
    )
}

fn completing_acp_script(invocations_log: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         set -eu\n\
         read_id() {{\n\
             printf '%s\\n' \"$1\" | sed -n 's/.*\"id\":[[:space:]]*\\([0-9][0-9]*\\).*/\\1/p'\n\
         }}\n\
         IFS= read -r line || exit 0\n\
         id1=$(read_id \"$line\")\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1}}}}\\n' \"${{id1:-1}}\"\n\
         IFS= read -r line || exit 0\n\
         id2=$(read_id \"$line\")\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"sessionId\":\"s-complete\"}}}}\\n' \"${{id2:-2}}\"\n\
         IFS= read -r line || exit 0\n\
         id3=$(read_id \"$line\")\n\
         printf 'invocation %s\\n' \"$$\" >> '{log}'\n\
         printf '{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"s-complete\",\"update\":{{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{{\"type\":\"text\",\"text\":\"acp fixture completed cleanly\"}}}}}}}}\\n'\n\
         printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"stopReason\":\"end_turn\"}}}}\\n' \"${{id3:-3}}\"\n",
        log = invocations_log.display(),
    )
}

fn non_empty_lines(path: &Path) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(raw) => raw
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_string)
            .collect(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(err) => panic!("reading {}: {err}", path.display()),
    }
}

fn wait_until<T>(timeout: Duration, description: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(val) = f() {
            return val;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {description}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn bind_failure_does_not_clobber_live_token_and_sigterm_removes_owned_token() {
    let (project, tm_home) = init_test_project();
    let root = project.path();
    let token_path = root.join(".tm").join("serve.token");

    // Start live server #1 with `--no-workers` and create a ready ticket so we can also prove a
    // colliding server #2 (with workers enabled) fails bind BEFORE starting workers or touching
    // `serve.token`.
    let mut server1 = RunningServer::spawn(root, tm_home.path(), "127.0.0.1:0", true);
    let token_before = std::fs::read_to_string(&token_path)
        .expect("read live server token")
        .trim()
        .to_string();
    assert_eq!(token_before, server1.token);

    let ticket_id = create_and_activate_ticket(&server1, "must stay untouched on bind collision");
    let (status1, state1) = server1.http_json("GET", "/state", None);
    assert_eq!(status1, 200);
    assert!(
        state1["leases"]
            .as_array()
            .expect("leases array")
            .is_empty(),
        "expected no leases before collision: {state1}"
    );

    // Launch colliding server #2 on server #1's exact bound port (with workers enabled).
    let colliding = tm_command(root, tm_home.path())
        .args(["serve", "--addr", &server1.addr.to_string()])
        .stdin(Stdio::null())
        .output()
        .expect("run colliding `tm serve`");
    assert!(
        !colliding.status.success(),
        "colliding `tm serve` on {} must fail with non-zero exit; stdout={}, stderr={}",
        server1.addr,
        String::from_utf8_lossy(&colliding.stdout),
        String::from_utf8_lossy(&colliding.stderr)
    );

    // Server #1's token on disk must be untouched and still accepted by server #1, and no ticket
    // may have been leased by the failed startup.
    let token_after_collision = std::fs::read_to_string(&token_path)
        .expect("serve.token must still exist after colliding bind failure")
        .trim()
        .to_string();
    assert_eq!(
        token_after_collision, token_before,
        "failed bind clobbered live server's serve.token"
    );

    let (status_after, state_after) =
        http_json_request(server1.addr, &token_after_collision, "GET", "/state", None);
    assert_eq!(
        status_after, 200,
        "live server #1 must still accept disk token after colliding bind failure"
    );
    assert!(
        state_after["leases"]
            .as_array()
            .expect("leases array")
            .is_empty(),
        "colliding bind failure must not leave any leased tickets: {state_after}"
    );
    let ticket_after = state_after["tickets"]
        .as_array()
        .expect("tickets array")
        .iter()
        .find(|t| t["id"].as_str() == Some(ticket_id.as_str()))
        .expect("ticket present");
    assert_eq!(ticket_after["state"].as_str(), Some("ready"));

    // SIGTERM server #1 -> clean exit 0 AND owned `serve.token` removed.
    server1.shutdown_sigterm_and_assert_clean();
    assert!(!token_path.exists());
    assert_doctor_ok(root, tm_home.path());
}

#[test]
fn sigterm_cancels_active_acp_worker_kills_child_and_grandchild_releases_lease_and_restarts_cleanly(
) {
    let (project, tm_home) = init_test_project();
    let root = project.path();
    let token_path = root.join(".tm").join("serve.token");

    let script_path = tm_home.path().join("acp-worker.sh");
    let marker_path = tm_home.path().join("active-pids.txt");
    let invocations_log = tm_home.path().join("invocations.log");

    write_executable_atomically(
        &script_path,
        &blocking_acp_script_with_grandchild(&marker_path),
    );
    write_acp_toml(root, &script_path);

    let mut pid_guard = PidCleanupGuard::new();

    let mut server1 = RunningServer::spawn(root, tm_home.path(), "127.0.0.1:0", false);
    let (health_status, health) = server1.http_json("GET", "/health", None);
    assert_eq!(health_status, 200);
    assert_eq!(health["workers"], true);

    let ticket_id = create_and_activate_ticket(&server1, "ACP worker SIGTERM teardown test");

    // Wait until the ACP worker is active with both direct child and grandchild alive, and the
    // ticket is durably `running`.
    let (child_pid, grand_pid) = wait_until(
        WORKER_TIMEOUT,
        "blocking ACP worker to start and write child+grandchild PIDs",
        || {
            let raw = std::fs::read_to_string(&marker_path).ok()?;
            let mut parts = raw.split_whitespace();
            let c = parts.next()?.parse::<u32>().ok()?;
            let g = parts.next()?.parse::<u32>().ok()?;
            let (st, ticket) = server1.http_json("GET", &format!("/tickets/{ticket_id}"), None);
            if st == 200 && ticket["state"].as_str() == Some("running") {
                Some((c, g))
            } else {
                None
            }
        },
    );
    pid_guard.track(child_pid);
    pid_guard.track(grand_pid);
    assert!(
        pid_is_alive(child_pid),
        "ACP direct child {child_pid} must be alive before SIGTERM"
    );
    assert!(
        pid_is_alive(grand_pid),
        "ACP grandchild {grand_pid} must be alive before SIGTERM"
    );

    // Send SIGTERM strictly to server #1 -> exit 0, BOTH child & grandchild dead, token removed,
    // ticket back to `ready`, no leases, doctor clean.
    server1.shutdown_sigterm_and_assert_clean();
    assert!(!token_path.exists());

    wait_until(
        Duration::from_secs(3),
        "both ACP child and grandchild to terminate after SIGTERM",
        || (!pid_is_alive(child_pid) && !pid_is_alive(grand_pid)).then_some(()),
    );

    let cli_ticket = run_tm_json(
        root,
        tm_home.path(),
        &["ticket", "show", &ticket_id, "--json"],
    );
    assert_eq!(
        cli_ticket["state"].as_str(),
        Some("ready"),
        "expected ticket to return to ready after SIGTERM cancellation: {cli_ticket}"
    );
    let cli_leases = run_tm_json(root, tm_home.path(), &["lease", "list", "--json"]);
    assert!(
        cli_leases.as_array().expect("lease list array").is_empty(),
        "expected zero leases after SIGTERM cancellation: {cli_leases}"
    );
    assert_doctor_ok(root, tm_home.path());

    // Swap fixture to completing ACP worker and restart server #2.
    write_executable_atomically(&script_path, &completing_acp_script(&invocations_log));
    let mut server2 = RunningServer::spawn(root, tm_home.path(), "127.0.0.1:0", false);

    let review = wait_until(
        WORKER_TIMEOUT,
        "restarted server #2 to run completing ACP worker and submit T-1",
        || {
            let (st, review) =
                server2.http_json("GET", &format!("/tickets/{ticket_id}/review"), None);
            if st == 200
                && review["ticket"]["state"].as_str() == Some("submitted")
                && review["submission"].is_object()
            {
                Some(review)
            } else {
                None
            }
        },
    );

    // Verify exact single worker invocation and single submission across HTTP, CLI, and event log.
    let invocations = non_empty_lines(&invocations_log);
    assert_eq!(
        invocations.len(),
        1,
        "expected exact 1 completing ACP worker invocation, got {invocations:?}"
    );
    let http_summary = review["submission"]["summary"]
        .as_str()
        .expect("HTTP submission summary");
    assert!(
        !http_summary.is_empty(),
        "HTTP submission summary must be non-empty"
    );
    assert_eq!(
        review["submission"]["evidence"]
            .as_array()
            .expect("HTTP submission evidence")
            .len(),
        1
    );

    let cli_after = run_tm_json(
        root,
        tm_home.path(),
        &["ticket", "show", &ticket_id, "--json"],
    );
    assert_eq!(cli_after["state"].as_str(), Some("submitted"));
    assert_eq!(cli_after["submission"].as_str(), Some(http_summary));
    assert_eq!(
        cli_after["submission_evidence"]
            .as_array()
            .expect("CLI submission_evidence")
            .len(),
        1
    );

    let submitted_events = run_tm_json_stream(
        root,
        tm_home.path(),
        &[
            "events",
            "tail",
            "--no-follow",
            "--from",
            "1",
            "--kind",
            "ticket.submitted",
            "--ticket",
            &ticket_id,
            "--json",
        ],
    );
    assert_eq!(
        submitted_events.len(),
        1,
        "expected exact 1 ticket.submitted event, got {submitted_events:?}"
    );

    server2.shutdown_sigterm_and_assert_clean();
    assert_doctor_ok(root, tm_home.path());
}

#[test]
fn sigkill_active_worker_recovers_bounded_by_real_policy_ttl_without_duplicate_result() {
    let (project, tm_home) = init_test_project();
    let root = project.path();

    // Real production policy loaded by `tm serve` from `<state_dir>/scheduler.toml`.
    // 4s TTL (materialized as 3..=4s due to sub-second truncation, with 1s heartbeats) gives
    // >=2s worst-case headroom on busy hosts between SIGKILL and the pre-expiry `/state` check
    // while still recovering quickly well inside the 12s bound.
    std::fs::write(
        root.join(".tm").join("scheduler.toml"),
        "default_lease_ttl_seconds = 4\ntick_interval_seconds = 1\nmax_in_flight_per_project = 1\n",
    )
    .expect("write scheduler.toml");

    let script_path = tm_home.path().join("acp-worker.sh");
    let marker_path = tm_home.path().join("sigkill-worker.pid");
    let invocations_log = tm_home.path().join("sigkill-invocations.log");

    write_executable_atomically(&script_path, &blocking_acp_script_stdin_eof(&marker_path));
    write_acp_toml(root, &script_path);

    let mut pid_guard = PidCleanupGuard::new();

    let mut server1 = RunningServer::spawn(root, tm_home.path(), "127.0.0.1:0", false);
    let ticket_id = create_and_activate_ticket(&server1, "SIGKILL policy-bounded TTL recovery");

    // Wait until the worker is running with live lease L1 (and confirm real 4s policy TTL took
    // effect).
    let (worker1_pid, l1_id) = wait_until(
        WORKER_TIMEOUT,
        "server #1 to lease T-1 with 4s TTL and start blocking ACP worker",
        || {
            let pid = std::fs::read_to_string(&marker_path)
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()?;
            let (st, state) = server1.http_json("GET", "/state", None);
            if st != 200 {
                return None;
            }
            let ticket = state["tickets"]
                .as_array()?
                .iter()
                .find(|t| t["id"].as_str() == Some(ticket_id.as_str()))?;
            if ticket["state"].as_str() != Some("running") {
                return None;
            }
            let lease = state["leases"]
                .as_array()?
                .iter()
                .find(|l| l["ticket"].as_str() == Some(ticket_id.as_str()))?;
            // `tm-core` materializes `ttl_seconds` as `expires_at.seconds_since(event.ts)`, where
            // `event.ts` is stamped a few microseconds after `acquire_lease` reads `now`, truncating
            // a 4s TTL to 3s on integer division. Checking `3..=4` proves `scheduler.toml`'s 4s
            // policy applied instead of the 300s default.
            let materialized_ttl = lease["ttl_seconds"].as_u64();
            assert!(
                matches!(materialized_ttl, Some(3..=4)),
                "expected scheduler.toml default_lease_ttl_seconds=4 to apply (materialized 3..=4s, not default 300s): {lease}"
            );
            Some((pid, lease["id"].as_str()?.to_string()))
        },
    );
    pid_guard.track(worker1_pid);

    // Hard crash server #1 with SIGKILL, swap fixture immediately, and bring up server #2 while
    // L1 is still within its 4s real policy TTL.
    let kill_status = server1.guard.sigkill_and_reap();
    assert_eq!(
        kill_status.signal(),
        Some(9),
        "expected server #1 to terminate via SIGKILL (9), got {kill_status:?}"
    );

    write_executable_atomically(&script_path, &completing_acp_script(&invocations_log));
    let mut server2 = RunningServer::spawn(root, tm_home.path(), "127.0.0.1:0", false);

    // Immediately after server #2 starts (still inside L1's 4s TTL): T-1 must STILL be running
    // under L1 with zero completing-worker invocations (no premature double-lease / duplicate
    // owner).
    let (immediate_status, immediate_state) = server2.http_json("GET", "/state", None);
    assert_eq!(immediate_status, 200);
    let immediate_ticket = immediate_state["tickets"]
        .as_array()
        .expect("tickets array")
        .iter()
        .find(|t| t["id"].as_str() == Some(ticket_id.as_str()))
        .expect("ticket present on immediate restart");
    assert_eq!(
        immediate_ticket["state"].as_str(),
        Some("running"),
        "expected T-1 to remain running while L1 is within its 4s policy TTL: {immediate_state}"
    );
    let immediate_leases: Vec<&Value> = immediate_state["leases"]
        .as_array()
        .expect("leases array")
        .iter()
        .filter(|l| l["ticket"].as_str() == Some(ticket_id.as_str()))
        .collect();
    assert_eq!(
        immediate_leases.len(),
        1,
        "expected exact 1 live lease L1 before TTL expiry: {immediate_leases:?}"
    );
    assert_eq!(
        immediate_leases[0]["id"].as_str(),
        Some(l1_id.as_str()),
        "expected original lease {l1_id} to still hold T-1 before TTL expiry"
    );
    assert!(
        non_empty_lines(&invocations_log).is_empty(),
        "completing worker must not have run before L1 expired: {:?}",
        non_empty_lines(&invocations_log)
    );

    // Confirm the EOF-aware blocking fixture from SIGKILL'd server #1 exited cleanly on pipe EOF.
    wait_until(
        Duration::from_secs(3),
        "blocking ACP fixture from SIGKILL'd server #1 to exit on stdin EOF",
        || (!pid_is_alive(worker1_pid)).then_some(()),
    );

    // Wait up to 12s for real 4s policy TTL expiry + same-tick re-dispatch at
    // `max_in_flight_per_project = 1` + completion.
    let review = wait_until(
        Duration::from_secs(12),
        "L1 to expire per 4s policy TTL and server #2 to re-dispatch and submit T-1",
        || {
            let (st, review) =
                server2.http_json("GET", &format!("/tickets/{ticket_id}/review"), None);
            if st == 200
                && review["ticket"]["state"].as_str() == Some("submitted")
                && review["submission"].is_object()
            {
                Some(review)
            } else {
                None
            }
        },
    );

    let invocations = non_empty_lines(&invocations_log);
    assert_eq!(
        invocations.len(),
        1,
        "expected exact 1 completing worker invocation after TTL recovery, got {invocations:?}"
    );
    let http_summary = review["submission"]["summary"]
        .as_str()
        .expect("HTTP submission summary");
    assert!(!http_summary.is_empty());
    assert_eq!(
        review["submission"]["evidence"]
            .as_array()
            .expect("HTTP submission evidence")
            .len(),
        1
    );

    let cli_after = run_tm_json(
        root,
        tm_home.path(),
        &["ticket", "show", &ticket_id, "--json"],
    );
    assert_eq!(cli_after["state"].as_str(), Some("submitted"));
    assert_eq!(cli_after["submission"].as_str(), Some(http_summary));
    assert_eq!(
        cli_after["submission_evidence"]
            .as_array()
            .expect("CLI submission_evidence")
            .len(),
        1
    );

    let submitted_events = run_tm_json_stream(
        root,
        tm_home.path(),
        &[
            "events",
            "tail",
            "--no-follow",
            "--from",
            "1",
            "--kind",
            "ticket.submitted",
            "--ticket",
            &ticket_id,
            "--json",
        ],
    );
    assert_eq!(
        submitted_events.len(),
        1,
        "expected exact 1 ticket.submitted event after SIGKILL recovery: {submitted_events:?}"
    );

    let expired_events = run_tm_json_stream(
        root,
        tm_home.path(),
        &[
            "events",
            "tail",
            "--no-follow",
            "--from",
            "1",
            "--kind",
            "ticket.lease_expired",
            "--ticket",
            &ticket_id,
            "--json",
        ],
    );
    assert_eq!(
        expired_events.len(),
        1,
        "expected exact 1 ticket.lease_expired event for L1: {expired_events:?}"
    );
    assert_eq!(
        expired_events[0]["payload"]["lease"].as_str(),
        Some(l1_id.as_str()),
        "expected lease_expired event to reference L1 ({l1_id}): {:?}",
        expired_events[0]
    );

    server2.shutdown_sigterm_and_assert_clean();
    assert_doctor_ok(root, tm_home.path());
}
