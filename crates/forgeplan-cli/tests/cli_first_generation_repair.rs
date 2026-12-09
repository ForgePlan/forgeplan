#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use forgeplan_core::artifact::identity_repair::{
    apply_repair_plan, read_plan_json, repair_journal_dir, sha256_hex,
};
use serde_json::Value;

const DOCUMENTS: [(&str, &str, &str); 2] = [
    ("prds/PRD-001-a.md", "First", "First body.\n"),
    ("prds/PRD-001-b.md", "Second", "Second body.\n"),
];

fn isolated_command(executable: &Path, root: &Path, home: &Path) -> Command {
    let mut command = Command::new(executable);
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("FORGEPLAN_HINTS", "0");
    command
}

fn run(root: &Path, home: &Path, args: &[&str]) -> Output {
    isolated_command(Path::new(env!("CARGO_BIN_EXE_forgeplan")), root, home)
        .args(args)
        .output()
        .unwrap()
}

fn exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn payload(output: &Output, version: u8) -> Value {
    let mut value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON: {error}; stdout: {}; stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    if version == 1 {
        value
    } else {
        assert_eq!(value["ok"], true);
        assert_eq!(value["meta"]["v"], 2);
        value["result"].take()
    }
}

// Snapshot files and empty directories too; workspace locks are the only
// documented bookkeeping excluded from the no-mutation assertion.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if relative == Path::new(".lock") {
                continue;
            }
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                out.insert(relative, None);
                visit(root, &path, out);
            } else {
                assert!(kind.is_file(), "unexpected entry {}", path.display());
                out.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    visit(root, root, &mut out);
    out
}

