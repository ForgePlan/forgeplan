//! Phase 5 Wave 4 — end-to-end integration tests for `forgeplan playbook`.
//!
//! This suite drives the full pipeline against a real on-disk fixture
//! [`brownfield-code-mini.yaml`] with a chain of skill requests.
//!
//! Test setup pattern (per w3a):
//!   1. `TempDir` workspace
//!   2. `forgeplan init -y`
//!   3. Copy fixture into `<tmp>/.forgeplan/playbooks/`
//!   4. Drive CLI via `assert_cmd`
//!
//! Each test sets `FORGEPLAN_DISABLE_PLUGIN_DISCOVERY=1` so the host
//! machine's `~/.claude/plugins/*/playbooks/` cannot leak into the
//! fixture playbook count.
//!
//! Smoke tests against `target/release/forgeplan` are gated with
//! `#[ignore]` so they only run on demand (`cargo test --release --
//! --ignored`); the release build is too slow for the default CI
//! pipeline.
//!
//! AC traceability (PRD-065):
//!   AC-1 -> e2e_playbook_validate_fixture
//!   AC-2 -> e2e_playbook_run_dry_run_lists_steps
//!   AC-3 -> e2e_playbook_run_yes_writes_journal
//!   AC-4 -> covered by `cli_playbook::playbook_validate_unknown_step_ref_lists_pairs`
//!           and dispatcher missing-plugin path (Wave 3 unit tests in
//!           `forgeplan-core::playbook::executor::tests`); fixture path
//!           covered indirectly because every step has `fallback_hint`.
//!   AC-5 -> covered by `cli_playbook::playbook_validate_bad_file_*`
//!   AC-6 -> entire suite green = AC-6 satisfied.

use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

// =====================================================================
// Helpers
// =====================================================================

fn forgeplan() -> Command {
    let mut cmd = Command::cargo_bin("forgeplan").expect("test fixture: cargo_bin forgeplan");
    cmd.env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1");
    cmd.env_remove("FORGEPLAN_JSON");
    cmd
}

fn init_workspace() -> TempDir {
    let tmp = TempDir::new().expect("test fixture: TempDir::new");
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();
    tmp
}

/// Path to the fixture file shipped alongside this test, relative to
/// `CARGO_MANIFEST_DIR` (the `forgeplan-cli` crate root).
fn fixture_path(rel: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(rel)
}

/// Copy the brownfield-code-mini fixture into the temp workspace's
/// `.forgeplan/playbooks/` so discovery (`list`/`show`/`run`) finds it.
fn install_fixture_playbook(tmp: &TempDir) -> std::path::PathBuf {
    let src = fixture_path("playbooks/brownfield-code-mini.yaml");
    let dst_dir = tmp.path().join(".forgeplan").join("playbooks");
    std::fs::create_dir_all(&dst_dir).expect("test fixture: create playbooks dir");
    let dst = dst_dir.join("brownfield-code-mini.yaml");
    std::fs::copy(&src, &dst).expect("test fixture: copy fixture playbook");
    dst
}

// =====================================================================
// AC-1 (validate fixture)
// =====================================================================

#[test]
fn e2e_playbook_validate_fixture() {
    // Fresh workspace — but `validate` takes a *file path* directly, so
    // we don't even need to install into `.forgeplan/playbooks/`.
    let tmp = init_workspace();
    let fixture = fixture_path("playbooks/brownfield-code-mini.yaml");

    // Text mode: assert exit 0 + report mentions name.
    forgeplan()
        .args(["playbook", "validate", fixture.to_str().unwrap()])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("OK: brownfield-code-mini"))
        .stdout(predicate::str::contains("Done."));

    // JSON mode: assert structured payload includes step count = 3.
    let out = forgeplan()
        .args(["playbook", "validate", fixture.to_str().unwrap(), "--json"])
        .current_dir(tmp.path())
        .output()
        .expect("test fixture: run validate --json");
    assert!(out.status.success(), "validate must succeed on fixture");
    let v: Value =
        serde_json::from_slice(&out.stdout).expect("test fixture: validate output is JSON");
    assert_eq!(v["passed"], true);
    assert_eq!(v["name"], "brownfield-code-mini");
    assert_eq!(
        v["steps_count"], 3,
        "fixture must contain exactly 3 steps; got: {v}"
    );
}

