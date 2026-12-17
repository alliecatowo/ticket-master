//! Exercise the review path recommended by `tm run` using the real CLI and an offline provider.

use std::path::Path;

use assert_cmd::assert::Assert;
use serde_json::Value;

fn tm(root: &Path, home: &Path, args: &[&str]) -> Assert {
    let mut command = assert_cmd::cargo_bin_cmd!("tm");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .env("HOME", home)
        .env("TM_HOME", home)
        .env("USER", "review-fixture")
        .env("TM_EMBEDDER", "hash")
        .env("TM_NOTIFY", "0")
        .env("TM_TEST_MOCK_PROVIDER", "1")
        .current_dir(root)
        .arg("--project")
        .arg(root)
        .args(args)
        .assert()
}

fn show(root: &Path, home: &Path, ticket: &str) -> Value {
    let result = tm(root, home, &["--json", "ticket", "show", ticket]).success();
    serde_json::from_slice(&result.get_output().stdout).expect("ticket details JSON")
}

#[test]
fn ticket_show_exposes_submission_and_evidence_for_human_review() {
    let project = tempfile::tempdir().expect("project");
    let home = tempfile::tempdir().expect("home");
    let root = project.path();
    let home = home.path();

    tm(root, home, &["init", "--fresh", "--no-index"]).success();
    let created = tm(root, home, &["--json", "ticket", "new", "Review fixture"]).success();
    let ticket: String =
        serde_json::from_slice(&created.get_output().stdout).expect("created ticket ID");

    let draft = show(root, home, &ticket);
    assert_eq!(draft["submission"], Value::Null);
    assert_eq!(draft["evidence"], serde_json::json!([]));

    tm(root, home, &["ticket", "activate", &ticket]).success();
    tm(root, home, &["run", &ticket]).success();
    let submitted = show(root, home, &ticket);
    assert_eq!(submitted["state"], "submitted");
    let summary = submitted["submission"]
        .as_str()
        .expect("submission summary");
    assert!(summary.contains("mock provider: scripted reply"));
    let evidence = submitted["evidence"]
        .as_array()
        .expect("evidence list")
        .iter()
        .find(|item| item["kind"] == "diff")
        .expect("evidence from the completed run");
    let artifact = evidence["artifact"].as_str().expect("evidence artifact ID");
    assert_eq!(evidence["ticket"], ticket);
    assert!(evidence["summary"].as_str().unwrap().contains(summary));
    assert!(submitted["usage"].is_object());

    let output = tm(root, home, &["ticket", "show", &ticket]).success();
    let detail = std::str::from_utf8(&output.get_output().stdout).expect("ticket details");
    assert!(detail.contains(summary), "{detail}");
    assert!(detail.contains(artifact), "{detail}");

    tm(root, home, &["ticket", "reject", &ticket, "--reason", " "]).failure();
    assert_eq!(show(root, home, &ticket)["state"], "submitted");
    tm(
        root,
        home,
        &[
            "ticket",
            "reject",
            &ticket,
            "--reason",
            "Add empty fixture coverage",
        ],
    )
    .success();
    let rejected = show(root, home, &ticket);
    assert_eq!(rejected["state"], "ready");
    assert_eq!(rejected["submission"], submitted["submission"]);
    assert_eq!(rejected["evidence"], submitted["evidence"]);

    tm(root, home, &["run", &ticket]).success();
    let resubmitted = show(root, home, &ticket);
    tm(root, home, &["ticket", "accept", &ticket]).success();
    let accepted = show(root, home, &ticket);
    assert_eq!(accepted["state"], "closed");
    assert_eq!(accepted["submission"], resubmitted["submission"]);
    assert_eq!(accepted["evidence"], resubmitted["evidence"]);
}

