//! E2E for `forgeplan constellation rebind`.
//!
//! The contract under test: a moved checkout is a new source identity, so
//! moving requires an explicit rebind — the registry path is rewritten and,
//! by default, the index's path-bound marker is too. Before the rebind,
//! `forgeplan index` at the new location must refuse with
//! `index_identity_mismatch`; after it, the pass runs and `constellation
//! get` answers again.
//!
//! HOME is pinned to a tempdir so the per-user registry
//! (`~/.forgeplan/constellations.yaml`) is hermetic, matching the pattern
//! in `cli_uncovered_coverage.rs`.

use std::path::Path;

use assert_cmd::Command;
use forgeplan_core::constellation::facade::path_bound_checkout_id;
use forgeplan_core::constellation::federation::{SourceSpec, spec_source_id};
use forgeplan_core::constellation::manifest::{BootstrapState, CurrentDescriptor};
use forgeplan_core::constellation::storage::{self, CURRENT_FILE_NAME, PROTOCOL_RELATIVE_PATH};
use predicates::prelude::*;
use tempfile::TempDir;

fn forgeplan() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

/// Pin HOME (and the Windows/XDG twins) so `dirs::home_dir()` — and with
/// it the constellation registry — is the test's own directory.
fn home_env<'a>(cmd: &'a mut Command, home: &Path) -> &'a mut Command {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", home)
}

fn init_workspace(root: &Path, home: &Path) {
    home_env(forgeplan().args(["init", "-y"]), home)
        .current_dir(root)
        .assert()
        .success();
}

fn new_prd(root: &Path, home: &Path, title: &str) {
    home_env(forgeplan().args(["new", "prd", title]), home)
        .current_dir(root)
        .assert()
        .success();
}

fn constellation(home: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    let mut full = vec!["constellation"];
    full.extend_from_slice(args);
    home_env(forgeplan().args(&full), home).assert()
}

fn source_id(workspace: &Path) -> String {
    spec_source_id(&SourceSpec::new(workspace)).unwrap()
}

fn current(workspace: &Path) -> CurrentDescriptor {
    storage::read_current(&workspace.join("lance"))
        .unwrap()
        .unwrap()
}

fn index_identity_files(workspace: &Path) -> (Vec<u8>, Vec<u8>) {
    let lance = workspace.join("lance");
    (
        std::fs::read(lance.join(PROTOCOL_RELATIVE_PATH)).unwrap(),
        std::fs::read(lance.join(CURRENT_FILE_NAME)).unwrap(),
    )
}

fn assert_rebound_index(workspace: &Path, prior: &CurrentDescriptor) -> CurrentDescriptor {
    let lance = workspace.canonicalize().unwrap().join("lance");
    let rebound = current(workspace);
    assert_ne!(rebound.generation_id, prior.generation_id);
    assert_eq!(rebound.index_epoch, prior.index_epoch + 1);
    assert_eq!(rebound.checkout_id, path_bound_checkout_id(&lance));
    let state = storage::read_marker(&lance).unwrap();
    let marker = state.marker().unwrap();
    assert_eq!(marker.state, BootstrapState::Active);
    assert_eq!(marker.checkout_id, rebound.checkout_id);
    assert_eq!(marker.index_epoch, rebound.index_epoch);
    assert!(storage::read_manifest(&lance, prior).is_ok());
    rebound
}

fn assert_indexed_answer(home: &Path, source: &str, generation: &str, title: &str) {
    constellation(home, &["doctor"])
        .success()
        .stdout(predicate::str::contains(format!(
            "healthy [crew] {source} @ {generation}\n"
        )));
    let result = constellation(home, &["get", &format!("PRD-001@{source}"), "--json"]).success();
    let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(json["result"], "found", "{json}");
    assert_eq!(json["source"]["source_id"], source, "{json}");
    assert_eq!(json["source"]["version_key"], generation, "{json}");
    assert_eq!(json["source"]["channel"], "pinned", "{json}");
    assert_eq!(json["title"], title, "{json}");
}

