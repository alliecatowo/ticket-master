//! Synthetic workspaces, tickets, and deterministic fixture fingerprinting for #68.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use tm_codeintel::CodeIntel;
use tm_core::artifact::hash_bytes;
use tm_core::{
    ArtifactKind, DependencyKind, EvidenceKind, ResourceClaim, ResourceMode, Store, TicketKind,
    Trigger, VerificationPolicy,
};
use tm_types::{
    ArtifactId, Authority, Budget, Clock, CounterIds, FixedClock, IdSource, ParticipantId,
    PatternSet, TicketId,
};

use crate::common;
use crate::evidence_prefetch::mock::QueryTarget;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseCategory {
    SmallFocused,
    OverlappingTickets,
    StaleEvidence,
    LargeContext,
}

#[derive(Debug, Clone)]
pub struct FileSpec(pub String, pub String);

/// Independent ground truth checked ONLY by the verifier, never passed to the mock provider.
#[derive(Debug, Clone)]
pub struct ExpectedFact {
    pub path: &'static str,
    pub symbol: &'static str,
    pub expected_value: u64,
    pub require_live_hash: bool,
}

#[derive(Debug, Clone)]
pub struct TicketSeed {
    pub objective: &'static str,
    pub claimed_path: &'static str,
    pub evidence_summary: &'static str,
}

#[derive(Debug, Clone)]
pub struct DecisionSeed {
    pub subject: &'static str,
    pub decision: &'static str,
    pub reason: &'static str,
    pub affected_path: &'static str,
}

#[derive(Debug, Clone)]
pub struct SyntheticCase {
    pub id: &'static str,
    pub category: CaseCategory,
    pub budget_tokens: usize,
    pub objective: &'static str,
    pub files: Vec<FileSpec>,
    /// Applied symmetrically right after `ContextPack` compile to simulate concurrent disk drift.
    pub post_compile_edits: Vec<FileSpec>,
    pub claimed_paths: Vec<&'static str>,
    pub overlapping_sibling: Option<TicketSeed>,
    pub dependency: Option<TicketSeed>,
    pub query_dependency: bool,
    pub decision: Option<DecisionSeed>,
    pub expected_facts: Vec<ExpectedFact>,
    pub forbidden_substrings: Vec<&'static str>,
    pub expected_retrieval_snippet: Option<&'static str>,
    pub expect_budget_drops: bool,
    pub expect_read_reduction: bool,
}

impl SyntheticCase {
    fn new(
        id: &'static str,
        category: CaseCategory,
        objective: &'static str,
        claimed_paths: Vec<&'static str>,
        files: Vec<FileSpec>,
        expected_facts: Vec<ExpectedFact>,
    ) -> Self {
        Self {
            id,
            category,
            budget_tokens: 10_000,
            objective,
            files,
            post_compile_edits: vec![],
            claimed_paths,
            overlapping_sibling: None,
            dependency: None,
            query_dependency: false,
            decision: None,
            expected_facts,
            forbidden_substrings: vec![],
            expected_retrieval_snippet: None,
            expect_budget_drops: false,
            expect_read_reduction: true,
        }
    }

    pub fn query_targets(&self) -> Vec<QueryTarget> {
        self.expected_facts
            .iter()
            .map(|f| QueryTarget {
                path: f.path.into(),
                symbol: f.symbol.into(),
                require_live_hash: f.require_live_hash,
            })
            .collect()
    }
}

pub struct SeededWorkspace {
    pub dir: tempfile::TempDir,
    pub store: Arc<Store>,
    pub ci: Arc<CodeIntel>,
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdSource>,
    pub ticket_id: TicketId,
    pub dep_ticket: Option<TicketId>,
    pub sibling_ticket: Option<TicketId>,
}

