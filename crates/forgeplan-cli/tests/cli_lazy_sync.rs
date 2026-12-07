//! SPEC-013 / RFC-021 Phase 1 — lazy sync on read.
//!
//! Read commands reconcile the canonical markdown against the derived
//! Constellation index before loading data, so an edited, new, or deleted
//! `.md` is never served stale. Detection is digest-based inside `capture`;
//! a no-change read pays one bounded scan and prints nothing.

#[path = "common/historical_lance.rs"]
mod historical_lance;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::prelude::*;
use forgeplan_core::constellation::storage::{self, IndexProtocolState};
use tempfile::TempDir;

const PRD_PATH: &str = "prds/PRD-001-lazy-sync.md";
const NOTE_PATH: &str = "notes/NOTE-001-lazy-sync.md";
const INITIAL_BODY: &str = "lazy_sync_initial_sentinel";
const EDITED_BODY: &str = "lazy_sync_edited_sentinel";

/// A workspace migrated onto the Constellation protocol: `CURRENT.json`
/// names a published generation and the legacy tables are retired.
struct Workspace {
    _temp: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Workspace {
    fn migrated() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        let workspace = Self {
            _temp: temp,
            root,
            home,
        };
        historical_lance::init_legacy_workspace(&workspace.root, "Lazy sync fixture");
        workspace.write_prd(INITIAL_BODY);
        workspace.write_note("note initial sentinel");
        workspace.run_ok(&["index"]);
        assert!(
            matches!(
                storage::read_marker(&workspace.lance()).unwrap(),
                IndexProtocolState::Active(_)
            ),
            "fixture did not migrate onto the constellation protocol"
        );
        assert!(storage::read_current(&workspace.lance()).unwrap().is_some());
        workspace
    }

    fn current_manifest(&self) -> forgeplan_core::constellation::manifest::GenerationManifest {
        let descriptor = storage::read_current(&self.lance()).unwrap().unwrap();
        storage::read_manifest(&self.lance(), &descriptor).unwrap()
    }

    fn workspace(&self) -> PathBuf {
        self.root.join(".forgeplan")
    }

    fn lance(&self) -> PathBuf {
        self.workspace().join("lance")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::cargo_bin("forgeplan").unwrap();
        command
            .args(args)
            .current_dir(&self.root)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_DATA_HOME", &self.home)
            .env("FORGEPLAN_MODEL_CACHE", self.home.join("models"))
            .env("HF_HUB_OFFLINE", "1")
            .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        assert_cmd::Command::from_std(self.command(args))
            .timeout(Duration::from_secs(120))
            .output()
            .unwrap()
    }

    fn run_ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "forgeplan {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn write_prd(&self, body: &str) {
        let source = format!(
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Lazy sync\n\
             slug: prd-lazy-sync\ndepth: standard\n---\n\n## Summary\n\n{body}\n"
        );
        let path = self.workspace().join(PRD_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }

