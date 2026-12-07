#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use forgeplan_core::artifact::identity_repair::{repair_journal_dir, sha256_hex};
use serde_json::{Value, json};

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;

fn run(root: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgeplan"))
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", home)
        .output()
        .unwrap()
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn payload(output: &Output, version: u8) -> Value {
    let mut value: Value = serde_json::from_slice(&output.stdout).unwrap();
    if version == 1 {
        value
    } else {
        assert_eq!(value["ok"], true);
        value["result"].take()
    }
}

// Include directory names (even empty ones) and exact bytes, not just counts
// or the existence of the marker. Reject unexpected entry types in this fixture.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                entries.insert(relative, None);
                visit(root, &path, entries);
            } else {
                assert!(
                    kind.is_file(),
                    "unexpected fixture entry: {}",
                    path.display()
                );
                entries.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }

    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

#[test]
fn cli_repair_pending_reads_canonical_and_fences_writes_until_explicit_recovery() {
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        success(&run(root.path(), home.path(), &["init", "-y"]));
        let ws = root.path().join(".forgeplan");
        let lance = ws.join("lance");
        // Real empty legacy tables, followed by two unindexed historical documents.
        fs::remove_file(lance.join("IDENTITY_V5.json")).unwrap();
        let tables = ["artifacts", "relations", "evidence"];
        for name in tables {
            fs::rename(
                lance.join(format!("{name}_identity_v5.lance")),
                lance.join(format!("{name}.lance")),
            )
            .unwrap();
        }
        let documents = [
            ("prds/PRD-001-a.md", "First", "First body.\n"),
            ("prds/PRD-001-b.md", "Second", "Second body.\n"),
        ];
        let originals = documents.map(|(path, title, body)| {
            let markdown = format!(
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: {title}\n---\n\n{body}"
            );
            fs::write(ws.join(path), &markdown).unwrap();
            markdown
        });
        let plan_path = root.path().join("plan.json");
        let plan_arg = plan_path.to_str().unwrap();
        let planned = run(
            root.path(),
            home.path(),
            &["reconcile-ids", "--plan-out", plan_arg, flag],
        );
        success(&planned);
        let plan: Value = serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
        let sources = plan["sources"].as_array().unwrap();
        assert_eq!(sources.len(), documents.len());
        let keys = documents.map(|(path, _, _)| {
            let source = sources
                .iter()
                .find(|source| source["relative_path"] == path)
                .unwrap();
            assert_eq!(source["proposed_path"], path);
            source["new_key"].as_str().unwrap()
        });
        assert_ne!(keys[0], keys[1]);
        json_contract_capture::record(
            "reconcile-ids",
            2,
            version,
            &planned,
            0,
            b"",
            "plan file contains both historical sources",
        );
        let missing = lance.join("evidence.lance");
        let parked = lance.join("evidence.saved");
        let original_tables = tables.map(|name| tree(&lance.join(format!("{name}.lance"))));
        fs::rename(&missing, &parked).unwrap();
        let apply = run(
            root.path(),
            home.path(),
            &["reconcile-ids", "--apply-plan", plan_arg, flag],
        );
        assert_eq!(apply.status.code(), Some(1));
        let report = payload(&apply, version);
        let transaction = report["transaction_id"].as_str().unwrap();
        let journal_dir = repair_journal_dir(&ws, transaction);
        let manifest = journal_dir.join("manifest.json");
        let pending_manifest = fs::read(&manifest).unwrap();
        let pending: Value = serde_json::from_slice(&pending_manifest).unwrap();
        let pending_status = "canonical_committed/index_pending";
        assert_eq!(report["mode"], "apply");
        assert_eq!(report["observed_status"], pending_status);
        assert_eq!(report["reconciliation_confirmed"], false);
        assert_eq!(pending["status"], pending_status);
        assert_eq!(pending["transaction_id"], transaction);
        let published = report["published"].as_array().unwrap();
        assert_eq!(published.len(), documents.len());
        let diagnostic = if version == 1 {
            "identity index reconciliation failed: original evidence table is missing"
        } else {
            "index reconciliation was not confirmed"
        };
        assert_eq!(report["reconciliation_error"], diagnostic);
        let expected_stderr = format!("Index reconciliation was not confirmed: {diagnostic}\n");
        assert_eq!(apply.stderr.as_slice(), expected_stderr.as_bytes());

        // The reconcile failure really happened after publication of both
        // planned postimages, without replacing the original index tables.
        let committed: [_; 2] = std::array::from_fn(|index| {
            let (path, _, _) = documents[index];
            assert!(published.contains(&json!(path)));
            let bytes = fs::read(ws.join(path)).unwrap();
            let path_hash = sha256_hex(path.as_bytes());
            assert_eq!(
                fs::read(
                    journal_dir
                        .join("postimages")
                        .join(format!("{path_hash}.post"))
                )
                .unwrap(),
                bytes
            );
            assert_eq!(pending["planned_postimages"][path], sha256_hex(&bytes));
            assert_eq!(
                fs::read(
                    journal_dir
                        .join("preimages")
                        .join(format!("{path_hash}.pre"))
                )
                .unwrap(),
                originals[index].as_bytes()
            );
            assert_ne!(bytes, originals[index].as_bytes());
            bytes
        });
        assert_eq!(tree(&lance.join("artifacts.lance")), original_tables[0]);
        assert_eq!(tree(&lance.join("relations.lance")), original_tables[1]);
        assert_eq!(tree(&parked), original_tables[2]);
        let pending_index = tree(&lance);
        for not_published in ["CURRENT.json", "IDENTITY_V5.json", "evidence.lance"] {
            assert!(!pending_index.contains_key(Path::new(not_published)));
        }
        let pending_journal = tree(&journal_dir);
        let pending_documents = tree(&ws.join("prds"));
        for ((_, title, body), key) in documents.into_iter().zip(keys) {
            let read = run(root.path(), home.path(), &["get", key, flag]);
            success(&read);
            let read = payload(&read, version);
            assert_eq!(read["canonical_key"], key);
            assert_eq!(read["id"], "PRD-001");
            assert_eq!(read["title"], title);
            assert_eq!(read["kind"], "prd");
            assert_eq!(read["status"], "draft");
            assert_eq!(read["body"], body);
            assert_eq!(read["links"], json!({"outbound": [], "inbound": []}));
            if version == 2 {
                assert_eq!(read["index"], "canonical");
                assert!(read.get("generation_id").is_some_and(Value::is_null));
                assert_eq!(read["persisted"], false);
            }
            assert_eq!(tree(&lance), pending_index);
            assert_eq!(tree(&journal_dir), pending_journal);
            assert_eq!(tree(&ws.join("prds")), pending_documents);
        }

        fs::rename(&parked, &missing).unwrap();
        let restored_index = tree(&lance);
        let update = ["update", keys[0], "--body", "Updated after recovery."];
        let refused = run(root.path(), home.path(), &update);
        assert!(!refused.status.success());
        let fence = format!(
            "repair transaction {transaction} requires recovery or index reconciliation (CanonicalCommittedIndexPending)"
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(&fence),
            "stderr: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert_eq!(tree(&lance), restored_index);
        assert_eq!(tree(&journal_dir), pending_journal);
        assert_eq!(tree(&ws.join("prds")), pending_documents);
        json_contract_capture::record(
            "reconcile-ids",
            3,
            version,
            &apply,
            1,
            expected_stderr.as_bytes(),
            "both canonical postimages published; missing legacy evidence leaves index pending, reads fresh and writes fenced",
        );
        let recovered = run(
            root.path(),
            home.path(),
            &[
                "reconcile-ids",
                "--recover",
                transaction,
                "--reconcile-index",
                flag,
            ],
        );
        success(&recovered);
        let report = payload(&recovered, version);
        assert_eq!(report["mode"], "reconcile_index");
        assert_eq!(report["transaction_id"], transaction);
        assert_eq!(report["observed_status"], "canonical_committed");
        assert_eq!(report["ready"], true);
        assert_eq!(report["reconciliation_confirmed"], true);
        assert_eq!(report["index_rebuilt"], true);
        assert_eq!(report["index_state"], "healthy");
        let recovered_manifest = fs::read(&manifest).unwrap();
        assert_ne!(recovered_manifest, pending_manifest);
        let terminal: Value = serde_json::from_slice(&recovered_manifest).unwrap();
        assert_eq!(terminal["status"], "canonical_committed");
        assert!(lance.join("IDENTITY_V5.json").is_file());
        assert!(!lance.join("CURRENT.json").exists());
        for name in tables {
            assert!(lance.join(format!("{name}_identity_v5.lance")).is_dir());
        }
        assert_eq!(tree(&ws.join("prds")), pending_documents);
        success(&run(root.path(), home.path(), &["get", keys[0]]));
        success(&run(root.path(), home.path(), &update));
        let read = run(root.path(), home.path(), &["get", keys[0], flag]);
        success(&read);
        let read = payload(&read, version);
        assert_eq!(read["canonical_key"], keys[0]);
        assert!(read["body"].as_str().unwrap().contains(update[3]));
        assert_ne!(fs::read(ws.join(documents[0].0)).unwrap(), committed[0]);
        assert_eq!(fs::read(ws.join(documents[1].0)).unwrap(), committed[1]);
        json_contract_capture::record(
            "reconcile-ids",
            10,
            version,
            &recovered,
            0,
            b"",
            "explicit reconcile published the V5 marker and tables, finalized the journal, and unblocked the same update",
        );
    }
}
