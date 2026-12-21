//! Local compatibility of the ordinary CLI surfaces AFTER `forgeplan index`
//! hands `.forgeplan/lance/` to the Constellation protocol (S1-R1).
//!
//! Before the cutover, `health` / `journal` / `decay` / `drift` / `anomalies`
//! / `release-notes` / `blindspots` / `status` all went through
//! `common::open_store`, which refuses outright once the index is migrated:
//! the legacy `artifacts.lance` is retired on purpose, and opening it would
//! recreate it. These tests pin the behaviour that replaced the refusal —
//! the same concrete values a legacy workspace produces, no retired table,
//! and an honest error when the capture itself cannot be read.
//!
//! Every case drives the real binary in a temp workspace. No mock, no fixture
//! index, no pre-baked JSON.

use assert_cmd::Command;
use tempfile::TempDir;

fn forgeplan() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

/// `init -y` — a legacy-layout workspace (no `CURRENT.json`).
fn init_legacy() -> TempDir {
    let tmp = TempDir::new().unwrap();
    forgeplan()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();
    tmp
}

/// `init -y` + `index` — the constellation-managed layout, with the same
/// artifact bytes on disk.
fn init_migrated() -> TempDir {
    let tmp = init_legacy();
    forgeplan()
        .args(["index"])
        .current_dir(tmp.path())
        .assert()
        .success();
    assert!(
        tmp.path().join(".forgeplan/lance/CURRENT.json").exists(),
        "forgeplan index must publish CURRENT.json — otherwise this is not \
         the migrated layout these tests claim to cover"
    );
    tmp
}

fn ws_of(root: &std::path::Path) -> std::path::PathBuf {
    root.join(".forgeplan")
}

fn artifact(root: &std::path::Path, rel: &str, body: &str) -> std::path::PathBuf {
    let path = ws_of(root).join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
    path
}

fn run(root: &std::path::Path, args: &[&str]) -> (bool, String, String) {
    let out = forgeplan().args(args).current_dir(root).output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_ok(root: &std::path::Path, args: &[&str]) -> String {
    let (ok, stdout, stderr) = run(root, args);
    assert!(ok, "`forgeplan {}` failed: {stderr}", args.join(" "));
    stdout
}

fn run_json(root: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let stdout = run_ok(root, args);
    serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!(
            "`forgeplan {}` did not emit JSON ({e}): {stdout}",
            args.join(" ")
        )
    })
}

/// The tables under `.forgeplan/lance` as they stand right now.
///
/// Taken **before** a command so the retired-table check can be "did this
/// command add one", not "does one exist". `init -y` runs `LanceStore::init`,
/// which creates `evidence.lance` before `forgeplan index` ever runs, and the
/// Constellation migration only renames aside the tables in `LEGACY_TABLES`
/// (`artifacts`, `relations`, the old `sections`), so `evidence.lance`
/// legitimately outlives the cutover. The absolute form of the assertion —
/// "no retired table exists" — was therefore false in the fixture itself,
/// before any command ran, and could not distinguish a command that reopened
/// the legacy store from one that did not.
fn lance_tables(root: &std::path::Path) -> Vec<String> {
    inventory(&ws_of(root).join("lance"))
}

/// No command under test added a legacy table to a migrated workspace.
///
/// The forbidden set is unchanged — `artifacts.lance`, `evidence.lance`,
/// `relations.lance` — because the regression being guarded against is a
/// command *creating* one of them, not the fixture having one already. A table
/// present in `before` is the fixture's; a table present now and absent from
/// `before` is the command's.
fn assert_no_retired_tables_added(root: &std::path::Path, before: &[String]) {
    let lance = ws_of(root).join("lance");
    for legacy in ["artifacts.lance", "evidence.lance", "relations.lance"] {
        assert!(
            !lance.join(legacy).exists() || before.iter().any(|name| name == legacy),
            "{legacy} appeared under {} while the command ran; baseline was {before:?}, now {:?}",
            lance.display(),
            inventory(&lance)
        );
    }
}

/// A markdown inventory, so the "nothing changed" assertions compare a real
/// list instead of an empty string.
fn inventory(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in rd.flatten() {
        out.push(entry.file_name().to_string_lossy().to_string());
    }
    out.sort();
    out
}