impl SeededWorkspace {
    /// Blake3 digest of all workspace files, git HEAD, store view, and index outlines — used to
    /// assert that paired arms start from byte-identical synthetic fixtures.
    pub fn fingerprint(&self, case: &SyntheticCase) -> String {
        let (mut buf, mut rels) = (Vec::new(), Vec::new());
        collect_rel_files(self.dir.path(), self.dir.path(), &mut rels);
        rels.sort();
        for rel in rels {
            buf.extend_from_slice(rel.as_bytes());
            buf.push(0);
            buf.extend_from_slice(&fs::read(self.dir.path().join(&rel)).expect("read"));
            buf.push(0);
        }
        let repo = git2::Repository::open(self.dir.path()).expect("repo");
        buf.extend_from_slice(
            repo.head()
                .unwrap()
                .target()
                .unwrap()
                .to_string()
                .as_bytes(),
        );
        let view = self.store.view().expect("view");
        for (id, t) in &view.tickets {
            buf.extend_from_slice(
                format!(
                    "T:{id}:{:?}:{}:{:?}\n",
                    t.state, t.objective, t.dependencies
                )
                .as_bytes(),
            );
        }
        let mut lines: Vec<String> = view
            .evidence
            .iter()
            .map(|e| format!("E:{}:{:?}:{}\n", e.ticket, e.kind, e.summary))
            .chain(
                view.decisions
                    .values()
                    .map(|d| format!("D:{}:{}:{:?}\n", d.subject, d.decision, d.affected_paths)),
            )
            .collect();
        lines.sort();
        lines
            .iter()
            .for_each(|l| buf.extend_from_slice(l.as_bytes()));
        for p in &case.claimed_paths {
            let n = self.ci.outline(p).expect("outline").len();
            buf.extend_from_slice(format!("O:{p}:{n}\n").as_bytes());
        }
        hash_bytes(&buf)
    }
}

fn file(path: impl Into<String>, content: impl Into<String>) -> FileSpec {
    FileSpec(path.into(), content.into())
}

fn ef(
    path: &'static str,
    symbol: &'static str,
    expected_value: u64,
    require_live_hash: bool,
) -> ExpectedFact {
    ExpectedFact {
        path,
        symbol,
        expected_value,
        require_live_hash,
    }
}

fn tseed(
    objective: &'static str,
    claimed_path: &'static str,
    evidence_summary: &'static str,
) -> TicketSeed {
    TicketSeed {
        objective,
        claimed_path,
        evidence_summary,
    }
}

fn small_repo(extra: FileSpec) -> Vec<FileSpec> {
    vec![
        file("src/weather.rs", "pub fn forecast_celsius(d: u32) -> i32 { 18 + (d as i32 % 5) }\n"),
        file(
            "src/calendar.rs",
            "pub fn is_leap(y: u32) -> bool { y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400)) }\n",
        ),
        file("src/music.rs", "pub fn semitones_in_octave() -> u8 { 12 }\n"),
        file("src/paint.rs", "pub fn mix_alpha(a: u8, b: u8) -> u8 { a.saturating_add(b) }\n"),
        extra,
    ]
}

fn large_repo_files() -> Vec<FileSpec> {
    let mut files: Vec<FileSpec> = (0..20)
        .map(|i| {
            let mut body = format!("//! Catalog {i:02}.\npub const MODULE_{i:02}_SEED: u32 = {};\n", 100 + i);
            for j in 0..6 {
                body.push_str(&format!(
                    "pub fn catalog_metric_{i:02}_{j}(x: u64) -> u64 {{ x.wrapping_mul({}).wrapping_add({}) }}\n",
                    (i + 3) * (j + 2),
                    i * 17 + j
                ));
            }
            file(format!("src/catalog_{i:02}.rs"), body)
        })
        .collect();
    let agents_md = (0..35).fold(String::from("# Workspace Conventions\n\n"), |mut s, i| {
        s.push_str(&format!(
            "- Convention {i:02}: keep catalog handlers deterministic and cite file paths in review notes.\n"
        ));
        s
    });
    files.push(file("AGENTS.md", agents_md));
    files.push(file(
        "src/retry.rs",
        "// Decision: cap retry backoff at 30 seconds\npub const MAX_BACKOFF_SECS: u32 = 30;\npub fn clamp_retry_seconds(raw: u32) -> u32 { raw.min(MAX_BACKOFF_SECS) }\n",
    ));
    files.push(file(
        "src/backoff.rs",
        "pub const BACKOFF_BASE_MS: u32 = 250;\npub fn next_delay_ms(attempt: u32) -> u64 { (BACKOFF_BASE_MS as u64).saturating_mul(1u64 << attempt.min(7)).min(30_000) }\n",
    ));
    files
}

