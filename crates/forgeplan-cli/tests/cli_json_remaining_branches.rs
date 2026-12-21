//! Additional real-process branch captures. Live-provider tests are opt-in.
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;
#[path = "support/live_reason_provider.rs"]
mod live_reason_provider;

use live_reason_provider::{LiveReasonProvider, published_notes, remove_llm_overrides};

fn run(root: &Path, home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_forgeplan"));
    command
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("FORGEPLAN_MODEL_CACHE", home.join("models"))
        .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1")
        .env("HF_HUB_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env_remove("FORGEPLAN_JSON")
        .env_remove("FORGEPLAN_WORKSPACE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    remove_llm_overrides(&mut command);
    command.output().unwrap()
}

fn prd_files(root: &Path) -> std::collections::BTreeMap<std::ffi::OsString, Vec<u8>> {
    fs::read_dir(root.join(".forgeplan/prds"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), fs::read(entry.path()).unwrap())
        })
        .collect()
}

#[cfg(not(feature = "semantic-search"))]
#[test]
#[ignore = "requires an approved live LLM configuration and provider authorization"]
fn reason_save_managed_reconcile_failure_preserves_committed_note_and_link() {
    if let Some(workspace) = std::env::var_os("FORGEPLAN_TEST_AUTHORITY_WORKSPACE") {
        let home = std::env::var_os("FORGEPLAN_TEST_AUTHORITY_HOME")
            .expect("private fixture home required");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                forgeplan_core::constellation::runtime::setup_semantic_authority(
                    Path::new(&workspace),
                    Path::new(&home),
                    std::time::Instant::now() + std::time::Duration::from_secs(120),
                ),
            )
            .expect("prepare local semantic authority before the tested mutation");
        return;
    }
    let llm = LiveReasonProvider::load();

    for version in [1, 2] {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        assert!(run(&root, &home, &["init", "-y"]).status.success());
        let ws = root.join(".forgeplan");
        let source = ws.join("prds/PRD-001-analysis-plan.md");
        let source_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Analysis plan\nslug: prd-analysis-plan\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nA team needs a reliable estimate.\n\n## Goals\n\nPreserve the requirements.\n";
        fs::write(&source, source_bytes).unwrap();
        let workspace_config = ws.join("config.yaml");
        let mut config: serde_yaml::Value =
            serde_yaml::from_slice(&fs::read(&workspace_config).unwrap()).unwrap();
        let mapping = config.as_mapping_mut().unwrap();
        mapping.insert(serde_yaml::Value::String("llm".into()), llm.config.clone());
        mapping.insert(
            serde_yaml::Value::String("embedding".into()),
            serde_yaml::from_str("model: bge-m3").unwrap(),
        );
        fs::write(&workspace_config, serde_yaml::to_string(&config).unwrap()).unwrap();
        let canonical_ws = ws.canonicalize().unwrap();
        let canonical_home = home.canonicalize().unwrap();
        let setup = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "reason_save_managed_reconcile_failure_preserves_committed_note_and_link",
                "--ignored",
            ])
            .env("FORGEPLAN_TEST_AUTHORITY_WORKSPACE", &canonical_ws)
            .env("FORGEPLAN_TEST_AUTHORITY_HOME", &canonical_home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("FORGEPLAN_MODEL_CACHE", home.join("models"))
            .env("HF_HUB_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            setup.status.success(),
            "private local semantic authority setup failed"
        );
        assert!(
            String::from_utf8_lossy(&setup.stdout).contains("1 passed"),
            "private authority setup test did not run"
        );
        assert!(
            run(&root, &home, &["index"]).status.success(),
            "managed index setup failed"
        );
        assert!(forgeplan_core::constellation::facade::workspace_is_migrated(&ws));
        let current = ws.join("lance/CURRENT.json");
        let current_before =
            fs::read(&current).expect("managed CURRENT must exist before mutation");

        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = run(
            &root,
            &home,
            &["reason", "prd-analysis-plan", "--fpf", "--save", flag],
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "expected post-commit reconciliation failure"
        );
        let value: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
        assert_eq!(value["ok"], false);
        assert_eq!(
            fs::read(&source).unwrap().as_slice(),
            source_bytes.as_slice()
        );
        assert_eq!(fs::read(&current).unwrap(), current_before);
        let notes = published_notes(&ws.join("notes"));
        assert_eq!(notes.len(), 1);
        let note = fs::read_to_string(&notes[0]).unwrap();
        assert!(note.contains("informs") && note.contains("prd-analysis-plan"));
        let exported = run(&root, &home, &["export", "--json-version=2"]);
        assert_eq!(exported.status.code(), Some(0));
        let bundle: Value = serde_json::from_slice(&exported.stdout).unwrap();
        let artifact = bundle["result"]["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == "note" && item["title"] == "ADI analysis of PRD-001")
            .unwrap();
        let note_id = artifact["id"].as_str().unwrap();
        let note_key = artifact["canonical_key"].as_str().unwrap();
        assert!(
            bundle["result"]["relations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|edge| edge["source_key"] == note_key
                    && edge["target_key"] == "prd-analysis-plan"
                    && edge["relation"] == "informs")
        );
        let prefix = llm.stderr(
            "  No FPF sections found (run `forgeplan fpf ingest` first)\n",
            "note: derived index reconciliation follows the canonical mutation\n",
        );
        let stderr = if version == 2 {
            assert_eq!(value["error"]["code"], "save_failed");
            let details = &value["error"]["details"];
            assert_eq!(details["stage"], "reconcile");
            assert_eq!(details["note_state"], "committed");
            assert_eq!(details["note_id"], note_id);
            assert_eq!(details["note_key"], note_key);
            assert_eq!(details["link_state"], "committed");
            assert_eq!(details["reconcile_state"], "failed");
            format!("{prefix}Error: reason save failed at reconcile\n")
        } else {
            let message = format!(
                "reason note {note_id} ({note_key}) and link committed; index reconciliation was not confirmed"
            );
            assert_eq!(value["error"], message);
            format!("{prefix}Error: {message}\n")
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        if version == 2 {
            json_contract_capture::record_stage(
                "reason",
                (6, "reconcile"),
                version,
                &output,
                1,
                stderr.as_bytes(),
                "note and link committed; source and published generation unchanged",
            );
        } else {
            json_contract_capture::record(
                "reason",
                6,
                version,
                &output,
                1,
                stderr.as_bytes(),
                "note and link committed; source and published generation unchanged",
            );
        }
    }
}

#[test]
fn selected_tree_and_blocked_reports_preserve_canonical_source() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let source = root.join(".forgeplan/prds/PRD-001-selected-report.md");
    let source_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Selected report\nslug: prd-selected-report\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nKeep the report read-only.\n";
    fs::write(&source, source_bytes).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        for (command, stderr) in [
            ("tree", &b"Next: forgeplan health\n"[..]),
            ("blocked", &b""[..]),
        ] {
            let output = run(&root, &home, &[command, "prd-selected-report", flag]);
            assert_eq!(output.status.code(), Some(0));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if version == 2 {
                assert_eq!(document["ok"], true);
                &document["result"]
            } else {
                &document
            };
            assert_eq!(result["id"], "PRD-001");
            assert_eq!(result["canonical_key"], "prd-selected-report");
            if command == "tree" {
                assert_eq!(result["children"], serde_json::json!([]));
            } else {
                assert_eq!(result["blocked"], false);
                assert_eq!(result["blocked_by"], serde_json::json!([]));
            }
            assert_eq!(
                fs::read(&source).unwrap().as_slice(),
                source_bytes.as_slice()
            );
            json_contract_capture::record(
                command,
                0,
                version,
                &output,
                0,
                stderr,
                "selected report resolved the canonical source without changing it",
            );
        }
    }
}

