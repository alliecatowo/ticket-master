//! Offline e2e test: `tm serve`'s HTTP API drives a ticket through creation, transitions and
//! error paths (`p1-e2e-http-api-lifecycle`).
//!
//! Regression coverage for what the `serve-api` probe verified by hand with `curl`: `POST
//! /tickets` creating a ticket, reading it back via `GET /tickets/{id}` and
//! `/tickets/{id}/events`, the `/schema`/`/health`/`/state` endpoints, the `activate` transition,
//! and the JSON `{error, message}` error shape (`p1-http-error-json-format`) for both a 404 and a
//! malformed `POST` body. This binds the real axum router to an ephemeral loopback port and
//! drives it with a real `reqwest` client, rather than calling handlers directly, so it exercises
//! the actual HTTP plumbing (routing, extractors, status codes) end to end. Everything runs
//! against a fresh tempdir project with no network involved: no provider is ever invoked, since
//! this only exercises ticket CRUD/transition endpoints.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use tm_server::state::{AppState, ServerConfig};
use tm_types::{Clock, CounterIds, FixedClock, IdSource};

/// The operator token the test server is configured with (loopback requires one too).
const OPERATOR_TOKEN: &str = "test-operator-token";

/// A `reqwest::Client` that never consults `HTTP_PROXY`/`HTTPS_PROXY`. A sandboxed or CI shell
/// commonly sets one of those, and without this a loopback request can get silently routed
/// through it and fail or hang instead of hitting the server this test just bound.
fn http_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {OPERATOR_TOKEN}").parse().expect("header"),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .no_proxy()
        .build()
        .expect("build a proxy-free reqwest client")
}

/// Bind `tm-server`'s real router to an ephemeral loopback port and spawn it serving in the
/// background, returning the base URL. The `TempDir` is returned alongside it (not dropped) so
/// the project's state directory stays alive for the caller's duration, same as `routes.rs`'s own
/// `test_state` helper.
async fn spawn_server() -> (TempDir, String) {
    let (dir, base, _state) = spawn_server_with_state().await;
    (dir, base)
}

async fn spawn_server_with_state() -> (TempDir, String, AppState) {
    spawn_server_bound("127.0.0.1:0").await
}