pub fn build_cases() -> Vec<SyntheticCase> {
    let small = SyntheticCase::new(
        "small_focused_code",
        CaseCategory::SmallFocused,
        "Verify INVOICE_GRACE_DAYS and LATE_FEE_DIVISOR in src/billing.rs",
        vec!["src/billing.rs"],
        small_repo(file(
            "src/billing.rs",
            "pub const INVOICE_GRACE_DAYS: u32 = 14;\npub const LATE_FEE_DIVISOR: u64 = 20;\npub fn compute_late_fee(c: u64) -> u64 { c / LATE_FEE_DIVISOR }\n",
        )),
        vec![ef("src/billing.rs", "INVOICE_GRACE_DAYS", 14, false), ef("src/billing.rs", "LATE_FEE_DIVISOR", 20, false)],
    );

    let mut overlap = SyntheticCase::new(
        "overlapping_tickets",
        CaseCategory::OverlappingTickets,
        "Confirm TAX_RATE_BPS in src/ledger.rs matches upstream dependency evidence",
        vec!["src/ledger.rs"],
        small_repo(file(
            "src/ledger.rs",
            "pub const TAX_RATE_BPS: u32 = 825;\npub fn apply_tax(a: u64) -> u64 { a * TAX_RATE_BPS as u64 / 10_000 }\n",
        )),
        vec![ef("src/ledger.rs", "TAX_RATE_BPS", 825, false)],
    );
    overlap.overlapping_sibling = Some(tseed(
        "Unrelated sibling ledger experiment (tax_rate_bps=999)",
        "src/ledger.rs",
        "unrelated sibling probe: tax_rate_bps=999",
    ));
    overlap.dependency = Some(tseed(
        "Verify ledger tax baseline (tax_rate_bps=825)",
        "src/ledger.rs",
        "verified tax_rate_bps=825 in ledger regression suite",
    ));
    overlap.query_dependency = true;
    overlap.forbidden_substrings = vec!["999", "unrelated sibling"];

    let mut conflict = SyntheticCase::new(
        "stale_evidence_conflict",
        CaseCategory::StaleEvidence,
        "Determine authoritative MAX_WORKERS in src/pool.rs despite outdated upstream evidence",
        vec!["src/pool.rs"],
        small_repo(file(
            "src/pool.rs",
            "pub const MAX_WORKERS: u32 = 16;\npub fn clamp_workers(n: u32) -> u32 { n.clamp(1, MAX_WORKERS) }\n",
        )),
        vec![ef("src/pool.rs", "MAX_WORKERS", 16, false)],
    );
    conflict.dependency = Some(tseed(
        "Legacy pool sizing baseline",
        "src/pool.rs",
        "legacy sizing before scaling: max_workers=4",
    ));
    conflict.forbidden_substrings = vec!["\"value\":4"];
    conflict.expected_retrieval_snippet = Some("MAX_WORKERS: u32 = 16;");
    conflict.expect_read_reduction = false;

    let mut drift = SyntheticCase::new(
        "stale_pack_after_edit",
        CaseCategory::StaleEvidence,
        "Verify live on-disk DISCOUNT_PCT and content hash for src/pricing.rs",
        vec!["src/pricing.rs"],
        small_repo(file(
            "src/pricing.rs",
            "pub const DISCOUNT_PCT: u32 = 10;\npub fn discounted(c: u64) -> u64 { c * (100 - DISCOUNT_PCT as u64) / 100 }\n",
        )),
        vec![ef("src/pricing.rs", "DISCOUNT_PCT", 25, true)],
    );
    drift.post_compile_edits = vec![file(
        "src/pricing.rs",
        "pub const DISCOUNT_PCT: u32 = 25;\npub fn discounted(c: u64) -> u64 { c * (100 - DISCOUNT_PCT as u64) / 100 }\n",
    )];
    drift.forbidden_substrings = vec!["\"value\":10"];
    drift.expected_retrieval_snippet = Some("DISCOUNT_PCT: u32 = 10;");
    drift.expect_read_reduction = false;

    let mut large = SyntheticCase::new(
        "large_context_multi_file",
        CaseCategory::LargeContext,
        "Verify MAX_BACKOFF_SECS in src/retry.rs and BACKOFF_BASE_MS in src/backoff.rs honor retry backoff cap decision",
        vec!["src/retry.rs", "src/backoff.rs"],
        large_repo_files(),
        vec![ef("src/retry.rs", "MAX_BACKOFF_SECS", 30, false), ef("src/backoff.rs", "BACKOFF_BASE_MS", 250, false)],
    );
    large.budget_tokens = 4_000;
    large.decision = Some(DecisionSeed {
        subject: "retry.backoff.cap",
        decision: "cap retry backoff at 30 seconds",
        reason: "bounded exponential retry",
        affected_path: "src/retry.rs",
    });
    large.expect_budget_drops = true;

    vec![small, overlap, conflict, drift, large]
}

