//! Negative-path and edge-case contracts — the half of the surface the
//! positive suites don't exercise. Every command must fail with a clear
//! named error (and a `Fix:` hint where the UX contract defines one),
//! never panic, never silently succeed.

use assert_cmd::Command;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn forgeplan() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

fn init_workspace(tmp: &TempDir) {
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();
}

fn new_artifact(tmp: &TempDir, kind: &str, title: &str) -> String {
    let out = forgeplan()
        .args(["new", kind, title, "--allow-duplicate"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "new {kind}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().strip_prefix("ID:").map(str::trim))
        .unwrap_or_else(|| panic!("no ID in new {kind}"))
        .to_string()
}

fn cmd(tmp: &TempDir, args: &[&str]) -> (bool, String, String) {
    let out = forgeplan()
        .args(args)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}
fn workspace_image(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, dir: &Path, image: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                image.push((relative, b"<directory>".to_vec()));
                visit(root, &path, image);
            } else if kind.is_file() {
                image.push((relative, std::fs::read(path).unwrap()));
            } else if kind.is_symlink() {
                image.push((
                    relative,
                    std::fs::read_link(path)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                ));
            }
        }
    }
    let mut image = Vec::new();
    visit(root, root, &mut image);
    image.sort_by(|a, b| a.0.cmp(&b.0));
    image
}

fn seed_index(tmp: &TempDir) {
    let (ok, out, err) = cmd(tmp, &["index"]);
    assert!(ok, "valid config must seed an index: {out}\n{err}");
}

fn write_selector_artifact(
    tmp: &TempDir,
    relative_path: &str,
    kind: &str,
    id: &str,
    slug: &str,
    title: &str,
    body: &str,
) {
    let path = tmp.path().join(".forgeplan").join(relative_path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            "---\nid: {id}\nkind: {kind}\nstatus: draft\ntitle: {title}\nslug: {slug}\ndepth: standard\n---\n\n{body}\n"
        ),
    )
    .unwrap();
}

/// Seed a managed generation, then make the canonical source stale before the
/// tested selector command. Ambiguity adds a second canonical key with the
/// same display id only after that generation was published.
fn stale_selector_workspace(
    tmp: &TempDir,
    ambiguous_kind: Option<&str>,
) -> Vec<(PathBuf, Vec<u8>)> {
    init_workspace(tmp);
    write_selector_artifact(
        tmp,
        "prds/prd-first.md",
        "prd",
        "PRD-001",
        "prd-first",
        "First PRD",
        "indexed body",
    );
    write_selector_artifact(
        tmp,
        "epics/epic-first.md",
        "epic",
        "EPIC-001",
        "epic-first",
        "First epic",
        "indexed body",
    );
    seed_index(tmp);
    write_selector_artifact(
        tmp,
        "prds/prd-first.md",
        "prd",
        "PRD-001",
        "prd-first",
        "First PRD",
        "edited after the index was published",
    );
    match ambiguous_kind {
        Some("prd") => write_selector_artifact(
            tmp,
            "prds/prd-second.md",
            "prd",
            "PRD-001",
            "prd-second",
            "Second PRD",
            "second canonical document",
        ),
        Some("epic") => write_selector_artifact(
            tmp,
            "epics/epic-second.md",
            "epic",
            "EPIC-001",
            "epic-second",
            "Second epic",
            "second canonical document",
        ),
        None => {}
        Some(kind) => panic!("unsupported ambiguous selector kind: {kind}"),
    }
    workspace_image(&tmp.path().join(".forgeplan"))
}

