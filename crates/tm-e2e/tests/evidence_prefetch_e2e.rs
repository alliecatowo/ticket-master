//! Paired offline evidence prefetch vs no-prefetch baseline benchmark & regression (#68).
//!
//! Compares two arms on byte-identical synthetic workspaces (attested via blake3 fixture
//! fingerprints) over 4 counterbalanced (`ABBA`) rounds with an arm-agnostic, non-overfit
//! [`QueryBasedMockProvider`] (zero expected values, 0ms latency):
//! - **Baseline**: minimal `ContextPack` (`Objective` + `Budget` only).
//! - **Prefetch**: full `tm_context::compile` pack (`Objective`, `Budget`, `Decisions`,
//!   `Dependencies`, `Retrieval`, `Wiki`, `SymbolOutlines`, `GitHistory`, `Conventions`).
//!
//! Covers small focused tasks, overlapping tickets, stale upstream evidence conflicts, stale
//! compiled packs after concurrent edits, and larger multi-file contexts under budget pressure.
//! Reports wins and regressions (including `tm_context::compile` wall-time cost and stale-case
//! overhead) with local token estimates. Configuration, results and limits: `bench/README.md`.

mod common;
mod evidence_prefetch;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use evidence_prefetch::fixtures::{
    build_cases, setup_case_workspace, write_files, CaseCategory, SeededWorkspace, SyntheticCase,
};
use evidence_prefetch::mock::{
    EvidenceReport, NullCmd, QueryBasedMockProvider, QueryTarget, SubmittedFact,
};
use serde::Serialize;
use tm_agent::{
    worker_fragments, AgentLoop, AgentOutcome, AgentTask, PromptEnvironment, ToolRegistry,
};
use tm_codeintel::SignalWeights;
use tm_context::{
    compile, estimate_tokens_prose, sections, ContextPack, RawSection, Section, SectionKind,
    TokenBudget,
};
use tm_core::artifact::hash_bytes;
use tm_core::{ArtifactStorage, Ticket, TicketState};
use tm_events::EventKind;
use tm_provider::{Fabric, ModelId, RoleTable};
use tm_types::{Authority, Budget, Id, IdKind, Role, SessionId};

const ROUNDS: usize = 4;
const ROUND_ORDERS: [(Arm, Arm); ROUNDS] = [
    (Arm::Baseline, Arm::Prefetch),
    (Arm::Prefetch, Arm::Baseline),
    (Arm::Prefetch, Arm::Baseline),
    (Arm::Baseline, Arm::Prefetch),
];
const ROLE_TABLE_TOML: &str =
    "[coder_fast]\ncandidates = [{ provider = \"mock\", model = \"m1\", max_concurrency = 1 }]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    Baseline,
    Prefetch,
}
impl Arm {
    fn as_str(self) -> &'static str {
        if self == Arm::Baseline {
            "baseline"
        } else {
            "prefetch"
        }
    }
}

fn compile_baseline_pack(ticket: &Ticket, roles: &RoleTable) -> ContextPack {
    let to_sec = |raw: RawSection| Section {
        kind: raw.kind,
        title: raw.title,
        bytes: raw.body.len(),
        tokens: estimate_tokens_prose(&raw.body),
        body: raw.body,
        provenance: raw.provenance,
    };
    let sections = vec![
        to_sec(sections::build_objective(ticket)),
        to_sec(sections::build_budget(ticket, roles)),
    ];
    let provenance = sections.iter().flat_map(|s| s.provenance.clone()).collect();
    ContextPack {
        bytes: sections.iter().map(|s| s.bytes).sum(),
        tokens: sections.iter().map(|s| s.tokens).sum(),
        sections,
        provenance,
        dropped: Vec::new(),
    }
}

fn is_read_tool(name: &str) -> bool {
    matches!(name, "fs.read" | "fs.read_range" | "ticket.get")
        || name.starts_with("search.")
        || name.starts_with("symbol.")
}

