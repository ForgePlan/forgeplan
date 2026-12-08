use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;

fn run(root: &Path, home: &Path, args: &[&str]) -> String {
    let output = Command::cargo_bin("forgeplan")
        .unwrap()
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("HF_HUB_OFFLINE", "1")
        .env_remove("FORGEPLAN_WORKSPACE")
        .env_remove("FORGEPLAN_JSON")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn git(root: &Path, home: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_COUNT")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn records(text: &str, key: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter_map(|line| line.get(key).cloned())
        .collect()
}

fn expected_snapshot_digest() -> String {
    let files = [
        (
            "prds/PRD-001-alpha.md",
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-alpha\nlinks:\n  - target: RFC-002\n    relation: based_on\n---\n\nAlpha body.\n",
        ),
        (
            "rfcs/RFC-002-beta.md",
            "---\nid: RFC-002\nkind: rfc\nstatus: draft\ntitle: Beta\n---\n\nBeta body.\n",
        ),
    ];
    let mut framed = b"forgeplan.constellation.source-set.v1".to_vec();
    for (path, content) in files {
        framed.extend_from_slice(&path.len().to_le_bytes());
        framed.extend_from_slice(path.as_bytes());
        framed.extend_from_slice(
            forgeplan_core::artifact::identity_repair::sha256_hex(content.as_bytes()).as_bytes(),
        );
    }
    forgeplan_core::artifact::identity_repair::sha256_hex(&framed)
}

#[test]
fn live_and_pinned_exports_report_documents_edges_and_provenance() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    run(&root, &home, &["init", "-y"]);
    fs::write(root.join(".forgeplan/prds/PRD-001-alpha.md"), "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-alpha\nlinks:\n  - target: RFC-002\n    relation: based_on\n---\n\nAlpha body.\n").unwrap();
    fs::write(
        root.join(".forgeplan/rfcs/RFC-002-beta.md"),
        "---\nid: RFC-002\nkind: rfc\nstatus: draft\ntitle: Beta\n---\n\nBeta body.\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), ".forgeplan/lance/\n").unwrap();
    git(&root, &home, &["init", "-q"]);
    git(&root, &home, &["add", "-A"]);
    git(
        &root,
        &home,
        &[
            "-c",
            "user.name=Eli Rum",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    );
    let oid = git(&root, &home, &["rev-parse", "HEAD"]);
    run(&root, &home, &["constellation", "create", "portable"]);
    run(
        &root,
        &home,
        &[
            "constellation",
            "add",
            root.join(".forgeplan").to_str().unwrap(),
        ],
    );
    let snapshot = run(&root, &home, &["constellation", "snapshot"]);
    let snapshot = snapshot.split_whitespace().nth(1).unwrap();
    assert!(snapshot.starts_with("snap-"));
    for pinned in [false, true] {
        let mut json_args = vec!["constellation", "export", "--format", "jsonl"];
        let mut scip_args = vec!["constellation", "export", "--format", "scip"];
        if pinned {
            json_args.extend(["--snapshot", snapshot]);
            scip_args.extend(["--snapshot", snapshot]);
        }
        let json = run(&root, &home, &json_args);
        let scip = run(&root, &home, &scip_args);
        let kinds = |text: &str| -> Vec<String> {
            text.lines()
                .map(|line| {
                    let value: Value = serde_json::from_str(line).unwrap();
                    let object = value.as_object().unwrap();
                    assert_eq!(object.len(), 1, "each line has exactly one record type");
                    object.keys().next().unwrap().clone()
                })
                .collect()
        };
        assert_eq!(
            kinds(&json),
            ["header", "source", "document", "document", "edge", "footer"]
        );
        assert_eq!(
            kinds(&scip),
            ["meta", "package", "document", "document", "relationship"]
        );
        assert_eq!(
            records(&json, "footer")[0],
            serde_json::json!({"documents": 2, "edges": 1})
        );
        let header = records(&json, "header");
        assert_eq!(header[0]["format"], "constellation-export-v1");
        assert_eq!(
            records(&scip, "meta")[0]["format"],
            "constellation-scip-jsonl-v1"
        );
        let sources = records(&json, "source");
        let packages = records(&scip, "package");
        assert_eq!(sources.len(), 1);
        assert_eq!(packages.len(), 1);
        let source = &sources[0];
        assert_eq!(source["documents"], 2);
        assert!(!source["source_id"].as_str().unwrap().is_empty());
        assert!(!source["version_key"].as_str().unwrap().is_empty());
        for field in [
            "source_id",
            "version_key",
            "channel",
            "git_oid",
            "tree_oid",
            "bytes_digest",
        ] {
            let package_field = if field == "version_key" {
                "version"
            } else {
                field
            };
            assert_eq!(source[field], packages[0][package_field]);
        }
        if pinned {
            assert_eq!(source["git_oid"], oid);
            assert_eq!(
                source["tree_oid"],
                git(&root, &home, &["rev-parse", "HEAD:.forgeplan"])
            );
            assert_eq!(source["bytes_digest"], expected_snapshot_digest());
        }
        let documents = records(&json, "document");
        let scip_documents = records(&scip, "document");
        assert_eq!(documents.len(), 2);
        assert_eq!(scip_documents.len(), 2);
        for (id, key, title, body, path) in [
            (
                "PRD-001",
                "prd-alpha",
                "Alpha",
                "Alpha body.\n",
                "prds/PRD-001-alpha.md",
            ),
            (
                "RFC-002",
                "RFC-002",
                "Beta",
                "Beta body.\n",
                "rfcs/RFC-002-beta.md",
            ),
        ] {
            let doc = documents.iter().find(|d| d["display_id"] == id).unwrap();
            assert_eq!(doc["canonical_key"], key);
            assert_eq!(doc["title"], title);
            assert_eq!(doc["relative_path"], path);
            assert_eq!(doc["source_id"], source["source_id"]);
            assert_eq!(doc["body"], body);
            assert_eq!(
                doc["body_sha256"],
                forgeplan_core::artifact::identity_repair::sha256_hex(body.as_bytes())
            );
            let other = scip_documents
                .iter()
                .find(|d| d["display_id"] == id)
                .unwrap();
            assert_eq!(other["body_sha256"], doc["body_sha256"]);
            assert_eq!(other["relative_path"], doc["relative_path"]);
            assert_eq!(other["title"], title);
        }
        let edges = records(&json, "edge");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0]["from"], "prd-alpha");
        assert_eq!(edges[0]["target"], "RFC-002");
        assert_eq!(edges[0]["resolved"], "RFC-002");
        assert_eq!(edges[0]["relation"], "based_on");
        let relationships = records(&scip, "relationship");
        assert_eq!(relationships.len(), 1);
        assert_eq!(relationships[0]["relation"], "based_on");
        assert_eq!(relationships[0]["target"], "RFC-002");
        let source_id = source["source_id"].as_str().unwrap();
        assert_eq!(
            relationships[0]["symbol"],
            format!("forgeplan {source_id} artifact#prd-alpha")
        );
        assert_eq!(
            relationships[0]["resolved_symbol"],
            format!("forgeplan {source_id} artifact#RFC-002")
        );
    }
    for (leaf, branch, pinned) in [("get", 6, true), ("impact", 1, false)] {
        for version in [1, 2] {
            let flag = if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            };
            let mut args = vec!["constellation", leaf, "prd 001"];
            if pinned {
                args.extend(["--snapshot", snapshot]);
            }
            args.push(flag);
            let output = Command::cargo_bin("forgeplan")
                .unwrap()
                .args(&args)
                .current_dir(&root)
                .env("HOME", &home)
                .env("USERPROFILE", &home)
                .env("XDG_DATA_HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("HF_HUB_OFFLINE", "1")
                .env_remove("FORGEPLAN_WORKSPACE")
                .env_remove("FORGEPLAN_JSON")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1));
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            let refusal = if version == 1 {
                &value
            } else {
                &value["error"]["details"]
            };
            assert_eq!(refusal["error"], "invalid_selector");
            assert_eq!(refusal["input"], "prd 001");
            assert_eq!(refusal["candidates"], serde_json::json!([]));
            assert_eq!(
                refusal["message"],
                "selector 'prd 001' is not a valid artifact reference"
            );
            if version == 2 {
                assert_eq!(value["ok"], false);
                assert_eq!(value["error"]["code"], "internal");
                assert_eq!(value["meta"]["v"], 2);
            }
            assert_eq!(fs::read(root.join(".forgeplan/prds/PRD-001-alpha.md")).unwrap(),
                b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: prd-alpha\nlinks:\n  - target: RFC-002\n    relation: based_on\n---\n\nAlpha body.\n");
            json_contract_capture::record(
                &format!("constellation {leaf}"),
                branch,
                version,
                &output,
                1,
                b"Error: selector 'prd 001' is not a valid artifact reference\n",
                "registered source bytes remain unchanged",
            );
        }
    }
    // Losing the pinned repository is a strict refusal, not an empty success.
    fs::rename(root.join(".git"), root.join(".git-held")).unwrap();
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = Command::cargo_bin("forgeplan")
            .unwrap()
            .args([
                "constellation",
                "search",
                "Alpha",
                "--snapshot",
                snapshot,
                flag,
            ])
            .current_dir(&root)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_DATA_HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("HF_HUB_OFFLINE", "1")
            .env_remove("FORGEPLAN_WORKSPACE")
            .env_remove("FORGEPLAN_JSON")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.ends_with(b"\n"));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], false);
        let expected_stderr: &[u8] = if version == 1 {
            assert_eq!(value["error"], "source_unavailable");
            b"Error: source_unavailable\n"
        } else {
            assert_eq!(value["error"]["code"], "constellation_source_unavailable");
            assert_eq!(value["meta"]["v"], 2);
            b""
        };
        assert!(!String::from_utf8_lossy(&output.stdout).contains(root.to_str().unwrap()));
        assert!(root.join(".git-held").is_dir());
        json_contract_capture::record(
            "constellation search",
            1,
            version,
            &output,
            1,
            expected_stderr,
            "pinned source remains unavailable and no partial result is returned",
        );
    }
}

