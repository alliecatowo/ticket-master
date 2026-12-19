//! `tm serve`: build the [`tm_server`] router over the opened project and bind to it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::net::TcpListener;
use tower_http::services::{ServeDir, ServeFile};

use crate::args::ServeArgs;
use crate::project::Project;
use crate::render::Renderer;

/// Where the web client lives on the server. A prefix of its own keeps its routes (`/graph`,
/// `/decisions`, ...) from colliding with the API's.
const WEB_PREFIX: &str = "/app";

/// How often `tm serve`'s workers look for ready tickets.
const WORKER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// Maximum time `tm serve` waits for open HTTP/SSE streams, the broadcast poller, and background
/// workers to drain cleanly after the first shutdown signal before aborting remaining tasks.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Brief ceiling when waiting for an already-aborted async task to drop its state handles before
/// `AppState` is dropped on exit.
const ABORT_SETTLE_GRACE: std::time::Duration = std::time::Duration::from_millis(50);

/// Run `tm serve`: bind `tm-server`'s axum router to `args.addr` (default: loopback, ephemeral
/// port), serve the web client at `/app/` when it's built, work tickets in the background unless
/// `--no-workers`, print the URL, and shut down cleanly within a bounded grace period on
/// `SIGTERM` or `SIGINT`.
pub async fn serve(
    args: &ServeArgs,
    project: Arc<Project>,
    renderer: &Renderer,
) -> tm_types::Result<()> {
    let bind_addr = parse_bind_addr(args.addr.as_deref())?;
    let configured_token = match &args.token_file {
        Some(path) => Some(read_token_file(path)?),
        None => None,
    };

    // Install OS signal handlers eagerly before binding the listener or printing the ready
    // banner so a `SIGTERM`/`SIGINT` arriving immediately after startup is never lost to a
    // registration race.
    let mut signals = ShutdownSignals::install()?;

    // Bind the TCP listener FIRST — before opening `AppState`, preparing/starting background
    // workers, spawning the broadcast poller, or writing `serve.token`. A bind failure (such as
    // `EADDRINUSE` when another `tm serve` is already running on the port) therefore exits
    // cleanly without touching the live server's token file or acquiring any ticket leases.
    let listener = TcpListener::bind(bind_addr).await?;
    let resolved_addr = listener.local_addr()?;
    let base = format!("http://{resolved_addr}");

    // Prepare (but do not start) the headless worker runner before building `ServerConfig` so
    // `/health` and `/state` report accurate worker availability while ensuring no tick runs
    // until `AppState`, `serve.token`, the poller, and the HTTP task are all ready.
    let prepared_workers = if args.no_workers {
        None
    } else {
        match crate::sched::prepare_headless_background_runner(
            Arc::clone(&project),
            WORKER_INTERVAL,
        ) {
            Ok(prepared) => Some(prepared),
            Err(e) => {
                renderer.note(&format!(
                    "Couldn't start working tickets: {e}. You can still create and review them."
                ));
                None
            }
        }
    };

    let config = tm_server::state::ServerConfig {
        project_root: project.root.clone(),
        state_dir: project.state_dir.clone(),
        bind_addr,
        token: configured_token,
        presence_ttl_seconds: 3600,
        broadcast_poll_interval: std::time::Duration::from_millis(100),
        sse_replay_page_size: 100,
        sse_keep_alive: std::time::Duration::from_secs(15),
        workers: prepared_workers.is_some(),
    };

    let state = Arc::new(tm_server::state::AppState::open(
        config,
        project.clock.clone(),
        project.ids.clone(),
    )?);

    // Every request needs the operator bearer token, loopback included. It lives in an atomically
    // written 0600 file under the state dir (never printed) so the `tm` tooling and the user can
    // read it, and is cleaned up on shutdown only if it still holds this server's token.
    let token_path = project.state_dir.join(TOKEN_FILE);
    let mut token_guard = TokenFileGuard::create(
        token_path.clone(),
        state.credentials.operator_token().to_string(),
    )?;

    let web_dir = find_web_client_dir(args.web_dir.as_deref());
    let router = compose_app(
        tm_server::routes::router((*state).clone()),
        (*state).clone(),
        web_dir.as_deref(),
    );

    let mut poller = state.spawn_broadcast_poller();

    let (http_shutdown_tx, http_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let mut http_handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = http_shutdown_rx.await;
            })
            .await
    });

    let workers = prepared_workers.map(crate::sched::PreparedBackgroundRunner::start);

    if !renderer.is_quiet() {
        renderer.note(&format!("Serving the API at {base}"));
        if !bind_addr.ip().is_loopback() {
            renderer.note(
                "warning: this address is reachable from other machines over plain HTTP, so the \
                 bearer token travels in the clear. Prefer a loopback address behind an SSH tunnel \
                 or a TLS reverse proxy.",
            );
        }
        renderer.note(&format!(
            "Every request needs `Authorization: Bearer <token>`; the token is in {}.",
            token_path.display()
        ));
        match &web_dir {
            Some(_) => renderer.note(&format!("Web client: {base}{WEB_PREFIX}/")),
            None => renderer.note(
                "Web client not found; build it with `pnpm -C clients/web install && pnpm -C \
                 clients/web build`, or point --web-dir / TM_WEB_DIR at a build.",
            ),
        }
        if workers.is_some() {
            renderer.note("Working ready tickets in the background (--no-workers to stop).");
        }
    }
    if args.open {
        let fragment = format!("#token={}", state.credentials.operator_token());
        let url = match &web_dir {
            Some(_) => format!("{base}{WEB_PREFIX}/{fragment}"),
            None => base.clone(),
        };
        if let Err(e) = open_in_browser(&url) {
            renderer.note(&format!(
                "Couldn't open a browser ({e}); visit {}#token=<token>, using the token in {}",
                url.split('#').next().unwrap_or(&url),
                token_path.display()
            ));
        }
    }

    let served = tokio::select! {
        sig = signals.recv() => {
            if !renderer.is_quiet() {
                renderer.note(&format!("Received {sig}; shutting down..."));
            }

            // Signal all three subsystems simultaneously so open SSE streams, pending approvals,
            // the broadcast poller, and the worker loop unwind in parallel.
            state.signal_shutdown();
            if let Some(workers) = workers.as_ref() {
                workers.begin_shutdown();
            }
            let _ = http_shutdown_tx.send(());

            drain_subsystems(
                &mut http_handle,
                &mut poller,
                workers,
                signals.recv(),
                SHUTDOWN_GRACE,
                renderer,
            )
            .await
        }
        res = &mut http_handle => {
            // The HTTP server stopped before any shutdown signal arrived: tear down the
            // remaining background subsystems cleanly before propagating the outcome.
            state.signal_shutdown();
            if let Some(workers) = workers.as_ref() {
                workers.begin_shutdown();
            }
            drain_background_subsystems(&mut poller, workers, SHUTDOWN_GRACE).await;
            match res {
                Ok(io_res) => io_res.map_err(tm_types::TmError::from),
                Err(err) => Err(tm_types::TmError::Io(format!(
                    "HTTP server task failed: {err}"
                ))),
            }
        }
    };

    // Remove our owned `serve.token` (only if untouched by a newer server) and explicitly release
    // `EventHub` and SQLite handles before returning `Ok(())` so any remaining SSE bridge threads
    // wake and close cleanly prior to process exit.
    token_guard.cleanup();
    drop(token_guard);
    drop(state);
    drop(project);
    served
}