fn verify_evidence_payload(case: &SyntheticCase, root: &Path, bytes: &[u8]) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("non-utf8: {e}"))?;
    for bad in &case.forbidden_substrings {
        if text.contains(bad) {
            return Err(format!("contains forbidden/stale substring {bad:?}"));
        }
    }
    let report: EvidenceReport =
        serde_json::from_slice(bytes).map_err(|e| format!("malformed json: {e}"))?;
    if report.case_id != case.id {
        return Err(format!("case_id mismatch: {:?}", report.case_id));
    }
    if report.facts.len() != case.expected_facts.len() {
        return Err(format!(
            "facts count {} != {}",
            report.facts.len(),
            case.expected_facts.len()
        ));
    }
    for exp in &case.expected_facts {
        let got = report
            .facts
            .iter()
            .find(|f| f.path == exp.path && f.symbol == exp.symbol)
            .ok_or_else(|| format!("missing fact {}::{}", exp.path, exp.symbol))?;
        if got.value != exp.expected_value {
            return Err(format!(
                "stale/wrong value for {}::{}: got {}, expected {}",
                exp.path, exp.symbol, got.value, exp.expected_value
            ));
        }
        if exp.require_live_hash {
            let expected_hash =
                hash_bytes(&fs::read(root.join(exp.path)).map_err(|e| e.to_string())?);
            if got.live_hash.as_deref() != Some(expected_hash.as_str()) {
                return Err(format!(
                    "live_hash mismatch: got {:?}, expected {expected_hash}",
                    got.live_hash
                ));
            }
        }
    }
    if case.query_dependency {
        let obj = case.dependency.as_ref().expect("dep").objective;
        if !report
            .dependency_summary
            .as_deref()
            .is_some_and(|s| s.contains(obj))
        {
            return Err(format!("dependency_summary missing {obj:?}"));
        }
    }
    if let Some(dec) = &case.decision {
        if !report
            .decision_summary
            .as_deref()
            .is_some_and(|s| s.contains(dec.decision))
        {
            return Err(format!("decision_summary missing {:?}", dec.decision));
        }
    }
    Ok(())
}

fn verify_prefetch_pack(case: &SyntheticCase, ws: &SeededWorkspace, pack: &ContextPack) {
    let sec_body = |kind| {
        &pack
            .sections
            .iter()
            .find(|s| s.kind == kind)
            .unwrap_or_else(|| panic!("{}: missing {kind:?}", case.id))
            .body
    };
    assert!(
        pack.bytes <= case.budget_tokens * 4,
        "{}: pack exceeded budget",
        case.id
    );
    if case.expect_budget_drops {
        assert!(
            !pack.dropped.is_empty(),
            "{}: expected budget trimming drops",
            case.id
        );
    }
    if let Some(needle) = case.expected_retrieval_snippet {
        assert!(
            sec_body(SectionKind::Retrieval).contains(needle),
            "{}: Retrieval missing {needle:?}",
            case.id
        );
    }
    if let Some(dep) = &case.dependency {
        let body = sec_body(SectionKind::Dependencies);
        assert!(
            body.contains(dep.evidence_summary),
            "{}: missing dep evidence",
            case.id
        );
        if let Some(sib) = &ws.sibling_ticket {
            assert!(
                !body.contains(sib.as_str()),
                "{}: sibling {sib} leaked into Dependencies",
                case.id
            );
        }
        for bad in &case.forbidden_substrings {
            assert!(
                !body.contains(bad),
                "{}: forbidden {bad:?} leaked into Dependencies",
                case.id
            );
        }
    }
    if let Some(dec) = &case.decision {
        assert!(
            sec_body(SectionKind::Decisions).contains(dec.decision),
            "{}: missing active decision",
            case.id
        );
    }
}