/// Like [`spawn_server_with_state`], but the *configured* bind address (the one `requires_auth`
/// looks at) is `configured_bind`; the real listener always stays on loopback.
async fn spawn_server_bound(configured_bind: &str) -> (TempDir, String, AppState) {
    let dir = TempDir::new().expect("tempdir");
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
    let ids: Arc<dyn IdSource> = Arc::new(CounterIds::new());
    let config = ServerConfig {
        project_root: dir.path().to_path_buf(),
        state_dir: dir.path().join(".tm"),
        bind_addr: configured_bind
            .parse::<SocketAddr>()
            .expect("valid bind addr"),
        token: Some(OPERATOR_TOKEN.to_string()),
        presence_ttl_seconds: 60,
        broadcast_poll_interval: Duration::from_millis(10),
        sse_replay_page_size: 100,
        sse_keep_alive: Duration::from_secs(15),
        workers: false,
    };
    let state = AppState::open(config, clock, ids).expect("open app state");
    let router = tm_server::routes::router(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback port");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });

    (dir, format!("http://{addr}"), state)
}

fn create_ticket_body() -> Value {
    json!({
        "kind": "work",
        "objective": "drive the HTTP API end to end",
        "actor": "human:test",
    })
}

#[tokio::test]
async fn ticket_lifecycle_through_the_real_http_api() {
    let (_dir, base) = spawn_server().await;
    let client = http_client();

    // `GET /health`, `/state`, `/schema` all answer 200 against a freshly opened project.
    let health = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health request");
    assert_eq!(health.status(), reqwest::StatusCode::OK);
    let health_body: Value = health.json().await.expect("health json");
    assert_eq!(health_body["status"], "ok");

    let state_resp = client
        .get(format!("{base}/state"))
        .send()
        .await
        .expect("state request");
    assert_eq!(state_resp.status(), reqwest::StatusCode::OK);

    let schema_resp = client
        .get(format!("{base}/schema"))
        .send()
        .await
        .expect("schema request");
    assert_eq!(schema_resp.status(), reqwest::StatusCode::OK);

    // `POST /tickets` creates a ticket and returns it plus the events it produced.
    let create_resp = client
        .post(format!("{base}/tickets"))
        .json(&create_ticket_body())
        .send()
        .await
        .expect("create request");
    assert_eq!(create_resp.status(), reqwest::StatusCode::CREATED);
    let create_body: Value = create_resp.json().await.expect("create json");
    let ticket_id = create_body["ticket"]["id"]
        .as_str()
        .expect("ticket id in create response")
        .to_string();
    assert_eq!(
        create_body["ticket"]["objective"],
        "drive the HTTP API end to end"
    );
    assert!(
        !create_body["events"]
            .as_array()
            .expect("events array")
            .is_empty(),
        "creating a ticket should append at least one event"
    );

    // `GET /tickets/{id}` reads the same ticket back.
    let get_resp = client
        .get(format!("{base}/tickets/{ticket_id}"))
        .send()
        .await
        .expect("get ticket request");
    assert_eq!(get_resp.status(), reqwest::StatusCode::OK);
    let get_body: Value = get_resp.json().await.expect("get ticket json");
    assert_eq!(get_body["id"], ticket_id);
    assert_eq!(get_body["state"], "draft");

    // `GET /tickets/{id}/events` returns the ticket's own history, oldest first.
    let events_resp = client
        .get(format!("{base}/tickets/{ticket_id}/events"))
        .send()
        .await
        .expect("ticket events request");
    assert_eq!(events_resp.status(), reqwest::StatusCode::OK);
    let events_body: Value = events_resp.json().await.expect("ticket events json");
    assert!(
        !events_body["events"]
            .as_array()
            .expect("events array")
            .is_empty(),
        "a freshly created ticket should have at least one history event"
    );

    // `POST /tickets/{id}/transition` drives the draft -> ready `activate` transition.
    let activate_resp = client
        .post(format!("{base}/tickets/{ticket_id}/transition"))
        .json(&json!({"activate": {"actor": "human:test"}}))
        .send()
        .await
        .expect("activate request");
    assert_eq!(activate_resp.status(), reqwest::StatusCode::OK);

    let after_activate = client
        .get(format!("{base}/tickets/{ticket_id}"))
        .send()
        .await
        .expect("get ticket after activate")
        .json::<Value>()
        .await
        .expect("get ticket after activate json");
    assert_eq!(after_activate["state"], "ready");
}

#[tokio::test]
async fn a_malformed_ticket_id_returns_json_400_with_error_and_message() {
    let (_dir, base) = spawn_server().await;
    let client = http_client();

    let resp = client
        .get(format!("{base}/tickets/NOTFOUND"))
        .send()
        .await
        .expect("get malformed ticket id request");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.expect("error body is JSON");
    assert!(
        !body["error"].as_str().unwrap_or_default().is_empty(),
        "error body must carry a non-empty error code: {body}"
    );
    assert!(
        !body["message"].as_str().unwrap_or_default().is_empty(),
        "error body must carry a non-empty message: {body}"
    );
}

#[tokio::test]
async fn get_a_well_formed_but_missing_ticket_id_returns_json_404() {
    let (_dir, base) = spawn_server().await;
    let client = http_client();

    let resp = client
        .get(format!("{base}/tickets/T-999999"))
        .send()
        .await
        .expect("get missing ticket request");
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
    let body: Value = resp.json().await.expect("error body is JSON");
    assert_eq!(body["error"], "not_found");
    assert!(
        !body["message"].as_str().unwrap_or_default().is_empty(),
        "error body must carry a non-empty message: {body}"
    );
}

#[tokio::test]
async fn malformed_create_ticket_body_returns_json_400_naming_every_missing_field() {
    let (_dir, base) = spawn_server().await;
    let client = http_client();

    let resp = client
        .post(format!("{base}/tickets"))
        .json(&json!({}))
        .send()
        .await
        .expect("malformed create request");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.expect("error body is JSON");
    assert!(
        !body["error"].as_str().unwrap_or_default().is_empty(),
        "error body must carry a non-empty error code: {body}"
    );
    let message = body["message"].as_str().unwrap_or_default();
    for field in ["objective", "kind", "actor"] {
        assert!(
            message.contains(field),
            "message should name missing field `{field}` together with the others: {message}"
        );
    }
}

/// `tm serve` on loopback has no bearer token, so it must refuse a request addressed to (or
/// issued by) a foreign host: the DNS-rebinding and cross-site-request cases.
#[tokio::test]
async fn loopback_server_rejects_foreign_host_and_origin() {
    let (_dir, base) = spawn_server().await;
    let client = http_client();

    let ok = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    let rebound = client
        .get(format!("{base}/state"))
        .header("Host", "attacker.example:4477")
        .send()
        .await
        .expect("rebound host");
    assert_eq!(rebound.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = rebound.json().await.expect("error json");
    assert_eq!(body["error"], "forbidden_origin");

    let cross_site = client
        .post(format!("{base}/tickets"))
        .header("Origin", "https://attacker.example")
        .json(&create_ticket_body())
        .send()
        .await
        .expect("cross-site post");
    assert_eq!(cross_site.status(), reqwest::StatusCode::FORBIDDEN);

    let same_origin = client
        .get(format!("{base}/health"))
        .header("Origin", "http://localhost:5173")
        .send()
        .await
        .expect("local dev origin");
    assert_eq!(same_origin.status(), reqwest::StatusCode::OK);
}

/// On a non-loopback bind the origin guard steps aside (a LAN client legitimately sends its own
/// `Host`) and the bearer token is the only gate: the foreign `Host` is not a 403, but a missing
/// or wrong token still is a 401.
#[tokio::test]
async fn non_loopback_bind_skips_origin_guard_but_still_requires_the_token() {
    let (_dir, base, _state) = spawn_server_bound("0.0.0.0:0").await;

    let authed = http_client()
        .get(format!("{base}/state"))
        .header("Host", "tm.lan.example:4477")
        .send()
        .await
        .expect("authed foreign host");
    assert_eq!(authed.status(), reqwest::StatusCode::OK);

    let anon = bare_client()
        .get(format!("{base}/state"))
        .header("Host", "tm.lan.example:4477")
        .send()
        .await
        .expect("anonymous foreign host");
    assert_eq!(anon.status(), reqwest::StatusCode::UNAUTHORIZED);
}

fn bare_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
}

/// Mint an agent token through the API as the operator.
async fn mint_agent(base: &str, name: &str) -> String {
    let resp = http_client()
        .post(format!("{base}/agent-tokens"))
        .json(&json!({"name": name}))
        .send()
        .await
        .expect("mint");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let body: Value = resp.json().await.expect("json");
    body["token"].as_str().expect("token").to_string()
}

#[tokio::test]
async fn loopback_requires_a_bearer_token() {
    let (_dir, base) = spawn_server().await;
    let none = bare_client()
        .get(format!("{base}/state"))
        .send()
        .await
        .expect("req");
    assert_eq!(none.status(), reqwest::StatusCode::UNAUTHORIZED);
    let wrong = bare_client()
        .get(format!("{base}/state"))
        .bearer_auth("nope")
        .send()
        .await
        .expect("req");
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);
    let empty = bare_client()
        .get(format!("{base}/state"))
        .header("authorization", "Bearer ")
        .send()
        .await
        .expect("req");
    assert_eq!(empty.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unconfigured_loopback_server_generates_a_random_operator_token() {
    let dir = TempDir::new().expect("tempdir");
    let mut config = ServerConfig {
        project_root: dir.path().to_path_buf(),
        state_dir: dir.path().join(".tm"),
        bind_addr: "127.0.0.1:0".parse::<SocketAddr>().expect("addr"),
        token: None,
        presence_ttl_seconds: 60,
        broadcast_poll_interval: Duration::from_millis(10),
        sse_replay_page_size: 100,
        sse_keep_alive: Duration::from_secs(15),
        workers: false,
    };
    let a = AppState::open(
        config.clone(),
        Arc::new(FixedClock::epoch()),
        Arc::new(CounterIds::new()),
    )
    .expect("open");
    config.state_dir = dir.path().join(".tm2");
    let b = AppState::open(
        config,
        Arc::new(FixedClock::epoch()),
        Arc::new(CounterIds::new()),
    )
    .expect("open");
    let (ta, tb) = (
        a.credentials.operator_token(),
        b.credentials.operator_token(),
    );
    assert!(
        ta.len() >= 32 && ta != tb,
        "tokens must be long and unpredictable"
    );
}

#[tokio::test]
async fn body_cannot_claim_a_different_actor() {
    let (_dir, base) = spawn_server().await;
    let client = http_client();
    let resp = client
        .post(format!("{base}/tickets"))
        .json(&json!({"kind": "work", "objective": "x", "actor": "human:allie"}))
        .send()
        .await
        .expect("create");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let body: Value = resp.json().await.expect("json");
    let id = body["ticket"]["id"].as_str().expect("id").to_string();
    let events: Value = client
        .get(format!("{base}/tickets/{id}/events"))
        .send()
        .await
        .expect("events")
        .json()
        .await
        .expect("json");
    let text = events.to_string();
    assert!(
        text.contains("human:operator"),
        "actor bound to the credential: {text}"
    );
    assert!(
        !text.contains("human:allie"),
        "body claim must be ignored: {text}"
    );
}

#[tokio::test]
async fn agent_token_cannot_impersonate_a_human_or_decide_approvals() {
    let (_dir, base) = spawn_server().await;
    let agent = mint_agent(&base, "bot").await;
    let agent_client = || bare_client();

    // Agent decides an approval claiming to be a human: refused before the lookup.
    let decide = agent_client()
        .post(format!("{base}/approvals/AP-x/decide"))
        .bearer_auth(&agent)
        .json(&json!({"decision": {"approve": {}}, "decided_by": "human:allie"}))
        .send()
        .await
        .expect("decide");
    assert_eq!(decide.status(), reqwest::StatusCode::FORBIDDEN);

    // Agent cannot mint further tokens.
    let mint = agent_client()
        .post(format!("{base}/agent-tokens"))
        .bearer_auth(&agent)
        .json(&json!({"name": "sub"}))
        .send()
        .await
        .expect("mint");
    assert_eq!(mint.status(), reqwest::StatusCode::FORBIDDEN);

    // Agent creates a ticket "as" a human with a huge authority grant: actor is the agent and
    // the authority is clamped to the worker default.
    let resp = agent_client()
        .post(format!("{base}/tickets"))
        .bearer_auth(&agent)
        .json(&json!({
            "kind": "work", "objective": "x", "actor": "human:allie",
            "authority": tm_types::Authority::root(),
        }))
        .send()
        .await
        .expect("create");
    let status = resp.status();
    let text = resp.text().await.expect("text");
    assert_eq!(status, reqwest::StatusCode::CREATED, "{text}");
    let body: Value = serde_json::from_str(&text).expect("json");
    let id = body["ticket"]["id"].as_str().expect("id").to_string();
    let worker =
        serde_json::to_value(tm_types::Authority::root().intersect(&tm_types::Authority::worker()))
            .expect("authority json");
    assert_eq!(body["ticket"]["authority"], worker);
    let events = http_client()
        .get(format!("{base}/tickets/{id}/events"))
        .send()
        .await
        .expect("events")
        .text()
        .await
        .expect("text");
    assert!(
        events.contains("agent:api/bot") && !events.contains("human:allie"),
        "{events}"
    );

    // Accept (human-only) with a human claim in the body is still the agent, so it is refused.
    let accept = agent_client()
        .post(format!("{base}/tickets/{id}/transition"))
        .bearer_auth(&agent)
        .json(&json!({"accept": {"actor": "human:allie"}}))
        .send()
        .await
        .expect("accept");
    assert!(
        accept.status().is_client_error(),
        "an agent must not accept work, got {}",
        accept.status()
    );
}

#[tokio::test]
async fn wiki_escapes_html_sets_csp_and_refuses_symlinks() {
    let (dir, base) = spawn_server().await;
    let wiki = dir.path().join("docs/wiki");
    std::fs::create_dir_all(&wiki).expect("mkdir");
    std::fs::write(
        wiki.join("x.md"),
        "# hi\n\n<script>fetch('/approvals')</script>\n\n<img src=x onerror=alert(1)>\n",
    )
    .expect("write");
    // A file whose *name* is an XSS payload.
    std::fs::write(wiki.join("\"><img src=x onerror=alert(1)>.md"), "# n").expect("write");
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET-CONTENT").expect("write");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, wiki.join("link.md")).expect("symlink");
        std::os::unix::fs::symlink(&wiki, wiki.join("loop")).expect("dir symlink");
    }
    let client = http_client();

    let page = client
        .get(format!("{base}/wiki/x"))
        .send()
        .await
        .expect("page");
    assert_eq!(page.status(), reqwest::StatusCode::OK);
    let csp = page
        .headers()
        .get("content-security-policy")
        .expect("csp header")
        .to_str()
        .expect("ascii")
        .to_string();
    assert!(csp.contains("default-src 'none'"), "{csp}");
    assert_eq!(page.headers()["x-content-type-options"], "nosniff");
    let html = page.text().await.expect("text");
    assert!(!html.contains("<script"), "{html}");
    assert!(!html.contains("<img"), "{html}");

    let index = client
        .get(format!("{base}/wiki"))
        .send()
        .await
        .expect("index");
    assert_eq!(index.status(), reqwest::StatusCode::OK);
    let index = index.text().await.expect("text");
    assert!(!index.contains("<img"), "{index}");
    assert!(
        !index.contains("link"),
        "symlinked page must not be listed: {index}"
    );

    #[cfg(unix)]
    {
        let leaked = client
            .get(format!("{base}/wiki/link"))
            .send()
            .await
            .expect("link");
        assert_eq!(leaked.status(), reqwest::StatusCode::NOT_FOUND);
        assert!(!leaked.text().await.expect("text").contains("TOP-SECRET"));
    }
}

fn http_client_with_token(token: &str) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {token}").parse().expect("header"),
    );
    reqwest::Client::builder()
        .default_headers(headers)
        .no_proxy()
        .build()
        .expect("build a proxy-free reqwest client")
}