/// The API router plus, when a web client build exists, `/app/` and a `/` redirect to it. The
/// origin guard wraps the whole composed app, so the static client is covered too (it carries no
/// secrets, but it should not be reachable through a rebound hostname either). The bearer-token
/// layer stays on the API routes only: the browser has to load the client before it has a token.
pub(crate) fn compose_app(
    router: axum::Router,
    state: tm_server::state::AppState,
    web_dir: Option<&Path>,
) -> axum::Router {
    let mut router = router;
    if let Some(web_dir) = web_dir {
        // Any path under the prefix that isn't a built file is a client route: hand it
        // `index.html` so a reload or a pasted link works.
        let app = ServeDir::new(web_dir).fallback(ServeFile::new(web_dir.join("index.html")));
        router = router.nest_service(WEB_PREFIX, app).route(
            "/",
            axum::routing::get(|| async { axum::response::Redirect::temporary("/app/") }),
        );
    }
    router.layer(axum::middleware::from_fn_with_state(
        state,
        tm_server::auth::guard_local_origin,
    ))
}

/// Read a bearer token from `path`: trimmed, and at least 16 characters (an empty or tiny token
/// is as good as none).
pub(crate) fn read_token_file(path: &Path) -> tm_types::Result<String> {
    let raw = std::fs::read_to_string(path).map_err(|e| {
        tm_types::TmError::Io(format!("reading token file {}: {e}", path.display()))
    })?;
    let token = raw.trim().to_string();
    if token.chars().count() < 16 {
        return Err(tm_types::TmError::parse(format!(
            "the token in {} is too short; use at least 16 characters (for example `openssl rand -hex 32`)",
            path.display()
        )));
    }
    Ok(token)
}