fn selector_command(consumer: &str, selector: &str) -> Vec<String> {
    match consumer {
        "fpf" => vec!["fpf", "check", selector, "--json"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        "dispatch" => vec!["dispatch", "--agents", "1", "--epic", selector, "--json"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        "claim" => vec!["claim", selector, "--agent", "selector-test", "--json"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        _ => unreachable!("known selector consumer"),
    }
}

fn assert_selector_refusal(
    tmp: &TempDir,
    args: &[String],
    selector: &str,
    expected_status: i32,
    candidates: &[&str],
    before: &[(PathBuf, Vec<u8>)],
) {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let output = forgeplan()
        .args(args)
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_status),
        "selector refusal must retain its typed exit status; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "stdout must be one complete JSON error report: {error}\n{}",
                String::from_utf8_lossy(&output.stdout)
            )
        });
    assert!(
        report.get("error").is_some() || report["ok"] == false,
        "the parsed JSON must report an error: {report}"
    );
    let serialized = report.to_string();
    assert!(
        serialized.contains(selector),
        "the typed error must preserve the refused selector {selector:?}: {report}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for candidate in candidates {
        assert!(
            stderr.contains(candidate),
            "V1 ambiguity diagnostics must identify {candidate:?}: {stderr}"
        );
    }
    assert_eq!(
        workspace_image(&tmp.path().join(".forgeplan")),
        before,
        "selector refusal must preserve the complete stale managed workspace image"
    );
}

#[test]
fn read_consumers_refuse_missing_selectors_before_managed_maintenance() {
    for (consumer, selector) in [("fpf", "PRD-404"), ("dispatch", "EPIC-404")] {
        let tmp = TempDir::new().unwrap();
        let before = stale_selector_workspace(&tmp, None);
        let args = selector_command(consumer, selector);
        assert_selector_refusal(&tmp, &args, selector, 3, &[], &before);
    }
}

#[test]
fn read_consumers_refuse_ambiguous_selectors_before_managed_maintenance() {
    for (consumer, selector, kind, candidates) in [
        ("fpf", "PRD-001", "prd", ["prd-first", "prd-second"]),
        (
            "dispatch",
            "EPIC-001",
            "epic",
            ["epic-first", "epic-second"],
        ),
        ("claim", "PRD-001", "prd", ["prd-first", "prd-second"]),
    ] {
        let tmp = TempDir::new().unwrap();
        let before = stale_selector_workspace(&tmp, Some(kind));
        let args = selector_command(consumer, selector);
        assert_selector_refusal(&tmp, &args, selector, 5, &candidates, &before);
    }
}

// ── get ───────────────────────────────────────────────────────────────────

/// `get` on a non-existent id must fail and name the id — not print an empty
/// artifact or panic.
#[test]
fn get_missing_id_errors_with_id() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let (ok, out, err) = cmd(&tmp, &["get", "NOPE-999"]);
    assert!(!ok, "get of a missing id must fail");
    assert!(
        out.contains("NOPE-999") || err.contains("NOPE-999") || err.contains("not found"),
        "error must name the missing id; got:\n{out}\nerr:\n{err}"
    );
}

/// `get` on a malformed id (no kind-number shape) must fail cleanly.
#[test]
fn get_malformed_id_errors() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let (ok, _out, _err) = cmd(&tmp, &["get", "not-an-id"]);
    assert!(!ok, "malformed id must fail");
}

/// `get --json` on a missing id emits a JSON error shape, not a plain-text
/// crash — the machine-consumption contract.
#[test]
fn get_missing_id_json_is_parseable() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let (ok, out, _err) = cmd(&tmp, &["get", "NOPE-999", "--json"]);
    // --json contract must survive the error path: stdout stays a JSON
    // envelope `{ok:false,error:...}` so callers can still parse a result
    // object. Plain `Error:` text on stdout is a bug — the flag asked for
    // machine output.
    let envelope: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|_| {
        panic!("--json must produce a JSON envelope even on error; got:\n{out}")
    });
    assert_eq!(envelope["ok"], false, "envelope must report failure: {out}");
    assert!(
        envelope["error"]
            .as_str()
            .unwrap_or("")
            .contains("NOPE-999"),
        "error must name the bad selector; got:\n{out}"
    );
    assert!(!ok, "get of a missing id must exit non-zero");
}

