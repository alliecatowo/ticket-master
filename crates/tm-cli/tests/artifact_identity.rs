//! Separate CLI subprocesses must never silently replace each other's evidence artifacts.

use std::path::Path;

use assert_cmd::assert::Assert;
use tm_core::{artifact::hash_bytes, Store, Trigger};
use tm_types::{ParticipantId, TicketId};

fn tm(root: &Path, home: &Path, args: &[&str]) -> Assert {
    let mut command = assert_cmd::cargo_bin_cmd!("tm");
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .env("HOME", home)
        .env("TM_HOME", home)
        .env("USER", "artifact-fixture")
        .env("TM_EMBEDDER", "hash")
        .env("TM_NOTIFY", "0")
        .current_dir(root)
        .arg("--project")
        .arg(root)
        .args(args)
        .assert()
}

#[test]
fn independent_cli_submissions_preserve_each_artifact() {
    let project = tempfile::tempdir().expect("project");
    let home = tempfile::tempdir().expect("home");
    let root = project.path();
    let home = home.path();
    tm(root, home, &["init", "--fresh", "--no-index"]).success();
    let store = Store::open(root).expect("open fixture store");
    let actor = ParticipantId::system();
    let submit = |summary: &str, filename: &str, bytes: &[u8]| {
        let result = tm(root, home, &["--json", "ticket", "new", summary]).success();
        let id: TicketId = serde_json::from_slice(&result.get_output().stdout).expect("ticket ID");
        tm(root, home, &["ticket", "activate", id.as_str()]).success();
        let authority = store.view().expect("view").tickets[&id].authority.clone();
        store
            .acquire_lease(&id, actor.clone(), authority, vec![], 60, actor.clone())
            .expect("lease fixture ticket");
        store
            .transition(&id, Trigger::WorkStarted, actor.clone())
            .expect("start fixture ticket");
        std::fs::write(root.join(filename), bytes).expect("write evidence file");
        tm(
            root,
            home,
            &[
                "ticket",
                "submit",
                id.as_str(),
                "--summary",
                summary,
                "--evidence",
                filename,
            ],
        )
        .success();
        id
    };

    let first_bytes = b"the first independent report";
    let second_bytes = b"the second independent report";
    let first = submit("first submission", "first.txt", first_bytes);
    let second = submit("second submission", "second.txt", second_bytes);
    let view = store.view().expect("view after both CLI processes");
    let first_link = view
        .evidence
        .iter()
        .find(|item| item.ticket == first)
        .expect("first ticket evidence");
    let second_link = view
        .evidence
        .iter()
        .find(|item| item.ticket == second)
        .expect("second ticket evidence");
    assert_ne!(first_link.artifact, second_link.artifact);
    assert_eq!(
        view.artifacts[&first_link.artifact].hash,
        hash_bytes(first_bytes)
    );
    assert_eq!(
        view.artifacts[&second_link.artifact].hash,
        hash_bytes(second_bytes)
    );
}