/// File (under the project state dir) holding the operator bearer token of the running server.
const TOKEN_FILE: &str = "serve.token";

/// Monotonic counter for unique sibling temp filenames in [`write_token_file`].
static TOKEN_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically write `token` to `path` readable only by the current user (`0o600` on Unix),
/// replacing any stale file via sibling temp file + `sync_all` + `rename`.
pub(crate) fn write_token_file(path: &Path, token: &str) -> std::io::Result<()> {
    use std::io::Write;

    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let pid = std::process::id();

    let mut tmp_path = None;
    let mut file = None;
    for _ in 0..16 {
        let seq = TOKEN_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{TOKEN_FILE}.tmp.{pid}.{seq}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(opened) => {
                tmp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let (Some(tmp_path), Some(mut file)) = (tmp_path, file) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "could not allocate temporary token file in {}",
                parent.display()
            ),
        ));
    };

    let write_res = (|| -> std::io::Result<()> {
        file.write_all(token.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

/// RAII guard for `<state_dir>/serve.token`.
///
/// Removes `path` on explicit [`Self::cleanup`] or [`Drop`] ONLY if its trimmed contents still
/// equal `token`, ensuring a shutting-down server never deletes a newer server's token file.
struct TokenFileGuard {
    path: PathBuf,
    token: String,
    cleaned: bool,
}

impl TokenFileGuard {
    fn create(path: PathBuf, token: String) -> std::io::Result<Self> {
        write_token_file(&path, &token)?;
        Ok(TokenFileGuard {
            path,
            token,
            cleaned: false,
        })
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        match std::fs::read_to_string(&self.path) {
            Ok(on_disk) if on_disk.trim() == self.token => {
                if let Err(err) = std::fs::remove_file(&self.path) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(
                            path = %self.path.display(),
                            error = %err,
                            "failed to remove owned serve.token on shutdown"
                        );
                    }
                }
            }
            Ok(_) => {
                tracing::debug!(
                    path = %self.path.display(),
                    "leaving serve.token untouched because it now holds a different token"
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "could not inspect serve.token before cleanup"
                );
            }
        }
    }
}

impl Drop for TokenFileGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Open `url` with the platform's opener.
fn open_in_browser(url: &str) -> std::io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Parse a bind address string or return the default loopback with ephemeral port.
fn parse_bind_addr(addr: Option<&str>) -> tm_types::Result<SocketAddr> {
    match addr {
        Some(s) => s.parse().map_err(|_e| {
            tm_types::TmError::parse(format!(
                "\"{s}\" isn't a valid address to bind to; try something like 127.0.0.1:4477"
            ))
        }),
        None => "127.0.0.1:0".parse().map_err(|_e| {
            tm_types::TmError::invariant(
                "internal error: the default loopback address failed to parse",
            )
        }),
    }
}

/// The built web client to serve: `explicit` (`--web-dir`), else `TM_WEB_DIR`, else the
/// *installed* layout next to the running executable (`scripts/install.sh` and `mise run
/// release`'s tarball both lay out `<prefix>/bin/tm` + `<prefix>/share/tm/web/`), else
/// `clients/web/dist` in the source checkout this binary was built from. Only a directory with an
/// `index.html` counts. The project being served is never searched: its own `web/dist` is its
/// app, not tm's.
fn find_web_client_dir(explicit: Option<&Path>) -> Option<PathBuf> {
    let built_from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../clients/web/dist");
    // `current_exe()` can hand back a symlink (e.g. a `$PREFIX/bin/tm` that is itself a symlink
    // into a version-pinned install dir); canonicalize so the `../share/tm/web` walk resolves
    // against the real install layout rather than the symlink's own parent.
    let installed = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .ok()
        .and_then(|exe| installed_web_dir(&exe));
    web_client_dir_from(
        explicit,
        std::env::var_os("TM_WEB_DIR").map(PathBuf::from),
        installed.as_deref(),
        &built_from,
    )
}

/// The installed layout's web-client dir for a running executable at `exe`:
/// `<dir of exe>/../share/tm/web`. Pure path math, no filesystem or environment access — whether
/// that directory actually has a build lives in [`web_client_dir_from`], alongside the other
/// three sources, so all four are judged by the same `index.html` check.
fn installed_web_dir(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.parent()?.join("share/tm/web"))
}