/// A moved checkout: registry rebound, marker refused → rewritten →
/// `forgeplan index` answers again, `constellation get` keeps working, and
/// the old `src:` qualifier fails loudly.
#[test]
fn a_moved_checkout_must_be_rebound_before_index_answers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();

    init_workspace(&ws_a, &home);
    new_prd(&ws_a, &home, "Auth");
    // Build a real index so there is a marker to rebind.
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_a)
        .assert()
        .success();

    let forgeplan_a = ws_a.join(".forgeplan");
    let forgeplan_b = ws_b.join(".forgeplan");
    let old_id = source_id(&forgeplan_a);
    let prior = current(&forgeplan_a);
    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", &forgeplan_a.display().to_string()]).success();
    assert_indexed_answer(&home, &old_id, &prior.generation_id, "Auth");

    // The checkout moves.
    std::fs::rename(&ws_a, &ws_b).unwrap();
    let new_id = source_id(&forgeplan_b);
    assert_ne!(old_id, new_id);

    // The registry still points at the old path.
    constellation(&home, &["doctor"])
        .success()
        .stdout(predicate::str::contains(format!(
            "unavailable [crew] {old_id} @ unknown"
        )));
    // And the index at the new location refuses: its marker still claims
    // the old path's identity. This is the loud failure rebind exists for.
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("index_identity_mismatch"));

    // Rebind by a fragment of the old stored path.
    let assert = constellation(
        &home,
        &["rebind", "ws-a", &forgeplan_b.display().to_string()],
    )
    .success();
    let out = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    assert!(out.contains("Rebound in 'crew'"), "{out}");
    assert!(
        out.contains(&format!("source id: {old_id} → {new_id}")),
        "{out}"
    );
    assert!(out.contains("checkout"), "{out}");

    // Doctor healthy again, `forgeplan index` works at the new location,
    // and the artifact answers as before.
    let rebound = assert_rebound_index(&forgeplan_b, &prior);
    assert_indexed_answer(&home, &new_id, &rebound.generation_id, "Auth");
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_b)
        .assert()
        .success();
    assert_eq!(current(&forgeplan_b), rebound);
    constellation(&home, &["get", "PRD-001"])
        .success()
        .stdout(predicate::str::contains("Auth"));

    // The old source identity is gone: refs qualified by it fail loudly
    // via the qualifier-miss path, not silently wider.
    constellation(&home, &["get", &format!("PRD-001@{old_id}")])
        .failure()
        .stderr(predicate::str::contains("matches no source"));
}

/// A workspace that was never indexed has no marker: the registry rebind
/// still applies, the marker step reports there was nothing to rewrite,
/// and reads fall back to markdown as before.
#[test]
fn rebind_without_an_index_leaves_the_marker_alone() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();

    init_workspace(&ws_a, &home);
    new_prd(&ws_a, &home, "Auth");
    let forgeplan_a = ws_a.join(".forgeplan");
    let forgeplan_b = ws_b.join(".forgeplan");
    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", &forgeplan_a.display().to_string()]).success();

    std::fs::rename(&ws_a, &ws_b).unwrap();

    constellation(
        &home,
        &["rebind", "ws-a", &forgeplan_b.display().to_string()],
    )
    .success()
    .stdout(predicate::str::contains("nothing to rewrite"));

    let new_id = source_id(&forgeplan_b);
    assert!(
        storage::read_marker(&forgeplan_b.join("lance"))
            .unwrap()
            .marker()
            .is_none()
    );
    assert!(
        storage::read_current(&forgeplan_b.join("lance"))
            .unwrap()
            .is_none()
    );
    constellation(&home, &["doctor"])
        .success()
        .stdout(predicate::str::contains(format!(
            "healthy [crew] {new_id} @ "
        )));
    let result = constellation(&home, &["get", &format!("PRD-001@{new_id}"), "--json"]).success();
    let json: serde_json::Value = serde_json::from_slice(&result.get_output().stdout).unwrap();
    assert_eq!(json["source"]["source_id"], new_id, "{json}");
    assert_eq!(json["source"]["channel"], "markdown", "{json}");
    assert_eq!(json["title"], "Auth", "{json}");
}

