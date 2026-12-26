use std::path::Path;
use std::process::Output;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;

fn private_home(root: &Path) -> std::path::PathBuf {
    static HOMES: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, TempDir>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut homes = HOMES.lock().unwrap();
    homes
        .entry(root.to_path_buf())
        .or_insert_with(|| TempDir::new().unwrap())
        .path()
        .to_path_buf()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::cargo_bin("forgeplan")
        .unwrap()
        .current_dir(root)
        .env_remove("FORGEPLAN_JSON")
        .env("HOME", private_home(root))
        .env_remove("FORGEPLAN_WORKSPACE")
        .env("HF_HUB_OFFLINE", "1")
        .args(args)
        .output()
        .unwrap()
}

fn document(output: &Output) -> Value {
    assert!(output.stdout.ends_with(b"\n"));
    serde_json::from_slice(&output.stdout).expect("stdout is exactly one JSON document")
}

#[test]
fn list_v1_and_v2_preserve_empty_and_populated_results() {
    let tmp = TempDir::new().unwrap();
    assert!(run(tmp.path(), &["init", "-y"]).status.success());
    let empty_v1 = run(tmp.path(), &["list", "--json"]);
    let empty_v2 = run(tmp.path(), &["list", "--json-version", "2"]);
    assert!(empty_v1.status.success());
    assert!(empty_v2.status.success());
    assert_eq!(document(&empty_v1), serde_json::json!([]));
    let empty = document(&empty_v2);
    assert_eq!(empty["ok"], true);
    assert_eq!(empty["meta"]["v"], 2);
    assert_eq!(empty["result"], serde_json::json!([]));
    json_contract_capture::record(
        "list",
        0,
        1,
        &empty_v1,
        0,
        b"Next: forgeplan new prd \"<title>\"\n",
        "empty result",
    );
    json_contract_capture::record(
        "list",
        0,
        2,
        &empty_v2,
        0,
        b"Next: forgeplan new prd \"<title>\"\n",
        "empty result",
    );

    let created = run(tmp.path(), &["new", "prd", "Read contract fixture"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let lock = tmp.path().join(".forgeplan/.lock");
    if lock.exists() {
        std::fs::remove_file(&lock).unwrap();
    }
    let v1 = run(tmp.path(), &["list", "--json"]);
    let v2 = run(tmp.path(), &["list", "--json-version", "2"]);
    assert!(v1.status.success());
    assert!(v2.status.success());
    let legacy = document(&v1);
    assert!(
        legacy
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["title"] == "Read contract fixture")
    );
    assert_eq!(document(&v2)["result"], legacy);
    json_contract_capture::record(
        "list",
        1,
        1,
        &v1,
        0,
        b"Next: forgeplan get PRD-001\n",
        "one created artifact is listed",
    );
    json_contract_capture::record(
        "list",
        1,
        2,
        &v2,
        0,
        b"Next: forgeplan get PRD-001\n",
        "one created artifact is listed",
    );
    assert!(
        !lock.exists(),
        "a fresh list read must not create a workspace lock"
    );
}

#[cfg(unix)]
#[test]
fn capture_creates_private_nested_directory() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let existing = tmp.path().join("existing");
    std::fs::create_dir(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o751)).unwrap();
    let nested = existing.join("missing").join("deep");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "list_v1_and_v2_preserve_empty_and_populated_results",
        ])
        .env("FORGEPLAN_JSON_CONTRACT_CAPTURE", &nested)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "child test failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let captures: Vec<_> = std::fs::read_dir(&nested)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            assert!(entry.file_type().unwrap().is_file());
            assert_eq!(
                entry.metadata().unwrap().permissions().mode() & 0o777,
                0o600
            );
            let bytes = std::fs::read(entry.path()).unwrap();
            serde_json::from_slice::<Value>(&bytes).expect("capture is valid JSON")
        })
        .collect();
    assert_eq!(captures.len(), 4);
    let cases: std::collections::HashSet<_> = captures
        .iter()
        .map(|capture| {
            assert_eq!(capture["command"], "list");
            (
                capture["branch"].as_u64().unwrap(),
                capture["version"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(cases.len(), 4);
    assert_eq!(cases, [(0, 1), (0, 2), (1, 1), (1, 2)].into());
    assert_eq!(
        std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
        0o751
    );
    assert_eq!(
        std::fs::metadata(existing.join("missing"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn capture_with_empty_path_keeps_child_cwd_behavior() {
    let cwd = TempDir::new().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "list_v1_and_v2_preserve_empty_and_populated_results",
        ])
        .current_dir(cwd.path())
        .env("FORGEPLAN_JSON_CONTRACT_CAPTURE", "")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "child test failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let captures: Vec<_> = std::fs::read_dir(cwd.path())
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            assert_eq!(
                path.extension().and_then(std::ffi::OsStr::to_str),
                Some("json")
            );
            serde_json::from_slice::<Value>(&std::fs::read(path).unwrap())
                .expect("capture is valid JSON")
        })
        .collect();
    assert_eq!(captures.len(), 4);
}

#[test]
fn read_reports_keep_their_v1_payload_inside_v2() {
    let tmp = TempDir::new().unwrap();
    assert!(run(tmp.path(), &["init", "-y"]).status.success());
    assert!(
        run(tmp.path(), &["new", "prd", "Report fixture"])
            .status
            .success()
    );
    let source = std::fs::read_dir(tmp.path().join(".forgeplan/prds"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let source_bytes = std::fs::read(&source).unwrap();
    for command in [
        "blindspots",
        "blocked",
        "contradictions",
        "decay",
        "drift",
        "fgr",
        "gaps",
        "graph",
        "journal",
        "order",
        "orphans",
        "progress",
        "stale",
        "tree",
    ] {
        let v1 = run(tmp.path(), &[command, "--json"]);
        let v2 = run(tmp.path(), &[command, "--json-version", "2"]);
        assert!(
            v1.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&v1.stderr)
        );
        assert!(
            v2.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&v2.stderr)
        );
        let result = document(&v2);
        assert_eq!(result["ok"], true, "{command}");
        assert_eq!(result["meta"]["v"], 2, "{command}");
        assert_eq!(result["result"], document(&v1), "{command}");
        let branch = match command {
            "blocked" | "tree" | "progress" => 1,
            _ => 0,
        };
        match command {
            "graph" => assert_eq!(result["result"]["edges"], serde_json::json!([])),
            "stale" => assert_eq!(result["result"]["stale"], serde_json::json!([])),
            "decay" => assert_eq!(result["result"]["entries"], serde_json::json!([])),
            _ => {}
        }
        assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
        let stderr: &[u8] = if command == "tree" {
            b"Next: forgeplan health\n"
        } else {
            b""
        };
        json_contract_capture::record(
            command,
            branch,
            1,
            &v1,
            0,
            stderr,
            "seeded canonical source remains unchanged",
        );
        json_contract_capture::record(
            command,
            branch,
            2,
            &v2,
            0,
            stderr,
            "seeded canonical source remains unchanged",
        );
    }
}

#[test]
fn status_and_export_preserve_payload_and_written_bundle() {
    let tmp = TempDir::new().unwrap();
    assert!(run(tmp.path(), &["init", "-y"]).status.success());
    let empty_status_v1 = run(tmp.path(), &["status", "--json"]);
    let empty_status_v2 = run(tmp.path(), &["status", "--json-version=2"]);
    assert_eq!(document(&empty_status_v1)["total"], 0);
    assert_eq!(document(&empty_status_v2)["result"]["total"], 0);
    json_contract_capture::record(
        "status",
        0,
        1,
        &empty_status_v1,
        0,
        b"",
        "workspace has no artifacts",
    );
    json_contract_capture::record(
        "status",
        0,
        2,
        &empty_status_v2,
        0,
        b"",
        "workspace has no artifacts",
    );
    assert!(
        run(tmp.path(), &["new", "prd", "Export fixture"])
            .status
            .success()
    );
    let v1 = run(tmp.path(), &["status", "--json"]);
    let v2 = run(tmp.path(), &["status", "--json-version", "2"]);
    assert!(v1.status.success());
    assert!(v2.status.success());
    let legacy = document(&v1);
    assert!(legacy["total"].as_u64().unwrap() >= 1);
    assert_eq!(document(&v2)["result"], legacy);
    assert!(
        legacy["by_status"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["status"] == "draft" && row["count"].as_u64().unwrap() > 0)
    );
    json_contract_capture::record(
        "status",
        1,
        1,
        &v1,
        0,
        b"",
        "one draft artifact remains present",
    );
    json_contract_capture::record(
        "status",
        1,
        2,
        &v2,
        0,
        b"",
        "one draft artifact remains present",
    );

    let legacy_bundle = run(tmp.path(), &["export", "--json"]);
    assert!(legacy_bundle.status.success());

    let bundle = run(tmp.path(), &["export", "--json-version", "2"]);
    assert!(bundle.status.success());
    let exported = document(&bundle);
    assert!(
        exported["result"]["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|artifact| artifact["title"] == "Export fixture")
    );
    assert_eq!(document(&legacy_bundle), exported["result"]);
    json_contract_capture::record(
        "export",
        0,
        1,
        &legacy_bundle,
        0,
        b"",
        "export contains the fixture artifact",
    );
    json_contract_capture::record(
        "export",
        0,
        2,
        &bundle,
        0,
        b"",
        "export contains the fixture artifact",
    );
    let confirmation = run(
        tmp.path(),
        &["export", "--output", "backup.json", "--json-version", "2"],
    );
    assert!(confirmation.status.success());
    let response = document(&confirmation);
    assert_eq!(response["ok"], true);
    let file: Value =
        serde_json::from_slice(&std::fs::read(tmp.path().join("backup.json")).unwrap()).unwrap();
    assert_eq!(file["artifacts"], exported["result"]["artifacts"]);
    assert_eq!(file["relations"], exported["result"]["relations"]);
    assert_eq!(
        response["result"]["artifacts"],
        file["artifacts"].as_array().unwrap().len()
    );
    json_contract_capture::record(
        "export",
        1,
        2,
        &confirmation,
        0,
        b"",
        "written bundle matches the exported artifacts and relations",
    );
    let legacy_confirmation = run(
        tmp.path(),
        &["export", "--output", "backup-v1.json", "--json"],
    );
    assert!(legacy_confirmation.status.success());
    let legacy_file: Value =
        serde_json::from_slice(&std::fs::read(tmp.path().join("backup-v1.json")).unwrap()).unwrap();
    assert_eq!(legacy_file["artifacts"], file["artifacts"]);
    assert_eq!(legacy_file["relations"], file["relations"]);
    assert_eq!(
        document(&legacy_confirmation)["artifacts"],
        legacy_file["artifacts"].as_array().unwrap().len()
    );
    json_contract_capture::record(
        "export",
        1,
        1,
        &legacy_confirmation,
        0,
        b"",
        "written bundle matches the exported artifacts and relations",
    );
    assert!(
        run(tmp.path(), &["activate", "PRD-001", "--force"])
            .status
            .success()
    );
    let active_v1 = run(tmp.path(), &["status", "--json"]);
    let active_v2 = run(tmp.path(), &["status", "--json-version=2"]);
    assert!(
        document(&active_v1)["by_status"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["status"] == "active" && row["count"] == 1)
    );
    assert_eq!(document(&active_v2)["result"], document(&active_v1));
    json_contract_capture::record(
        "status",
        2,
        1,
        &active_v1,
        0,
        b"",
        "activated artifact is present",
    );
    json_contract_capture::record(
        "status",
        2,
        2,
        &active_v2,
        0,
        b"",
        "activated artifact is present",
    );
}

#[test]
fn activity_empty_windows_preserve_hints_and_do_not_create_logs() {
    let tmp = TempDir::new().unwrap();
    assert!(run(tmp.path(), &["init", "-y"]).status.success());
    let logs = tmp.path().join(".forgeplan/logs");
    assert!(!logs.exists() || std::fs::read_dir(&logs).unwrap().next().is_none());
    for command in ["activity", "activity-stats"] {
        for (hours, branch) in [("24", 0), ("720", 1)] {
            for version in [1, 2] {
                let flag = if version == 1 {
                    "--json"
                } else {
                    "--json-version=2"
                };
                let output = run(tmp.path(), &[command, "--since-hours", hours, flag]);
                assert_eq!(output.status.code(), Some(0));
                let value = document(&output);
                let result = if version == 1 {
                    &value
                } else {
                    &value["result"]
                };
                let field = if command == "activity" {
                    "entries"
                } else {
                    "stats"
                };
                assert_eq!(result[field], serde_json::json!([]));
                assert_eq!(result["since_hours"], hours.parse::<u64>().unwrap());
                if branch == 1 {
                    assert_eq!(result["_next_action"], Value::Null);
                    assert_eq!(result["hints"], serde_json::json!([]));
                } else {
                    assert!(result["_next_action"].is_string());
                }
                assert!(!logs.exists() || std::fs::read_dir(&logs).unwrap().next().is_none());
                // The new journal lives under the private global home, not the
                // project, so the check above cannot see it: an empty window
                // must leave the private home's global log directory absent.
                let global_logs = private_home(tmp.path()).join(".forgeplan").join("logs");
                assert!(
                    !global_logs.exists(),
                    "empty-window reads must not create the private global journal: {}",
                    global_logs.display()
                );
                json_contract_capture::record(
                    command,
                    branch,
                    version,
                    &output,
                    0,
                    b"",
                    "empty log directory remains unchanged",
                );
            }
        }
    }
    let ws = tmp.path().join(".forgeplan");
    let home = forgeplan_core::activity::LogHome::for_home(&private_home(tmp.path())).unwrap();
    let scope = forgeplan_core::activity::LogScope::Project(&ws);
    let entry = forgeplan_core::activity::make_entry(
        "forgeplan_health",
        &serde_json::json!({}),
        17,
        forgeplan_core::activity::status::OK,
        &ws,
        None,
        false,
    );
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(forgeplan_core::activity::append(&home, scope, &entry))
        .unwrap();
    let logfile = forgeplan_core::activity::log_file_for(&home, scope, chrono::Utc::now()).unwrap();
    let before = std::fs::read(&logfile).unwrap();
    for command in ["activity", "activity-stats"] {
        for version in [1, 2] {
            let flag = if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            };
            let output = run(tmp.path(), &[command, "--since-hours", "24", flag]);
            assert_eq!(output.status.code(), Some(0));
            let value = document(&output);
            let result = if version == 1 {
                &value
            } else {
                &value["result"]
            };
            if command == "activity" {
                assert_eq!(result["entries"][0]["tool"], "forgeplan_health");
                assert_eq!(result["returned"], 1);
            } else {
                assert_eq!(result["stats"][0]["tool"], "forgeplan_health");
                assert_eq!(result["total_calls"], 1);
                assert_eq!(result["total_ms"], 17);
            }
            assert_eq!(std::fs::read(&logfile).unwrap(), before);
            json_contract_capture::record(
                command,
                2,
                version,
                &output,
                0,
                b"",
                "seeded activity log remains unchanged",
            );
        }
    }
}

#[test]
fn claim_and_release_refusals_preserve_holder_details() {
    let tmp = TempDir::new().unwrap();
    assert!(run(tmp.path(), &["init", "-y"]).status.success());
    assert!(
        run(tmp.path(), &["new", "prd", "Claim fixture"])
            .status
            .success()
    );
    let listed = run(tmp.path(), &["list", "--json"]);
    assert!(listed.status.success());
    let list = document(&listed);
    let id = list
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["title"] == "Claim fixture")
        .unwrap()["canonical_key"]
        .as_str()
        .unwrap();
    let claimed = run(
        tmp.path(),
        &["claim", id, "--agent", "fixture-one", "--json-version", "2"],
    );
    assert!(claimed.status.success());
    assert_eq!(document(&claimed)["ok"], true);
    let claims_v1 = run(tmp.path(), &["claims", "--json"]);
    let claims_v2 = run(tmp.path(), &["claims", "--json-version=2"]);
    assert_eq!(document(&claims_v1)["claims"][0]["agent_id"], "fixture-one");
    assert_eq!(
        document(&claims_v2)["result"]["claims"][0]["agent_id"],
        "fixture-one"
    );
    json_contract_capture::record(
        "claim",
        0,
        2,
        &claimed,
        0,
        b"",
        "fixture-one holds the claim",
    );
    json_contract_capture::record(
        "claims",
        1,
        1,
        &claims_v1,
        0,
        b"",
        "fixture-one holds the claim",
    );
    json_contract_capture::record(
        "claims",
        1,
        2,
        &claims_v2,
        0,
        b"",
        "fixture-one holds the claim",
    );
    let legacy_conflict = run(
        tmp.path(),
        &["claim", id, "--agent", "fixture-two", "--json"],
    );
    assert_eq!(legacy_conflict.status.code(), Some(1));
    assert_eq!(document(&legacy_conflict)["agent_id"], "fixture-one");
    let conflict_output = run(
        tmp.path(),
        &["claim", id, "--agent", "fixture-two", "--json-version", "2"],
    );
    assert_eq!(conflict_output.status.code(), Some(1));
    let conflict = document(&conflict_output);
    assert_eq!(conflict["error"]["code"], "already_held");
    assert_eq!(conflict["error"]["details"]["agent_id"], "fixture-one");
    assert!(conflict["error"]["details"]["expires_at"].is_string());
    assert!(conflict["error"]["details"]["hints"].is_array());
    let legacy_refused = run(
        tmp.path(),
        &["release", id, "--agent", "fixture-two", "--json"],
    );
    assert_eq!(legacy_refused.status.code(), Some(1));
    assert_eq!(document(&legacy_refused)["held_by"], "fixture-one");
    let refused_output = run(
        tmp.path(),
        &[
            "release",
            id,
            "--agent",
            "fixture-two",
            "--json-version",
            "2",
        ],
    );
    assert_eq!(refused_output.status.code(), Some(1));
    let refused = document(&refused_output);
    assert_eq!(refused["error"]["code"], "not_held_by_requester");
    assert_eq!(refused["error"]["details"]["held_by"], "fixture-one");
    assert!(refused["error"]["details"]["_alternative_action"].is_string());
    assert_eq!(
        document(&run(tmp.path(), &["claims", "--json"]))["claims"][0]["agent_id"],
        "fixture-one"
    );
    json_contract_capture::record(
        "claim",
        1,
        1,
        &legacy_conflict,
        1,
        b"",
        "conflicting claimant did not replace holder",
    );
    json_contract_capture::record(
        "claim",
        1,
        2,
        &conflict_output,
        1,
        b"",
        "conflicting claimant did not replace holder",
    );
    json_contract_capture::record(
        "release",
        1,
        1,
        &legacy_refused,
        1,
        b"",
        "refusal retained fixture-one claim",
    );
    json_contract_capture::record(
        "release",
        1,
        2,
        &refused_output,
        1,
        b"",
        "refusal retained fixture-one claim",
    );
    let released = run(
        tmp.path(),
        &[
            "release",
            id,
            "--agent",
            "fixture-one",
            "--json-version",
            "2",
        ],
    );
    assert!(released.status.success());
    assert_eq!(document(&released)["result"]["released"], true);
    let empty_claims_v1 = run(tmp.path(), &["claims", "--json"]);
    let empty_claims_v2 = run(tmp.path(), &["claims", "--json-version=2"]);
    assert_eq!(document(&empty_claims_v1)["count"], 0);
    assert_eq!(document(&empty_claims_v2)["result"]["count"], 0);
    json_contract_capture::record(
        "claims",
        0,
        1,
        &empty_claims_v1,
        0,
        b"",
        "claim list is empty after release",
    );
    json_contract_capture::record(
        "claims",
        0,
        2,
        &empty_claims_v2,
        0,
        b"",
        "claim list is empty after release",
    );
    json_contract_capture::record("release", 0, 2, &released, 0, b"", "claim was released");
    let legacy_claim = run(
        tmp.path(),
        &["claim", id, "--agent", "fixture-one", "--json"],
    );
    assert_eq!(legacy_claim.status.code(), Some(0));
    assert_eq!(document(&legacy_claim)["agent_id"], "fixture-one");
    assert_eq!(
        document(&run(tmp.path(), &["claims", "--json"]))["claims"][0]["agent_id"],
        "fixture-one"
    );
    json_contract_capture::record(
        "claim",
        0,
        1,
        &legacy_claim,
        0,
        b"",
        "fixture-one reacquired claim",
    );
    let legacy_release = run(
        tmp.path(),
        &["release", id, "--agent", "fixture-one", "--json"],
    );
    assert_eq!(legacy_release.status.code(), Some(0));
    assert_eq!(document(&legacy_release)["released"], true);
    assert_eq!(
        document(&run(tmp.path(), &["claims", "--json"]))["count"],
        0
    );
    json_contract_capture::record(
        "release",
        0,
        1,
        &legacy_release,
        0,
        b"",
        "claim was released",
    );
}

#[test]
fn drift_reads_yaml_frontmatter_on_both_index_layouts() {
    for migrated in [false, true] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(root)
                .env("GIT_AUTHOR_DATE", "2021-01-01T00:00:00Z")
                .env("GIT_COMMITTER_DATE", "2021-01-01T00:00:00Z")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q", "--initial-branch=main"]);
        git(&["config", "user.email", "fixture@example.test"]);
        git(&["config", "user.name", "Fixture"]);
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/unchanged.rs"), "fn unchanged() {}\n").unwrap();
        git(&["add", "src/unchanged.rs"]);
        let old = std::process::Command::new("git")
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2019-01-01T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2019-01-01T00:00:00Z")
            .args(["commit", "-q", "-m", "unchanged fixture"])
            .output()
            .unwrap();
        assert!(
            old.status.success(),
            "{}",
            String::from_utf8_lossy(&old.stderr)
        );
        std::fs::write(root.join("src/changed.rs"), "fn changed() {}\n").unwrap();
        git(&["add", "src/changed.rs"]);
        git(&["commit", "-q", "-m", "fixture"]);
        assert!(run(root, &["init", "-y"]).status.success());
        std::fs::write(root.join(".forgeplan/adrs/ADR-991-yaml.md"),
            "---\nid: ADR-991\nkind: adr\nstatus: active\ntitle: YAML drift\ndepth: standard\ncreated_at: 2020-01-01T00:00:00Z\naffected_files: [src/changed.rs, src/unchanged.rs]\n---\n\n## Context\n\nA YAML-only affected file list.\n").unwrap();
        if migrated {
            let index = run(root, &["index"]);
            assert!(
                index.status.success(),
                "{}",
                String::from_utf8_lossy(&index.stderr)
            );
        }
        let output = run(root, &["drift", "--json-version", "2"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let result = document(&output);
        let report = result["result"]["reports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|report| report["id"] == "ADR-991")
            .unwrap();
        assert_eq!(report["is_stale"], true);
        assert_eq!(report["changed_files"].as_array().unwrap().len(), 1);
        assert_eq!(report["changed_files"][0]["path"], "src/changed.rs");
    }
}

#[test]
fn missing_workspace_is_one_v2_failure() {
    let tmp = TempDir::new().unwrap();
    let legacy = run(tmp.path(), &["list", "--json"]);
    let output = run(tmp.path(), &["list", "--json-version", "2"]);
    assert_eq!(legacy.status.code(), Some(1));
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(document(&legacy)["ok"], false);
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["meta"]["v"], 2);
    assert_eq!(value["error"]["code"], "read_failed");
    assert_eq!(value["error"]["message"], "command failed");
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "list",
        2,
        1,
        &legacy,
        1,
        b"Error: No .forgeplan/ found. Run `forgeplan init` first.\n",
        "workspace remains absent",
    );
    json_contract_capture::record(
        "list",
        2,
        2,
        &output,
        1,
        b"Error: read_failed: command failed\n",
        "workspace remains absent",
    );
    for (command, branch, code) in [
        ("activity", 3, "activity_io_error"),
        ("activity-stats", 3, "activity_io_error"),
        ("claims", 2, "read_failed"),
    ] {
        let v1 = run(tmp.path(), &[command, "--json"]);
        let v2 = run(tmp.path(), &[command, "--json-version=2"]);
        assert_eq!(v1.status.code(), Some(1));
        assert_eq!(v2.status.code(), Some(1));
        assert_eq!(document(&v1)["ok"], false);
        assert_eq!(document(&v2)["error"]["code"], code);
        assert!(!tmp.path().join(".forgeplan").exists());
        let expected = format!("Error: {code}: command failed\n");
        json_contract_capture::record(
            command,
            branch,
            1,
            &v1,
            1,
            b"Error: No .forgeplan/ found. Run `forgeplan init` first.\n",
            "workspace remains absent",
        );
        json_contract_capture::record(
            command,
            branch,
            2,
            &v2,
            1,
            expected.as_bytes(),
            "workspace remains absent",
        );
    }
}