fn closed_form_expected_counts(head: u64, final_head: u64) -> (u64, u64, u64, u64, u64) {
    assert!(head <= final_head, "unexpected head {head} > {final_head}");
    let q = head / 5;
    let r = head % 5;
    assert_ne!(
        r, 1,
        "head {head} must never land between create_ticket's two events in one transaction"
    );
    let (exp_tickets, exp_artifacts, exp_evidence) = match r {
        0 => (q, q, q),
        2 => (q + 1, q, q),
        3 => (q + 1, q + 1, q),
        4 => (q + 1, q + 1, q + 1),
        _ => unreachable!("r == 1 checked above"),
    };
    (q, r, exp_tickets, exp_artifacts, exp_evidence)
}

fn assert_closed_form_state(body: &Value, final_head: u64) -> u64 {
    let head = body["head"].as_u64().expect("state.head is u64");
    let (q, r, exp_tickets, exp_artifacts, exp_evidence) =
        closed_form_expected_counts(head, final_head);

    let tickets = body["tickets"].as_array().expect("state.tickets array");
    let artifacts = body["artifacts"].as_array().expect("state.artifacts array");
    let evidence = body["evidence"].as_array().expect("state.evidence array");

    assert_eq!(
        tickets.len() as u64,
        exp_tickets,
        "torn tickets.len() at head {head}"
    );
    assert_eq!(
        artifacts.len() as u64,
        exp_artifacts,
        "torn artifacts.len() at head {head}"
    );
    assert_eq!(
        evidence.len() as u64,
        exp_evidence,
        "torn evidence.len() at head {head}"
    );
    assert!(
        body["leases"].as_array().expect("leases array").is_empty(),
        "unexpected leases at head {head}"
    );
    assert!(
        body["decisions"]
            .as_array()
            .expect("decisions array")
            .is_empty(),
        "unexpected decisions at head {head}"
    );
    assert!(
        body["milestones"]
            .as_array()
            .expect("milestones array")
            .is_empty(),
        "unexpected milestones at head {head}"
    );
    assert!(
        body["budgets"]
            .as_array()
            .expect("budgets array")
            .is_empty(),
        "unexpected budgets at head {head}"
    );

    let mut ticket_map = std::collections::HashMap::with_capacity(tickets.len());
    for t in tickets {
        let id = t["id"].as_str().expect("ticket id");
        assert!(
            ticket_map.insert(id, t).is_none(),
            "duplicate ticket {id} at head {head}"
        );
    }

    let mut artifact_ids = std::collections::HashSet::with_capacity(artifacts.len());
    for a in artifacts {
        let id = a["id"].as_str().expect("artifact id");
        assert!(
            artifact_ids.insert(id),
            "duplicate artifact {id} at head {head}"
        );
    }

    for j in 1..=q {
        let tid = format!("T-{j}");
        let ticket = ticket_map
            .get(tid.as_str())
            .unwrap_or_else(|| panic!("missing completed ticket {tid} at head {head}"));
        assert_eq!(
            ticket["priority"].as_i64(),
            Some((10 * j) as i64),
            "priority mismatch for {tid} at head {head}"
        );
    }
    if r >= 2 {
        let k = q + 1;
        let tid = format!("T-{k}");
        let ticket = ticket_map
            .get(tid.as_str())
            .unwrap_or_else(|| panic!("missing in-progress ticket {tid} at head {head}"));
        assert_eq!(
            ticket["priority"].as_i64(),
            Some(k as i64),
            "priority mismatch for in-progress {tid} at head {head}"
        );
    }

    let mut evidence_by_ticket: std::collections::HashMap<&str, Vec<&str>> =
        std::collections::HashMap::new();
    for ev in evidence {
        let tid = ev["ticket"].as_str().expect("evidence.ticket");
        let aid = ev["artifact"].as_str().expect("evidence.artifact");
        let summary = ev["summary"].as_str().expect("evidence.summary");
        assert!(
            ticket_map.contains_key(tid),
            "dangling evidence ticket {tid} at head {head}"
        );
        assert!(
            artifact_ids.contains(aid),
            "dangling evidence artifact {aid} at head {head}"
        );
        evidence_by_ticket.entry(tid).or_default().push(summary);
    }

    for j in 1..=exp_evidence {
        let tid = format!("T-{j}");
        let expected_summary = format!("ev-{j}");
        let summaries = evidence_by_ticket
            .get(tid.as_str())
            .unwrap_or_else(|| panic!("missing evidence for {tid} at head {head}"));
        assert!(
            summaries.contains(&expected_summary.as_str()),
            "missing summary {expected_summary} for {tid} at head {head}: {summaries:?}"
        );
    }
    if r == 2 || r == 3 {
        let k = q + 1;
        let tid = format!("T-{k}");
        assert!(
            !evidence_by_ticket.contains_key(tid.as_str()),
            "unexpected premature evidence for {tid} at head {head}"
        );
    }

    head
}