struct Fixture {
    root: tempfile::TempDir,
    home: tempfile::TempDir,
    workspace: PathBuf,
    original: [Vec<u8>; 2],
    plan: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        exit(&run(root.path(), home.path(), &["init", "-y"]), 0);
        let workspace = root.path().join(".forgeplan");
        let original = DOCUMENTS.map(|(path, title, body)| {
            let bytes = format!(
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: {title}\n---\n\n{body}"
            )
            .into_bytes();
            fs::write(workspace.join(path), &bytes).unwrap();
            bytes
        });
        let output = run(root.path(), home.path(), &["index"]);
        assert!(
            !output.status.success(),
            "collision index unexpectedly succeeded"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("IdentityCollision"), "stderr: {stderr}");
        for (path, _, _) in DOCUMENTS {
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            assert!(stderr.contains(name), "stderr: {stderr}");
        }
        let marker: Value = serde_json::from_slice(
            &fs::read(workspace.join("lance/constellation/PROTOCOL.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["state"], "initializing");
        assert!(!workspace.join("lance/CURRENT.json").exists());
        let plan = root.path().join("plan.json");
        let output = run(
            root.path(),
            home.path(),
            &[
                "reconcile-ids",
                "--plan-out",
                plan.to_str().unwrap(),
                "--json",
            ],
        );
        exit(&output, 0);
        let parsed = read_plan_json(&plan).unwrap();
        assert_eq!(parsed.sources.len(), 2);
        assert_ne!(parsed.sources[0].new_key, parsed.sources[1].new_key);
        for (path, _, _) in DOCUMENTS {
            let source = parsed
                .sources
                .iter()
                .find(|source| source.relative_path == path)
                .unwrap();
            assert_eq!(source.proposed_path, path);
        }
        Self {
            root,
            home,
            workspace,
            original,
            plan,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        run(self.root.path(), self.home.path(), args)
    }

    fn pointer(&self) -> PathBuf {
        self.workspace.join("lance/CURRENT.json")
    }

    fn pending(&self) -> String {
        let output = isolated_command(
            &std::env::current_exe().unwrap(),
            self.root.path(),
            self.home.path(),
        )
        .args(["--exact", "pending_apply_child", "--nocapture"])
        .env("FORGEPLAN_605_PENDING_CHILD", self.root.path())
        .output()
        .unwrap();
        exit(&output, 0);
        let stdout = String::from_utf8(output.stdout).unwrap();
        let transaction = stdout
            .lines()
            .find_map(|line| line.split_once("FIRST_GENERATION_TRANSACTION="))
            .map(|(_, id)| id.trim().to_owned())
            .expect("child emitted its real transaction ID");
        assert!(!transaction.is_empty());
        assert!(!self.pointer().exists());
        let journal = repair_journal_dir(&self.workspace, &transaction);
        let manifest: Value =
            serde_json::from_slice(&fs::read(journal.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], "canonical_committed/index_pending");
        transaction
    }

    fn assert_readable(&self, version: u8, flag: &str) {
        let plan = read_plan_json(&self.plan).unwrap();
        for (path, title, body) in DOCUMENTS {
            let source = plan
                .sources
                .iter()
                .find(|source| source.relative_path == path)
                .unwrap();
            let output = self.run(&["get", &source.new_key, flag]);
            exit(&output, 0);
            let value = payload(&output, version);
            assert_eq!(value["canonical_key"], source.new_key);
            assert_eq!(value["id"], "PRD-001");
            assert_eq!(value["title"], title);
            assert_eq!(value["body"], body);
            assert!(self.workspace.join(path).is_file());
        }
    }
}

#[test]
fn pending_apply_child() {
    let Some(root) = std::env::var_os("FORGEPLAN_605_PENDING_CHILD") else {
        return;
    };
    let root = PathBuf::from(root).canonicalize().unwrap();
    assert_eq!(
        std::env::current_dir().unwrap().canonicalize().unwrap(),
        root
    );
    let workspace = root.join(".forgeplan");
    let plan = read_plan_json(&root.join("plan.json")).unwrap();
    assert_eq!(
        Path::new(&plan.workspace_path),
        workspace.canonicalize().unwrap()
    );
    let applied = apply_repair_plan(&workspace, &plan).unwrap();
    assert_eq!(applied.published.len(), 2);
    println!("FIRST_GENERATION_TRANSACTION={}", applied.transaction_id);
}

#[test]
fn apply_and_reconcile_pending_publish_first_generation() {
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let fixture = Fixture::new();
        let output = fixture.run(&[
            "reconcile-ids",
            "--apply-plan",
            fixture.plan.to_str().unwrap(),
            flag,
        ]);
        exit(&output, 0);
        let result = payload(&output, version);
        assert_eq!(result["mode"], "apply");
        assert_eq!(result["observed_status"], "canonical_committed");
        assert_eq!(result["reconciliation_confirmed"], true);
        assert_eq!(result["index_state"], "healthy");
        assert_eq!(result["ready"], true);
        assert!(fixture.pointer().is_file());
        let journal = repair_journal_dir(
            &fixture.workspace,
            result["transaction_id"].as_str().unwrap(),
        );
        let manifest: Value =
            serde_json::from_slice(&fs::read(journal.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], "canonical_committed");
        fixture.assert_readable(version, flag);

        let fixture = Fixture::new();
        let transaction = fixture.pending();
        let output = fixture.run(&[
            "reconcile-ids",
            "--recover",
            &transaction,
            "--reconcile-index",
            flag,
        ]);
        exit(&output, 0);
        let result = payload(&output, version);
        assert_eq!(result["mode"], "reconcile_index");
        assert_eq!(result["transaction_id"], transaction);
        assert_eq!(result["observed_status"], "canonical_committed");
        assert_eq!(result["reconciliation_confirmed"], true);
        assert_eq!(result["index_state"], "healthy");
        assert_eq!(result["ready"], true);
        assert!(fixture.pointer().is_file());
        let journal = repair_journal_dir(&fixture.workspace, &transaction);
        let manifest: Value =
            serde_json::from_slice(&fs::read(journal.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], "canonical_committed");
        fixture.assert_readable(version, flag);
    }
}

#[test]
fn rollback_first_publication_keeps_exact_conflict_inventory_and_preimages() {
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let fixture = Fixture::new();
        let plan = read_plan_json(&fixture.plan).unwrap();
        let transaction = fixture.pending();
        let output = fixture.run(&[
            "reconcile-ids",
            "--recover",
            &transaction,
            "--rollback",
            flag,
        ]);
        exit(&output, 1);
        let result = payload(&output, version);
        assert_eq!(result["observed_status"], "rolled_back");
        assert_eq!(result["reconciliation_confirmed"], true);
        assert_eq!(result["index_state"], "diagnostic_identity_conflicts");
        assert_eq!(result["ready"], false);
        assert_eq!(result["semantic"], "blocked_by_identity_conflicts");
        assert!(fixture.pointer().is_file());
        let current: Value = serde_json::from_slice(&fs::read(fixture.pointer()).unwrap()).unwrap();
        let generation: Value = serde_json::from_slice(
            &fs::read(
                fixture
                    .workspace
                    .join("lance")
                    .join(current["manifest_path"].as_str().unwrap()),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(generation["coverage"]["kind"], "identity_conflicts");
        assert_eq!(
            generation["coverage"]["inventory"],
            result["conflict_documents"]
        );
        assert!(
            generation["source_entries"].as_array().unwrap().is_empty(),
            "neither conflicting claimant may become an addressable winner"
        );
        let conflicts = result["conflict_documents"].as_array().unwrap();
        assert_eq!(conflicts.len(), 2);
        for (index, (path, title, _)) in DOCUMENTS.into_iter().enumerate() {
            let source = plan
                .sources
                .iter()
                .find(|source| source.relative_path == path)
                .unwrap();
            let conflict = conflicts
                .iter()
                .find(|candidate| candidate["relative_path"] == path)
                .unwrap();
            assert_eq!(conflict["canonical_key"], source.old_key);
            assert_eq!(conflict["display_id"], "PRD-001");
            assert_eq!(conflict["title"], title);
            assert_eq!(
                conflict["source_digest"],
                sha256_hex(&fixture.original[index])
            );
            assert_eq!(
                fs::read(fixture.workspace.join(path)).unwrap(),
                fixture.original[index]
            );
        }
        let journal = repair_journal_dir(&fixture.workspace, &transaction);
        let manifest: Value =
            serde_json::from_slice(&fs::read(journal.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["status"], "rolled_back");
        // A terminal rollback cannot be retried as pending reconciliation.
        let retry = fixture.run(&[
            "reconcile-ids",
            "--recover",
            &transaction,
            "--reconcile-index",
            flag,
        ]);
        exit(&retry, 2);
        let next_plan = fixture.root.path().join("next-plan.json");
        let planned = fixture.run(&[
            "reconcile-ids",
            "--plan-out",
            next_plan.to_str().unwrap(),
            flag,
        ]);
        exit(&planned, 0);
        let next = read_plan_json(&next_plan).unwrap();
        let applied = fixture.run(&[
            "reconcile-ids",
            "--apply-plan",
            next_plan.to_str().unwrap(),
            flag,
        ]);
        exit(&applied, 0);
        let result = payload(&applied, version);
        assert_eq!(result["observed_status"], "canonical_committed");
        assert_eq!(result["reconciliation_confirmed"], true);
        assert_eq!(result["index_state"], "healthy");
        assert_eq!(result["ready"], true);
        for (path, title, body) in DOCUMENTS {
            let source = next
                .sources
                .iter()
                .find(|source| source.relative_path == path)
                .unwrap();
            let output = fixture.run(&["get", &source.new_key, flag]);
            exit(&output, 0);
            let document = payload(&output, version);
            assert_eq!(document["canonical_key"], source.new_key);
            assert_eq!(document["id"], "PRD-001");
            assert_eq!(document["title"], title);
            assert_eq!(document["body"], body);
        }
    }
}

#[test]
fn unsupported_marker_states_and_corrupt_pointer_refuse_without_mutation() {
    for state in ["active", "published", "staged_initial", "corrupt_current"] {
        let fixture = Fixture::new();
        let marker_path = fixture.workspace.join("lance/constellation/PROTOCOL.json");
        if state == "corrupt_current" {
            fs::write(fixture.pointer(), b"{not a valid descriptor").unwrap();
        } else {
            let mut marker: Value =
                serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
            marker["state"] = state.into();
            fs::write(&marker_path, serde_json::to_vec(&marker).unwrap()).unwrap();
        }
        let before = tree(&fixture.workspace);
        let output = fixture.run(&[
            "reconcile-ids",
            "--apply-plan",
            fixture.plan.to_str().unwrap(),
            "--json",
        ]);
        exit(&output, 2);
        assert_eq!(
            tree(&fixture.workspace),
            before,
            "state {state} mutated workspace"
        );
        assert_eq!(fixture.pointer().exists(), state == "corrupt_current");
    }
}

#[test]
fn rollback_with_unreadable_source_cannot_publish_first_diagnostic() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let transaction = fixture.pending();
    // Capture treats symlinked Markdown as unreadable independently of the
    // invoking user's privileges, unlike chmod-based unreadability.
    let extra = fixture.workspace.join("prds/unreadable.md");
    symlink(fixture.workspace.join(DOCUMENTS[0].0), &extra).unwrap();
    let output = fixture.run(&[
        "reconcile-ids",
        "--recover",
        &transaction,
        "--rollback",
        "--json",
    ]);
    exit(&output, 1);
    let result = payload(&output, 1);
    assert_eq!(result["observed_status"], "rolled_back/index_pending");
    assert_eq!(result["reconciliation_confirmed"], false);
    assert!(result["reconciliation_error"].as_str().is_some());
    assert!(!fixture.pointer().exists());
    for (index, (path, _, _)) in DOCUMENTS.into_iter().enumerate() {
        assert_eq!(
            fs::read(fixture.workspace.join(path)).unwrap(),
            fixture.original[index]
        );
    }
    let retry = fixture.run(&[
        "reconcile-ids",
        "--recover",
        &transaction,
        "--reconcile-index",
        "--json",
    ]);
    exit(&retry, 1);
    let result = payload(&retry, 1);
    assert_eq!(result["mode"], "reconcile_index");
    assert_eq!(result["observed_status"], "rolled_back/index_pending");
    assert_eq!(result["reconciliation_confirmed"], false);
    assert!(result["error"].as_str().is_some());
    assert!(!fixture.pointer().exists());
}