/// `link` with a bogus relation name must fail naming valid relations.
#[test]
fn link_rejects_invalid_relation() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    let a = new_artifact(&tmp, "prd", "A");
    let b = new_artifact(&tmp, "adr", "B");

    let (ok, _out, err) = cmd(&tmp, &["link", &a, &b, "--relation", "bogus"]);
    assert!(!ok, "bogus relation must fail");
    assert!(
        err.contains("informs") || err.contains("based_on") || err.contains("relation"),
        "error must hint valid relations; got:\n{err}"
    );
}

/// `link` a non-existent source or target must fail — no phantom edge.
#[test]
fn link_missing_endpoint_errors() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    let a = new_artifact(&tmp, "prd", "A");

    let (ok, _out, _err) = cmd(&tmp, &["link", &a, "NOPE-999", "--relation", "informs"]);
    assert!(!ok, "link to missing target must fail");

    let (ok, _out, _err) = cmd(&tmp, &["link", "NOPE-999", &a, "--relation", "informs"]);
    assert!(!ok, "link from missing source must fail");
}

/// `unlink` on a pair that was never linked must fail or report "no such
/// link" — not silently succeed.
#[test]
fn unlink_nonexistent_edge_reports() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    let a = new_artifact(&tmp, "prd", "A");
    let b = new_artifact(&tmp, "adr", "B");

    let (ok, out, err) = cmd(&tmp, &["unlink", &a, &b, "--relation", "informs"]);
    let all = format!("{out}{err}");
    assert!(
        !ok || all.contains("no") || all.contains("not") || all.contains("link"),
        "unlink of a non-existent edge must report the absence; got ok={ok}:\n{all}"
    );
}

// ── new ───────────────────────────────────────────────────────────────────

/// `new` on an identical title+kind must not silently produce a shadow
/// artifact — the collision must be visible in the output. Whether the
/// engine refuses or warns is policy; the observable contract is that
/// the user sees the collision, not a clean "Created:".
#[test]
fn new_duplicate_surfaces_collision() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    new_artifact(&tmp, "note", "Same Title");

    let (_ok, out, err) = cmd(&tmp, &["new", "note", "Same Title"]);
    let all = format!("{out}{err}");
    assert!(
        all.contains("duplicate")
            || all.contains("exists")
            || all.contains("collision")
            || all.contains("Same Title"),
        "duplicate creation must surface the collision in output; got:\n{all}"
    );
}

// ── delete ────────────────────────────────────────────────────────────────

/// `delete` on a missing id must fail naming the id.
#[test]
fn delete_missing_id_errors() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let (ok, _out, err) = cmd(&tmp, &["delete", "NOPE-999"]);
    assert!(!ok, "delete of a missing id must fail");
    assert!(
        err.contains("NOPE-999") || err.contains("not found") || err.contains("not a valid"),
        "error must name the id; got:\n{err}"
    );
}

// ── activate / validate gates ─────────────────────────────────────────────

/// `activate` on a draft with unfilled MUST sections must be refused with
/// the validation gate, not flip the status silently.
#[test]
fn activate_unfilled_draft_is_refused() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    let prd = new_artifact(&tmp, "prd", "Unfilled PRD");

    let (ok, out, err) = cmd(&tmp, &["activate", &prd]);
    let all = format!("{out}{err}");
    assert!(
        !ok || all.contains("MUST")
            || all.contains("validate")
            || all.contains("gate")
            || all.contains("section"),
        "unfilled draft must be refused at the gate; got ok={ok}:\n{all}"
    );
}

/// `validate` on a missing id fails; on a draft it reports the missing
/// MUST sections by name.
#[test]
fn validate_reports_missing_sections() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    let prd = new_artifact(&tmp, "prd", "Empty PRD");

    let (ok, _out, _err) = cmd(&tmp, &["validate", "NOPE-999"]);
    assert!(!ok, "validate of a missing id must fail");

    let (_, out, _) = cmd(&tmp, &["validate", &prd]);
    assert!(
        out.contains("MUST")
            || out.contains("missing")
            || out.contains("section")
            || out.contains("Problem")
            || out.contains("draft"),
        "validate must report the missing sections; got:\n{out}"
    );
}