fn assert_closed_form_metrics(body: &Value, final_head: u64) -> u64 {
    let head = body["event_head"]
        .as_u64()
        .expect("metrics.event_head is u64");
    let (_q, _r, exp_tickets, exp_artifacts, _exp_evidence) =
        closed_form_expected_counts(head, final_head);

    assert_eq!(
        body["ticket_count"].as_u64(),
        Some(exp_tickets),
        "torn metrics.ticket_count at head {head}"
    );
    assert_eq!(
        body["artifact_count"].as_u64(),
        Some(exp_artifacts),
        "torn metrics.artifact_count at head {head}"
    );
    assert_eq!(body["lease_count"].as_u64(), Some(0));
    assert_eq!(body["decision_count"].as_u64(), Some(0));
    assert_eq!(body["milestone_count"].as_u64(), Some(0));

    let by_state = body["tickets_by_state"]
        .as_object()
        .expect("metrics.tickets_by_state object");
    if exp_tickets == 0 {
        assert!(
            by_state.is_empty(),
            "expected empty tickets_by_state at head {head}, got {by_state:?}"
        );
    } else {
        assert_eq!(
            by_state.len(),
            1,
            "expected only draft tickets at head {head}, got {by_state:?}"
        );
        assert_eq!(
            by_state.get("draft").and_then(Value::as_u64),
            Some(exp_tickets),
            "torn draft count at head {head}: {by_state:?}"
        );
    }

    head
}