/// Run a git command in `root`, failing the test on a non-zero exit.
///
/// Release notes are built from a real `git log` walk: without committed
/// history and an explicit ref range, the walker has nothing to classify and
/// the command's success says nothing about the migrated read path.
fn git(root: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        // Identity is set per invocation so the test never depends on, or
        // mutates, the developer's global git config.
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .unwrap_or_else(|e| panic!("git {args:?} could not run: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Turn the tempdir into a git repository with one commit tagged `v0.1.0`, so
/// `--since v0.1.0` is a real range with real artifacts in it.
fn init_git_history(root: &std::path::Path) {
    git(root, &["init", "-q"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "initial"]);
    git(root, &["tag", "v0.1.0"]);
}

/// Seed a workspace with a PRD linked to an evidence pack plus one orphan
/// RFC.
///
/// Both layouts must hold the SAME population, not merely the same bytes:
/// the legacy layout enumerates LanceDB rows while the migrated one captures
/// the files. Writing markdown and stopping would leave the legacy side empty,
/// so every parity assertion would be comparing two different sets.
///
/// `forgeplan reindex` is the supported files-first command that fills the
/// legacy rows from the markdown — exactly the ordinary mutation an operator
/// would run.
fn seed_artifacts(root: &std::path::Path) {
    artifact(
        root,
        "prds/PRD-001-auth-rewrite.md",
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth rewrite\n\
         slug: prd-auth-rewrite\ndepth: standard\n\
         links:\n  - target: EVID-001\n    relation: informs\n---\n\n\
         ## Summary\n\nRewrite authentication.\n",
    );
    artifact(
        root,
        "evidence/EVID-001-stress-run.md",
        "---\nid: EVID-001\nkind: evidence\nstatus: active\ntitle: Stress run\n\
         depth: standard\n---\n\nverdict: supports\ncongruence_level: 3\n\
         evidence_type: measurement\n",
    );
    artifact(
        root,
        "rfcs/RFC-002-wire-format.md",
        "---\nid: RFC-002\nkind: rfc\nstatus: draft\ntitle: Wire format\ndepth: standard\n---\n\n## Summary\n\nUnrelated.\n",
    );
    populate_legacy_index(root);
}

/// Project the markdown into the legacy rows so a legacy-layout workspace
/// answers from the same population the migrated one captures.
///
/// Skipped on a migrated workspace: there the capture IS the file set, and
/// `reindex` is deliberately refused there rather than resurrecting the
/// retired tables.
fn populate_legacy_index(root: &std::path::Path) {
    if ws_of(root).join("lance/CURRENT.json").exists() {
        return;
    }
    let (ok, stdout, stderr) = run(root, &["reindex"]);
    assert!(ok, "reindex failed while seeding: {stderr}");
    // A zero exit code is not proof the legacy rows exist: `reindex` reports a
    // per-artifact failure as a `WARN … create failed` line, counts it, and
    // still exits 0. That is the right behaviour for a bulk command and the
    // wrong thing for a fixture to treat as success — an unpopulated legacy
    // side then reads as "the two layouts disagree" instead of "the seed never
    // worked". Checked here so the fixture fails where the cause is.
    assert!(
        !stdout.contains("create failed"),
        "reindex reported a failed projection, so the legacy side is empty and every parity \
         assertion below would compare against nothing. stdout: {stdout}"
    );
    assert!(
        !stderr.contains("create failed"),
        "reindex reported a failed projection on stderr. stderr: {stderr}"
    );
}

/// The same fixture plus one relation whose target does not exist — an
/// `orphan_link`, severity High, independent of any clock so the comparison
/// between layouts is deterministic.
fn seed_artifacts_with_dangling_link(root: &std::path::Path) {
    artifact(
        root,
        "prds/PRD-001-auth-rewrite.md",
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth rewrite\n\
         slug: prd-auth-rewrite\ndepth: standard\n\
         links:\n  - target: EVID-001\n    relation: informs\n\
         ---\n\n## Summary\n\nRewrite authentication.\n",
    );
    artifact(
        root,
        "evidence/EVID-001-stress-run.md",
        "---\nid: EVID-001\nkind: evidence\nstatus: active\ntitle: Stress run\n\
         depth: standard\n---\n\nverdict: supports\ncongruence_level: 3\n\
         evidence_type: measurement\n",
    );
    artifact(
        root,
        "rfcs/RFC-002-wire-format.md",
        "---\nid: RFC-002\nkind: rfc\nstatus: draft\ntitle: Wire format\ndepth: standard\n\
         links:\n  - target: PRD-404\n    relation: refines\n---\n\n## Summary\n\nPoints at an artifact that is not there.\n",
    );
    populate_legacy_index(root);
}

/// A linked ADR plus a note with no evidence — the two shapes the decision
/// journal actually contains (`DECISION_KINDS_JOURNAL` is adr/note/problem/
/// solution, not prd/rfc).
fn seed_decision_artifacts(root: &std::path::Path) {
    artifact(
        root,
        "adrs/ADR-030-storage.md",
        "---\nid: ADR-030\nkind: adr\nstatus: active\ntitle: Use Postgres\ndepth: standard\n\
         links:\n  - target: EVID-030\n    relation: based_on\n---\n\n## Decision\n\nPostgres.\n",
    );
    artifact(
        root,
        "evidence/EVID-030-measure.md",
        "---\nid: EVID-030\nkind: evidence\nstatus: active\ntitle: Load run\ndepth: standard\n\
         ---\n\nverdict: supports\ncongruence_level: 3\nevidence_type: measurement\n",
    );
    artifact(
        root,
        "notes/NOTE-031-followup.md",
        "---\nid: NOTE-031\nkind: note\nstatus: draft\ntitle: Follow up\ndepth: standard\n---\n\nLater.\n",
    );
    populate_legacy_index(root);
}

// ── report readers answer on the migrated layout ──────────────────────────

#[test]
fn health_reports_the_same_verdict_before_and_after_index() {
    let legacy = init_legacy();
    let migrated = init_migrated();
    for root in [legacy.path(), migrated.path()] {
        seed_artifacts(root);
    }

    let baseline = lance_tables(migrated.path());
    let before = run_json(legacy.path(), &["health", "--json"]);
    let after = run_json(migrated.path(), &["health", "--json"]);

    assert_eq!(
        after["verdict"], before["verdict"],
        "the migrated layout must reach the same verdict as the legacy one"
    );
    assert_eq!(after["total"], before["total"], "artifact count differs");
    assert_eq!(
        after["by_status"], before["by_status"],
        "status buckets differ between layouts"
    );
    // The linked PRD must not be reported as a blind spot on either layout.
    assert!(
        after["blind_spots"]
            .as_array()
            .map(|b| b.is_empty())
            .unwrap_or(false),
        "a PRD linked to evidence is not a blind spot, got {}",
        after["blind_spots"]
    );
    // `by_kind` is a real, non-empty dashboard on both, and the PRD count
    // is 1 in each — the counts are the values, not just the presence.
    let prd_count = |v: &serde_json::Value| -> u64 {
        v["by_kind"]
            .as_array()
            .expect("by_kind is a list of {kind,count}")
            .iter()
            .find(|e| e["kind"] == "prd")
            .and_then(|e| e["count"].as_u64())
            .unwrap_or(0)
    };
    assert_eq!(prd_count(&after), 1, "by_kind: {}", after["by_kind"]);
    assert_eq!(prd_count(&before), prd_count(&after));
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn health_strict_still_fires_on_a_migrated_workspace() {
    // The verdict contract must survive the cutover, not just the display:
    // an orphan RFC is a critical signal on both layouts.
    let migrated = init_migrated();
    seed_artifacts(migrated.path());

    let out = forgeplan()
        .args(["health", "--strict"])
        .current_dir(migrated.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "--strict must exit 1 on an orphan; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn journal_lists_the_linked_decision_after_index() {
    let migrated = init_migrated();
    seed_decision_artifacts(migrated.path());
    let baseline = lance_tables(migrated.path());

    let stdout = run_ok(migrated.path(), &["journal"]);
    assert!(
        stdout.contains("ADR-030"),
        "a linked ADR must appear in the journal, got: {stdout}"
    );
    assert!(
        !stdout.contains("RFC-002"),
        "an RFC is not a journal decision kind, got: {stdout}"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn journal_kind_filter_matches_the_same_records_after_index() {
    let migrated = init_migrated();
    seed_decision_artifacts(migrated.path());

    // The flag is `--type`; an ADR filter returns the ADR and not the note.
    let adr = run_ok(migrated.path(), &["journal", "--type", "adr"]);
    assert!(adr.contains("ADR-030"), "got: {adr}");
    assert!(
        !adr.contains("NOTE-031"),
        "--type adr returned a note: {adr}"
    );
    let note = run_ok(migrated.path(), &["journal", "--type", "note"]);
    assert!(note.contains("NOTE-031"), "got: {note}");
    assert!(
        !note.contains("ADR-030"),
        "--type note returned an ADR: {note}"
    );
}

#[test]
fn blindspots_sees_the_orphan_after_index() {
    let migrated = init_migrated();
    seed_artifacts(migrated.path());
    let baseline = lance_tables(migrated.path());

    let stdout = run_ok(migrated.path(), &["blindspots"]);
    assert!(
        stdout.contains("RFC-002"),
        "the unlinked RFC must be reported as an orphan, got: {stdout}"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn decay_reports_no_decay_for_current_evidence_after_index() {
    let migrated = init_migrated();
    seed_artifacts(migrated.path());

    let (ok, stdout, stderr) = run(migrated.path(), &["decay"]);
    assert!(ok, "decay failed: {stderr}");
    assert!(
        stdout.contains("No evidence decay detected"),
        "an unexpired evidence pack must not be reported as decayed, got: {stdout}"
    );
}

#[test]
fn drift_runs_after_index_and_reports_the_decision_it_checked() {
    // Drift only inspects an ACTIVE ADR/RFC that declares Affected Files, so
    // the fixture must be one of those — otherwise the assertion would pass
    // on an empty list and prove nothing.
    let migrated = init_migrated();
    artifact(
        migrated.path(),
        "adrs/ADR-010-storage.md",
        "---\nid: ADR-010\nkind: adr\nstatus: active\ntitle: Use Postgres\ndepth: standard\n\
         ---\n\n## Affected Files\n\n- src/db.rs\n",
    );

    let baseline = lance_tables(migrated.path());
    let payload = run_json(migrated.path(), &["drift", "--json"]);
    let reports = payload["reports"].as_array().expect("reports array");
    let ids: Vec<&str> = reports.iter().filter_map(|r| r["id"].as_str()).collect();
    assert!(
        ids.contains(&"ADR-010"),
        "an active ADR with an Affected Files section must be drift-checked, got {payload}"
    );
    // Outside a git repository nothing is stale; the check still completes.
    assert!(
        reports
            .iter()
            .find(|r| r["id"] == "ADR-010")
            .and_then(|r| r["is_stale"].as_bool())
            .is_some(),
        "the report must state staleness explicitly, got {payload}"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn anomalies_run_after_index_and_detect_the_same_thing_as_before_index() {
    // The comparison is against the LEGACY workspace, not a hard-coded count:
    // what matters is that the migrated layout computes the same detection.
    let legacy = init_legacy();
    let migrated = init_migrated();
    for root in [legacy.path(), migrated.path()] {
        seed_artifacts_with_dangling_link(root);
    }

    // The dangling edge exists on **both** sides in the markdown, but only the
    // legacy side can hold it in its rows: `reindex` prunes a relation whose
    // target is absent, while the migrated capture publishes `links:`
    // verbatim and flags the orphan. So the legacy fixture has to be given the
    // edge back after `populate_legacy_index` — before that, a repeat `reindex`
    // would cut it again, which is why this runs here and not inside the seed
    // helper. Without it the legacy side reports no `orphan_link` and the
    // comparison below fails on a real, intended difference between the two
    // layouts rather than on a defect.
    //
    // Gated on the same predicate `populate_legacy_index` uses, so it applies
    // to the legacy workspace only and leaves the migrated one untouched.
    if !ws_of(legacy.path()).join("lance/CURRENT.json").exists() {
        run_ok(
            legacy.path(),
            &[
                "link",
                "RFC-002",
                "PRD-404",
                "--relation",
                "refines",
                "--replace",
            ],
        );
    }

    let baseline = lance_tables(migrated.path());
    let before = run_json(legacy.path(), &["anomalies", "--json"]);
    let after = run_json(migrated.path(), &["anomalies", "--json"]);

    for field in ["anomalies", "total", "by_severity", "by_tier"] {
        assert!(
            after.get(field).is_some(),
            "anomalies must keep its shape on the migrated layout, missing {field}: {after}"
        );
    }
    let kinds = |v: &serde_json::Value| -> Vec<String> {
        let mut k: Vec<String> = v["anomalies"]
            .as_array()
            .expect("anomalies list")
            .iter()
            .map(|a| a["kind"].as_str().unwrap_or("?").to_string())
            .collect();
        k.sort();
        k
    };
    assert_eq!(
        kinds(&after),
        kinds(&before),
        "the migrated layout must detect the same anomalies as the legacy one"
    );
    assert!(
        kinds(&after).iter().any(|k| k == "orphan_link"),
        "a relation to PRD-404, which does not exist, must be detected, got {after}"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn status_counts_the_same_artifacts_after_index() {
    let legacy = init_legacy();
    let migrated = init_migrated();
    for root in [legacy.path(), migrated.path()] {
        seed_artifacts(root);
    }

    let baseline = lance_tables(migrated.path());
    let before = run_ok(legacy.path(), &["status"]);
    let after = run_ok(migrated.path(), &["status"]);

    let count = |s: &str| -> String {
        s.lines()
            .find(|l| l.contains("Artifacts:"))
            .unwrap_or_else(|| panic!("no artifact count in: {s}"))
            .trim()
            .to_string()
    };
    assert_eq!(count(&after), count(&before));
    assert!(after.contains("prd"), "by-kind breakdown missing: {after}");
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn release_notes_build_real_classifications_after_index() {
    // Release notes are produced by a real `git log` walk between two refs.
    // Without committed history and an explicit range there is nothing to
    // classify, and "the command exited 0" would prove nothing about the
    // migrated read path.
    let migrated = init_migrated();
    init_git_history(migrated.path());
    // Touch one artifact AFTER the tag, then amend nothing — the range
    // v0.1.0..HEAD now contains a real change to a real artifact.
    artifact(
        migrated.path(),
        "rfcs/RFC-002-wire-format.md",
        "---\nid: RFC-002\nkind: rfc\nstatus: active\ntitle: Wire format\ndepth: standard\n\
         ---\n\n## Summary\n\nChanged after the tag.\n",
    );
    git(migrated.path(), &["add", "-A"]);
    git(migrated.path(), &["commit", "-q", "-m", "wire format"]);

    let baseline = lance_tables(migrated.path());
    let payload = run_json(
        migrated.path(),
        &["release-notes", "--since", "v0.1.0", "--output", "json"],
    );
    assert_eq!(
        payload["since"], "v0.1.0",
        "the explicit --since range must be echoed, got {payload}"
    );
    // An active RFC that changed after the tag classifies into `changed`.
    let changed = payload["changed"]
        .as_array()
        .unwrap_or_else(|| panic!("`changed` must be a list, got {payload}"));
    assert!(
        changed.iter().any(|e| e["id"] == "RFC-002"),
        "the artifact changed since the tag must be classified, got {payload}"
    );
    assert!(
        payload["total"].as_u64().unwrap_or(0) > 0,
        "a non-empty range must produce entries, got {payload}"
    );
    assert!(
        !stderr_mentions_retired_store(migrated.path()),
        "release-notes fell back to the retired store"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

/// Run release-notes once and report whether its stderr names the retired
/// dataset — the error the migration exists to remove.
fn stderr_mentions_retired_store(root: &std::path::Path) -> bool {
    let (_, _out, stderr) = run(root, &["release-notes", "--since", "v0.1.0"]);
    stderr.contains("artifacts.lance was not found")
}

#[test]
fn index_prints_the_real_sections_version_and_never_a_placeholder() {
    // The three tables are always pinned, so `sections@v-` is a state the
    // index can no longer be in. The same holds for the verification line:
    // a staged pass must report the version it actually pinned.
    let migrated = init_migrated();
    seed_artifacts(migrated.path());

    let stdout = run_ok(migrated.path(), &["index"]);

    let tables = stdout
        .lines()
        .find(|l| l.contains("artifacts@v"))
        .unwrap_or_else(|| panic!("no tables line in: {stdout}"));
    assert!(
        !tables.contains("sections@v-"),
        "the sections version must be printed, not a `-` placeholder: {tables}"
    );
    // The real version is a positive integer — this pins that the value is
    // read from the outcome, not merely that the placeholder is gone.
    let sections_version = tables
        .split("sections@v")
        .nth(1)
        .unwrap()
        .trim()
        .parse::<u64>()
        .unwrap_or_else(|e| panic!("sections version is not a number ({e}): {tables}"));
    assert!(
        sections_version > 0,
        "the pinned sections version must be positive, got {tables}"
    );

    // The verification line, when present, carries a version too.
    if let Some(verified) = stdout
        .lines()
        .find(|l| l.trim_start().starts_with("verified:"))
    {
        assert!(
            !verified.contains("sections v-"),
            "the verification line must not report an absent sections version: {verified}"
        );
    }
}

// ── the failure side: a capture that cannot be read must say so ────────────

#[test]
fn a_corrupt_current_pointer_is_an_error_not_an_empty_report() {
    let migrated = init_migrated();
    seed_artifacts(migrated.path());

    // Corrupt the published pointer, not the workspace.
    std::fs::write(
        ws_of(migrated.path()).join("lance/CURRENT.json"),
        "{ not json",
    )
    .unwrap();

    for cmd in [
        vec!["health", "--json"],
        vec!["journal"],
        vec!["decay"],
        vec!["anomalies", "--json"],
    ] {
        let (ok, stdout, stderr) = run(migrated.path(), &cmd);
        assert!(
            !ok,
            "`forgeplan {}` reported success on a corrupt CURRENT pointer: {stdout}",
            cmd.join(" ")
        );
        assert!(
            !stdout.contains("\"total\": 0") && !stdout.contains("No decision artifacts"),
            "`forgeplan {}` degraded a read failure into an empty report: {stdout}",
            cmd.join(" ")
        );
        assert!(
            !stderr.is_empty(),
            "`forgeplan {}` failed silently: {cmd:?}",
            cmd.join(" ")
        );
    }
}

// ── session/discover surfaces touch no artifact index ──────────────────────

#[test]
fn discover_sessions_start_list_and_complete_on_a_migrated_workspace() {
    let migrated = init_migrated();
    // Taken before any command: `init -y` already created `evidence.lance`, so
    // "no retired table exists" is false here before `discover` runs anything.
    let baseline = lance_tables(migrated.path());

    run_ok(migrated.path(), &["discover", "start", "demo"]);
    let listed = run_ok(migrated.path(), &["discover", "list"]);
    assert!(
        listed.contains("demo"),
        "the started session must be listed, got: {listed}"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);

    // `show` / `complete` need the session id the start printed.
    let id = listed
        .lines()
        .find_map(|l| {
            let trimmed = l.trim();
            trimmed
                .split_whitespace()
                .next()
                .filter(|tok| tok.starts_with("disc-"))
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("no session id in: {listed}"));

    let shown = run_ok(migrated.path(), &["discover", "show", &id]);
    assert!(shown.contains("demo"), "got: {shown}");
    run_ok(migrated.path(), &["discover", "complete", &id]);
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

// ── scan-import on the migrated layout ─────────────────────────────────────

#[test]
fn a_dry_run_refuses_without_a_lock_file_and_does_not_create_one() {
    // The strongest form of "dry-run changes nothing": on a LEGACY layout the
    // mutation opener would run `LanceStore::open`, which migrates schema.
    // Removing `.lock` first makes a lock-taking preview observable as a new
    // file.
    let legacy = init_legacy();
    std::fs::create_dir_all(legacy.path().join("docs")).unwrap();
    std::fs::write(
        legacy.path().join("docs/ADR-060-preview.md"),
        "---\nkind: adr\nid: ADR-060\ntitle: Preview\nstatus: accepted\n---\n# Preview\n",
    )
    .unwrap();
    let lock_file = ws_of(legacy.path()).join(".lock");
    let _ = std::fs::remove_file(&lock_file);
    let (success, _stdout, _stderr) = run(legacy.path(), &["scan-import", "--dry-run"]);
    assert!(!success);
    assert!(!lock_file.exists(), "refusal created the missing lock");
}

#[test]
fn scan_import_dry_run_changes_nothing_on_a_migrated_workspace() {
    let migrated = init_migrated();
    // Before the command: the fixture already owns the `evidence.lance` that
    // `init -y`'s `LanceStore::init` created, so the check is "the dry run
    // added no retired table", not "none exists".
    let baseline = lance_tables(migrated.path());
    let source = migrated.path().join("docs/external.md");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let original = "---\nkind: adr\nid: ADR-050\ntitle: External doc\nstatus: accepted\n\
                     author: Ada\nreview_owner: platform-team\n\
                     links:\n  - target: PRD-001\n    relation: informed_by\n\
                     ---\n## Decision\n\nUse the capture.\n";
    std::fs::write(&source, original).unwrap();
    let lock_file = ws_of(migrated.path()).join(".lock");
    assert!(lock_file.exists(), "init must provide the admission lock");
    let before = inventory(&ws_of(migrated.path()));
    let stdout = run_ok(migrated.path(), &["scan-import", "--dry-run"]);
    assert!(
        stdout.contains("ADR-050"),
        "dry-run must preview the document it would import, got: {stdout}"
    );
    assert_eq!(
        inventory(&ws_of(migrated.path())),
        before,
        "dry-run created something in the workspace"
    );
    assert!(
        lock_file.exists(),
        "dry-run must preserve the admission lock"
    );
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        original,
        "dry-run rewrote its input"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn scan_import_apply_then_repeat_is_idempotent_and_preserves_the_document() {
    let migrated = init_migrated();
    seed_artifacts(migrated.path());
    let source = migrated.path().join("docs/external.md");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let original = "---\nkind: adr\nid: ADR-050\ntitle: External doc\nstatus: accepted\n\
                     author: Ada\nreview_owner: platform-team\n\
                     links:\n  - target: PRD-001\n    relation: informed_by\n\
                     ---\n## Decision\n\nUse the capture.\n";
    std::fs::write(&source, original).unwrap();

    let baseline = lance_tables(migrated.path());
    let first = run_ok(migrated.path(), &["scan-import"]);
    assert!(
        first.contains("1 imported"),
        "the external document must be imported, got: {first}"
    );

    let imported = ws_of(migrated.path()).join("adrs");
    let file = inventory(&imported)
        .into_iter()
        .find(|n| n.starts_with("ADR-050-"))
        .map(|n| imported.join(n))
        .expect("ADR-050 canonical file");
    let content = std::fs::read_to_string(&file).unwrap();
    assert!(
        content.contains("review_owner: platform-team"),
        "unknown frontmatter must survive the import: {content}"
    );
    assert!(content.contains("author: Ada"), "author lost: {content}");
    assert!(content.contains("status: active"), "status lost: {content}");
    assert!(
        content.contains("informed_by"),
        "typed relation lost: {content}"
    );
    assert!(content.contains("Use the capture."), "body lost: {content}");

    // The imported artifact is visible to the ordinary readers.
    let health = run_json(migrated.path(), &["health", "--json"]);
    assert_eq!(
        health["total"].as_u64(),
        Some(4),
        "the imported ADR must be counted: {health}"
    );

    // Repeat: nothing changes on either side.
    let second = run_ok(migrated.path(), &["scan-import"]);
    assert!(
        second.contains("0 imported") && second.contains("1 skipped"),
        "a repeat run must skip, got: {second}"
    );
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        content,
        "the repeat run rewrote the imported artifact"
    );
    assert_eq!(
        std::fs::read_to_string(&source).unwrap(),
        original,
        "the repeat run touched the external source"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn init_scan_imports_on_a_migrated_workspace_without_retired_tables() {
    let migrated = init_migrated();
    seed_artifacts(migrated.path());
    // Before `init --force --scan`: the forbidden set is what the command may
    // not *add*. `init -y` already ran `LanceStore::init` and left
    // `evidence.lance` behind, so its presence is the fixture's, not a
    // regression.
    let baseline = lance_tables(migrated.path());
    std::fs::create_dir_all(migrated.path().join("docs")).unwrap();
    std::fs::write(
        migrated.path().join("docs/brownfield.md"),
        "---\nkind: problem\nid: PROB-070\ntitle: Brownfield\nstatus: open\n---\n# Brownfield\n",
    )
    .unwrap();

    let (ok, stdout, stderr) = run(migrated.path(), &["init", "-y", "--force", "--scan"]);
    assert!(
        ok,
        "init --force --scan failed on a migrated workspace: {stderr}"
    );
    assert!(
        !stdout.contains("Skipped: scan-import needs the legacy store"),
        "init --scan must not report the retired skip any more, got: {stdout}"
    );
    let problems = ws_of(migrated.path()).join("problems");
    assert!(
        inventory(&problems)
            .iter()
            .any(|n| n.starts_with("PROB-070-")),
        "init --scan must actually import the document, got {problems:?}"
    );
    assert_no_retired_tables_added(migrated.path(), &baseline);
}

#[test]
fn get_reports_kind_from_canonical_directory_without_mutating_source() {
    let workspace = init_legacy();
    let missing_kind = artifact(
        workspace.path(),
        "prds/PRD-092-derived-index.md",
        "---\nid: PRD-092\nstatus: active\ntitle: Derived index\n---\n\nPersisted PRD without a kind field.\n",
    );
    let explicit_kind = artifact(
        workspace.path(),
        "prds/PRD-093-explicit-kind.md",
        "---\nid: PRD-093\nkind: prd\nstatus: draft\ntitle: Explicit PRD\n---\n\nExplicit kind.\n",
    );
    let before = [
        std::fs::read(&missing_kind).unwrap(),
        std::fs::read(&explicit_kind).unwrap(),
    ];
    run_ok(workspace.path(), &["index"]);

    let inferred = run_json(workspace.path(), &["get", "PRD-092", "--json"]);
    assert_eq!(inferred["kind"], "prd");
    assert_eq!(inferred["index"], "constellation");
    assert_eq!(inferred["persisted"], true);
    assert!(
        inferred["generation_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "a settled read must identify its published generation: {inferred}"
    );
    assert!(inferred.get("maintenance_pending").is_none());
    assert!(inferred.get("semantic_available").is_none());
    let explicit = run_json(workspace.path(), &["get", "PRD-093", "--json"]);
    assert_eq!(explicit["kind"], "prd");

    let malformed_kind = artifact(
        workspace.path(),
        "prds/PRD-094-unknown-kind.md",
        "---\nid: PRD-094\nkind: mythical\nstatus: draft\ntitle: Unknown kind\n---\n\nMust not be inferred as a PRD.\n",
    );
    let malformed_before = std::fs::read(&malformed_kind).unwrap();
    let (ok, stdout, stderr) = run(workspace.path(), &["get", "PRD-094", "--json"]);
    assert!(
        !ok,
        "unknown explicit kind must not produce a get record: {stdout}"
    );
    let diagnostic = format!("{stdout}\n{stderr}");
    assert!(
        diagnostic.contains("kind"),
        "unknown explicit kind refusal should identify the invalid kind: {diagnostic}"
    );
    assert_eq!(std::fs::read(&missing_kind).unwrap(), before[0]);
    assert_eq!(std::fs::read(&explicit_kind).unwrap(), before[1]);
    assert_eq!(std::fs::read(&malformed_kind).unwrap(), malformed_before);
}
#[test]
fn cli_body_update_forwards_only_context_and_refuses_assignment_changes() {
    for migrated in [false, true] {
        let workspace = init_legacy();
        let path = artifact(
            workspace.path(),
            "prds/PRD-001-context-update.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Update contract\nslug: prd-context-update\nauthor: original-author\ncontext: original-context\nassigned_number: 1\npredicted_number: 1\ndepth: standard\n---\n\nOriginal prose.\n",
        );
        if migrated {
            run_ok(workspace.path(), &["index"]);
        } else {
            populate_legacy_index(workspace.path());
        }

        let assigned_body_arg = "--body=---\nassigned_number: 1\npredicted_number: 1\n---\n\nAssignment-preserving prose.\n";
        run_ok(workspace.path(), &["update", "PRD-001", assigned_body_arg]);
        let assigned_only = std::fs::read_to_string(&path).unwrap();
        let (outer, body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&assigned_only).unwrap();
        assert_eq!(body, "Assignment-preserving prose.\n");
        assert_eq!(
            outer.get("context").and_then(|value| value.as_str()),
            Some("original-context")
        );
        assert_eq!(
            outer
                .get("assigned_number")
                .and_then(|value| value.as_u64()),
            Some(1)
        );
        assert_eq!(
            outer
                .get("predicted_number")
                .and_then(|value| value.as_u64()),
            Some(1)
        );

        run_ok(
            workspace.path(),
            &["update", "PRD-001", "--body", "Plain replacement prose.\n"],
        );
        let plain = std::fs::read_to_string(&path).unwrap();
        let (outer, body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&plain).unwrap();
        assert_eq!(body, "Plain replacement prose.\n");
        assert_eq!(
            outer.get("context").and_then(|value| value.as_str()),
            Some("original-context")
        );
        assert_eq!(
            outer
                .get("assigned_number")
                .and_then(|value| value.as_u64()),
            Some(1)
        );
        assert_eq!(
            outer
                .get("predicted_number")
                .and_then(|value| value.as_u64()),
            Some(1)
        );

        let body_file = workspace.path().join("replacement.md");
        std::fs::write(
            &body_file,
            "---\ncontext: explicit-cli-context\nstatus: active\ntitle: must-not-promote\nauthor: must-not-promote\nslug: prd-context-update\n---\n\nUpdated prose.\n",
        )
        .unwrap();
        let body_arg = format!("@{}", body_file.display());
        run_ok(
            workspace.path(),
            &["update", "PRD-001", "--body", &body_arg],
        );

        let updated = std::fs::read_to_string(&path).unwrap();
        let (outer, body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&updated).unwrap();
        assert_eq!(
            outer.get("context").and_then(|value| value.as_str()),
            Some("explicit-cli-context")
        );
        assert_eq!(
            outer.get("status").and_then(|value| value.as_str()),
            Some("draft"),
            "body YAML must not act as --status"
        );
        assert_eq!(
            outer.get("title").and_then(|value| value.as_str()),
            Some("Update contract")
        );
        assert_eq!(
            outer.get("author").and_then(|value| value.as_str()),
            Some("original-author")
        );
        assert_eq!(
            outer
                .get("assigned_number")
                .and_then(|value| value.as_u64()),
            Some(1)
        );
        assert_eq!(
            outer
                .get("predicted_number")
                .and_then(|value| value.as_u64()),
            Some(1)
        );
        assert!(body.contains("Updated prose."));
        assert!(!body.contains("must-not-promote"));
        assert!(!body.contains("assigned_number:"));
        assert!(!body.contains("predicted_number:"));

        let literal_body_arg = "--body=---\ncontext: literal-cli-context\nstatus: active\n---\n\nLiteral body update.\n";
        run_ok(workspace.path(), &["update", "PRD-001", literal_body_arg]);
        let literal = std::fs::read_to_string(&path).unwrap();
        let (outer, body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&literal).unwrap();
        assert_eq!(
            outer.get("context").and_then(|value| value.as_str()),
            Some("literal-cli-context")
        );
        assert_eq!(
            outer.get("status").and_then(|value| value.as_str()),
            Some("draft"),
            "literal body YAML must not act as --status"
        );
        assert!(body.contains("Literal body update."));
        assert!(!body.contains("assigned_number:"));
        assert!(!body.contains("predicted_number:"));

        run_ok(
            workspace.path(),
            &[
                "update",
                "PRD-001",
                "--body",
                "Replacement without context metadata.",
            ],
        );
        let omitted = std::fs::read_to_string(&path).unwrap();
        let (outer, body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&omitted).unwrap();
        assert_eq!(
            outer.get("context").and_then(|value| value.as_str()),
            Some("literal-cli-context"),
            "omitting context must preserve the effective value"
        );
        assert!(body.contains("Replacement without context metadata."));
        assert!(!body.contains("assigned_number:"));
        assert!(!body.contains("predicted_number:"));

        for (key, value, use_file) in [
            ("assigned_number", 99, true),
            ("predicted_number", 99, false),
        ] {
            let original = std::fs::read(&path).unwrap();
            let tampered = format!("---\n{key}: {value}\n---\n\nBlocked replacement.\n");
            let (ok, stdout, stderr) = if use_file {
                std::fs::write(&body_file, &tampered).unwrap();
                let body_arg = format!("@{}", body_file.display());
                run(
                    workspace.path(),
                    &["update", "PRD-001", "--body", &body_arg],
                )
            } else {
                let body_arg = format!("--body={tampered}");
                run(workspace.path(), &["update", "PRD-001", &body_arg])
            };
            assert!(
                !ok,
                "layout migrated={migrated} accepted {key} tampering: {stdout} {stderr}"
            );
            assert!(
                stderr.contains(&format!("ordinary body update cannot change `{key}`")),
                "layout migrated={migrated} {key} tampering did not reach assignment validation: {stderr}"
            );
            assert_eq!(
                std::fs::read(&path).unwrap(),
                original,
                "layout migrated={migrated} mutated Markdown after refusing {key}"
            );
        }

        let original = std::fs::read(&path).unwrap();
        let slug_body_arg = "--body=---\nslug: prd-attacker\n---\n\nBlocked replacement.\n";
        let (ok, stdout, stderr) = run(workspace.path(), &["update", "PRD-001", slug_body_arg]);
        assert!(
            !ok,
            "layout migrated={migrated} accepted a slug change: {stdout} {stderr}"
        );
        assert!(
            stderr.contains("canonical key change refused") && stderr.contains("prd-attacker"),
            "layout migrated={migrated} slug change did not reach canonical-key validation: {stderr}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}

#[test]
fn cli_full_document_body_reuses_inner_frontmatter_for_both_owners() {
    const PROSE: &str =
        "Replacement summary, preserved exactly.\n\nSecond paragraph stays intact.\n";
    for migrated in [false, true] {
        for include_inner_block in [false, true] {
            for inner_context_only in [false, true] {
                if inner_context_only && !include_inner_block {
                    continue;
                }
                let outer_context = if inner_context_only {
                    "original-context"
                } else {
                    "replacement-context"
                };
                let inner_context = if inner_context_only {
                    "replacement-context"
                } else {
                    "original-context"
                };
                let workspace = init_legacy();
                let original = r#"---
id: PRD-001
kind: prd
status: active
title: Update contract
slug: prd-context-update
author: original-author
context: original-context
assigned_number: 1
predicted_number: 1
depth: standard
---
---
id: PRD-001
kind: prd
status: active
title: Update contract
slug: prd-context-update
context: original-context
assigned_number: 1
predicted_number: 1
depth: standard
---
Original prose.
"#;
                let path = artifact(workspace.path(), "prds/PRD-001-context-update.md", original);
                if migrated {
                    run_ok(workspace.path(), &["index"]);
                } else {
                    populate_legacy_index(workspace.path());
                }

                let replacement = if include_inner_block {
                    format!(
                        r#"---
id: PRD-001
kind: prd
status: draft
title: Update contract
slug: prd-context-update
author: original-author
context: {outer_context}
assigned_number: 1
predicted_number: 1
depth: standard
---
---
id: PRD-001
kind: prd
status: draft
title: Update contract
slug: prd-context-update
context: {inner_context}
assigned_number: 1
predicted_number: 1
depth: standard
---
{PROSE}"#
                    )
                } else {
                    format!(
                        r#"---
id: PRD-001
kind: prd
status: draft
title: Update contract
slug: prd-context-update
author: original-author
context: {outer_context}
assigned_number: 1
predicted_number: 1
depth: standard
---
{PROSE}"#
                    )
                };
                let body_file = workspace.path().join("full-document.md");
                std::fs::write(&body_file, replacement).unwrap();
                let body_arg = format!("@{}", body_file.display());
                run_ok(
                    workspace.path(),
                    &["update", "PRD-001", "--body", &body_arg],
                );

                let updated = std::fs::read_to_string(&path).unwrap();
                let (outer, inner_document) =
                    forgeplan_core::artifact::frontmatter::parse_frontmatter(&updated).unwrap();
                assert_eq!(
                    outer.get("context").and_then(|value| value.as_str()),
                    Some("replacement-context")
                );
                let (inner, prose) =
                    forgeplan_core::artifact::frontmatter::parse_frontmatter(&inner_document)
                        .unwrap();
                assert_eq!(
                    inner.get("context").and_then(|value| value.as_str()),
                    Some("replacement-context")
                );
                assert_eq!(
                    inner
                        .get("assigned_number")
                        .and_then(|value| value.as_u64()),
                    Some(1)
                );
                assert_eq!(
                    inner
                        .get("predicted_number")
                        .and_then(|value| value.as_u64()),
                    Some(1)
                );
                assert_eq!(
                    outer.get("status").and_then(|value| value.as_str()),
                    Some("active"),
                    "full-copy status must not replace the outer status for migrated={migrated}, inner={include_inner_block}"
                );
                assert_eq!(prose, PROSE);

                let updated_body_arg = format!("--body={updated}");
                run_ok(workspace.path(), &["update", "PRD-001", &updated_body_arg]);
                assert_eq!(
                    std::fs::read_to_string(&path).unwrap(),
                    updated,
                    "repeating a canonical full-document copy must be idempotent for migrated={migrated}, inner={include_inner_block}, inner_context_only={inner_context_only}"
                );
            }
        }
    }
}

#[test]
fn cli_combined_metadata_and_body_assignment_conflict_is_atomic() {
    for migrated in [false, true] {
        let workspace = init_legacy();
        let path = artifact(
            workspace.path(),
            "prds/PRD-001-atomic-update.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Before update\nslug: prd-atomic-update\nauthor: original-author\nassigned_number: 1\npredicted_number: 1\ndepth: standard\n---\n\nOriginal prose.\n",
        );
        if migrated {
            run_ok(workspace.path(), &["index"]);
        } else {
            populate_legacy_index(workspace.path());
        }
        let original = std::fs::read(&path).unwrap();
        let body_file = workspace.path().join("conflicting-body.md");
        std::fs::write(
            &body_file,
            "---\nassigned_number: 999\n---\n\nReplacement prose.\n",
        )
        .unwrap();
        let body_arg = format!("@{}", body_file.display());
        let mut paths_before = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        paths_before.sort();

        let (ok, stdout, stderr) = run(
            workspace.path(),
            &[
                "update",
                "PRD-001",
                "--title",
                "After update",
                "--body",
                &body_arg,
            ],
        );
        assert!(
            !ok,
            "layout migrated={migrated} accepted a combined title/body assignment change: {stdout} {stderr}"
        );
        assert!(
            stderr.contains("ordinary body update cannot change `assigned_number`"),
            "layout migrated={migrated} combined title/body did not reach assigned_number validation: {stderr}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            original,
            "layout migrated={migrated} changed canonical Markdown after refusing the body assignment"
        );
        let mut paths_after = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        paths_after.sort();
        assert_eq!(
            paths_after, paths_before,
            "layout migrated={migrated} changed the canonical file path or created another Markdown file"
        );
    }
}