#[test]
fn playbook_show_and_validate_missing_target_do_not_create_workspace() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let stderr = b"Error: no playbook named `missing-playbook-0391` and no file at that path\nFix: forgeplan playbook list\n";
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        for (subcommand, name) in [("show", "playbook show"), ("validate", "playbook validate")] {
            let output = run(
                &root,
                &home,
                &["playbook", subcommand, "missing-playbook-0391", flag],
            );
            assert_eq!(output.status.code(), Some(2));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            if version == 2 {
                assert_eq!(document["error"]["code"], "playbook_target_not_found");
            } else {
                assert_eq!(document["passed"], false);
                assert_eq!(document["target"], "missing-playbook-0391");
            }
            assert!(!root.join(".forgeplan").exists());
            json_contract_capture::record(
                name,
                1,
                version,
                &output,
                2,
                stderr,
                "unresolved target did not create a workspace",
            );
        }
    }
}

#[test]
fn fpf_rules_json_flat_and_default_share_the_same_read_only_result() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let config_path = root.join(".forgeplan/config.yaml");
    let before = fs::read(&config_path).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["fpf", "rules", flag]);
        let flat = run(&root, &home, &["fpf", "rules", "--flat", flag]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(flat.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let flat_document: Value = serde_json::from_slice(&flat.stdout).unwrap();
        assert_eq!(document, flat_document);
        let result = if version == 2 {
            assert_eq!(document["ok"], true);
            &document["result"]
        } else {
            &document
        };
        assert!(result["rules"].is_array());
        assert_eq!(
            result["count"].as_u64().unwrap() as usize,
            result["rules"].as_array().unwrap().len()
        );
        assert_eq!(fs::read(&config_path).unwrap(), before);
        json_contract_capture::record(
            "fpf rules",
            0,
            version,
            &output,
            0,
            b"",
            "config unchanged and flat mode preserved JSON rules",
        );
    }
}