#[derive(Debug, Clone)]
struct ArmRun {
    reads: u32,
    provider_calls: u32,
    pack_bytes: usize,
    total_context_bytes: u64,
    total_estimated_tokens_prose: u64,
    dropped_sections: usize,
    compile_us: u128,
    run_us: u128,
    total_us: u128,
    evidence_correct: bool,
}

async fn execute_arm(
    case: &SyntheticCase,
    ws: &SeededWorkspace,
    arm: Arm,
    override_targets: Option<Vec<QueryTarget>>,
    assert_evidence: bool,
) -> (ArmRun, Result<(), String>) {
    let roles = RoleTable::parse(ROLE_TABLE_TOML).expect("roles");
    let view = ws.store.view().expect("view");
    let ticket = &view.tickets[&ws.ticket_id];

    let t0 = Instant::now();
    let pack = match arm {
        Arm::Baseline => compile_baseline_pack(ticket, &roles),
        Arm::Prefetch => compile(
            ticket,
            &view,
            &ws.ci,
            TokenBudget::even(case.budget_tokens),
            SignalWeights::default(),
            &[],
            &roles,
        )
        .expect("compile"),
    };
    let compile_us = t0.elapsed().as_micros();
    if arm == Arm::Prefetch && assert_evidence {
        verify_prefetch_pack(case, ws, &pack);
    }
    if !case.post_compile_edits.is_empty() {
        write_files(ws.dir.path(), &case.post_compile_edits);
    }

    let provider = Arc::new(QueryBasedMockProvider {
        model: ModelId::new("mock", "m1"),
        clock: ws.clock.clone(),
        case_id: case.id,
        targets: override_targets.unwrap_or_else(|| case.query_targets()),
        dep_ticket: case
            .query_dependency
            .then(|| ws.dep_ticket.clone())
            .flatten(),
        decision_subject: case.decision.as_ref().map(|d| d.subject),
        request_bytes: Mutex::new(Vec::new()),
    });
    let fabric = Arc::new(Fabric::new(roles, ws.clock.clone()));
    fabric.register_provider(provider.clone());
    let tools = ToolRegistry::standard(
        ws.ci.clone(),
        ws.store.clone(),
        Arc::new(NullCmd),
        Arc::new(NullCmd),
    );
    let session = SessionId::new(ws.ids.next(IdKind::Session).as_str()).expect("session");
    let mut agent = AgentLoop::new(
        fabric,
        tools,
        Authority::worker(),
        Budget::unlimited(),
        ws.clock.clone(),
        ws.ids.clone(),
        Role::CoderFast,
        common::agent("worker"),
        ws.store.clone(),
    )
    .with_root(ws.dir.path().to_path_buf())
    .with_prompt_fragments(worker_fragments(&PromptEnvironment {
        root: ".".into(),
        // Constant, so request byte counts do not depend on the host OS.
        platform: "linux".into(),
        date: "2024-01-01".into(),
        scope: "repo".into(),
        attached_ticket: Some(ws.ticket_id.to_string()),
    }));

    let task = AgentTask {
        ticket: Some(ws.ticket_id.clone()),
        context_pack: pack.clone(),
        authority: Authority::worker(),
        budget: Budget::unlimited(),
        harness_epoch: 0,
        session,
        conversation: None,
    };
    let t1 = Instant::now();
    let outcome = agent.run(task).await.expect("agent run");
    let run_us = t1.elapsed().as_micros();

    let AgentOutcome::Submitted { evidence, steps } = &outcome else {
        panic!(
            "{} ({}) expected Submitted, got {outcome:?}",
            case.id,
            arm.as_str()
        );
    };
    let post_view = ws.store.view().expect("post view");
    assert_eq!(
        post_view.tickets[&ws.ticket_id].state,
        TicketState::Submitted
    );
    assert!(!evidence.artifacts.is_empty());

    let verification = evidence.artifacts.iter().try_for_each(|id| {
        let ArtifactStorage::Inline(bytes) = &post_view
            .artifacts
            .get(id)
            .ok_or("missing artifact")?
            .storage
        else {
            return Err("unexpected on-disk artifact".into());
        };
        verify_evidence_payload(case, ws.dir.path(), bytes)
    });
    if assert_evidence {
        verification
            .as_ref()
            .unwrap_or_else(|e| panic!("{} ({}) evidence failed: {e}", case.id, arm.as_str()));
    }

    let reads = steps
        .iter()
        .flat_map(|s| &s.tool_calls)
        .filter(|tc| is_read_tool(&tc.tool_name))
        .count() as u32;
    let event_reads = ws
        .store
        .events_for_subject(&Id::from(ws.ticket_id.clone()))
        .expect("events")
        .iter()
        .filter(|e| e.payload.kind() == EventKind::ToolCallCompleted)
        .filter_map(|e| e.payload.as_tool_call_completed())
        .filter(|p| p.ticket.as_ref() == Some(&ws.ticket_id) && is_read_tool(&p.tool_name))
        .count() as u32;
    assert_eq!(reads, event_reads, "step reads must match event log reads");

    let reqs = provider.request_bytes.lock().expect("lock");
    let run = ArmRun {
        reads,
        provider_calls: reqs.len() as u32,
        pack_bytes: pack.bytes,
        total_context_bytes: reqs.iter().map(|&n| n as u64).sum(),
        total_estimated_tokens_prose: reqs.iter().map(|&n| n.div_ceil(4) as u64).sum(),
        dropped_sections: pack.dropped.len(),
        compile_us,
        run_us,
        total_us: compile_us + run_us,
        evidence_correct: verification.is_ok(),
    };
    (run, verification)
}