/// [`find_web_client_dir`]'s choice, given its four sources, in priority order.
fn web_client_dir_from(
    explicit: Option<&Path>,
    env: Option<PathBuf>,
    installed: Option<&Path>,
    built_from: &Path,
) -> Option<PathBuf> {
    explicit
        .map(Path::to_path_buf)
        .into_iter()
        .chain(env)
        .chain(installed.map(Path::to_path_buf))
        .chain(std::iter::once(built_from.to_path_buf()))
        .find(|dir| dir.join("index.html").is_file())
}

/// Eagerly installed OS shutdown signals (`SIGTERM` + `SIGINT` on Unix, `ctrl_c` elsewhere).
struct ShutdownSignals {
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sigint: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    #[cfg(unix)]
    fn install() -> tm_types::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        let sigterm = signal(SignalKind::terminate())
            .map_err(|e| tm_types::TmError::Io(format!("installing SIGTERM handler: {e}")))?;
        let sigint = signal(SignalKind::interrupt())
            .map_err(|e| tm_types::TmError::Io(format!("installing SIGINT handler: {e}")))?;
        Ok(ShutdownSignals { sigterm, sigint })
    }

    #[cfg(not(unix))]
    fn install() -> tm_types::Result<Self> {
        Ok(ShutdownSignals {})
    }

    #[cfg(unix)]
    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.sigterm.recv() => "SIGTERM",
            _ = self.sigint.recv() => "SIGINT",
        }
    }

    #[cfg(not(unix))]
    async fn recv(&mut self) -> &'static str {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

/// Wait in parallel for the HTTP server, broadcast poller, and optional background worker runner
/// to drain within `grace`, racing against `second_signal` for immediate abort.
async fn drain_subsystems<F>(
    http_handle: &mut tokio::task::JoinHandle<std::io::Result<()>>,
    poller: &mut tokio::task::JoinHandle<()>,
    mut workers: Option<crate::sched::BackgroundRunner>,
    second_signal: F,
    grace: std::time::Duration,
    renderer: &Renderer,
) -> tm_types::Result<()>
where
    F: std::future::Future<Output = &'static str>,
{
    let mut http_result: Option<tm_types::Result<()>> = None;
    let mut http_done = false;
    let mut poller_done = false;
    let mut workers_done = workers.is_none();

    let mut forced_by_signal = false;
    let mut timed_out = false;

    {
        let mut workers_fut = std::pin::pin!(async {
            if let Some(runner) = workers.as_mut() {
                let _ = runner.wait_until_stopped().await;
            }
        });
        let grace_timer = tokio::time::sleep(grace);
        tokio::pin!(grace_timer);
        tokio::pin!(second_signal);

        while !(http_done && poller_done && workers_done) {
            tokio::select! {
                biased;
                _ = &mut second_signal => {
                    forced_by_signal = true;
                    break;
                }
                res = &mut *http_handle, if !http_done => {
                    http_done = true;
                    match res {
                        Ok(Ok(())) => http_result = Some(Ok(())),
                        Ok(Err(err)) => http_result = Some(Err(err.into())),
                        Err(err) if err.is_cancelled() => {}
                        Err(err) => {
                            http_result = Some(Err(tm_types::TmError::Io(format!(
                                "HTTP server task panicked: {err}"
                            ))));
                        }
                    }
                }
                _ = &mut *poller, if !poller_done => {
                    poller_done = true;
                }
                _ = &mut workers_fut, if !workers_done => {
                    workers_done = true;
                }
                _ = &mut grace_timer => {
                    timed_out = true;
                    break;
                }
            }
        }
    }

    if forced_by_signal {
        if !renderer.is_quiet() {
            renderer.note("Received second signal; exiting immediately.");
        }
        tokio::join!(
            abort_if_pending(http_handle, http_done),
            abort_if_pending(poller, poller_done),
            abort_workers_if_pending(workers, workers_done),
        );
        return Ok(());
    }

    if timed_out {
        let mut stuck = Vec::new();
        if !http_done {
            stuck.push("HTTP server");
        }
        if !poller_done {
            stuck.push("event poller");
        }
        if !workers_done {
            stuck.push("background workers");
        }
        tracing::warn!(
            remaining = %stuck.join(", "),
            "shutdown grace period elapsed; aborting remaining server tasks"
        );
        if !renderer.is_quiet() {
            renderer.note(&format!(
                "Shutdown grace period elapsed ({}); aborting remaining tasks.",
                stuck.join(", ")
            ));
        }
        tokio::join!(
            abort_if_pending(http_handle, http_done),
            abort_if_pending(poller, poller_done),
            abort_workers_if_pending(workers, workers_done),
        );
        return http_result.unwrap_or(Ok(()));
    }

    http_result.unwrap_or(Ok(()))
}