#[test]
fn progress_captures_empty_and_scoped_checkbox_states() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let before = prd_files(&root);
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["progress", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["progress"], serde_json::json!([]));
        assert_eq!(result["_next_action"], "forgeplan new prd \"<title>\"");
        assert_eq!(prd_files(&root), before);
        assert!(output.stderr.is_empty());
        json_contract_capture::record(
            "progress",
            0,
            version,
            &output,
            0,
            b"",
            "workspace contains no artifact",
        );
    }
    for (number, slug, body, branch, completed, total) in [
        (1, "prd-progress-complete", "- [x] done\n", 2, 1, 1),
        (
            2,
            "prd-progress-incomplete",
            "- [x] done\n- [ ] pending\n",
            3,
            1,
            2,
        ),
        (3, "prd-progress-none", "No checkboxes.\n", 4, 0, 0),
    ] {
        let source = root.join(format!(".forgeplan/prds/PRD-{number:03}-progress.md"));
        let bytes = format!(
            "---\nid: PRD-{number:03}\nkind: prd\nstatus: draft\ntitle: Progress {number}\nslug: {slug}\npredicted_number: {number}\nassigned_number: null\ndepth: standard\n---\n\n{body}"
        );
        fs::write(&source, &bytes).unwrap();
        for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
            let output = run(&root, &home, &["progress", slug, flag]);
            assert_eq!(output.status.code(), Some(0));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if version == 2 {
                &document["result"]
            } else {
                &document
            };
            let rows = result["progress"].as_array().unwrap();
            if total == 0 {
                assert!(rows.is_empty());
            } else {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["id"], format!("PRD-{number:03}"));
                assert_eq!(rows[0]["completed"], completed);
                assert_eq!(rows[0]["total"], total);
            }
            let verb = if branch == 2 { "activate" } else { "get" };
            assert_eq!(result["_next_action"], format!("forgeplan {verb} {slug}"));
            assert_eq!(fs::read_to_string(&source).unwrap(), bytes);
            assert!(output.stderr.is_empty());
            json_contract_capture::record(
                "progress",
                branch,
                version,
                &output,
                0,
                b"",
                "scoped checkbox state and canonical source are unchanged",
            );
        }
    }
}