/// An index at the rebind target that claims a *third* checkout is a
/// foreign index: refused without `--force`, claimed with it.
#[test]
fn rebind_refuses_a_foreign_index_unless_forced() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_c = tmp.path().join("ws-c");
    let ws_d = tmp.path().join("ws-d");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_c).unwrap();

    // ws-a: registered, never indexed. It will be the moved checkout.
    init_workspace(&ws_a, &home);
    new_prd(&ws_a, &home, "Auth");
    // ws-c: a different checkout with its own index — its marker will be
    // the foreign claim at the rebind target.
    init_workspace(&ws_c, &home);
    new_prd(&ws_c, &home, "Other");
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_c)
        .assert()
        .success();

    let forgeplan_a = ws_a.join(".forgeplan");
    let forgeplan_d = ws_d.join(".forgeplan");
    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", &forgeplan_a.display().to_string()]).success();

    // ws-a moves away (registry still points at it); ws-c's whole checkout
    // — index and all — sits at ws-d.
    std::fs::rename(&ws_a, tmp.path().join("ws-a-moved")).unwrap();
    std::fs::rename(&ws_c, &ws_d).unwrap();
    let prior = current(&forgeplan_d);
    let foreign_identity = index_identity_files(&forgeplan_d);
    let registry_path = forgeplan_core::constellation::registry::registry_path(&home);
    let registry_before = std::fs::read(&registry_path).unwrap();
    let target_id = source_id(&forgeplan_d);

    // The marker at ws-d claims ws-c's checkout: neither the moved one's
    // nor ws-d's own. Refused — and the registry file stays untouched.
    constellation(
        &home,
        &["rebind", "ws-a", &forgeplan_d.display().to_string()],
    )
    .failure()
    .stderr(predicate::str::contains("foreign index"))
    .stderr(predicate::str::contains("--force"));
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry_before);
    assert_eq!(index_identity_files(&forgeplan_d), foreign_identity);
    constellation(&home, &["sources"])
        .success()
        .stdout(predicate::str::contains(forgeplan_a.display().to_string()));
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_d)
        .assert()
        .failure()
        .stderr(predicate::str::contains("index_identity_mismatch"));

    // Explicit force authorizes adoption, not publication from invalid config.
    let config = forgeplan_d.join("config.yaml");
    let saved_config = std::fs::read(&config).ok();
    std::fs::write(&config, b"[").unwrap();
    constellation(
        &home,
        &[
            "rebind",
            "ws-a",
            "--force",
            &forgeplan_d.display().to_string(),
        ],
    )
    .failure()
    .stderr(predicate::str::contains("source_unavailable:"))
    .stderr(predicate::str::contains("config.yaml"));
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry_before);
    assert_eq!(index_identity_files(&forgeplan_d), foreign_identity);
    if let Some(saved) = saved_config {
        std::fs::write(config, saved).unwrap();
    } else {
        std::fs::remove_file(config).unwrap();
    }

    // The target's canonical bytes outrank the foreign generation.
    let path = std::fs::read_dir(forgeplan_d.join("prds"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .unwrap();
    let before = std::fs::read_to_string(&path).unwrap();
    let after = before.replacen("title: Other", "title: Canonical target", 1);
    assert_ne!(before, after);
    std::fs::write(path, after).unwrap();

    // With --force the operator claims the index: marker rewritten to
    // ws-d's bound id.
    constellation(
        &home,
        &[
            "rebind",
            "ws-a",
            "--force",
            &forgeplan_d.display().to_string(),
        ],
    )
    .success()
    .stdout(predicate::str::contains("checkout"));
    let rebound = assert_rebound_index(&forgeplan_d, &prior);
    assert_indexed_answer(
        &home,
        &target_id,
        &rebound.generation_id,
        "Canonical target",
    );
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_d)
        .assert()
        .success();
    assert_eq!(current(&forgeplan_d), rebound);
}

/// `--skip-index-marker` rewrites only the registry entry; the index's
/// identity is left for a later pass.
#[test]
fn skip_index_marker_rebinds_the_registry_only() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();

    init_workspace(&ws_a, &home);
    new_prd(&ws_a, &home, "Auth");
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_a)
        .assert()
        .success();
    let forgeplan_a = ws_a.join(".forgeplan");
    let prior = current(&forgeplan_a);
    let old_id = source_id(&forgeplan_a);
    let original_identity = index_identity_files(&forgeplan_a);
    let forgeplan_b = ws_b.join(".forgeplan");
    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", &forgeplan_a.display().to_string()]).success();

    std::fs::rename(&ws_a, &ws_b).unwrap();
    let new_id = source_id(&forgeplan_b);

    constellation(
        &home,
        &[
            "rebind",
            "ws-a",
            "--skip-index-marker",
            &forgeplan_b.display().to_string(),
        ],
    )
    .success()
    .stdout(predicate::str::contains("left untouched"));

    // The registry points at the new source, but the old index claim is unchanged.
    assert_eq!(index_identity_files(&forgeplan_b), original_identity);
    constellation(&home, &["doctor"])
        .success()
        .stdout(predicate::str::contains(format!(
            "unavailable [crew] {new_id} @ unknown"
        )));
    constellation(&home, &["get", &format!("PRD-001@{new_id}")])
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("source_unavailable"));
    constellation(&home, &["get", &format!("PRD-001@{old_id}")])
        .failure()
        .stderr(predicate::str::contains("matches no source"));
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_b)
        .assert()
        .failure()
        .stderr(predicate::str::contains("index_identity_mismatch"));

    // A second rebind finishes the job. The stored path is ws-b now, so the
    // marker still claiming ws-a reads as foreign to this call — the
    // operator asserts the claim with --force, which is exactly what the
    // flag exists for.
    constellation(
        &home,
        &[
            "rebind",
            "ws-b",
            "--force",
            &forgeplan_b.display().to_string(),
        ],
    )
    .success();
    let rebound = assert_rebound_index(&forgeplan_b, &prior);
    assert_indexed_answer(&home, &new_id, &rebound.generation_id, "Auth");
    home_env(forgeplan().args(["index"]), &home)
        .current_dir(&ws_b)
        .assert()
        .success();
    assert_eq!(current(&forgeplan_b), rebound);
}