/// Wait in parallel for the broadcast poller and optional background worker runner to drain
/// within one shared `grace` period, concurrently aborting and briefly settling any remaining
/// task if `grace` elapses.
async fn drain_background_subsystems(
    poller: &mut tokio::task::JoinHandle<()>,
    mut workers: Option<crate::sched::BackgroundRunner>,
    grace: std::time::Duration,
) {
    let mut poller_done = false;
    let mut workers_done = workers.is_none();

    let timed_out = {
        let mut workers_fut = std::pin::pin!(async {
            if let Some(runner) = workers.as_mut() {
                let _ = runner.wait_until_stopped().await;
            }
        });
        tokio::time::timeout(grace, async {
            while !(poller_done && workers_done) {
                tokio::select! {
                    _ = &mut *poller, if !poller_done => {
                        poller_done = true;
                    }
                    _ = &mut workers_fut, if !workers_done => {
                        workers_done = true;
                    }
                }
            }
        })
        .await
        .is_err()
    };

    if timed_out {
        tokio::join!(
            abort_if_pending(poller, poller_done),
            abort_workers_if_pending(workers, workers_done),
        );
    }
}

/// Abort a task if it has not yet finished, waiting briefly so it can drop its owned state
/// handles cleanly before `AppState` is dropped.
async fn abort_if_pending<T>(handle: &mut tokio::task::JoinHandle<T>, done: bool) {
    if !done {
        handle.abort();
        let _ = tokio::time::timeout(ABORT_SETTLE_GRACE, handle).await;
    }
}