#[test]
fn migrate_secrets_without_workspace_refuses_before_writing() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let stderr = b"Error: no `.forgeplan/` workspace found in current dir or any parent.\nFix: cd into a forgeplan workspace, or run `forgeplan init` to create one.\n";
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["migrate-secrets", flag]);
        assert_eq!(output.status.code(), Some(2));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["ok"], false);
        if version == 2 {
            assert_eq!(document["error"]["code"], "workspace_unavailable");
            assert_eq!(document["error"]["details"], serde_json::json!({}));
        } else {
            assert_eq!(document["error"], "no .forgeplan/ workspace found");
        }
        assert!(!root.join(".forgeplan").exists());
        json_contract_capture::record(
            "migrate-secrets",
            1,
            version,
            &output,
            2,
            stderr,
            "no workspace or secrets file was created",
        );
    }
}

#[test]
fn graph_with_real_frontmatter_link_reports_canonical_edge() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let prd = root.join(".forgeplan/prds/PRD-001-graph.md");
    let spec = root.join(".forgeplan/specs/SPEC-001-graph.md");
    let prd_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Graph source\nslug: prd-graph-source\npredicted_number: 1\nassigned_number: null\ndepth: standard\nlinks:\n  - target: SPEC-001\n    relation: based_on\n---\n\n## Problem\n\nA real dependency edge.\n";
    let spec_bytes = b"---\nid: SPEC-001\nkind: spec\nstatus: draft\ntitle: Graph target\nslug: spec-graph-target\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Requirements\n\nKeep the edge.\n";
    fs::write(&prd, prd_bytes).unwrap();
    fs::write(&spec, spec_bytes).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["graph", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(
            result["edges"],
            serde_json::json!([{
                "from": "prd-graph-source", "to": "spec-graph-target", "relation": "based_on"
            }])
        );
        assert_eq!(
            result["_next_action"],
            "forgeplan graph | mmdc -o graph.png"
        );
        assert_eq!(fs::read(&prd).unwrap().as_slice(), prd_bytes.as_slice());
        assert_eq!(fs::read(&spec).unwrap().as_slice(), spec_bytes.as_slice());
        json_contract_capture::record(
            "graph",
            1,
            version,
            &output,
            0,
            b"",
            "both canonical source files and the declared edge remain unchanged",
        );
    }
}

#[test]
fn estimate_with_no_work_items_reports_zero_without_writing_source() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let source = root.join(".forgeplan/prds/PRD-001-empty-estimate.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Empty estimate\nslug: prd-empty-estimate\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nNo work items have been defined yet.\n";
    fs::write(&source, bytes).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["estimate", "prd-empty-estimate", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let payload = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(payload["result"]["artifact_id"], "PRD-001");
        assert_eq!(payload["result"]["items"], serde_json::json!([]));
        assert_eq!(payload["result"]["total_score"], 0.0);
        assert_eq!(payload["_next_action"], "forgeplan get prd-empty-estimate");
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        json_contract_capture::record(
            "estimate",
            0,
            version,
            &output,
            0,
            b"",
            "empty estimate and source remain unchanged",
        );
    }
}