#[test]
fn resubmission_keeps_current_evidence_separate_from_the_previous_attempt() {
    use tm_core::artifact::{hash_bytes, INLINE_LIMIT_BYTES};
    use tm_core::{ArtifactKind, ArtifactStorage, EvidenceKind, Store, Trigger};
    use tm_types::{ArtifactId, ParticipantId, TicketId};

    let project = tempfile::tempdir().expect("project");
    let home = tempfile::tempdir().expect("home");
    let root = project.path();
    let home = home.path();
    tm(root, home, &["init", "--fresh", "--no-index"]).success();
    let created = tm(root, home, &["--json", "ticket", "new", "Two attempts"]).success();
    let ticket: TicketId =
        serde_json::from_slice(&created.get_output().stdout).expect("created ticket ID");
    let id = ticket.as_str();
    tm(root, home, &["ticket", "activate", id]).success();
    let store = Store::open(root).expect("open fixture store");
    let actor = ParticipantId::system();
    let submit = |summary: &str, filename: &str, bytes: &[u8]| {
        let authority = store.view().expect("view").tickets[&ticket]
            .authority
            .clone();
        store
            .acquire_lease(&ticket, actor.clone(), authority, vec![], 60, actor.clone())
            .expect("lease fixture ticket");
        store
            .transition(&ticket, Trigger::WorkStarted, actor.clone())
            .expect("start fixture attempt");
        std::fs::write(root.join(filename), bytes).expect("write submission evidence");
        tm(
            root,
            home,
            &[
                "ticket",
                "submit",
                id,
                "--summary",
                summary,
                "--evidence",
                filename,
            ],
        )
        .success();
    };

    let first_bytes = vec![b'a'; INLINE_LIMIT_BYTES + 1];
    let revised_bytes = vec![b'b'; INLINE_LIMIT_BYTES + 1];
    submit("first submission only", "first-report.txt", &first_bytes);
    let first = show(root, home, id);
    let first_artifact = first["submission_evidence"][0]["artifact"]
        .as_str()
        .expect("first artifact");
    tm(
        root,
        home,
        &["ticket", "reject", id, "--reason", "Revise the work"],
    )
    .success();
    assert_eq!(
        show(root, home, id)["submission_evidence"],
        first["submission_evidence"]
    );

    let check_events = store
        .store_artifact(
            ArtifactKind::Report,
            "text/plain".into(),
            b"an independent review artifact".to_vec(),
            serde_json::json!({}),
            Some(ticket.clone()),
            actor.clone(),
        )
        .expect("pre-store separate report");
    let check = &check_events[0]
        .payload
        .as_artifact_created()
        .expect("artifact creation")
        .artifact;

    submit("revised submission", "revised-report.txt", &revised_bytes);
    store
        .attach_evidence(
            &ticket,
            EvidenceKind::Review,
            check,
            "submission evidence".into(),
            ParticipantId::new("human:review-fixture").expect("CLI submitter identity"),
        )
        .expect("attach matching report immediately after the submission");

    let second = show(root, home, id);
    assert_eq!(second["submission"], "revised submission");
    assert_eq!(second["evidence"].as_array().unwrap().len(), 3);
    let current = second["submission_evidence"]
        .as_array()
        .expect("current evidence");
    assert_eq!(current.len(), 1);
    let revised_artifact = current
        .iter()
        .find(|item| item["kind"] == "review")
        .and_then(|item| item["artifact"].as_str())
        .expect("revised artifact");
    assert_ne!(first_artifact, revised_artifact);
    let persisted = Store::open(root).expect("reopen after the independent CLI processes");
    let view = persisted
        .view()
        .expect("view with both submission artifacts");
    for (id, bytes) in [
        (first_artifact, first_bytes),
        (revised_artifact, revised_bytes),
    ] {
        let artifact = &view.artifacts[&ArtifactId::new(id).expect("artifact ID")];
        assert_eq!(artifact.hash, hash_bytes(&bytes));
        let ArtifactStorage::OnDisk(path) = &artifact.storage else {
            panic!("large CLI report must spill");
        };
        assert_eq!(std::fs::read(path).expect("read persisted report"), bytes);
    }

    assert!(current
        .iter()
        .all(|item| item["artifact"] != check.as_str()));
    assert!(current
        .iter()
        .all(|item| item["artifact"] != first_artifact));

    let output = tm(root, home, &["ticket", "show", id]).success();
    let detail = std::str::from_utf8(&output.get_output().stdout).expect("ticket details");
    let (latest, other) = detail
        .split_once("Other ticket evidence")
        .expect("separate evidence");
    assert!(latest.contains("revised submission") && latest.contains(revised_artifact));
    assert!(!latest.contains(check.as_str()) && !latest.contains(first_artifact));
    assert!(!detail.contains("first submission only"));
    assert!(other.contains(first_artifact) && !other.contains(revised_artifact));
    assert!(other.contains(check.as_str()));

    tm(root, home, &["ticket", "accept", id]).success();
    let accepted = show(root, home, id);
    assert_eq!(accepted["state"], "closed");
    assert_eq!(
        accepted["submission_evidence"],
        second["submission_evidence"]
    );
}