#[derive(Debug, Clone, Serialize)]
struct TimingStats {
    median_us: u128,
    min_us: u128,
    max_us: u128,
}
impl TimingStats {
    fn from_samples(mut s: Vec<u128>) -> Self {
        s.sort_unstable();
        let n = s.len();
        Self {
            median_us: if n % 2 == 1 {
                s[n / 2]
            } else {
                (s[n / 2 - 1] + s[n / 2]) / 2
            },
            min_us: s[0],
            max_us: s[n - 1],
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ArmSummary {
    arm: &'static str,
    reads: u32,
    provider_calls: u32,
    pack_bytes: usize,
    total_context_bytes: u64,
    total_estimated_tokens_prose: u64,
    dropped_sections: usize,
    compile_latency: TimingStats,
    run_latency: TimingStats,
    total_latency: TimingStats,
    evidence_correct: bool,
}

impl ArmSummary {
    fn from_repeats(arm: Arm, runs: &[ArmRun], case_id: &str) -> Self {
        let f = &runs[0];
        for (i, r) in runs.iter().enumerate().skip(1) {
            assert_eq!(
                (
                    r.reads,
                    r.provider_calls,
                    r.pack_bytes,
                    r.total_context_bytes,
                    r.dropped_sections
                ),
                (
                    f.reads,
                    f.provider_calls,
                    f.pack_bytes,
                    f.total_context_bytes,
                    f.dropped_sections
                ),
                "{case_id} ({}) non-deterministic metrics on round {i}",
                arm.as_str()
            );
            assert!(r.evidence_correct);
        }
        Self {
            arm: arm.as_str(),
            reads: f.reads,
            provider_calls: f.provider_calls,
            pack_bytes: f.pack_bytes,
            total_context_bytes: f.total_context_bytes,
            total_estimated_tokens_prose: f.total_estimated_tokens_prose,
            dropped_sections: f.dropped_sections,
            compile_latency: TimingStats::from_samples(runs.iter().map(|r| r.compile_us).collect()),
            run_latency: TimingStats::from_samples(runs.iter().map(|r| r.run_us).collect()),
            total_latency: TimingStats::from_samples(runs.iter().map(|r| r.total_us).collect()),
            evidence_correct: runs.iter().all(|r| r.evidence_correct),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct CaseReport {
    case_id: &'static str,
    category: CaseCategory,
    budget_tokens: usize,
    fixture_fingerprint: String,
    baseline: ArmSummary,
    prefetch: ArmSummary,
    delta_reads: i64,
    delta_provider_calls: i64,
    delta_pack_bytes: i64,
    delta_total_context_bytes: i64,
    delta_median_total_us: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct ArmTotals {
    reads: u32,
    provider_calls: u32,
    pack_bytes: usize,
    total_context_bytes: u64,
    total_estimated_tokens_prose: u64,
    dropped_sections: usize,
    sum_median_compile_us: u128,
    sum_median_run_us: u128,
    sum_median_total_us: u128,
}
impl ArmTotals {
    fn sum<'a>(arms: impl Iterator<Item = &'a ArmSummary>) -> Self {
        arms.fold(Self::default(), |mut t, a| {
            t.reads += a.reads;
            t.provider_calls += a.provider_calls;
            t.pack_bytes += a.pack_bytes;
            t.total_context_bytes += a.total_context_bytes;
            t.total_estimated_tokens_prose += a.total_estimated_tokens_prose;
            t.dropped_sections += a.dropped_sections;
            t.sum_median_compile_us += a.compile_latency.median_us;
            t.sum_median_run_us += a.run_latency.median_us;
            t.sum_median_total_us += a.total_latency.median_us;
            t
        })
    }
}

#[derive(Debug, Clone, Serialize)]
struct BenchmarkConfig {
    rounds_per_case: usize,
    counterbalance_order: &'static str,
    clock: &'static str,
    provider: &'static str,
    token_estimate_note: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct PairedBenchmarkReport {
    config: BenchmarkConfig,
    cases: Vec<CaseReport>,
    fresh_baseline: ArmTotals,
    fresh_prefetch: ArmTotals,
    stale_baseline: ArmTotals,
    stale_prefetch: ArmTotals,
    baseline_totals: ArmTotals,
    prefetch_totals: ArmTotals,
}

async fn run_paired_benchmark() -> PairedBenchmarkReport {
    let mut reports = Vec::new();
    for case in &build_cases() {
        let (mut base_runs, mut pref_runs, mut fp) = (Vec::new(), Vec::new(), None);
        for (first, second) in ROUND_ORDERS {
            let (ws_b, ws_p) = (setup_case_workspace(case), setup_case_workspace(case));
            let (fp_b, fp_p) = (ws_b.fingerprint(case), ws_p.fingerprint(case));
            assert_eq!(fp_b, fp_p, "{}: paired fixtures must be identical", case.id);
            assert_eq!(
                fp.get_or_insert_with(|| fp_b.clone()),
                &fp_b,
                "{}: fixture drift",
                case.id
            );
            for arm in [first, second] {
                let ws = if arm == Arm::Baseline { &ws_b } else { &ws_p };
                let (run, _) = execute_arm(case, ws, arm, None, true).await;
                if arm == Arm::Baseline {
                    base_runs.push(run);
                } else {
                    pref_runs.push(run);
                }
            }
        }
        let baseline = ArmSummary::from_repeats(Arm::Baseline, &base_runs, case.id);
        let prefetch = ArmSummary::from_repeats(Arm::Prefetch, &pref_runs, case.id);
        if case.expect_read_reduction {
            assert!(
                prefetch.reads < baseline.reads
                    && prefetch.provider_calls < baseline.provider_calls
            );
        } else {
            assert_eq!(
                prefetch.reads, baseline.reads,
                "{}: stale case must verify live",
                case.id
            );
        }
        assert!(prefetch.pack_bytes > baseline.pack_bytes);
        reports.push(CaseReport {
            case_id: case.id,
            category: case.category,
            budget_tokens: case.budget_tokens,
            fixture_fingerprint: fp.unwrap()[..12].to_string(),
            delta_reads: prefetch.reads as i64 - baseline.reads as i64,
            delta_provider_calls: prefetch.provider_calls as i64 - baseline.provider_calls as i64,
            delta_pack_bytes: prefetch.pack_bytes as i64 - baseline.pack_bytes as i64,
            delta_total_context_bytes: prefetch.total_context_bytes as i64
                - baseline.total_context_bytes as i64,
            delta_median_total_us: prefetch.total_latency.median_us as i64
                - baseline.total_latency.median_us as i64,
            baseline,
            prefetch,
        });
    }

    let is_stale = |c: &&CaseReport| c.category == CaseCategory::StaleEvidence;
    let fresh_baseline =
        ArmTotals::sum(reports.iter().filter(|c| !is_stale(c)).map(|c| &c.baseline));
    let fresh_prefetch =
        ArmTotals::sum(reports.iter().filter(|c| !is_stale(c)).map(|c| &c.prefetch));
    let stale_baseline = ArmTotals::sum(reports.iter().filter(is_stale).map(|c| &c.baseline));
    let stale_prefetch = ArmTotals::sum(reports.iter().filter(is_stale).map(|c| &c.prefetch));
    let baseline_totals = ArmTotals::sum(reports.iter().map(|c| &c.baseline));
    let prefetch_totals = ArmTotals::sum(reports.iter().map(|c| &c.prefetch));

    PairedBenchmarkReport {
        config: BenchmarkConfig {
            rounds_per_case: ROUNDS,
            counterbalance_order: "ABBA (B->P, P->B, P->B, B->P)",
            clock: "FixedClock::epoch()",
            provider: "QueryBasedMockProvider (offline, 0ms latency, non-real cost)",
            token_estimate_note: "tm_context::estimate_tokens_prose (~4 chars/token local estimate; NOT provider billing)",
        },
        cases: reports,
        fresh_baseline,
        fresh_prefetch,
        stale_baseline,
        stale_prefetch,
        baseline_totals,
        prefetch_totals,
    }
}

fn print_report(r: &PairedBenchmarkReport) {
    println!("=== Offline Paired Evidence Prefetch vs No-Prefetch Baseline (#68) ===");
    println!(
        "Config: {} rounds ({}) | {} | {}",
        r.config.rounds_per_case, r.config.counterbalance_order, r.config.clock, r.config.provider
    );
    println!("Tokens*: {}", r.config.token_estimate_note);
    println!(
        "{:<25} | {:>9} | {:>9} | {:>12} | {:>15} | {:>11} | {:>4} | {:>24}",
        "Case (base -> prefetch)",
        "Reads",
        "Turns",
        "Pack Bytes",
        "Tot Ctx Bytes",
        "Est Tok*",
        "Drop",
        "Med Wall us (comp)"
    );
    println!("{}", "-".repeat(126));
    let row = |label: &str, rb, rp, tb, tp, pb, pp, cb, cp, eb, ep, dr, wb, wp, comp| {
        println!(
            "{label:<25} | {rb:>3} -> {rp:<3} | {tb:>3} -> {tp:<3} | {pb:>4} -> {pp:<5} | {cb:>6} -> {cp:<6} | {eb:>4} -> {ep:<4} | {dr:>4} | {wb:>6} -> {wp:<7} (c:{comp})"
        );
    };
    let totals_row = |label: &str, b: &ArmTotals, p: &ArmTotals| {
        row(
            label,
            b.reads,
            p.reads,
            b.provider_calls,
            p.provider_calls,
            b.pack_bytes,
            p.pack_bytes,
            b.total_context_bytes,
            p.total_context_bytes,
            b.total_estimated_tokens_prose,
            p.total_estimated_tokens_prose,
            p.dropped_sections,
            b.sum_median_total_us,
            p.sum_median_total_us,
            p.sum_median_compile_us,
        );
    };
    for c in &r.cases {
        row(
            c.case_id,
            c.baseline.reads,
            c.prefetch.reads,
            c.baseline.provider_calls,
            c.prefetch.provider_calls,
            c.baseline.pack_bytes,
            c.prefetch.pack_bytes,
            c.baseline.total_context_bytes,
            c.prefetch.total_context_bytes,
            c.baseline.total_estimated_tokens_prose,
            c.prefetch.total_estimated_tokens_prose,
            c.prefetch.dropped_sections,
            c.baseline.total_latency.median_us,
            c.prefetch.total_latency.median_us,
            c.prefetch.compile_latency.median_us,
        );
    }
    println!("{}", "-".repeat(126));
    totals_row("Subtotal: fresh (3)", &r.fresh_baseline, &r.fresh_prefetch);
    totals_row("Subtotal: stale (2)", &r.stale_baseline, &r.stale_prefetch);
    totals_row("TOTAL (5 cases)", &r.baseline_totals, &r.prefetch_totals);
    let (fb, fp, sb, sp, b, p) = (
        &r.fresh_baseline,
        &r.fresh_prefetch,
        &r.stale_baseline,
        &r.stale_prefetch,
        &r.baseline_totals,
        &r.prefetch_totals,
    );
    println!(
        "\nWins (fresh cases): reads {}->{} ({:+}), turns {}->{} ({:+}), total ctx bytes {}->{} ({:+}).",
        fb.reads, fp.reads, fp.reads as i64 - fb.reads as i64,
        fb.provider_calls, fp.provider_calls, fp.provider_calls as i64 - fb.provider_calls as i64,
        fb.total_context_bytes, fp.total_context_bytes, fp.total_context_bytes as i64 - fb.total_context_bytes as i64,
    );
    println!(
        "Regressions: stale/conflict cases save 0 reads ({}->{}) while increasing total ctx bytes {}->{} ({:+}); across all 5 cases upfront pack_bytes {}->{} ({:+}) and offline median wall time {}us->{}us ({:+}us, dominated by tm_context::compile {}us vs 0ms mock).",
        sb.reads, sp.reads, sb.total_context_bytes, sp.total_context_bytes,
        sp.total_context_bytes as i64 - sb.total_context_bytes as i64,
        b.pack_bytes, p.pack_bytes, p.pack_bytes as i64 - b.pack_bytes as i64,
        b.sum_median_total_us, p.sum_median_total_us,
        p.sum_median_total_us as i64 - b.sum_median_total_us as i64,
        p.sum_median_compile_us,
    );
    println!(
        "\nJSON report:\n{}",
        serde_json::to_string_pretty(r).unwrap()
    );
}

#[tokio::test]
async fn paired_offline_evidence_prefetch_benchmark_and_report() {
    let report = run_paired_benchmark().await;
    print_report(&report);

    assert_eq!(report.cases.len(), 5);
    assert_eq!(report.fresh_prefetch.reads, 0);
    assert!(report.fresh_prefetch.total_context_bytes < report.fresh_baseline.total_context_bytes);
    assert_eq!(report.stale_prefetch.reads, report.stale_baseline.reads);
    assert!(report.stale_prefetch.total_context_bytes > report.stale_baseline.total_context_bytes);
    assert!(report.prefetch_totals.reads < report.baseline_totals.reads);
    assert!(report.prefetch_totals.pack_bytes > report.baseline_totals.pack_bytes);
    assert!(
        report.prefetch_totals.sum_median_compile_us > report.baseline_totals.sum_median_compile_us
    );

    let json = serde_json::to_value(&report).expect("serialize");
    assert_eq!(
        json["config"]["rounds_per_case"].as_u64(),
        Some(ROUNDS as u64)
    );
    for c in json["cases"].as_array().expect("cases") {
        assert!(c["fixture_fingerprint"]
            .as_str()
            .is_some_and(|s| s.len() == 12));
        for arm_key in ["baseline", "prefetch"] {
            let arm = &c[arm_key];
            assert!(arm["reads"].is_u64() && arm["provider_calls"].is_u64());
            assert!(arm["pack_bytes"].is_u64() && arm["total_context_bytes"].is_u64());
            assert!(arm["total_estimated_tokens_prose"].is_u64());
            assert!(
                arm["compile_latency"]["median_us"].is_u64()
                    && arm["total_latency"]["median_us"].is_u64()
            );
            assert!(arm.get("simulated_provider_latency_ms").is_none());
            assert_eq!(arm["evidence_correct"].as_bool(), Some(true));
        }
    }
}

/// Proves the mock does not know the expected values and the verifier catches stale prefetch:
/// running `stale_pack_after_edit` WITHOUT `require_live_hash` makes the mock trust the stale
/// compiled pack (`DISCOUNT_PCT = 10` vs edited disk `25`), and the verifier rejects it.
#[tokio::test]
async fn stale_pack_without_live_verification_is_caught() {
    let cases = build_cases();
    let case = cases
        .iter()
        .find(|c| c.id == "stale_pack_after_edit")
        .unwrap();
    let ws = setup_case_workspace(case);
    let naive = vec![QueryTarget {
        path: "src/pricing.rs".into(),
        symbol: "DISCOUNT_PCT".into(),
        require_live_hash: false,
    }];
    let (run, verification) = execute_arm(case, &ws, Arm::Prefetch, Some(naive), false).await;

    assert_eq!(
        run.reads, 0,
        "naive query should trust stale compiled pack without disk read"
    );
    assert!(!run.evidence_correct);
    let err = verification.expect_err("verifier must reject stale value 10 vs live disk 25");
    assert!(
        err.contains("10") || err.contains("stale"),
        "unexpected error: {err}"
    );
}

#[test]
fn verifier_rejects_stale_and_invalid_evidence_outputs() {
    let cases = build_cases();
    let drift = cases
        .iter()
        .find(|c| c.id == "stale_pack_after_edit")
        .unwrap();
    let overlap = cases
        .iter()
        .find(|c| c.id == "overlapping_tickets")
        .unwrap();
    let ws_drift = setup_case_workspace(drift);
    write_files(ws_drift.dir.path(), &drift.post_compile_edits);
    let ws_overlap = setup_case_workspace(overlap);
    let good_hash = Some(hash_bytes(
        &fs::read(ws_drift.dir.path().join("src/pricing.rs")).unwrap(),
    ));
    let encode = |case_id: &str, facts: Vec<SubmittedFact>, dep: Option<&str>| {
        serde_json::to_string(&EvidenceReport {
            case_id: case_id.into(),
            facts,
            dependency_summary: dep.map(Into::into),
            decision_summary: None,
        })
        .unwrap()
    };
    let sf = |path: &str, symbol: &str, value: u64, live_hash: Option<String>| SubmittedFact {
        path: path.into(),
        symbol: symbol.into(),
        value,
        live_hash,
    };

    for bad in [
        "not-json".into(),
        encode(
            "wrong",
            vec![sf("src/pricing.rs", "DISCOUNT_PCT", 25, good_hash.clone())],
            None,
        ),
        encode(
            "stale_pack_after_edit",
            vec![sf("src/pricing.rs", "DISCOUNT_PCT", 10, good_hash)],
            None,
        ),
        encode(
            "stale_pack_after_edit",
            vec![sf(
                "src/pricing.rs",
                "DISCOUNT_PCT",
                25,
                Some("deadbeef".into()),
            )],
            None,
        ),
        encode("stale_pack_after_edit", vec![], None),
    ] {
        assert!(verify_evidence_payload(drift, ws_drift.dir.path(), bad.as_bytes()).is_err());
    }
    let sibling_bleed = encode(
        "overlapping_tickets",
        vec![sf("src/ledger.rs", "TAX_RATE_BPS", 999, None)],
        Some("Unrelated sibling ledger experiment (tax_rate_bps=999)"),
    );
    assert!(
        verify_evidence_payload(overlap, ws_overlap.dir.path(), sibling_bleed.as_bytes()).is_err()
    );
}
