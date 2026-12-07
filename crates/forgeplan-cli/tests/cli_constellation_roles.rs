//! E2E for the required/optional source-role contract on
//! `forgeplan constellation` reads.
//!
//! The contract under test: a `required` source that cannot answer aborts
//! a strict query with `source_unavailable` — no envelope that would read
//! as complete — while an `optional` source, or any source under
//! `--allow-partial`, lands in `failures` and the answer prints `partial`.
//!
//! HOME is pinned to a tempdir so the per-user registry
//! (`~/.forgeplan/constellations.yaml`) is hermetic, matching
//! `cli_constellation_rebind.rs`.

use std::path::Path;

use assert_cmd::Command;
use forgeplan_core::constellation::federation::{SourceSpec, spec_source_id};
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

fn assert_partial_search(home: &Path, args: &[&str], live_id: &str, dead_id: &str) {
    let result = constellation(home, args)
        .success()
        .stdout(predicate::str::contains("Auth"))
        .stdout(predicate::str::contains("partial"))
        .stdout(predicate::str::contains(format!("[{live_id}]")))
        .stderr(predicate::str::contains("warning: a source is unavailable"));
    let out = String::from_utf8_lossy(&result.get_output().stdout);
    assert!(
        out.lines().any(|line| {
            line.starts_with(&format!("Source {live_id} version "))
                && line.contains(": coverage Complete ")
        }),
        "{out}"
    );
    assert!(
        out.lines().any(|line| line.starts_with(&format!(
            "Source {dead_id} version unknown: coverage Unavailable "
        ))),
        "{out}"
    );
}

/// Every live-read surface shares the role contract: a dead required
/// source is a strict error on each of them, and `--allow-partial`
/// turns each into a partial answer instead.
#[test]
fn a_dead_required_source_fails_strict_reads_and_allow_partial_recovers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();

    init_workspace(&ws_a, &home);
    new_prd(&ws_a, &home, "Auth");
    init_workspace(&ws_b, &home);

    let forgeplan_a = ws_a.join(".forgeplan");
    let forgeplan_b = ws_b.join(".forgeplan");
    let live_id = spec_source_id(&SourceSpec::new(&forgeplan_a)).unwrap();
    let dead_id = spec_source_id(&SourceSpec::new(&forgeplan_b)).unwrap();
    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", &forgeplan_b.display().to_string()]).success();
    constellation(&home, &["add", &forgeplan_a.display().to_string()]).success();

    // The required source dies after registration; the registry still lists it.
    std::fs::remove_dir_all(&ws_b).unwrap();

    // Strict reads refuse outright on every surface — a partial envelope
    // over a dead required source would read as a complete answer.
    for args in [
        vec!["search", "auth"],
        vec!["get", "PRD-001"],
        vec!["pack", "auth storage"],
        vec!["graph"],
        vec!["impact", "PRD-001"],
        vec!["export"],
    ] {
        constellation(&home, &args)
            .failure()
            .stdout(predicate::str::is_empty())
            .stderr(predicate::str::contains("source_unavailable"));
    }

    // `--allow-partial` is the caller opting into a partial answer: the
    // live source still responds and the dead one is a named failure.
    assert_partial_search(
        &home,
        &["search", "auth", "--allow-partial"],
        &live_id,
        &dead_id,
    );
    constellation(&home, &["get", "PRD-001", "--allow-partial"])
        .success()
        .stdout(predicate::str::contains("Auth"));
    constellation(&home, &["graph", "--allow-partial"])
        .success()
        .stdout(predicate::str::contains("partial"));
    constellation(&home, &["pack", "auth storage", "--allow-partial"])
        .success()
        .stdout(predicate::str::contains("\"receipt\""))
        .stdout(predicate::str::contains("\"source_complete\": false"));
    constellation(&home, &["impact", "PRD-001", "--allow-partial"])
        .success()
        .stderr(predicate::str::contains("unread"));
    constellation(&home, &["export", "--allow-partial"])
        .success()
        .stdout(predicate::str::contains("\"failures\""));
}

/// An optional source's outage degrades to `partial` — the strict query
/// still answers from the sources that responded.
#[test]
fn an_optional_source_outage_is_partial_not_fatal() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();

    init_workspace(&ws_a, &home);
    new_prd(&ws_a, &home, "Auth");
    init_workspace(&ws_b, &home);

    let forgeplan_a = ws_a.join(".forgeplan");
    let forgeplan_b = ws_b.join(".forgeplan");
    let live_id = spec_source_id(&SourceSpec::new(&forgeplan_a)).unwrap();
    let dead_id = spec_source_id(&SourceSpec::new(&forgeplan_b)).unwrap();
    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", &forgeplan_a.display().to_string()]).success();
    constellation(
        &home,
        &["add", &forgeplan_b.display().to_string(), "--optional"],
    )
    .success()
    .stdout(predicate::str::contains("optional"));

    // The role persists in the registry file — back to YAML on disk.
    let registry_yaml = home.join(".forgeplan").join("constellations.yaml");
    let body = std::fs::read_to_string(&registry_yaml).unwrap();
    assert!(body.contains("role: optional"), "{body}");

    std::fs::remove_dir_all(&ws_b).unwrap();

    assert_partial_search(&home, &["search", "auth"], &live_id, &dead_id);
    constellation(&home, &["get", "PRD-001"])
        .success()
        .stdout(predicate::str::contains("Auth"));
    constellation(&home, &["graph"])
        .success()
        .stdout(predicate::str::contains("partial"));
}