#[test]
fn stale_report_includes_expired_source_without_mutation() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let source = root.join(".forgeplan/prds/PRD-001-expired.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Expired decision\nslug: prd-expired-decision\nvalid_until: '2001-01-01'\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nThe decision expired.\n";
    fs::write(&source, bytes).unwrap();
    let text = run(&root, &home, &["stale"]);
    assert!(text.status.success());
    let stdout = std::str::from_utf8(&text.stdout).unwrap();
    assert!(stdout.contains("PRD-001"));
    assert!(stdout.lines().any(|line| line == "Done."));
    assert!(!stdout.contains("Next: forgeplan renew "));
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["stale", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        let stale = result["stale"].as_array().unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0]["id"], "PRD-001");
        assert_eq!(stale[0]["valid_until"], "2001-01-01");
        assert!(stale[0]["days_expired"].as_i64().unwrap() > 0);
        assert_eq!(result["_next_action"], Value::Null);
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        json_contract_capture::record(
            "stale",
            1,
            version,
            &output,
            0,
            b"",
            "expired source remains unchanged",
        );
    }

    let eligible = root.join(".forgeplan/prds/PRD-002-eligible.md");
    let eligible_bytes = b"---\nid: PRD-002\nkind: prd\nstatus: stale\ntitle: Eligible decision\nslug: prd-eligible-decision\nvalid_until: '2002-01-01'\npredicted_number: 2\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nReview the decision before renewal.\n";
    fs::write(&eligible, eligible_bytes).unwrap();
    let text = run(&root, &home, &["stale"]);
    assert!(text.status.success());
    let stdout = std::str::from_utf8(&text.stdout).unwrap();
    assert!(stdout.contains("Next: forgeplan renew PRD-002 "));
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["stale", flag]);
        assert!(output.status.success());
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["stale"].as_array().unwrap().len(), 2);
        assert!(
            result["_next_action"]
                .as_str()
                .unwrap()
                .starts_with("forgeplan renew PRD-002 ")
        );
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        assert_eq!(
            fs::read(&eligible).unwrap().as_slice(),
            eligible_bytes.as_slice()
        );
    }
}

#[test]
fn score_without_id_returns_usage_without_opening_a_workspace() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["score", flag]);
        assert_eq!(output.status.code(), Some(1));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["ok"], false);
        let stderr: &[u8] = if version == 2 {
            assert_eq!(document["error"]["code"], "invalid_arguments");
            assert_eq!(document["error"]["details"], serde_json::json!({}));
            b"Error: invalid_arguments: command failed\n"
        } else {
            assert_eq!(document["error"], "Usage: forgeplan score <ID>");
            b"Error: Usage: forgeplan score <ID>\n"
        };
        assert!(!root.join(".forgeplan").exists());
        assert!(!home.join(".forgeplan").exists());
        assert_eq!(output.stderr, stderr);
        json_contract_capture::record(
            "score",
            2,
            version,
            &output,
            1,
            stderr,
            "usage refusal created no workspace",
        );
    }
}

#[test]
fn validate_empty_workspace_reports_no_eligible_artifacts() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let before = prd_files(&root);
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["validate", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["results"], serde_json::json!([]));
        assert_eq!(result["_next_action"], "forgeplan health");
        assert_eq!(prd_files(&root), before);
        assert!(output.stderr.is_empty());
        json_contract_capture::record(
            "validate",
            3,
            version,
            &output,
            0,
            b"",
            "workspace remains without eligible artifacts",
        );
    }
}

#[test]
fn validate_all_and_ci_report_the_active_invalid_artifact() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let source = root.join(".forgeplan/prds/PRD-001-invalid-validation.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Invalid validation\nslug: prd-invalid-validation\npredicted_number: 1\nassigned_number: null\ndepth: deep\n---\n\nOnly a bare body, without required PRD sections.\n";
    fs::write(&source, bytes).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        for (ci, branch) in [(false, 1), (true, 2)] {
            let args: &[&str] = if ci {
                &["validate", "--ci", flag]
            } else {
                &["validate", flag]
            };
            let output = run(&root, &home, args);
            assert_eq!(output.status.code(), Some(1));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if version == 2 {
                &document["result"]
            } else {
                &document
            };
            let rows = result["results"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["artifact_id"], "PRD-001");
            assert_eq!(rows[0]["passed"], false);
            let errors = rows[0]["errors"].as_u64().unwrap();
            assert!(errors > 0);
            let stderr = if ci {
                format!("CI FAILED — {errors} MUST error(s) in 1 artifact(s)\n")
            } else {
                String::new()
            };
            assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
            json_contract_capture::record(
                "validate",
                branch,
                version,
                &output,
                1,
                stderr.as_bytes(),
                "one active invalid PRD was reported and its source remains unchanged",
            );
        }
    }
}