// ── workspace boundary ────────────────────────────────────────────────────

/// Commands run outside a `.forgeplan` workspace must fail with a clear
/// "no workspace" error — not silently create state.
#[test]
fn commands_fail_outside_workspace() {
    let tmp = TempDir::new().unwrap();
    // No init — bare directory.
    for args in [
        vec!["list"],
        vec!["new", "prd", "X"],
        vec!["get", "PRD-001"],
        vec!["health"],
    ] {
        let out = forgeplan()
            .args(&args)
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "{args:?} outside a workspace must fail; got:\n{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            all.contains("forgeplan")
                || all.contains("workspace")
                || all.contains("init")
                || all.contains("found"),
            "{args:?} error must name the missing workspace; got:\n{all}"
        );
    }
}

// ── scan-import edge cases ────────────────────────────────────────────────

/// `scan-import --dry-run` on a nonexistent in-root path must fail or report
/// zero candidates — not fabricate results.
#[test]
fn scan_import_handles_missing_dir() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let (ok, out, err) = cmd(&tmp, &["scan-import", "--path", "no-such-dir", "--dry-run"]);
    let all = format!("{out}{err}");
    assert!(
        !ok || all.contains("0")
            || all.contains("no")
            || all.contains("empty")
            || all.contains("not found"),
        "scan of a missing dir must report emptiness; got ok={ok}:\n{all}"
    );
}

// ── index on a broken workspace ───────────────────────────────────────────

/// `index` with a corrupted `.forgeplan/` structure must report the
/// corruption, not panic mid-pass.
#[test]
fn index_reports_corrupt_workspace() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    // Corrupt the config so the index pass can't read it.
    std::fs::write(
        tmp.path().join(".forgeplan/config.yaml"),
        "{{{{not valid yaml: [unclosed",
    )
    .unwrap();

    let (ok, out, err) = cmd(&tmp, &["index"]);
    let all = format!("{out}{err}");
    assert!(
        !ok || all.contains("config") || all.contains("error") || all.contains("yaml"),
        "corrupt config must surface an error; got ok={ok}:\n{all}"
    );
}

/// Full config validation rejects every malformed entry before bootstrap
/// changes the seeded index or any workspace file.
#[test]
fn index_rejects_invalid_config_without_persistent_index_state() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    seed_index(&tmp);
    let config_path = tmp.path().join(".forgeplan/config.yaml");
    let invalid = [
        b"".as_slice(),
        b"{{{{not valid yaml: [unclosed",
        b"integrity:\n  duplicate_threshold: 2\n",
        b"embedding:\n  chunk_size: wrong-type\n",
    ];
    for config in invalid {
        std::fs::write(&config_path, config).unwrap();
        let before = workspace_image(&tmp.path().join(".forgeplan"));
        let (ok, out, err) = cmd(&tmp, &["index"]);
        assert!(
            !ok,
            "invalid config must refuse index bootstrap: {out}\n{err}"
        );
        assert!(
            format!("{out}{err}").contains("config.yaml"),
            "the refusal must identify config.yaml: {out}\n{err}",
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), config);
        assert_eq!(
            workspace_image(&tmp.path().join(".forgeplan")),
            before,
            "invalid config refusal must preserve CURRENT, marker, tables, ledger, and all workspace files",
        );
    }
}