#[test]
fn ordinary_export_import_preserves_logical_artifacts_and_typed_links() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let source = tmp.path().join("source");
    let target = tmp.path().join("target");
    for path in [&home, &source, &target] {
        fs::create_dir_all(path).unwrap();
    }
    run(&source, &home, &["init", "-y"]);
    run(&target, &home, &["init", "-y"]);
    let seed = tmp.path().join("seed.json");
    fs::write(&seed, serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "artifacts": [
            {"id":"PRD-021", "canonical_key":"prd-portable", "kind":"prd", "status":"draft",
             "title":"Portable plan", "body":"Portable plan body.", "depth":"deep",
             "author":"Fixture Author", "parent_epic":"EPIC-007", "valid_until":"2099-12-31",
             "tags":["alpha","zeta"]},
            {"id":"RFC-022", "canonical_key":"rfc-portable", "kind":"rfc", "status":"draft",
             "title":"Portable design", "body":"Portable design body.", "depth":"standard", "tags":[]}
        ],
        "relations": [{"source":"RFC-022", "target":"PRD-021", "relation":"based_on",
                       "source_key":"rfc-portable", "target_key":"prd-portable"}]
    })).unwrap()).unwrap();
    run(&source, &home, &["import", seed.to_str().unwrap()]);
    let bundle = tmp.path().join("export.json");
    run(
        &source,
        &home,
        &["export", "--output", bundle.to_str().unwrap()],
    );
    let exported: Value = serde_json::from_slice(&fs::read(&bundle).unwrap()).unwrap();
    assert_eq!(exported["version"], 1);
    let artifacts = exported["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 2);
    let plan = artifacts
        .iter()
        .find(|a| a["canonical_key"] == "prd-portable")
        .unwrap();
    assert_eq!(plan["id"], "PRD-021");
    assert_eq!(plan["title"], "Portable plan");
    assert_eq!(plan["body"], "Portable plan body.");
    assert_eq!(plan["depth"], "deep");
    assert_eq!(plan["author"], "Fixture Author");
    assert_eq!(plan["parent_epic"], "EPIC-007");
    assert_eq!(plan["valid_until"], "2099-12-31");
    assert_eq!(plan["tags"], serde_json::json!(["alpha", "zeta"]));
    let relations = exported["relations"].as_array().unwrap();
    assert_eq!(relations.len(), 1);
    assert_eq!(relations[0]["source_key"], "rfc-portable");
    assert_eq!(relations[0]["target_key"], "prd-portable");
    assert_eq!(relations[0]["relation"], "based_on");
    run(&target, &home, &["import", bundle.to_str().unwrap()]);
    let listed: Value = serde_json::from_str(&run(&target, &home, &["list", "--json"])).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    for original in artifacts {
        let key = original["canonical_key"].as_str().unwrap();
        let fetched: Value =
            serde_json::from_str(&run(&target, &home, &["get", key, "--json"])).unwrap();
        for field in [
            "id",
            "canonical_key",
            "kind",
            "status",
            "title",
            "body",
            "depth",
            "author",
            "parent_epic",
            "valid_until",
            "tags",
        ] {
            assert_eq!(fetched[field], original[field], "{key} field {field}");
        }
    }
    let roundtrip = tmp.path().join("roundtrip.json");
    run(
        &target,
        &home,
        &["export", "--output", roundtrip.to_str().unwrap()],
    );
    let roundtrip: Value = serde_json::from_slice(&fs::read(roundtrip).unwrap()).unwrap();
    assert_eq!(roundtrip["relations"], exported["relations"]);
}

