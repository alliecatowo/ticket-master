//! CI-runnable proof that every starter template (`templates/starter/*`, `SPEC.md` §27.3)
//! actually works: scaffold each into a fresh tempdir with representative parameter values, then
//! run its `verify.toml` for real, through the same `tm_context::command::run` path production
//! code uses. Deliberately not mocked — a template that does not build is a bug in the template,
//! and the only way to catch that is to actually build it (`SPEC.md` §27.2). `--offline` in each
//! `verify.toml` keeps this test network-free and deterministic, per this workspace's hygiene
//! rule against network access in tests: every dependency each starter template needs is already
//! warm in the local Cargo registry cache. CI also runs this suite through
//! `scripts/starter-proof.sh`, against a fresh Cargo home populated by `cargo fetch --locked`
//! from the workspace.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};

use tm_context::command::CommandCache;
use tm_templates::verify::{self, MemoryCommandCache, ProcessCommandExecutor};
use tm_templates::{apply, Template};
use tm_types::{Authority, CounterIds, FixedClock, ParticipantId, PatternSet, ShellAuthority};

/// `templates/starter/<name>`, resolved relative to this crate's own manifest directory so the
/// test works regardless of the caller's current directory.
fn starter_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("templates")
        .join("starter")
        .join(name)
}

/// Just enough authority for `verify.toml`'s `cargo build`/`cargo test` checks — mirrors the
/// `ShellAuthority` shape a real ticket's authority would carry, not `Authority::root()`, since
/// `SPEC.md` §27.4 treats a template's `verify.toml` as untrusted input that runs under whatever
/// authority the caller grants, not implicit full authority.
fn cargo_authority() -> Authority {
    Authority {
        shell: ShellAuthority {
            enabled: true,
            allow: PatternSet::parse(["cargo*"]).expect("valid shell pattern"),
            deny: PatternSet::empty(),
            pty: false,
        },
        ..Authority::none()
    }
}

/// Load `templates/starter/<name>`, apply it into a fresh tempdir with `params`, then run its
/// `verify.toml` for real and assert every check passed.
fn scaffold_and_verify(name: &str, params: BTreeMap<String, String>) {
    let dir = starter_dir(name);
    let template =
        Template::load(&dir).unwrap_or_else(|e| panic!("loading starter template {name}: {e}"));

    let dest = tempfile::tempdir().expect("tempdir");
    apply(&template, &params, dest.path())
        .unwrap_or_else(|e| panic!("applying starter template {name}: {e}"));

    let verify_spec = verify::load(&template.verify_path())
        .unwrap_or_else(|e| panic!("loading verify.toml for {name}: {e}"));
    assert!(
        !verify_spec.checks.is_empty(),
        "starter template {name} ships a verify.toml with zero checks"
    );

    for check in &verify_spec.checks {
        assert!(
            check.argv.iter().any(|arg| arg == "--offline"),
            "check {:?} of starter template {name} must run offline",
            check.name
        );
    }

    let cache = MemoryCommandCache::new();
    let executor = ProcessCommandExecutor;
    let clock = FixedClock::epoch();
    let ids = CounterIds::new();
    let actor = ParticipantId::system();

    // Each Cargo command gets two jobs, so run only one scaffold build at a time.
    static BUILD_LOCK: Mutex<()> = Mutex::new(());
    let _build_lock = BUILD_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let report = verify::run(
        &verify_spec,
        dest.path(),
        &cargo_authority(),
        &cache,
        &executor,
        &clock,
        &ids,
        &actor,
    )
    .unwrap_or_else(|e| panic!("verifying starter template {name}: {e}"));

    assert_eq!(report.outcomes.len(), verify_spec.checks.len());
    for outcome in &report.outcomes {
        assert_eq!(
            outcome.result.exit_code, 0,
            "check {:?} of starter template {name} exited non-zero",
            outcome.name
        );
    }
}