async fn consume_sse_until_eof(
    mut resp: reqwest::Response,
    expected_start: u64,
    target_final_seq: u64,
    reached_final: tokio::sync::oneshot::Sender<()>,
) -> Vec<u64> {
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut cur_id: Option<String> = None;
    let mut cur_event: Option<String> = None;
    let mut cur_data: Vec<String> = Vec::new();
    let mut expected_next = expected_start;
    let mut seqs = Vec::new();
    let mut reached_final = Some(reached_final);

    while let Some(chunk) = resp.chunk().await.expect("read SSE chunk") {
        raw_buf.extend_from_slice(&chunk);
        while let Some(newline_pos) = raw_buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = raw_buf.drain(..=newline_pos).collect();
            line_bytes.pop(); // trailing '\n'
            if line_bytes.last() == Some(&b'\r') {
                line_bytes.pop();
            }
            let line = String::from_utf8(line_bytes).expect("SSE line is UTF-8");
            if line.is_empty() {
                if !cur_data.is_empty() {
                    let id_str = cur_id.take().expect("SSE event missing id");
                    let id: u64 = id_str.parse().expect("SSE id is u64");
                    let event_name = cur_event.take().expect("SSE event missing event type");
                    let payload_str = cur_data.join("\n");
                    cur_data.clear();
                    let data: Value = serde_json::from_str(&payload_str).expect("SSE data is JSON");
                    assert_eq!(
                        data["seq"].as_u64(),
                        Some(id),
                        "SSE data.seq must match frame id: {data}"
                    );
                    assert_eq!(
                        data["kind"].as_str(),
                        Some(event_name.as_str()),
                        "SSE data.kind must match frame event: {data}"
                    );
                    assert_eq!(
                        id, expected_next,
                        "SSE stream gap/duplicate: expected seq {expected_next}, got {id}"
                    );
                    expected_next += 1;
                    seqs.push(id);
                    if id == target_final_seq {
                        if let Some(tx) = reached_final.take() {
                            let _ = tx.send(());
                        }
                    }
                } else {
                    cur_id = None;
                    cur_event = None;
                }
            } else if line.starts_with(':') {
                // Keep-alive comment line.
            } else if let Some((field, rest)) = line.split_once(':') {
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                match field {
                    "id" => cur_id = Some(value.to_string()),
                    "event" => cur_event = Some(value.to_string()),
                    "data" => cur_data.push(value.to_string()),
                    _ => {}
                }
            }
        }
    }

    assert!(
        cur_data.is_empty(),
        "unexpected unterminated SSE frame at EOF: {cur_data:?}"
    );
    seqs
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writer_never_tears_state_or_metrics_and_streams_gap_free_sse() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tm_core::{
        ArtifactKind, EvidenceKind, ExecutorRequirements, RetryPolicy, TicketKind,
        VerificationPolicy,
    };
    use tm_types::{ArtifactId, Authority, Budget, ParticipantId, Role, TicketId, Tolerance};

    const ROUNDS: u64 = 40;
    const FINAL_HEAD: u64 = ROUNDS * 5;
    const BARRIER_ROUND: u64 = 10;
    const BARRIER_HEAD: u64 = BARRIER_ROUND * 5;
    const SSE2_FROM: u64 = 25;
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    let dir = TempDir::new().expect("tempdir");
    let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
    let ids: Arc<dyn IdSource> = Arc::new(CounterIds::new());
    let config = ServerConfig {
        project_root: dir.path().to_path_buf(),
        state_dir: dir.path().join(".tm"),
        bind_addr: "127.0.0.1:0"
            .parse::<SocketAddr>()
            .expect("valid bind addr"),
        token: Some(TOKEN.to_string()),
        presence_ttl_seconds: 60,
        broadcast_poll_interval: Duration::from_millis(5),
        sse_replay_page_size: 4,
        sse_keep_alive: Duration::from_secs(15),
        workers: false,
    };
    let state = Arc::new(AppState::open(config, clock, ids).expect("open app state"));
    let poller_handle = state.spawn_broadcast_poller();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral loopback port");
    let addr = listener.local_addr().expect("local addr");
    let base = format!("http://{addr}");
    let mut server_shutdown_rx = state.subscribe_shutdown();
    let router = tm_server::routes::router((*state).clone());
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = server_shutdown_rx.wait_for(|&stopped| stopped).await;
            })
            .await
            .expect("serve");
    });

    let client = http_client_with_token(TOKEN);

    // Open SSE #1 from seq 0 and wait for 200 OK headers before unblocking the writer.
    let sse1_resp = client
        .get(format!("{base}/events?from=0"))
        .send()
        .await
        .expect("connect SSE #1");
    assert_eq!(sse1_resp.status(), reqwest::StatusCode::OK);
    let (sse1_reached_tx, sse1_reached_rx) = tokio::sync::oneshot::channel::<()>();
    let sse1_handle = tokio::spawn(consume_sse_until_eof(
        sse1_resp,
        1,
        FINAL_HEAD,
        sse1_reached_tx,
    ));

    let writer_done = Arc::new(AtomicBool::new(false));
    let (start_tx, start_rx) = tokio::sync::oneshot::channel::<()>();
    let (r10_reached_tx, r10_reached_rx) = tokio::sync::oneshot::channel::<()>();
    let (r10_resume_tx, r10_resume_rx) = tokio::sync::oneshot::channel::<()>();

    let writer_store = Arc::clone(&state.store);
    let writer_done_flag = Arc::clone(&writer_done);
    let writer_handle = tokio::task::spawn_blocking(move || {
        start_rx.blocking_recv().expect("start writer signal");
        let actor = ParticipantId::system();
        let executor = ExecutorRequirements {
            role: Role::CoderFast,
            human_required: false,
            min_capability: Tolerance::Any,
        };
        let retry = RetryPolicy {
            max_attempts: 3,
            base_delay_seconds: 1,
            backoff_multiplier: 2.0,
            max_delay_seconds: 60,
        };
        let mut r10_reached_tx = Some(r10_reached_tx);
        let mut r10_resume_rx = Some(r10_resume_rx);

        for k in 1..=ROUNDS {
            let create_events = writer_store
                .create_ticket(
                    TicketKind::Work,
                    format!("round-{k}"),
                    None,
                    None,
                    Authority::root(),
                    vec![],
                    executor.clone(),
                    vec![],
                    vec![],
                    VerificationPolicy::None,
                    Budget::unlimited(),
                    retry,
                    k as i32,
                    actor.clone(),
                )
                .expect("create_ticket");
            assert_eq!(create_events.len(), 2);
            assert_eq!(create_events[0].seq, 5 * (k - 1) + 1);
            assert_eq!(create_events[1].seq, 5 * (k - 1) + 2);
            let tid = TicketId::new(create_events[0].subject.as_str()).expect("ticket id");
            assert_eq!(tid.as_str(), format!("T-{k}"));

            let art_events = writer_store
                .store_artifact(
                    ArtifactKind::Report,
                    "text/plain".into(),
                    format!("artifact-{k}").into_bytes(),
                    json!({ "round": k }),
                    Some(tid.clone()),
                    actor.clone(),
                )
                .expect("store_artifact");
            assert_eq!(art_events.len(), 1);
            assert_eq!(art_events[0].seq, 5 * (k - 1) + 3);
            let art_id = ArtifactId::new(art_events[0].subject.as_str()).expect("artifact id");

            let ev_events = writer_store
                .attach_evidence(
                    &tid,
                    EvidenceKind::Review,
                    &art_id,
                    format!("ev-{k}"),
                    actor.clone(),
                )
                .expect("attach_evidence");
            assert_eq!(ev_events.len(), 1);
            assert_eq!(ev_events[0].seq, 5 * (k - 1) + 4);

            let upd_events = writer_store
                .update_ticket(&tid, json!({ "priority": (10 * k) as i32 }), actor.clone())
                .expect("update_ticket");
            assert_eq!(upd_events.len(), 1);
            assert_eq!(upd_events[0].seq, 5 * k);

            if k == BARRIER_ROUND {
                r10_reached_tx
                    .take()
                    .expect("r10_reached_tx")
                    .send(())
                    .expect("notify round 10 reached");
                r10_resume_rx
                    .take()
                    .expect("r10_resume_rx")
                    .blocking_recv()
                    .expect("wait for round 10 resume");
            }
        }

        writer_done_flag.store(true, Ordering::Release);
    });

    // Spawn concurrent HTTP reader tasks hammering GET /state and GET /metrics while the writer runs.
    let state_reads = Arc::new(AtomicUsize::new(0));
    let intermediate_state_reads = Arc::new(AtomicUsize::new(0));
    let metrics_reads = Arc::new(AtomicUsize::new(0));
    let intermediate_metrics_reads = Arc::new(AtomicUsize::new(0));

    let mut reader_handles = Vec::new();
    for _ in 0..2 {
        let reader_client = client.clone();
        let reader_base = base.clone();
        let done = Arc::clone(&writer_done);
        let reads = Arc::clone(&state_reads);
        let intermediate = Arc::clone(&intermediate_state_reads);
        reader_handles.push(tokio::spawn(async move {
            while !done.load(Ordering::Acquire) {
                let resp = reader_client
                    .get(format!("{reader_base}/state"))
                    .send()
                    .await
                    .expect("concurrent GET /state");
                assert_eq!(resp.status(), reqwest::StatusCode::OK);
                let body: Value = resp.json().await.expect("GET /state JSON");
                let head = assert_closed_form_state(&body, FINAL_HEAD);
                reads.fetch_add(1, Ordering::Relaxed);
                if head > 0 && head < FINAL_HEAD {
                    intermediate.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }
    for _ in 0..2 {
        let reader_client = client.clone();
        let reader_base = base.clone();
        let done = Arc::clone(&writer_done);
        let reads = Arc::clone(&metrics_reads);
        let intermediate = Arc::clone(&intermediate_metrics_reads);
        reader_handles.push(tokio::spawn(async move {
            while !done.load(Ordering::Acquire) {
                let resp = reader_client
                    .get(format!("{reader_base}/metrics"))
                    .send()
                    .await
                    .expect("concurrent GET /metrics");
                assert_eq!(resp.status(), reqwest::StatusCode::OK);
                let body: Value = resp.json().await.expect("GET /metrics JSON");
                let head = assert_closed_form_metrics(&body, FINAL_HEAD);
                reads.fetch_add(1, Ordering::Relaxed);
                if head > 0 && head < FINAL_HEAD {
                    intermediate.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    // Unblock the synthetic writer and pause briefly at round 10 (seq = 50).
    start_tx.send(()).expect("send writer start");
    tokio::time::timeout(Duration::from_secs(10), r10_reached_rx)
        .await
        .expect("timed out waiting for writer round 10")
        .expect("round 10 channel closed");

    // Verify mid-flight GET /state at exact seq == 50.
    let mid_resp = client
        .get(format!("{base}/state"))
        .send()
        .await
        .expect("mid-flight GET /state");
    assert_eq!(mid_resp.status(), reqwest::StatusCode::OK);
    let mid_body: Value = mid_resp.json().await.expect("mid-flight state JSON");
    assert_eq!(
        assert_closed_form_state(&mid_body, FINAL_HEAD),
        BARRIER_HEAD
    );

    // Open SSE #2 from seq 25 while head is 50 (forces multi-page backlog replay 26..=50+
    // concurrently with live writes 51..=200 once the writer resumes).
    let sse2_resp = client
        .get(format!("{base}/events?from={SSE2_FROM}"))
        .send()
        .await
        .expect("connect SSE #2");
    assert_eq!(sse2_resp.status(), reqwest::StatusCode::OK);
    let (sse2_reached_tx, sse2_reached_rx) = tokio::sync::oneshot::channel::<()>();
    let sse2_handle = tokio::spawn(consume_sse_until_eof(
        sse2_resp,
        SSE2_FROM + 1,
        FINAL_HEAD,
        sse2_reached_tx,
    ));

    // Release writer for rounds 11..=40.
    r10_resume_tx
        .send(())
        .expect("resume writer after round 10");

    tokio::time::timeout(Duration::from_secs(30), writer_handle)
        .await
        .expect("writer timed out")
        .expect("writer panicked");

    for handle in reader_handles {
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("reader timed out")
            .expect("reader panicked");
    }

    let observed_state_reads = state_reads.load(Ordering::Relaxed);
    let observed_intermediate_state = intermediate_state_reads.load(Ordering::Relaxed);
    let observed_metrics_reads = metrics_reads.load(Ordering::Relaxed);
    let observed_intermediate_metrics = intermediate_metrics_reads.load(Ordering::Relaxed);
    println!(
        "concurrent_writer_metrics: state_reads={observed_state_reads} \
         intermediate_state_reads={observed_intermediate_state} \
         metrics_reads={observed_metrics_reads} \
         intermediate_metrics_reads={observed_intermediate_metrics}"
    );
    assert!(
        observed_state_reads >= 20,
        "expected >= 20 concurrent /state reads, observed {observed_state_reads}"
    );
    assert!(
        observed_metrics_reads >= 10,
        "expected >= 10 concurrent /metrics reads, observed {observed_metrics_reads}"
    );
    assert!(
        observed_intermediate_state > 0,
        "expected intermediate /state snapshots (0 < head < {FINAL_HEAD}), observed 0"
    );

    // Final post-writer GET /state and GET /metrics must match exact FINAL_HEAD == 200.
    let final_state_resp = client
        .get(format!("{base}/state"))
        .send()
        .await
        .expect("final GET /state");
    assert_eq!(final_state_resp.status(), reqwest::StatusCode::OK);
    let final_state_body: Value = final_state_resp.json().await.expect("final state JSON");
    assert_eq!(
        assert_closed_form_state(&final_state_body, FINAL_HEAD),
        FINAL_HEAD
    );

    let final_metrics_resp = client
        .get(format!("{base}/metrics"))
        .send()
        .await
        .expect("final GET /metrics");
    assert_eq!(final_metrics_resp.status(), reqwest::StatusCode::OK);
    let final_metrics_body: Value = final_metrics_resp.json().await.expect("final metrics JSON");
    assert_eq!(
        assert_closed_form_metrics(&final_metrics_body, FINAL_HEAD),
        FINAL_HEAD
    );

    // Wait for both SSE streams to observe event 200, then trigger graceful shutdown.
    tokio::time::timeout(Duration::from_secs(10), sse1_reached_rx)
        .await
        .expect("SSE #1 timed out waiting for final seq")
        .expect("SSE #1 channel closed");
    tokio::time::timeout(Duration::from_secs(10), sse2_reached_rx)
        .await
        .expect("SSE #2 timed out waiting for final seq")
        .expect("SSE #2 channel closed");

    state.signal_shutdown();

    let sse1_seqs = tokio::time::timeout(Duration::from_secs(2), sse1_handle)
        .await
        .expect("SSE #1 should close promptly on shutdown")
        .expect("SSE #1 task panicked");
    assert_eq!(sse1_seqs, (1..=FINAL_HEAD).collect::<Vec<u64>>());

    let sse2_seqs = tokio::time::timeout(Duration::from_secs(2), sse2_handle)
        .await
        .expect("SSE #2 should close promptly on shutdown")
        .expect("SSE #2 task panicked");
    assert_eq!(
        sse2_seqs,
        ((SSE2_FROM + 1)..=FINAL_HEAD).collect::<Vec<u64>>()
    );

    // Drop pooled reqwest connections so axum graceful shutdown finishes promptly.
    drop(client);

    tokio::time::timeout(Duration::from_secs(2), poller_handle)
        .await
        .expect("broadcast poller should exit promptly on shutdown")
        .expect("poller panicked");
    tokio::time::timeout(Duration::from_secs(2), server_handle)
        .await
        .expect("server should exit promptly on graceful shutdown")
        .expect("server panicked");
}