// =====================================================================
// `show` renders all 3 step IDs
// =====================================================================

#[test]
fn e2e_playbook_show_renders_structure() {
    let tmp = init_workspace();
    install_fixture_playbook(&tmp);

    let assertion = forgeplan()
        .args(["playbook", "show", "brownfield-code-mini"])
        .current_dir(tmp.path())
        .assert()
        .success()
        // All 3 step IDs must be present.
        .stdout(predicate::str::contains("mine-history"))
        .stdout(predicate::str::contains("extract-c4"))
        .stdout(predicate::str::contains("validate-graph"))
        // Phase 6 Wave 4: fixture now uses 3× skill delegates (ALL skill —
        // no plugin/forgeplan_core), so we assert presence of skill labels
        // representing each step.
        .stdout(predicate::str::contains("skill:forge-history-miner"))
        .stdout(predicate::str::contains("skill:c4-extractor-stub"))
        // The `Next:` hint must point at the run command.
        .stdout(predicate::str::contains(
            "Next: forgeplan playbook run brownfield-code-mini",
        ));

    // Sanity: `show --json` returns the playbook object with 3 steps.
    let _ = assertion;
    let out = forgeplan()
        .args(["playbook", "show", "brownfield-code-mini", "--json"])
        .current_dir(tmp.path())
        .output()
        .expect("test fixture: run show --json");
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).expect("test fixture: show output is JSON");
    let steps = v["playbook"]["steps"]
        .as_array()
        .expect("test fixture: steps array");
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["id"], "mine-history");
    assert_eq!(steps[1]["id"], "extract-c4");
    assert_eq!(steps[2]["id"], "validate-graph");
}

// =====================================================================
// AC-2 (dry-run lists steps, no journal)
// =====================================================================

#[test]
fn e2e_playbook_run_dry_run_lists_steps() {
    let tmp = init_workspace();
    install_fixture_playbook(&tmp);

    let journal_path = tmp
        .path()
        .join(".forgeplan")
        .join("journal")
        .join("playbook-runs.jsonl");
    assert!(
        !journal_path.exists(),
        "pre-condition: no journal yet at {journal_path:?}"
    );

    forgeplan()
        .args([
            "playbook",
            "run",
            "brownfield-code-mini",
            "--yes",
            "--dry-run",
        ])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Dry-run: brownfield-code-mini"))
        .stdout(predicate::str::contains("mine-history"))
        .stdout(predicate::str::contains("extract-c4"))
        .stdout(predicate::str::contains("validate-graph"))
        .stdout(predicate::str::contains(
            "Next: forgeplan playbook run brownfield-code-mini --yes",
        ));

    // Dry-run MUST NOT write the journal — that's the whole point.
    assert!(
        !journal_path.exists(),
        "dry-run must not write journal; found {journal_path:?}"
    );
}

// =====================================================================
// AC-3 (real run writes RunStart / 3x StepStart+StepEnd / RunEnd)
// =====================================================================