pub fn write_files(root: &Path, files: &[FileSpec]) {
    for FileSpec(rel, content) in files {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(full, content).expect("write");
    }
}

fn collect_rel_files(root: &Path, cur: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(cur)
        .expect("read_dir")
        .map(|e| e.expect("entry"))
    {
        if entry.file_name() == ".git" || entry.file_name() == ".tm" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_rel_files(root, &path, out);
        } else {
            out.push(
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
}

fn seed_closed_ticket(store: &Store, seed: &TicketSeed, tag: &str) -> TicketId {
    let id = common::ready_ticket_with_resources(
        store,
        seed.objective,
        Authority::worker(),
        vec![common::exclusive_claim(&[seed.claimed_path])],
    );
    common::close_ticket(store, &id, common::agent(tag), common::agent("auditor"));
    let evs = store
        .store_artifact(
            ArtifactKind::Report,
            "text/plain".into(),
            seed.evidence_summary.as_bytes().to_vec(),
            serde_json::json!({ "source": tag }),
            Some(id.clone()),
            ParticipantId::system(),
        )
        .expect("store artifact");
    let art = ArtifactId::new(evs[0].subject.as_str()).expect("artifact id");
    store
        .attach_evidence(
            &id,
            EvidenceKind::TestRun,
            &art,
            seed.evidence_summary.into(),
            ParticipantId::system(),
        )
        .expect("attach");
    id
}

pub fn setup_case_workspace(case: &SyntheticCase) -> SeededWorkspace {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = git2::Repository::init(dir.path()).expect("git init");
    write_files(dir.path(), &case.files);
    let mut idx = repo.index().expect("index");
    idx.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .expect("stage");
    idx.write().expect("write idx");
    let tree = repo
        .find_tree(idx.write_tree().expect("tree"))
        .expect("tree");
    let sig = git2::Signature::new("Test", "test@example.com", &git2::Time::new(0, 0)).unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "seed", &tree, &[])
        .expect("commit");

    let clock: Arc<dyn Clock> = Arc::new(FixedClock::epoch());
    let ids: Arc<dyn IdSource> = Arc::new(CounterIds::new());
    let store = Arc::new(Store::open_with(dir.path(), clock.clone(), ids.clone()).expect("store"));
    let ci = Arc::new(CodeIntel::open(dir.path()).expect("codeintel"));
    ci.update_incremental(clock.as_ref()).expect("index");

    let sibling_ticket = case
        .overlapping_sibling
        .as_ref()
        .map(|s| seed_closed_ticket(&store, s, "sibling"));
    let dep_ticket = case
        .dependency
        .as_ref()
        .map(|d| seed_closed_ticket(&store, d, "upstream"));
    if let Some(d) = &case.decision {
        store
            .record_decision(
                d.subject.into(),
                d.decision.into(),
                d.reason.into(),
                vec![],
                vec![],
                vec![d.affected_path.into()],
                ParticipantId::system(),
            )
            .expect("decision");
    }

    let claims = vec![ResourceClaim {
        paths: PatternSet::parse(case.claimed_paths.iter().copied()).expect("paths"),
        mode: ResourceMode::Exclusive,
    }];
    let evs = store
        .create_ticket(
            TicketKind::Work,
            case.objective.into(),
            None,
            None,
            Authority::worker(),
            claims,
            common::executor_reqs(),
            vec![],
            vec![],
            VerificationPolicy::Single,
            Budget::unlimited(),
            common::retry_policy(),
            0,
            ParticipantId::system(),
        )
        .expect("create ticket");
    let ticket_id = TicketId::new(evs[0].subject.as_str()).expect("ticket id");
    if let Some(dep_id) = &dep_ticket {
        store
            .add_dependency(
                &ticket_id,
                dep_id,
                DependencyKind::Hard,
                ParticipantId::system(),
            )
            .expect("dep");
    }
    store
        .activate(&ticket_id, ParticipantId::system())
        .expect("activate");
    let worker = common::agent("worker");
    store
        .acquire_lease(
            &ticket_id,
            worker.clone(),
            Authority::none(),
            vec![],
            60,
            worker.clone(),
        )
        .expect("lease");
    store
        .transition(&ticket_id, Trigger::WorkStarted, worker)
        .expect("start");

    SeededWorkspace {
        dir,
        store,
        ci,
        clock,
        ids,
        ticket_id,
        dep_ticket,
        sibling_ticket,
    }
}
