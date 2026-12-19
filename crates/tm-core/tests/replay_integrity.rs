//! Replay-derived paths (#66): `rebuild` keeps what no event carries, and `rebuild`,
//! `view_as_of` and `fork_ticket` refuse a log whose hash chain does not verify.

use tm_core::artifact::ArtifactKind;
use tm_core::Store;
use tm_types::{ParticipantId, TicketId, TmError};

fn actor() -> ParticipantId {
    ParticipantId::system()
}

fn store_one_artifact(store: &Store) {
    store
        .store_artifact(
            ArtifactKind::Transcript,
            "text/plain".into(),
            b"a recorded transcript".to_vec(),
            serde_json::json!({ "source": "test" }),
            None,
            actor(),
        )
        .expect("store artifact");
}

#[test]
fn rebuild_keeps_artifact_metadata_and_sidecar_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).expect("open");
    store_one_artifact(&store);
    store
        .register_workflow_def("ci".into(), "hash-1".into(), "name = \"ci\"".into())
        .expect("register workflow");
    let ticket = TicketId::new("T-1").expect("id");
    store
        .link_mirror(&ticket, "linear".into(), actor())
        .expect("link");
    store
        .set_mirror_content_hash(&ticket, "linear", "content-hash")
        .expect("content hash");
    store
        .promote_epoch("candidate".into(), actor())
        .expect("promote");
    store
        .set_harness_epoch_benchmark(1, "{\"score\":1}")
        .expect("benchmark");

    let artifacts = store.view().expect("view").artifacts;
    let workflows = store.workflow_defs(None).expect("workflows");
    let mirrors = store.mirror_links().expect("mirrors");
    let epochs = store.harness_epochs().expect("epochs");
    assert!(mirrors[0].content_hash.is_some() && epochs[0].benchmark_json.is_some());

    store.rebuild().expect("rebuild");

    assert_eq!(store.view().expect("view").artifacts, artifacts);
    assert_eq!(store.workflow_defs(None).expect("workflows"), workflows);
    assert_eq!(store.mirror_links().expect("mirrors"), mirrors);
    assert_eq!(store.harness_epochs().expect("epochs"), epochs);
}

#[test]
fn a_tampered_log_is_neither_rebuilt_replayed_nor_forked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path()).expect("open");
    store_one_artifact(&store);
    store
        .transaction(|tx| {
            tx.raw()
                .execute_batch(
                    "DROP TRIGGER events_no_update;
                     UPDATE events SET actor = 'human:mallory' WHERE seq = 1;",
                )
                .map_err(|e| TmError::storage(e.to_string()))
        })
        .expect("tamper");
    let artifacts = store.view().expect("view").artifacts;

    let ticket = TicketId::new("T-1").expect("id");
    for error in [
        store.rebuild().expect_err("rebuild"),
        store.view_as_of(1).map(|_| ()).expect_err("view_as_of"),
        store
            .fork_ticket(&ticket, 1, actor())
            .map(|_| ())
            .expect_err("fork"),
    ] {
        assert!(matches!(error, TmError::Invariant(_)), "{error}");
        assert!(error.to_string().contains("seq 1"), "{error}");
    }
    assert_eq!(store.view().expect("view").artifacts, artifacts);
}