#[cfg(all(unix, not(feature = "semantic-search")))]
#[test]
fn restore_and_undo_report_committed_when_authorized_semantic_drain_fails() {
    use std::os::unix::fs::PermissionsExt;
    for command in ["restore", "undo-last"] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("workspace");
        let home = tmp.path().join("home");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&home).unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        run(&root, &home, &["init", "-y"]);
        run(&root, &home, &["new", "prd", "Committed restoration"]);
        let original_path = fs::read_dir(root.join(".forgeplan/prds"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let original_bytes = fs::read(&original_path).unwrap();
        run(&root, &home, &["delete", "PRD-001", "--yes"]);
        let ws = root.join(".forgeplan").canonicalize().unwrap();
        let config = ws.join("config.yaml");
        let original = fs::read_to_string(&config).unwrap();
        fs::write(
            &config,
            format!("{original}\nembedding:\n  model: bge-m3\n"),
        )
        .unwrap();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                forgeplan_core::constellation::runtime::setup_semantic_authority(
                    &ws,
                    &home.canonicalize().unwrap(),
                    std::time::Instant::now() + std::time::Duration::from_secs(120),
                ),
            )
            .unwrap();
        let receipt_path = fs::read_dir(ws.join("trash"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("receipt-")
            })
            .unwrap();
        let receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
        let expected_id = receipt["snapshot"]["id"].as_str().unwrap();
        let args: &[&str] = if command == "restore" {
            &["restore", "PRD-001", "--json-version=2"]
        } else {
            &["undo-last", "--json-version=2"]
        };
        let output = Command::cargo_bin("forgeplan")
            .unwrap()
            .args(args)
            .current_dir(&root)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_DATA_HOME", &home)
            .env("HF_HUB_OFFLINE", "1")
            .env_remove("FORGEPLAN_WORKSPACE")
            .env_remove("FORGEPLAN_JSON")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.ends_with(b"\n"));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "ok": false,
                "error": {
                    "code": "restore_failed",
                    "message": "restore committed, but semantic drain failed",
                    "details": {"restore_state": "committed", "artifact_id": expected_id, "drain_state": "failed"}
                },
                "meta": {"v": 2}
            })
        );
        assert_eq!(
            output.stderr.as_slice(),
            b"Error: restore committed, but semantic drain failed\n"
        );
        let restored_receipt = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(forgeplan_core::undo::read_receipt(&receipt_path))
            .unwrap();
        assert!(restored_receipt.consumed);
        assert_eq!(restored_receipt.snapshot.id, expected_id);
        assert_eq!(fs::read(&original_path).unwrap(), original_bytes);
        json_contract_capture::record(
            command,
            2,
            2,
            &output,
            1,
            b"Error: restore committed, but semantic drain failed\n",
            "original bytes restored and receipt consumed",
        );
    }
}
