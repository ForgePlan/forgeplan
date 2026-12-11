//! E2E contract for a stale stored `root_binding`.
//!
//! When a stored binding can never match the live computation (the macOS
//! reboot renumbered `st_dev` under a dev-based `v1:unix:` row), the read
//! fails closed with the typed `root_binding_changed` class — and the
//! machine answer carries neither an absolute source path nor the human
//! remediation text. The `Fix:` line belongs to the human path only, and
//! it names the same-path rebind verbatim.
//!
//! HOME is pinned to a tempdir so the per-user registry
//! (`~/.forgeplan/constellations.yaml`) is hermetic, matching the pattern
//! in `cli_constellation_rebind.rs`.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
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

/// A hermetic workspace registered in a hermetic constellation whose one
/// source carries a dev-based pre-upgrade binding: exactly the row a
/// reboot left behind, which the live computation can never reproduce.
fn stale_binding_fixture(tmp: &Path) -> (PathBuf, PathBuf) {
    let home = tmp.join("home");
    let ws = tmp.join("ws");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    home_env(forgeplan().args(["init", "-y"]), &home)
        .current_dir(&ws)
        .assert()
        .success();
    home_env(forgeplan().args(["constellation", "create", "test"]), &home)
        .assert()
        .success();
    home_env(
        forgeplan().args([
            "constellation",
            "add",
            ws.join(".forgeplan").to_str().unwrap(),
        ]),
        &home,
    )
    .assert()
    .success();
    let registry = home.join(".forgeplan").join("constellations.yaml");
    let text = std::fs::read_to_string(&registry).unwrap();
    let stale: String = text
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("root_binding:") {
                let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
                format!(
                    "{indent}root_binding: \"v1:unix:0000000001000011:0000000000000002:0000000000000000:00000000\""
                )
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&registry, format!("{stale}\n")).unwrap();
    (home, ws)
}

/// (a) The v2 failure carries `details.class == root_binding_changed` and
/// no absolute source path, and (b) the JSON error carries no `Fix:` text.
#[test]
fn stale_binding_json_v2_failure_is_typed_without_path_or_fix_text() {
    let tmp = TempDir::new().unwrap();
    let (home, ws) = stale_binding_fixture(tmp.path());
    let canonical = ws.join(".forgeplan").canonicalize().unwrap();
    let canonical = canonical.display().to_string();

    let output = home_env(
        forgeplan().args(["constellation", "search", "needle", "--json-version=2"]),
        &home,
    )
    .current_dir(&ws)
    .assert()
    .failure()
    .get_output()
    .stdout
    .clone();
    let stdout = String::from_utf8(output).unwrap();
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["ok"], false, "{stdout}");
    assert_eq!(
        json["error"]["code"], "constellation_source_unavailable",
        "{stdout}"
    );
    assert_eq!(
        json["error"]["details"]["class"], "root_binding_changed",
        "{stdout}"
    );
    // No absolute source path in either spelling — canonical or as the
    // caller wrote it.
    assert!(!stdout.contains(&canonical), "{stdout}");
    assert!(!stdout.contains(tmp.path().to_str().unwrap()), "{stdout}");
    // The human remediation never rides in the machine answer.
    assert!(!stdout.contains("Fix:"), "{stdout}");
}

/// (c) The human path prints the same-path rebind remediation verbatim,
/// with the real registered source named twice.
#[test]
fn stale_binding_human_error_prints_the_exact_same_path_rebind_fix_line() {
    let tmp = TempDir::new().unwrap();
    let (home, ws) = stale_binding_fixture(tmp.path());
    let canonical = ws
        .join(".forgeplan")
        .canonicalize()
        .unwrap()
        .display()
        .to_string();

    let output = home_env(
        forgeplan().args(["constellation", "search", "needle"]),
        &home,
    )
    .current_dir(&ws)
    .assert()
    .failure()
    .get_output()
    .stderr
    .clone();
    let stderr = String::from_utf8(output).unwrap();
    assert!(stderr.contains("Error: source_unavailable"), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "Fix: forgeplan constellation rebind --skip-index-marker {canonical} {canonical}"
        )),
        "{stderr}"
    );
}