/// `index` must fail closed when `.forgeplan/config.yaml` exists but is not a
/// readable file. The old `is_file()` gate read a directory or a broken
/// symlink as "no config" and indexed under silent defaults — a TOCTOU-adjacent
/// hole, because the gate's own probe disagreed with what the loader would do.
/// The contract: any on-disk entry named `config.yaml` (anything but a
/// `NotFound` at the path itself) is handed to the loader, whose error fails
/// the pass and names the file.
#[test]
fn index_fails_when_config_yaml_is_a_directory() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    seed_index(&tmp);

    let config = tmp.path().join(".forgeplan/config.yaml");
    if config.exists() {
        std::fs::remove_file(&config).unwrap();
    }
    std::fs::create_dir(&config).unwrap();
    let before = workspace_image(&tmp.path().join(".forgeplan"));

    let (ok, out, err) = cmd(&tmp, &["index"]);
    assert!(
        !ok,
        "index must fail when config.yaml is a directory; got success:\n{out}\n{err}"
    );
    let all = format!("{out}{err}");
    assert!(
        all.contains("config.yaml"),
        "the failure must name config.yaml; got:\n{all}"
    );
    assert_eq!(
        workspace_image(&tmp.path().join(".forgeplan")),
        before,
        "directory config refusal must preserve the seeded workspace image",
    );
}

/// A dangling `config.yaml` symlink exists on disk even though `stat` (and
/// therefore `is_file`) reports nothing — the gate must use the existence of
/// the entry, not of its target. The loader's `NotFound` on the broken target
/// is then an error the pass surfaces, not a licence to skip config loading.
#[cfg(unix)]
#[test]
fn index_fails_when_config_yaml_is_a_broken_symlink() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);
    seed_index(&tmp);

    let config = tmp.path().join(".forgeplan/config.yaml");
    if config.exists() {
        std::fs::remove_file(&config).unwrap();
    }
    std::os::unix::fs::symlink(tmp.path().join(".forgeplan/does-not-exist.yaml"), &config).unwrap();
    let before = workspace_image(&tmp.path().join(".forgeplan"));

    let (ok, out, err) = cmd(&tmp, &["index"]);
    assert!(
        !ok,
        "index must fail when config.yaml is a broken symlink; got success:\n{out}\n{err}"
    );
    let all = format!("{out}{err}");
    assert!(
        all.contains("config.yaml"),
        "the failure must name config.yaml; got:\n{all}"
    );
    assert_eq!(
        workspace_image(&tmp.path().join(".forgeplan")),
        before,
        "broken symlink config refusal must preserve the seeded workspace image",
    );
}

/// The fail-closed rule covers entries that exist; an absent `config.yaml`
/// keeps the legacy behaviour — a workspace restored from markdown alone must
/// still index (defaults, no config-driven embedding profile).
#[test]
fn index_succeeds_when_config_yaml_is_absent() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let config = tmp.path().join(".forgeplan/config.yaml");
    if config.exists() {
        std::fs::remove_file(&config).unwrap();
    }

    let (ok, out, err) = cmd(&tmp, &["index"]);
    assert!(
        ok,
        "index must succeed without config.yaml; got failure:\n{out}\n{err}"
    );
}

// ── reporting --json surface (issue #571) ───────────────────────────────

/// `status --json` is the flagship of the issue-#571 reporting set: stdout
/// must be a single JSON object with the MCP-mirroring keys (project,
/// workspace, total, by_kind, by_status, _next_action) — never the text
/// dashboard. Pinning `status` exercises both the new flag and the
/// workspace-empty success path.
#[test]
fn status_json_emits_parseable_report() {
    let tmp = TempDir::new().unwrap();
    init_workspace(&tmp);

    let (ok, out, err) = cmd(&tmp, &["status", "--json"]);
    assert!(
        ok,
        "status --json must succeed on an init'd workspace; err:\n{err}"
    );
    let report: serde_json::Value = serde_json::from_str(out.trim())
        .unwrap_or_else(|_| panic!("status --json must emit one JSON object; got:\n{out}"));
    for key in [
        "project",
        "workspace",
        "total",
        "by_kind",
        "by_status",
        "_next_action",
    ] {
        assert!(
            report.get(key).is_some(),
            "status --json must carry `{key}` (MCP StatusResponse shape); got:\n{out}"
        );
    }
    assert!(
        report["total"].is_number(),
        "total must be a number; got:\n{out}"
    );
}