    fn write_note(&self, body: &str) {
        let source = format!(
            "---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Lazy sync note\n\
             slug: note-lazy-sync\ndepth: standard\n---\n\n## Summary\n\n{body}\n"
        );
        let path = self.workspace().join(NOTE_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
}

/// Edited `.md` is visible to `get` without an operator `index` run, and the
/// active generation and source entry are updated by the ordinary read
/// (SPEC-013 lazy-sync s1).
#[test]
fn edited_markdown_is_visible_to_get() {
    let workspace = Workspace::migrated();
    let mut before = workspace.current_manifest();
    let descriptor = || storage::read_current(&workspace.lance()).unwrap().unwrap();
    let source_digest = |manifest: &forgeplan_core::constellation::manifest::GenerationManifest| {
        manifest
            .source_entries
            .iter()
            .find(|entry| entry.canonical_key == "prd-lazy-sync")
            .unwrap()
            .source_digest
            .clone()
    };
    let read_result = |output: &Output, v2| {
        let mut doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        if v2 {
            assert_eq!(doc["ok"], true);
            assert_eq!(doc["meta"]["v"], 2);
            doc["result"].take()
        } else {
            doc
        }
    };

    for (flag, body, v2) in [
        ("--json-version=1", EDITED_BODY, false),
        ("--json-version=2", "lazy_sync_next_edit_sentinel", true),
    ] {
        workspace.write_prd(body);
        let args = ["get", "PRD-001", flag];
        let output = workspace.run_ok(&args);
        let result = read_result(&output, v2);
        let after = workspace.current_manifest();
        let current = descriptor();
        assert_ne!(before.generation_id, current.generation_id);
        assert_ne!(before.source_set_digest, current.source_set_digest);
        assert_ne!(source_digest(&before), source_digest(&after));
        assert_eq!(result["body"], format!("## Summary\n\n{body}\n"));
        assert_eq!(result["index"], "constellation");
        assert_eq!(result["generation_id"], current.generation_id);
        // Wire provenance identifies the raw census; CURRENT uses managed digests.
        let census_digest = result["source_set_digest"].as_str().unwrap();
        assert_eq!(census_digest.len(), 64);
        assert!(census_digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(result["snapshot_id"], result["source_set_digest"]);
        assert_eq!(result["persisted"], true);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.starts_with("reconciled:"))
                .collect::<Vec<_>>(),
            ["reconciled: 1 file(s)"],
            "{stderr}"
        );

        let unchanged = workspace.run_ok(&args);
        assert_eq!(read_result(&unchanged, v2), result);
        assert_eq!(descriptor(), current);
        assert!(!String::from_utf8_lossy(&unchanged.stderr).contains("reconciled:"));
        before = after;
    }
}

/// New `.md` is visible and enters the active generation without an operator
/// `index` run (s2).
#[test]
fn new_markdown_is_visible_to_list() {
    let workspace = Workspace::migrated();
    // Remove the note the fixture indexed so the created file is the delta.
    fs::remove_file(workspace.workspace().join(NOTE_PATH)).unwrap();
    workspace.run_ok(&["index"]);
    let before = workspace.current_manifest();
    assert!(
        !before
            .source_entries
            .iter()
            .any(|entry| entry.canonical_key == "note-lazy-sync")
    );

    workspace.write_note("fresh note sentinel");
    let output = workspace.run_ok(&["list", "--type", "note"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stdout.contains("NOTE-001"),
        "list missed the new note\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let after = workspace.current_manifest();
    let added = after
        .source_entries
        .iter()
        .find(|entry| entry.canonical_key == "note-lazy-sync")
        .unwrap();
    assert_ne!(before.generation_id, after.generation_id);
    assert_ne!(before.source_set_digest, after.source_set_digest);
    assert_eq!(added.relative_path, NOTE_PATH);
    assert!(
        stderr.contains("reconciled: 1 file(s)"),
        "a changed publication must report its reconciled source count: {stderr}"
    );
}

/// Deleted `.md` disappears from `list` and the active generation (s3).
#[test]
fn deleted_markdown_is_absent_from_list() {
    let workspace = Workspace::migrated();
    let before = workspace.current_manifest();
    assert!(
        before
            .source_entries
            .iter()
            .any(|entry| entry.canonical_key == "note-lazy-sync")
    );

    fs::remove_file(workspace.workspace().join(NOTE_PATH)).unwrap();
    let output = workspace.run_ok(&["list", "--type", "note"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !stdout.contains("NOTE-001"),
        "list still shows the deleted note\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let after = workspace.current_manifest();
    assert_ne!(before.generation_id, after.generation_id);
    assert_ne!(before.source_set_digest, after.source_set_digest);
    assert!(
        !after
            .source_entries
            .iter()
            .any(|entry| entry.canonical_key == "note-lazy-sync")
    );
    assert!(
        after
            .tombstones
            .iter()
            .any(|entry| entry.canonical_key == "note-lazy-sync")
    );
    assert!(
        stderr.contains("reconciled: 1 file(s)"),
        "a changed publication must report its reconciled source count: {stderr}"
    );
}

/// Unchanged tree is a no-op: no reconcile line, no new generation (s4).
#[test]
fn unchanged_tree_is_a_noop() {
    let workspace = Workspace::migrated();
    let workspace_lock = workspace.workspace().join(".lock");
    if workspace_lock.exists() {
        fs::remove_file(&workspace_lock).unwrap();
    }
    let generation_before = storage::read_current(&workspace.lance())
        .unwrap()
        .unwrap()
        .manifest_path;

    let output = workspace.run_ok(&["get", "PRD-001"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stdout.contains(INITIAL_BODY),
        "get lost the indexed body\nstdout:\n{stdout}"
    );
    assert!(
        !stderr.contains("reconciled:"),
        "unchanged read printed a reconcile line\nstderr:\n{stderr}"
    );
    let generation_after = storage::read_current(&workspace.lance())
        .unwrap()
        .unwrap()
        .manifest_path;
    assert_eq!(
        generation_before, generation_after,
        "unchanged read published a new generation"
    );
    assert!(
        !workspace_lock.exists(),
        "an unchanged read must not leave a workspace lock behind"
    );
}

/// Bounded whole-command scan: many files and a small set of edits (s5).
/// This does not measure the specified 50 ms p95 decision-time target.
#[test]
fn many_files_bounded_cost() {
    let workspace = Workspace::migrated();

    // Grow the corpus so the scan is over a realistic file set, then index.
    for i in 0..120 {
        let source = format!(
            "---\nid: NOTE-{i:03}\nkind: note\nstatus: draft\ntitle: Bulk {i}\n\
             slug: note-bulk-{i}\ndepth: standard\n---\n\n## Summary\n\nbulk body {i}\n"
        );
        let path = workspace
            .workspace()
            .join(format!("notes/NOTE-{i:03}-bulk.md"));
        fs::write(path, source).unwrap();
    }
    workspace.run_ok(&["index"]);

    // Exactly 3 files change.
    for i in 0..3 {
        let path = workspace
            .workspace()
            .join(format!("notes/NOTE-{i:03}-bulk.md"));
        let source = format!(
            "---\nid: NOTE-{i:03}\nkind: note\nstatus: draft\ntitle: Bulk {i}\n\
             slug: note-bulk-{i}\ndepth: standard\n---\n\n## Summary\n\nedited body {i}\n"
        );
        fs::write(path, source).unwrap();
    }

    let before = workspace.current_manifest();
    let old_digests: Vec<_> = (0..3)
        .map(|i| {
            before
                .source_entries
                .iter()
                .find(|entry| entry.canonical_key == format!("note-bulk-{i}"))
                .unwrap()
                .source_digest
                .clone()
        })
        .collect();
    let start = Instant::now();
    let output = workspace.run_ok(&["list", "--type", "note"]);
    let elapsed = start.elapsed();
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains("edited body") || stdout.contains("NOTE-000"),
        "list missed the corpus\nstdout:\n{stdout}"
    );
    let after = workspace.current_manifest();
    assert_ne!(before.generation_id, after.generation_id);
    assert_ne!(before.source_set_digest, after.source_set_digest);
    for (i, old_digest) in old_digests.iter().enumerate() {
        let entry = after
            .source_entries
            .iter()
            .find(|entry| entry.canonical_key == format!("note-bulk-{i}"))
            .unwrap();
        assert_ne!(old_digest, &entry.source_digest);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("reconciled: 3 file(s)"),
        "the three-file publication must report its exact reconciled count: {stderr}"
    );
    assert!(
        elapsed < Duration::from_secs(60),
        "lazy sync on ~125 files took {elapsed:?} — whole-command time must remain bounded"
    );
}

/// Cold-cache `embed` must attempt the model bootstrap, not point at
/// `setup --warm-model` (SPEC-013 "first semantic use bootstraps",
/// RFC-021 Phase 2.2). With `FORGEPLAN_MODEL_CACHE` empty and the hub
/// offline, the download fails — but the failure must be the bootstrap
/// path, never the "warm the model by hand" refusal that fired before the
/// resolver ran.
#[test]
fn cold_cache_embed_bootstraps_not_warm_model_hint() {
    let workspace = Workspace::migrated();

    let output = workspace.run(&["embed"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Offline + empty cache → the run cannot succeed; assert it reached the
    // bootstrap path rather than the "warm by hand" refusal.
    assert!(
        !stderr.contains("setup --warm-model") && !stdout.contains("setup --warm-model"),
        "embed on cold cache must bootstrap, not refuse with the manual hint\n\
         stdout:\n{stdout}\nstderr:\n{stderr}"
    );
}
