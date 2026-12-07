// PRD-056 (EPIC-005): integration tests for `forgeplan phase-advance`
// CLI command.
//
// Verifies advisory phase advance semantics:
//   * advance writes / updates `.forgeplan/state/<id>.yaml`
//   * out-of-order jumps are allowed (advisory layer per FR)
//   * subsequent reads surface the new current_phase + cumulative history
//   * --reason is recorded
//   * --json emits a parseable payload

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const PRD_KEY: &str = "prd-phase-test-k11111111111111111111111111111111";

fn forgeplan() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

fn phase_workspace(tmp: &TempDir) -> PathBuf {
    let workspace = forgeplan_core::workspace::init_workspace(tmp.path(), "phase-contract")
        .expect("initialize canonical fixture directories");
    create_prd(&workspace, "PRD-001", PRD_KEY);
    workspace
}

fn create_prd(workspace: &Path, id: &str, key: &str) {
    std::fs::write(
        workspace.join("prds").join(format!("{id}-{key}.md")),
        format!(
            "---\nid: {id}\nslug: {key}\nkind: prd\nstatus: draft\n\
             title: Phase advance test\ndepth: standard\ncreated_at: 2026-01-01T00:00:00Z\n---\n\n\
             Phase state belongs to this canonical document.\n"
        ),
    )
    .expect("write fixture document");
}

#[test]
fn advance_to_shape_then_code_records_history() {
    let tmp = TempDir::new().unwrap();
    let workspace = phase_workspace(&tmp);

    // First advance: shape.
    forgeplan()
        .args(["phase-advance", "PRD-001", "--to", "shape"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("shape"));

    // Second advance: code (jump over validate/adi -- advisory allows it).
    forgeplan()
        .args([
            "phase-advance",
            "PRD-001",
            "--to",
            "code",
            "--reason",
            "skipping forward",
        ])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("code"));

    // Read it back; cumulative history must include both transitions.
    let output = forgeplan()
        .args(["phase", "PRD-001", "--json"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&output).expect("valid json");
    assert_eq!(v["current_phase"], "code");
    let history = v["history"].as_array().expect("history is array");
    assert!(
        history.len() >= 2,
        "expected at least 2 history entries, got {}",
        history.len()
    );
    let last = &history[history.len() - 1];
    assert_eq!(last["to"], "code");
    assert_eq!(last["reason"], "skipping forward");
    assert!(!workspace.join("lance").exists());
}

#[test]
fn advance_json_emits_suggested_next() {
    let tmp = TempDir::new().unwrap();
    phase_workspace(&tmp);

    let output = forgeplan()
        .args(["phase-advance", "PRD-001", "--to", "validate", "--json"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&output).expect("valid json");
    assert_eq!(v["current_phase"], "validate");
    assert_eq!(v["suggested_next"], "adi");
    assert_eq!(v["artifact_id"], "PRD-001");
}

#[test]
fn advance_to_done_is_terminal() {
    let tmp = TempDir::new().unwrap();
    let workspace = phase_workspace(&tmp);

    forgeplan()
        .args(["phase-advance", "PRD-001", "--to", "done"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("done"))
        .stdout(predicate::str::contains("terminal"));
    assert!(!workspace.join("lance").exists());
}

#[test]
fn advance_rejects_invalid_phase_value() {
    let tmp = TempDir::new().unwrap();
    // clap value_enum should reject an unknown variant before our code runs.
    forgeplan()
        .args(["phase-advance", "PRD-001", "--to", "bogus"])
        .current_dir(tmp.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("bogus"));
    assert!(!tmp.path().join(".forgeplan").exists());
}

#[test]
fn advance_without_workspace_errors_clearly() {
    let tmp = TempDir::new().unwrap();
    // Deliberately do not init -- there is no .forgeplan/.
    forgeplan()
        .args(["phase-advance", "PRD-001", "--to", "shape"])
        .current_dir(tmp.path())
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("forgeplan init").or(predicate::str::contains(".forgeplan")),
        );
}

#[test]
fn phase_by_key_refuses_normalized_ambiguous_legacy_state() {
    let tmp = TempDir::new().unwrap();
    let workspace = forgeplan_core::workspace::init_workspace(tmp.path(), "phase-aliases").unwrap();
    let docs = [
        ("prd-alpha-k11111111111111111111111111111111", "PRD-001"),
        ("prd-beta-k22222222222222222222222222222222", "PRD-1"),
    ];
    for (key, id) in docs {
        create_prd(&workspace, id, key);
    }
    let state = workspace.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let legacy = state.join("PRD-001.yaml");
    let bytes = b"artifact_id: PRD-001\ncurrent_phase: shape\n";
    std::fs::write(&legacy, bytes).unwrap();
    for (key, _) in docs {
        for args in [
            vec!["phase", key, "--json"],
            vec!["phase-advance", key, "--to", "code"],
        ] {
            let output = forgeplan()
                .args(&args)
                .current_dir(tmp.path())
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("matches 2 documents"),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(!state.join(format!("{key}.yaml")).exists());
    }
    assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
    let key = docs[0].0;
    let keyed = state.join(format!("{key}.yaml"));
    std::fs::write(&keyed, format!(
        "artifact_id: PRD-001\ncanonical_key: {key}\ncurrent_phase: shape\nadvanced_at: '2025-01-01T00:00:00Z'\nhistory: []\n"
    )).unwrap();
    forgeplan()
        .args(["phase-advance", key, "--to", "code"])
        .current_dir(tmp.path())
        .assert()
        .success();
    let keyed_after: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(&keyed).unwrap()).unwrap();
    assert_eq!(keyed_after["current_phase"].as_str(), Some("code"));
    assert_eq!(keyed_after["history"].as_sequence().unwrap().len(), 1);
    assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
    assert!(!workspace.join("lance").exists());
}