#[test]
fn starter_ratatui_scaffolds_and_verifies() {
    let mut params = BTreeMap::new();
    params.insert("project_name".to_string(), "demo-ratatui".to_string());
    params.insert(
        "description".to_string(),
        "Demo ratatui scaffold from tm-templates' CI proof".to_string(),
    );
    scaffold_and_verify("ratatui", params);
}

#[test]
fn starter_axum_scaffolds_and_verifies() {
    let mut params = BTreeMap::new();
    params.insert("project_name".to_string(), "demo-axum".to_string());
    params.insert(
        "description".to_string(),
        "Demo axum scaffold from tm-templates' CI proof".to_string(),
    );
    params.insert("port".to_string(), "9090".to_string());
    scaffold_and_verify("axum", params);
}

#[test]
fn starter_rust_lib_scaffolds_and_verifies() {
    let mut params = BTreeMap::new();
    params.insert("project_name".to_string(), "demo-rust-lib".to_string());
    params.insert(
        "description".to_string(),
        "Demo rust-lib scaffold from tm-templates' CI proof".to_string(),
    );
    scaffold_and_verify("rust-lib", params);
}

/// The negative control for the isolated proof: a scaffold that reaches for a crate the workspace
/// lockfile does not pin must fail to resolve offline. Without this, a proof that silently ran
/// against a warm Cargo home would look the same as an isolated one.
#[test]
#[ignore = "needs a Cargo home holding only the workspace lockfile: scripts/starter-proof.sh"]
fn undeclared_dependency_fails_offline() {
    const UNDECLARED: &str = "humantime";
    let template = Template::load(&starter_dir("rust-lib")).expect("loads rust-lib");
    let dest = tempfile::tempdir().expect("tempdir");
    let params = BTreeMap::from([
        ("project_name".to_string(), "demo-undeclared".to_string()),
        ("description".to_string(), "Negative control".to_string()),
    ]);
    apply(&template, &params, dest.path()).expect("applies rust-lib");

    let manifest = dest.path().join("Cargo.toml");
    let mut contents = std::fs::read_to_string(&manifest).expect("reads Cargo.toml");
    contents.push_str(&format!("\n[dependencies]\n{UNDECLARED} = \"2\"\n"));
    std::fs::write(&manifest, contents).expect("writes Cargo.toml");

    let verify_spec = verify::load(&template.verify_path()).expect("loads verify.toml");
    let cache = MemoryCommandCache::new();
    let report = verify::run(
        &verify_spec,
        dest.path(),
        &cargo_authority(),
        &cache,
        &ProcessCommandExecutor,
        &FixedClock::epoch(),
        &CounterIds::new(),
        &ParticipantId::system(),
    )
    .expect("runs the checks");

    let build = &report.outcomes[0].result;
    assert_ne!(build.exit_code, 0, "an undeclared dependency built offline");
    let stderr = cache
        .read_artifact(&build.stderr_artifact)
        .expect("reads build stderr");
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(
        stderr.contains(&format!("no matching package named `{UNDECLARED}`")),
        "build failed for another reason: {stderr}"
    );
}

/// The repo-root `templates/templates.toml` registry pins each starter template's content
/// checksum; this test is the tripwire that catches drift the moment a starter template's files
/// change without `templates.toml` being updated to match (`SPEC.md` §27.4).
#[test]
fn registry_pins_match_starter_template_contents() {
    let registry_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("templates")
        .join("templates.toml");
    let base_dir = registry_path.parent().expect("has a parent").to_path_buf();
    let registry =
        tm_templates::TemplateRegistry::load(&registry_path).expect("loads templates.toml");
    assert_eq!(
        registry.entries.len(),
        3,
        "expected all three starter templates registered"
    );

    for (id, result) in registry.resolve_all(&base_dir) {
        result.unwrap_or_else(|e| panic!("resolving registered template {id:?}: {e}"));
    }
}