#[test]
fn score_single_uses_real_canonical_artifact_without_evidence() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let source = root.join(".forgeplan/prds/PRD-001-score.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Score example\nslug: prd-score-example\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nScore this decision without evidence.\n";
    fs::write(&source, bytes).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["score", "prd-score-example", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["id"], "PRD-001");
        assert_eq!(result["title"], "Score example");
        assert!(result["r_eff"].is_number());
        assert_eq!(result["evidence"], serde_json::json!([]));
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        json_contract_capture::record(
            "score",
            1,
            version,
            &output,
            0,
            b"",
            "canonical score input remains unchanged and has no evidence",
        );
    }
}

#[test]
fn missing_workspace_report_failures_do_not_create_state() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let cases: &[(&str, usize, &[&str], &str)] = &[
        ("status", 3, &["status"], "read_failed"),
        (
            "validate",
            4,
            &["validate", "PRD-001"],
            "source_or_resolution_error",
        ),
        (
            "score",
            3,
            &["score", "PRD-001"],
            "source_or_resolution_error",
        ),
        ("estimate", 2, &["estimate", "PRD-001"], "estimate_failed"),
        ("graph", 2, &["graph"], "read_failed"),
        ("stale", 2, &["stale"], "read_failed"),
        (
            "progress",
            5,
            &["progress", "PRD-001"],
            "source_or_resolution_error",
        ),
        (
            "claim",
            2,
            &["claim", "PRD-001", "--agent", "fixture"],
            "claim_failed",
        ),
        ("decay", 2, &["decay"], "scoring_failed"),
        (
            "reason",
            7,
            &["reason", "PRD-001"],
            "source_or_resolution_error",
        ),
        (
            "context",
            4,
            &["context", "PRD-001"],
            "source_or_resolution_error",
        ),
    ];
    for (command, branch, args, code) in cases {
        for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
            let mut invocation = args.to_vec();
            invocation.push(flag);
            let output = run(&root, &home, &invocation);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{command} missing-workspace exit"
            );
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(document["ok"], false);
            let stderr = if version == 2 {
                assert_eq!(document["error"]["code"], *code);
                format!("Error: {code}: command failed\n")
            } else {
                assert_eq!(
                    document["error"],
                    "No .forgeplan/ found. Run `forgeplan init` first."
                );
                "Error: No .forgeplan/ found. Run `forgeplan init` first.\n".to_string()
            };
            assert!(!root.join(".forgeplan").exists());
            json_contract_capture::record(
                command,
                *branch,
                version,
                &output,
                1,
                stderr.as_bytes(),
                "missing workspace remained uncreated",
            );
        }
    }
}

#[test]
fn legacy_get_missing_workspace_is_a_structured_failure() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let output = run(&root, &home, &["get", "PRD-001", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["ok"], false);
    assert_eq!(
        document["error"],
        "No .forgeplan/ found. Run `forgeplan init` first."
    );
    assert!(!root.join(".forgeplan").exists());
    json_contract_capture::record(
        "get",
        3,
        1,
        &output,
        1,
        b"Error: No .forgeplan/ found. Run `forgeplan init` first.\n",
        "missing workspace remained uncreated",
    );
}

#[test]
#[ignore = "requires an approved live LLM configuration and provider authorization"]
fn reason_without_save_captures_the_real_provider_response_shape() {
    let llm = LiveReasonProvider::load();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        assert!(run(&root, &home, &["init", "-y"]).status.success());
        let ws = root.join(".forgeplan");
        let source = ws.join("prds/PRD-001-reason-no-save.md");
        let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Reason without save\nslug: prd-reason-no-save\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nAnalyze a real decision without mutating it.\n";
        fs::write(&source, bytes).unwrap();
        let workspace_config = ws.join("config.yaml");
        let mut config: serde_yaml::Value =
            serde_yaml::from_slice(&fs::read(&workspace_config).unwrap()).unwrap();
        config
            .as_mapping_mut()
            .unwrap()
            .insert(serde_yaml::Value::String("llm".into()), llm.config.clone());
        fs::write(&workspace_config, serde_yaml::to_string(&config).unwrap()).unwrap();
        let output = run(&root, &home, &["reason", "prd-reason-no-save", flag]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "approved live provider did not return a reasoning result"
        );
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["artifact_id"], "PRD-001");
        let branch = if result.get("adi_output").is_some() {
            assert!(result["adi_output"].is_object());
            0
        } else {
            assert!(
                result["adi_analysis"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            );
            1
        };
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        assert!(published_notes(&ws.join("notes")).is_empty());
        let stderr = llm.stderr("", "");
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        json_contract_capture::record(
            "reason",
            branch,
            version,
            &output,
            0,
            stderr.as_bytes(),
            "source unchanged and no note was created without --save",
        );
    }
}