/// Abort and briefly settle the background worker runner if it has not yet finished.
async fn abort_workers_if_pending(workers: Option<crate::sched::BackgroundRunner>, done: bool) {
    if done {
        return;
    }
    if let Some(runner) = workers {
        runner.abort_and_settle(ABORT_SETTLE_GRACE).await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_file_rejects_empty_and_short_tokens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t");
        std::fs::write(&path, "\n").expect("write");
        assert!(super::read_token_file(&path).is_err());
        std::fs::write(&path, "short").expect("write");
        assert!(super::read_token_file(&path).is_err());
        std::fs::write(&path, "  0123456789abcdef0123  \n").expect("write");
        assert_eq!(
            super::read_token_file(&path).expect("ok"),
            "0123456789abcdef0123"
        );
    }

    #[tokio::test]
    async fn static_app_is_covered_by_the_origin_guard() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).expect("mkdir");
        std::fs::write(web.join("index.html"), "<html>app</html>").expect("write");
        let config = tm_server::state::ServerConfig {
            project_root: dir.path().to_path_buf(),
            state_dir: dir.path().join("state"),
            bind_addr: "127.0.0.1:0".parse().expect("addr"),
            token: None,
            presence_ttl_seconds: 60,
            broadcast_poll_interval: std::time::Duration::from_millis(10),
            sse_replay_page_size: 10,
            sse_keep_alive: std::time::Duration::from_secs(15),
            workers: false,
        };
        let state = tm_server::state::AppState::open(
            config,
            std::sync::Arc::new(tm_types::FixedClock::epoch()),
            std::sync::Arc::new(tm_types::CounterIds::new()),
        )
        .expect("state");
        let app = super::compose_app(tm_server::routes::router(state.clone()), state, Some(&web));
        let get = |host: &str| {
            Request::builder()
                .uri("/app/")
                .header("host", host)
                .body(Body::empty())
                .expect("request")
        };
        let ok = app
            .clone()
            .oneshot(get("localhost:4477"))
            .await
            .expect("resp");
        assert_eq!(ok.status(), StatusCode::OK);
        let rebound = app.oneshot(get("attacker.example")).await.expect("resp");
        assert_eq!(rebound.status(), StatusCode::FORBIDDEN);
    }

    #[cfg(unix)]
    #[test]
    fn token_file_is_owner_only_and_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("serve.token");
        std::fs::write(&path, "stale").expect("seed");
        super::write_token_file(&path, "fresh-token").expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "fresh-token");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    use super::*;

    #[test]
    fn parse_bind_addr_default() {
        let addr = parse_bind_addr(None).expect("default should parse");
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert_eq!(addr.port(), 0);
    }

    #[test]
    fn parse_bind_addr_custom() {
        let addr = parse_bind_addr(Some("127.0.0.1:4477")).expect("custom should parse");
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert_eq!(addr.port(), 4477);
    }

    #[test]
    fn parse_bind_addr_invalid() {
        let result = parse_bind_addr(Some("not-a-valid-address"));
        assert!(result.is_err());
    }

    fn built(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).expect("create dir");
        std::fs::write(dir.join("index.html"), "<html></html>").expect("write index");
        dir.to_path_buf()
    }

    #[test]
    fn the_web_client_is_found_by_flag_then_env_then_installed_then_the_build_checkout() {
        let root = tempfile::TempDir::new().expect("temp dir");
        let flag = built(&root.path().join("flag"));
        let env = built(&root.path().join("env"));
        let installed = built(&root.path().join("installed"));
        let checkout = built(&root.path().join("checkout"));
        assert_eq!(
            web_client_dir_from(Some(&flag), Some(env.clone()), Some(&installed), &checkout),
            Some(flag),
            "--web-dir wins over everything else"
        );
        assert_eq!(
            web_client_dir_from(None, Some(env.clone()), Some(&installed), &checkout),
            Some(env),
            "TM_WEB_DIR wins over the installed layout and the build checkout"
        );
        assert_eq!(
            web_client_dir_from(None, None, Some(&installed), &checkout),
            Some(installed.clone()),
            "the installed layout wins over the build checkout"
        );
        assert_eq!(
            web_client_dir_from(None, None, None, &checkout),
            Some(checkout.clone()),
            "the build checkout is the last resort"
        );
        let unbuilt = root.path().join("unbuilt");
        std::fs::create_dir_all(&unbuilt).expect("create dir");
        assert_eq!(
            web_client_dir_from(Some(&unbuilt), None, None, &checkout),
            Some(checkout.clone()),
            "a directory without index.html isn't a build"
        );
        assert_eq!(
            web_client_dir_from(None, None, Some(&unbuilt), &checkout),
            Some(checkout),
            "an installed dir without index.html falls through to the build checkout too"
        );
        assert_eq!(web_client_dir_from(None, None, None, &unbuilt), None);
    }

    #[test]
    fn installed_web_dir_is_share_tm_web_next_to_the_exe() {
        assert_eq!(
            installed_web_dir(Path::new("/opt/tm/bin/tm")),
            Some(PathBuf::from("/opt/tm/share/tm/web"))
        );
        assert_eq!(
            installed_web_dir(Path::new("/home/allie/.local/bin/tm")),
            Some(PathBuf::from("/home/allie/.local/share/tm/web"))
        );
        // No grandparent to walk up to: stays None rather than panicking.
        assert_eq!(installed_web_dir(Path::new("tm")), None);
        assert_eq!(installed_web_dir(Path::new("/tm")), None);
    }

    #[tokio::test]
    async fn drain_subsystems_completes_cleanly_within_grace() {
        let mut http = tokio::spawn(async { Ok(()) });
        let mut poller = tokio::spawn(async {});
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let worker_handle = tokio::spawn(async move {
            let _ = rx.wait_for(|&stopped| stopped).await;
        });
        let workers = crate::sched::BackgroundRunner::from_test_parts(tx, worker_handle);
        workers.begin_shutdown();
        let renderer = Renderer::new(false, true, true, false);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            drain_subsystems(
                &mut http,
                &mut poller,
                Some(workers),
                std::future::pending::<&'static str>(),
                std::time::Duration::from_secs(2),
                &renderer,
            ),
        )
        .await
        .expect("clean drain should complete well within 1s");
        assert!(result.is_ok(), "clean drain should succeed: {result:?}");
    }

    #[tokio::test]
    async fn drain_subsystems_aborts_immediately_on_second_signal() {
        let mut http = tokio::spawn(async { std::future::pending::<std::io::Result<()>>().await });
        let mut poller = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let worker_handle = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let workers = crate::sched::BackgroundRunner::from_test_parts(tx, worker_handle);
        let (sig_tx, sig_rx) = tokio::sync::oneshot::channel::<&'static str>();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            let _ = sig_tx.send("SIGTERM");
        });
        let renderer = Renderer::new(false, true, true, false);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            drain_subsystems(
                &mut http,
                &mut poller,
                Some(workers),
                async move { sig_rx.await.unwrap_or("SIGTERM") },
                std::time::Duration::from_secs(5),
                &renderer,
            ),
        )
        .await
        .expect("second signal should abort well before grace deadline");
        assert!(result.is_ok(), "second-signal abort should return Ok");
        assert!(http.is_finished(), "HTTP task should be aborted");
        assert!(poller.is_finished(), "poller task should be aborted");
    }

    #[tokio::test]
    async fn drain_subsystems_aborts_remaining_tasks_when_grace_elapses() {
        let mut http = tokio::spawn(async { std::future::pending::<std::io::Result<()>>().await });
        let mut poller = tokio::spawn(async {});
        let (tx, _rx) = tokio::sync::watch::channel(false);
        let worker_handle = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let workers = crate::sched::BackgroundRunner::from_test_parts(tx, worker_handle);
        let renderer = Renderer::new(false, true, true, false);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            drain_subsystems(
                &mut http,
                &mut poller,
                Some(workers),
                std::future::pending::<&'static str>(),
                std::time::Duration::from_millis(60),
                &renderer,
            ),
        )
        .await
        .expect("grace timeout should stay bounded within 1s");
        assert!(
            result.is_ok(),
            "grace timeout should abort cleanly and return Ok"
        );
        assert!(http.is_finished(), "stuck HTTP task should be aborted");
        assert!(poller.is_finished(), "poller task should have finished");
    }

    #[tokio::test]
    async fn drain_background_subsystems_bounds_poller_and_workers_under_one_grace() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct MarkDropped(Arc<AtomicBool>);
        impl Drop for MarkDropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let poller_dropped = Arc::new(AtomicBool::new(false));
        let worker_dropped = Arc::new(AtomicBool::new(false));

        let poller_guard = MarkDropped(Arc::clone(&poller_dropped));
        let mut poller = tokio::spawn(async move {
            let _guard = poller_guard;
            std::future::pending::<()>().await;
        });

        let (tx, rx) = tokio::sync::watch::channel(false);
        let worker_guard = MarkDropped(Arc::clone(&worker_dropped));
        let worker_handle = tokio::spawn(async move {
            let _guard = worker_guard;
            std::future::pending::<()>().await;
        });
        let workers = crate::sched::BackgroundRunner::from_test_parts(tx, worker_handle);

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            drain_background_subsystems(
                &mut poller,
                Some(workers),
                std::time::Duration::from_millis(60),
            ),
        )
        .await
        .expect("unexpected-HTTP-exit teardown should stay bounded under one grace period");

        assert!(
            *rx.borrow(),
            "background worker runner should receive shutdown signal"
        );
        assert!(poller.is_finished(), "stuck poller task should be aborted");
        assert!(
            poller_dropped.load(Ordering::SeqCst),
            "stuck poller task should settle and drop its state"
        );
        assert!(
            worker_dropped.load(Ordering::SeqCst),
            "stuck worker task should settle and drop its state"
        );
    }

    #[test]
    fn token_file_guard_removes_owned_token_and_preserves_replaced_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("serve.token");

        {
            let _guard = TokenFileGuard::create(path.clone(), "token-owned-123456".to_string())
                .expect("create owned token");
            assert_eq!(
                std::fs::read_to_string(&path).expect("read owned token"),
                "token-owned-123456"
            );
        }
        assert!(
            !path.exists(),
            "dropping TokenFileGuard must remove the token file it still owns"
        );

        {
            let _guard = TokenFileGuard::create(path.clone(), "token-older-123456".to_string())
                .expect("create older token");
            write_token_file(&path, "token-newer-654321").expect("replace token");
        }
        assert!(
            path.exists(),
            "dropping TokenFileGuard must NOT remove a token file overwritten by a newer server"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read newer token"),
            "token-newer-654321"
        );
    }
}