/// Match each role in `sources` to its actual health in `doctor`.
#[test]
fn sources_and_doctor_report_role_and_health_for_the_same_sources() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_a = tmp.path().join("ws-a");
    let ws_b = tmp.path().join("ws-b");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws_a).unwrap();
    std::fs::create_dir_all(&ws_b).unwrap();

    init_workspace(&ws_a, &home);
    init_workspace(&ws_b, &home);
    let forgeplan_a = ws_a.join(".forgeplan").canonicalize().unwrap();
    let forgeplan_b = ws_b.join(".forgeplan").canonicalize().unwrap();
    let live_id = spec_source_id(&SourceSpec::new(&forgeplan_a)).unwrap();
    let dead_id = spec_source_id(&SourceSpec::new(&forgeplan_b)).unwrap();

    constellation(&home, &["create", "crew"]).success();
    constellation(&home, &["add", forgeplan_a.to_str().unwrap()])
        .success()
        .stdout(predicate::str::contains("required"));
    constellation(&home, &["add", forgeplan_b.to_str().unwrap(), "--optional"]).success();

    let result = constellation(&home, &["sources"]).success();
    let sources = String::from_utf8_lossy(&result.get_output().stdout);
    for (role, path) in [("required", &forgeplan_a), ("optional", &forgeplan_b)] {
        assert!(
            sources.lines().any(|line| {
                line.split_once(char::is_whitespace)
                    .is_some_and(|(label, value)| {
                        label == role && value.trim_start() == path.to_str().unwrap()
                    })
            }),
            "{sources}"
        );
    }

    std::fs::remove_dir_all(&ws_b).unwrap();
    let result = constellation(&home, &["doctor"]).success();
    let doctor = String::from_utf8_lossy(&result.get_output().stdout);
    assert!(
        doctor
            .lines()
            .any(|line| line.starts_with(&format!("healthy [crew] {live_id} @ "))),
        "{doctor}"
    );
    assert!(
        doctor
            .lines()
            .any(|line| line == format!("unavailable [crew] {dead_id} @ unknown")),
        "{doctor}"
    );
    assert!(!doctor.contains(tmp.path().canonicalize().unwrap().to_str().unwrap()));
}

#[test]
fn pack_json_receipt_measures_emitted_bytes() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    init_workspace(&ws, &home);
    new_prd(&ws, &home, "Auth");
    constellation(&home, &["create", "crew"]).success();
    constellation(
        &home,
        &["add", &ws.join(".forgeplan").display().to_string()],
    )
    .success();
    let result = constellation(
        &home,
        &[
            "pack",
            "uniquenomatch \"雪\"",
            "--seed",
            "PRD-001",
            "--json",
            "--byte-cap",
            "20000",
        ],
    )
    .success();
    let output = &result.get_output().stdout;
    let pack: serde_json::Value = serde_json::from_slice(output).unwrap();
    assert_eq!(
        pack["receipt"]["measured_bytes"].as_u64().unwrap() as usize,
        output.len()
    );
    assert!(output.len() <= 20000);
    assert!(output.ends_with(b"\n"));
    let human = constellation(
        &home,
        &[
            "pack",
            "uniquenomatch \"雪\"",
            "--seed",
            "PRD-001",
            "--byte-cap",
            "20000",
        ],
    )
    .success();
    let text = std::str::from_utf8(&human.get_output().stdout).unwrap();
    let unit = &pack["units"][0];
    for field in ["source_digest", "status", "role"] {
        assert!(
            text.contains(unit[field].as_str().unwrap()),
            "missing {field}"
        );
    }
    assert!(text.contains(unit["source"]["version_key"].as_str().unwrap()));
    assert!(text.contains("\"span\""));
    assert!(text.contains("\"valid_until\""));
    assert!(text.contains("\"reasons\""));
    let body = text
        .split_once("Source body (each line prefixed by `  | `):\n")
        .unwrap()
        .1;
    let reconstructed = body
        .lines()
        .map(|line| line.strip_prefix("  | ").unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(reconstructed, unit["excerpt"].as_str().unwrap());
    assert!(human.get_output().stdout.len() <= 20000);
}

#[cfg(unix)]
#[test]
fn pack_refuses_a_registered_root_replaced_by_symlink() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws = tmp.path().join("source");
    let outside = tmp.path().join("outside");
    for dir in [&home, &ws, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    init_workspace(&ws, &home);
    init_workspace(&outside, &home);
    new_prd(&outside, &home, "External secret");
    constellation(&home, &["create", "crew"]).success();
    let root = ws.join(".forgeplan");
    constellation(&home, &["add", &root.display().to_string()]).success();
    std::fs::rename(&root, ws.join("saved")).unwrap();
    std::os::unix::fs::symlink(outside.join(".forgeplan"), &root).unwrap();
    constellation(&home, &["pack", "secret", "--json"])
        .failure()
        .stderr(predicate::str::contains("source_unavailable"));
}