#[test]
fn smart_search_empty_and_keyword_match_are_distinct_completed_results() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    assert!(run(&root, &home, &["init", "-y"]).status.success());
    let before = prd_files(&root);
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["search", "satellite", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["results"], serde_json::json!([]));
        assert_eq!(result["_next_action"], "forgeplan new prd \"<title>\"");
        assert_eq!(prd_files(&root), before);
        assert!(output.stderr.is_empty());
        json_contract_capture::record(
            "search",
            5,
            version,
            &output,
            0,
            b"",
            "smart search left an empty corpus unchanged",
        );
    }
    let source = root.join(".forgeplan/prds/PRD-001-satellite.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Satellite guidance\nslug: prd-satellite-guidance\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nSatellite guidance needs accurate positioning.\n";
    fs::write(&source, bytes).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["search", "satellite", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        let rows = result["results"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "PRD-001");
        assert_eq!(rows[0]["canonical_key"], "prd-satellite-guidance");
        assert_eq!(rows[0]["mode"], "smart");
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        assert!(output.stderr.is_empty());
        json_contract_capture::record(
            "search",
            4,
            version,
            &output,
            0,
            b"",
            "smart match retained the canonical source unchanged",
        );
    }
}

/// macOS Seatbelt denies writes to final Markdown paths while allowing the
/// `.projection-*` temporary write and hard-link publication. This is an
/// explicit live-provider lane; no retry or scheduler race selects the fault.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires sandbox-exec and the approved live LLM configuration"]
fn reason_save_link_failure_preserves_published_note() {
    let llm = LiveReasonProvider::load();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        assert!(run(&root, &home, &["init", "-y"]).status.success());
        let ws = root.join(".forgeplan");
        let source = ws.join("prds/PRD-001-link-refusal.md");
        let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Link refusal\nslug: prd-link-refusal\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Problem\n\nRecord partial publication truthfully.\n";
        fs::write(&source, bytes).unwrap();
        let workspace_config = ws.join("config.yaml");
        let mut config: serde_yaml::Value =
            serde_yaml::from_slice(&fs::read(&workspace_config).unwrap()).unwrap();
        config
            .as_mapping_mut()
            .unwrap()
            .insert(serde_yaml::Value::String("llm".into()), llm.config.clone());
        fs::write(&workspace_config, serde_yaml::to_string(&config).unwrap()).unwrap();
        assert!(
            run(&root, &home, &["index"]).status.success(),
            "managed index setup failed"
        );
        assert!(forgeplan_core::constellation::facade::workspace_is_migrated(&ws));
        let current = ws.join("lance/CURRENT.json");
        let current_before = fs::read(&current).unwrap();
        let notes = ws.join("notes");
        let notes_path = notes
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let profile = temp.path().join("deny-note-rewrite.sb");
        fs::write(&profile, format!("(version 1)\n(allow default)\n(deny file-write-data (require-all (subpath \"{notes_path}\") (regex #\".*[.]md$\")))\n")).unwrap();
        let mut command = Command::new("/usr/bin/sandbox-exec");
        command
            .arg("-f")
            .arg(&profile)
            .arg(env!("CARGO_BIN_EXE_forgeplan"))
            .args(["reason", "prd-link-refusal", "--fpf", "--save", flag])
            .current_dir(&root)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("FORGEPLAN_MODEL_CACHE", home.join("models"))
            .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1")
            .env("HF_HUB_OFFLINE", "1")
            .env("NO_COLOR", "1")
            .env_remove("FORGEPLAN_JSON")
            .env_remove("FORGEPLAN_WORKSPACE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        remove_llm_overrides(&mut command);
        let output = command.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "expected the post-publication link write refusal"
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], false);
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        assert_eq!(fs::read(&current).unwrap(), current_before);
        let entries = published_notes(&notes);
        assert_eq!(entries.len(), 1);
        let note = fs::read_to_string(&entries[0]).unwrap();
        let (frontmatter, _) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&note).unwrap();
        let note_id = frontmatter["id"].as_str().unwrap();
        let note_key =
            forgeplan_core::artifact::canonical_key::canonical_key_from_document(note_id, &note);
        assert!(
            frontmatter
                .get("links")
                .is_none_or(|links| links.as_sequence().is_some_and(Vec::is_empty))
        );
        let prefix = llm.stderr(
            "  No FPF sections found (run `forgeplan fpf ingest` first)\n",
            "",
        );
        let stderr = if version == 2 {
            assert_eq!(value["error"]["code"], "save_failed");
            let details = &value["error"]["details"];
            assert_eq!(details["stage"], "link");
            assert_eq!(details["note_state"], "committed");
            assert_eq!(details["note_id"], note_id);
            assert_eq!(details["note_key"], note_key);
            assert_eq!(details["link_state"], "unknown");
            assert_eq!(details["drain_state"], "not_started");
            format!("{prefix}Error: reason save failed at link\n")
        } else {
            let message =
                format!("reason note {note_id} ({note_key}) committed; link outcome is unknown");
            assert_eq!(value["error"], message);
            format!("{prefix}Error: {message}\n")
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        if version == 2 {
            json_contract_capture::record_stage(
                "reason",
                (6, "link"),
                version,
                &output,
                1,
                stderr.as_bytes(),
                "published note has no link; source and generation unchanged",
            );
        } else {
            json_contract_capture::record(
                "reason",
                6,
                version,
                &output,
                1,
                stderr.as_bytes(),
                "published note has no link; source and generation unchanged",
            );
        }
    }
}

