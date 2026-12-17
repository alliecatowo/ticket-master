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
