//! W5-D — `forgeplan health --strict` flag tests.
//!
//! Contract:
//! - Default `health` always exits 0 (legacy behavior, advisory tool).
//! - `--strict` exits 1 when verdict ∈ {NeedsAttention, Unhealthy} OR any
//!   of {orphans, blind_spots, active_stubs, at_risk} > 0.
//! - Empty workspace → exit 0 (no critical signal, just "nothing").
//! - Advisory-only signals (phase mismatches alone) → exit 0
//!   (consistency with PROB-063: advisory ≠ critical).
//! - JSON mode (`--json --strict`) emits an `exit_code` integer field for
//!   parseable gate state.

use assert_cmd::Command;
use tempfile::TempDir;

fn forgeplan() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

/// Empty workspace: `--strict` must still exit 0. "No artifacts" is not a
/// critical signal — operator just hasn't started yet.
#[test]
fn health_strict_exits_zero_on_empty_workspace() {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let out = forgeplan()
        .args(["health", "--strict"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "empty workspace must exit 0 even under --strict (verdict=Empty); \
         got status={:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Helper: read the first ID of the given prefix (e.g. "PRD-") from
/// the workspace's artifact directory. Returns e.g. `PRD-001`.
fn first_id_with_prefix(ws: &std::path::Path, subdir: &str, prefix: &str) -> String {
    let dir = ws.join(".forgeplan").join(subdir);
    // The file is named after the document's canonical key (ADR-030), so the
    // display id is read from the frontmatter the document declares.
    let mut ids: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("read_dir({}) failed: {e}", dir.display()))
        .filter_map(|e| e.ok())
    {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read the document");
        for line in text.lines().take(12) {
            let Some(value) = line.strip_prefix("id: ") else {
                continue;
            };
            let id = value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string();
            if id.starts_with(prefix) {
                ids.push(id);
            }
            break;
        }
    }
    ids.sort();
    ids.first()
        .unwrap_or_else(|| panic!("no {prefix}* document in {}", dir.display()))
        .clone()
}

/// Healthy workspace — two linked artifacts (no orphans, no blind spots,
/// no stubs) → verdict `Healthy` → exit 0. Mirrors a green CI gate.
#[test]
fn health_strict_exits_zero_on_healthy_workspace() {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();

    // Two linked artifacts: PRD ← Note (informs). Single artifacts trip
    // the orphan detector (no links → critical signal under --strict).
    forgeplan()
        .args(["new", "prd", "Healthy Strict"])
        .current_dir(tmp.path())
        .assert()
        .success();
    forgeplan()
        .args(["new", "note", "Healthy Strict Note"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let prd = first_id_with_prefix(tmp.path(), "prds", "PRD-");
    let note = first_id_with_prefix(tmp.path(), "notes", "NOTE-");

    forgeplan()
        .args(["link", &note, &prd, "--relation", "informs"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let out = forgeplan()
        .args(["health", "--strict"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "healthy workspace must exit 0 under --strict; \
         got status={:?}, stderr={}, stdout={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Active artifact without any linked evidence → blind spot → critical
/// signal → `--strict` must exit 1.
#[test]
fn health_strict_exits_nonzero_on_blind_spots() {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let new_out = forgeplan()
        .args(["new", "prd", "Strict Blind Spot"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&new_out.stdout);
    // Extract the artifact id from `Created PRD-XXX` line if it appears,
    // otherwise fall back to scanning the prds directory.
    let id = stdout
        .split_whitespace()
        .find(|w| w.starts_with("PRD-"))
        .map(|s| s.trim_end_matches(',').to_string())
        .unwrap_or_else(|| {
            let prds_dir = tmp.path().join(".forgeplan/prds");
            let entry = std::fs::read_dir(&prds_dir)
                .expect("prds dir exists")
                .next()
                .expect("at least one prd file")
                .expect("dirent ok");
            // The file is named after the document's canonical key (ADR-030),
            // so the display id is read from the frontmatter it declares.
            let text = std::fs::read_to_string(entry.path()).expect("read the document");
            text.lines()
                .take(12)
                .find_map(|line| line.strip_prefix("id: "))
                .map(|value| {
                    value
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'')
                        .to_string()
                })
                .expect("the document declares its id")
        });

    // Force-activate (bypass evidence gate) so the PRD becomes active
    // without any linked evidence → classic blind-spot pattern.
    forgeplan()
        .args(["activate", &id, "--force"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let out = forgeplan()
        .args(["health", "--strict"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "blind spot must trip --strict (exit 1); \
         got status={:?}, stderr={}, stdout={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
}

/// `--json --strict` must emit an `exit_code` integer field. Empty
/// workspace baseline → `exit_code == 0`. Field is the canonical
/// parseable signal for CI scripts that don't want to recompute the gate
/// from counts.
#[test]
fn health_json_strict_includes_exit_code_field() {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let out = forgeplan()
        .args(["health", "--json", "--strict"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "empty workspace JSON --strict must exit 0; status={:?}",
        out.status.code()
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("health --json must produce valid JSON");
    let code = json
        .get("exit_code")
        .expect("--strict must include exit_code field");
    assert_eq!(
        code.as_i64(),
        Some(0),
        "empty workspace exit_code must be 0 in JSON; got {code}"
    );
}

/// Default `health` (no `--strict`) must NOT include `exit_code` in JSON
/// to keep legacy consumers untouched. Field is opt-in.
#[test]
fn health_json_default_omits_exit_code_field() {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let out = forgeplan()
        .args(["health", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert!(
        json.get("exit_code").is_none(),
        "default health --json (no --strict) must NOT emit exit_code (legacy compat); \
         got: {:?}",
        json.get("exit_code")
    );
}

/// PROB-063 consistency check: advisory phase mismatches alone must NOT
/// trip `--strict`. We use the strict_exit_code helper indirectly via
/// the JSON contract: a healthy workspace with no orphans/stubs/etc but
/// hypothetical advisory phase mismatches stays at exit 0.
///
/// Implementation note: phase tracking is opt-in per workspace config
/// and disabled by default, so we cannot easily construct an "advisory
/// mismatch present" fixture from the CLI alone. Instead we cover the
/// invariant from two angles:
///
/// 1. The function `strict_exit_code` (source-level inspection in
///    `crates/forgeplan-cli/src/commands/health.rs`) does NOT read
///    `phase_mismatches` — `Verdict::Healthy` plus zero critical signals
///    ⇒ no failure. This is the static guarantee.
///
/// 2. The dynamic baseline below: two linked artifacts → zero critical
///    signals → exit 0. If a future change folded phase mismatches into
///    the strict gate AND those mismatches were also reported on a
///    healthy linked baseline, this test would fail and force a
///    methodology decision (advisory ≠ critical was an explicit choice).
#[test]
fn health_strict_exits_zero_on_advisory_only_signals() {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();

    // Two linked artifacts: no orphans/blind spots/stubs/at-risk.
    // Phase tracking off (default) → no critical signal → exit 0.
    forgeplan()
        .args(["new", "prd", "Advisory PRD"])
        .current_dir(tmp.path())
        .assert()
        .success();
    forgeplan()
        .args(["new", "note", "Advisory Note"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let prd = first_id_with_prefix(tmp.path(), "prds", "PRD-");
    let note = first_id_with_prefix(tmp.path(), "notes", "NOTE-");

    forgeplan()
        .args(["link", &note, &prd, "--relation", "informs"])
        .current_dir(tmp.path())
        .assert()
        .success();

    let out = forgeplan()
        .args(["health", "--strict"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "advisory-only state must NOT trip --strict (PROB-063 consistency); \
         got status={:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Build one active PRD without evidence. It is nonempty, has one blind spot
/// and one orphan, and independently trips the `--strict` gate.
fn create_active_blind_spot(ws: &std::path::Path) {
    forgeplan()
        .args(["init", "-y"])
        .current_dir(ws)
        .assert()
        .success();
    forgeplan()
        .args(["new", "prd", "CI Threshold Fixture"])
        .current_dir(ws)
        .assert()
        .success();
    let prd = first_id_with_prefix(ws, "prds", "PRD-");
    forgeplan()
        .args(["activate", &prd, "--force"])
        .current_dir(ws)
        .assert()
        .success();
}

#[test]
fn health_ci_threshold_failure_applies_to_every_output_format() {
    let tmp = TempDir::new().unwrap();
    create_active_blind_spot(tmp.path());

    let cases: &[(&[&str], bool)] = &[
        (&["health", "--ci"], false),
        (&["health", "--compact", "--ci"], false),
        (&["health", "--ci", "--json"], true),
        (&["health", "--ci", "--json-version=2"], true),
    ];
    for (args, is_json) in cases {
        let out = forgeplan()
            .args(*args)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(1),
            "{args:?} must fail CI thresholds; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("blind_spots: 1"), "{args:?}: {stderr}");
        assert!(stderr.contains("orphans: 1"), "{args:?}: {stderr}");
        if *is_json {
            let _: serde_json::Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|e| panic!("{args:?}: invalid JSON stdout: {e}"));
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains("CI FAILED"),
                "{args:?} must keep diagnostics off JSON stdout"
            );
        }
        if args.contains(&"--compact") {
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("Project:"), "compact output lost: {stdout}");
            assert!(!stdout.contains("CI FAILED"), "compact stdout: {stdout}");
            assert!(!stdout.contains("CI PASSED"), "compact stdout: {stdout}");
        }
    }
}

#[test]
fn health_custom_ci_threshold_does_not_disable_strict_gate() {
    let tmp = TempDir::new().unwrap();
    create_active_blind_spot(tmp.path());

    let cases: &[(&[&str], bool, bool)] = &[
        (&[], false, false),
        (&["--compact"], false, true),
        (&["--json"], true, false),
        (&["--json-version=2"], true, false),
    ];
    for (format_args, is_json, is_compact) in cases {
        let out = forgeplan()
            .args(["health", "--ci", "--fail-on", "blind_spots=1,orphans=1"])
            .args(*format_args)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{format_args:?} custom thresholds should allow one blind spot and one orphan; \
             stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        if *is_json {
            let _: serde_json::Value = serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|e| panic!("{format_args:?}: invalid JSON stdout: {e}"));
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains("CI PASSED"),
                "JSON stdout must not contain CI prose"
            );
        } else if *is_compact {
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(stdout.contains("Blind spots: 1"), "{stdout}");
            assert!(!stdout.contains("CI PASSED"), "{stdout}");
        } else {
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("CI PASSED"),
                "text mode should retain the CI success message"
            );
        }
    }

    for args in [
        &[
            "health",
            "--ci",
            "--fail-on",
            "blind_spots=1,orphans=1",
            "--strict",
        ][..],
        &[
            "health",
            "--ci",
            "--fail-on",
            "blind_spots=1,orphans=1",
            "--compact",
            "--strict",
        ][..],
        &["health", "--compact", "--strict"][..],
    ] {
        let strict = forgeplan()
            .args(args)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert_eq!(
            strict.status.code(),
            Some(1),
            "{args:?}: custom CI thresholds must not disable --strict; stdout={} stderr={}",
            String::from_utf8_lossy(&strict.stdout),
            String::from_utf8_lossy(&strict.stderr)
        );
        if args.contains(&"--compact") {
            let stdout = String::from_utf8_lossy(&strict.stdout);
            assert!(stdout.contains("Blind spots: 1"), "{stdout}");
            assert!(!stdout.contains("CI PASSED"), "{stdout}");
        } else {
            assert!(
                String::from_utf8_lossy(&strict.stdout).contains("CI PASSED"),
                "CI threshold passes before independent strict failure"
            );
        }
    }

    let ci_before_strict = forgeplan()
        .args(["health", "--compact", "--ci", "--strict"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(ci_before_strict.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&ci_before_strict.stderr);
    assert!(stderr.contains("CI FAILED"), "{stderr}");
    assert!(stderr.contains("blind_spots: 1"), "{stderr}");
    assert!(stderr.contains("orphans: 1"), "{stderr}");
    let stdout = String::from_utf8_lossy(&ci_before_strict.stdout);
    assert!(stdout.contains("Blind spots: 1"), "{stdout}");
    assert!(!stdout.contains("CI FAILED"), "{stdout}");
    assert!(!stdout.contains("CI PASSED"), "{stdout}");
}