#[test]
fn e2e_playbook_run_yes_writes_journal() {
    let tmp = init_workspace();
    install_fixture_playbook(&tmp);

    // A machine client receives a request, not a fabricated skill result.
    let out = forgeplan()
        .args(["playbook", "run", "brownfield-code-mini", "--yes", "--json"])
        .current_dir(tmp.path())
        .output()
        .expect("test fixture: run playbook with --yes");
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value =
        serde_json::from_slice(&out.stdout).expect("run output must be one JSON document");
    assert_eq!(v["report"]["success"], 0);
    assert_eq!(v["report"]["failed"], 0);
    assert_eq!(v["report"]["handoffs"], 1);
    assert_eq!(v["report"]["skipped"], 2);
    assert_eq!(v["report"]["per_step"][0]["step_id"], "mine-history");
    assert_eq!(v["report"]["per_step"][0]["status"], "handoff");
    assert_eq!(
        v["report"]["per_step"][0]["skill_request"]["name"],
        "forge-history-miner"
    );
    assert_eq!(v["report"]["per_step"][1]["status"], "skipped");
    assert_eq!(v["report"]["per_step"][2]["status"], "skipped");
    assert!(v["_next_action"].is_string());

    // Skipped steps close with a journal event but never start.
    let journal_path = tmp
        .path()
        .join(".forgeplan")
        .join("journal")
        .join("playbook-runs.jsonl");
    assert!(
        journal_path.exists(),
        "journal must exist at {journal_path:?}"
    );

    let body = std::fs::read_to_string(&journal_path).expect("test fixture: read journal");
    let entries: Vec<Value> = body
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("journal event"))
        .collect();
    let events: Vec<_> = entries
        .iter()
        .map(|event| {
            (
                event["kind"].as_str().unwrap(),
                event["step_id"].as_str(),
                event["payload"]["status"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        events,
        [
            ("run_start", None, None),
            ("step_start", Some("mine-history"), None),
            ("step_end", Some("mine-history"), Some("handoff")),
            ("step_end", Some("extract-c4"), Some("skipped")),
            ("step_end", Some("validate-graph"), Some("skipped")),
            ("run_end", None, None),
        ]
    );
}

// =====================================================================
// Smoke test (release binary) — gated #[ignore]
// =====================================================================
//
// `cargo build --release` is slow (~5-10 min); these tests only run on
// demand via:
//
//     cargo test -p forgeplan --tests integration_phase5_playbook \
//         --release -- --ignored
//
// They prove the cargo-published artifact (which `homebrew-forgeplan` and
// `install.sh` ship) actually starts and emits the contractual hint
// markers. Ideal Wave 4 audit smoke check.

/// Locate the release binary built by `cargo build --release`. Returns
/// `None` if it has not been built yet (the test will then skip).
fn locate_release_binary() -> Option<std::path::PathBuf> {
    // CARGO_MANIFEST_DIR points at crates/forgeplan-cli; release lives at
    // ../../target/release/forgeplan.
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("target")
        .join("release")
        .join("forgeplan");
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

#[test]
#[ignore = "requires release binary (cargo build --release first); run via --ignored"]
fn smoke_release_binary_playbook_list_empty_workspace() {
    let bin = match locate_release_binary() {
        Some(p) => p,
        None => {
            eprintln!(
                "skip: release binary not found at target/release/forgeplan; \
                 build it first with `cargo build --release`"
            );
            return;
        }
    };
    let cwd = TempDir::new().expect("test fixture: TempDir for release smoke");

    let out = std::process::Command::new(&bin)
        .args(["playbook", "list"])
        .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1")
        .current_dir(cwd.path())
        .output()
        .expect("test fixture: spawn release binary");
    assert!(
        out.status.success(),
        "release binary failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Empty workspace -> "No playbooks found." + Done. terminal hint.
    assert!(stdout.contains("No playbooks found"), "stdout={stdout}");
    assert!(stdout.contains("Done."), "stdout={stdout}");
}

#[test]
#[ignore = "requires release binary (cargo build --release first); run via --ignored"]
fn smoke_release_binary_plugins_list_json_is_valid() {
    let bin = match locate_release_binary() {
        Some(p) => p,
        None => {
            eprintln!("skip: release binary not found; build with `cargo build --release`");
            return;
        }
    };
    let home = TempDir::new().expect("test fixture: clean HOME");
    let cwd = TempDir::new().expect("test fixture: cwd");

    let out = std::process::Command::new(&bin)
        .args(["plugins", "list", "--json"])
        // Empty HOME so filesystem scanner deterministically reports no
        // installed plugins (only the synthetic forgeplan entry).
        .env("HOME", home.path())
        .current_dir(cwd.path())
        .output()
        .expect("test fixture: spawn release binary");
    assert!(
        out.status.success(),
        "plugins list --json failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("release binary did not emit JSON: {e}\n{stdout}"));
    assert!(v["installed"].is_array());
}