#[test]
fn federated_reads_refuse_an_absent_constellation_without_creating_one() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let cases: &[(&str, usize, &[&str])] = &[
        ("constellation get", 7, &["constellation", "get", "PRD-001"]),
        (
            "constellation pack",
            1,
            &["constellation", "pack", "review"],
        ),
        ("constellation graph", 1, &["constellation", "graph"]),
        (
            "constellation impact",
            2,
            &["constellation", "impact", "PRD-001"],
        ),
    ];
    for (command, branch, args) in cases {
        for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
            let mut invocation = args.to_vec();
            invocation.push(flag);
            let output = run(&root, &home, &invocation);
            assert_eq!(output.status.code(), Some(1));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(document["ok"], false);
            let stderr: &[u8] = if version == 2 {
                assert_eq!(document["error"]["code"], "internal");
                b"Error: internal: command failed\n"
            } else {
                assert_eq!(document["error"], "no active constellation");
                b"Error: no active constellation\n"
            };
            assert!(!home.join(".forgeplan").exists());
            assert!(!root.join(".forgeplan").exists());
            json_contract_capture::record(
                command,
                *branch,
                version,
                &output,
                1,
                stderr,
                "no constellation or workspace was created",
            );
        }
    }
}

#[test]
fn ci_assign_id_empty_legacy_result_reports_no_candidates() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let output = run(&root, &home, &["ci-assign-id", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["summary"]["exit_code"], 2);
    assert_eq!(document["assignments"], serde_json::json!([]));
    assert!(!root.join(".forgeplan").exists());
    json_contract_capture::record(
        "ci-assign-id",
        1,
        1,
        &output,
        2,
        b"",
        "no candidate artifacts or workspace were created",
    );
}
