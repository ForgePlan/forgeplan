//! Binary-level opt-in JSON v2 coverage for the remaining read and report paths.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use forgeplan_core::changelog::ChangeLogEntry;
use forgeplan_core::db::auxiliary::AuxiliaryStore;
use forgeplan_core::db::store::{LanceStore, NewArtifact};
use forgeplan_core::fpf::core::config::FpfConfig;
use forgeplan_core::fpf::core::model::ActionType;
use forgeplan_core::fpf::ext::rules::{Condition, NumericExpr, Rule, ValueMatch};
use forgeplan_core::projection::{self, MutationContext};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;
#[path = "support/live_reason_provider.rs"]
mod live_reason_provider;

use live_reason_provider::{LiveReasonProvider, published_notes, remove_llm_overrides};

const PLAN: &str = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Analysis plan\nslug: prd-analysis-plan\npredicted_number: 1\nassigned_number: null\ndepth: standard\nlinks:\n  - target: SPEC-001\n    relation: based_on\n---\n\n## Problem\n\nA team needs a reliable estimate.\n\n## Goals\n\nPreserve the requirements and dependency graph.\n\n## Functional Requirements\n\n| ID | Category | Priority | Requirement | Journey |\n|----|----------|----------|-------------|---------|\n| FR-001 | Core | Must | Implement request validation | Delivery |\n| FR-002 | UI | Should | Display a result table | Delivery |\n\n## Implementation Phases\n\n- [ ] **1.1** Implement the report renderer\n- [x] **1.2** Add unit tests for the parser\n";
const SPEC: &str = "---\nid: SPEC-001\nkind: spec\nstatus: draft\ntitle: Analysis specification\nslug: spec-analysis-specification\npredicted_number: 1\nassigned_number: null\ndepth: standard\n---\n\n## Requirements\n\nUse canonical artifact data.\n";
const BROKEN: &str = "---\nid: PRD-004\nkind: prd\nstatus: draft\ntitle: Broken proposal\nslug: prd-broken-check\npredicted_number: 4\nassigned_number: null\ndepth: deep\n---\n\n## Related Artifacts\n\n| Artifact | Role |\n| --- | --- |\n| NOTE-001 | Input |\n";
const PLAYBOOK: &str = "schema_version: \"1.0\"\nname: demo-json\ntitle: Sample demo-json\nsteps:\n  - id: only-step\n    delegate_to:\n      type: forgeplan_core\n      target: search\n    input:\n      query: hello\n";

struct Fixture {
    temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        for dir in ["home", "tmp", "config", "cache", "data"] {
            std::fs::create_dir_all(temp.path().join(dir)).unwrap();
        }
        let fixture = Self { temp, root };
        fixture.ok(&["init", "-y"]);
        fixture
    }

    fn ws(&self) -> PathBuf {
        self.root.join(".forgeplan")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_forgeplan"));
        command
            .args(args)
            .current_dir(&self.root)
            .env("HOME", self.temp.path().join("home"))
            .env("USERPROFILE", self.temp.path().join("home"))
            .env("TMPDIR", self.temp.path().join("tmp"))
            .env("XDG_CONFIG_HOME", self.temp.path().join("config"))
            .env("XDG_CACHE_HOME", self.temp.path().join("cache"))
            .env("XDG_DATA_HOME", self.temp.path().join("data"))
            .env(
                "FORGEPLAN_MODEL_CACHE",
                self.temp.path().join("cache/models"),
            )
            .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1")
            .env("HF_HUB_OFFLINE", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("NO_COLOR", "1")
            .env("CLICOLOR", "0")
            .env_remove("FORGEPLAN_JSON")
            .env_remove("FORGEPLAN_WORKSPACE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_CONFIG_GLOBAL")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY");
        remove_llm_overrides(&mut command);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn json(&self, args: &[&str], version: u8, exit: i32) -> Value {
        let mut command = args.to_vec();
        if version == 1 {
            command.push("--json");
        } else {
            command.extend(["--json-version", "2"]);
        }
        let out = self.run(&command);
        assert_eq!(
            out.status.code(),
            Some(exit),
            "{command:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.ends_with(b"\n"),
            "missing terminating newline: {command:?}"
        );
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("{command:?}: {e}: {}", String::from_utf8_lossy(&out.stdout))
        });
        if version == 2 {
            assert_eq!(value["ok"], true, "{command:?}: {value}");
            assert_eq!(value["meta"]["v"], 2);
            assert!(value.get("error").is_none());
            value["result"].clone()
        } else {
            value
        }
    }

    fn pair(&self, args: &[&str], exit: i32) -> Value {
        let v1 = self.json(args, 1, exit);
        let v2 = self.json(args, 2, exit);
        assert_eq!(v2, v1, "payload changed for {args:?}");
        v2
    }

    fn seed(&self) {
        let ws = self.ws();
        let records = [
            (
                "prds/PRD-001-analysis-plan.md",
                "PRD-001",
                "prd-analysis-plan",
                "prd",
                "Analysis plan",
                "standard",
                PLAN,
            ),
            (
                "specs/SPEC-001-analysis-specification.md",
                "SPEC-001",
                "spec-analysis-specification",
                "spec",
                "Analysis specification",
                "standard",
                SPEC,
            ),
            (
                "prds/PRD-004-broken-proposal.md",
                "PRD-004",
                "prd-broken-check",
                "prd",
                "Broken proposal",
                "deep",
                BROKEN,
            ),
        ];
        for (path, _, _, _, _, _, body) in records {
            let path = ws.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let lock = forgeplan_core::workspace::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let store = LanceStore::open(&ws).await.unwrap();
            let ctx = MutationContext::new(&ws, &lock, Some(&store));
            for (_, id, key, kind, title, depth, body) in records {
                projection::sync_artifact_from_file(
                    &ctx,
                    &NewArtifact {
                        canonical_key: key.into(),
                        id: id.into(),
                        kind: kind.into(),
                        status: "draft".into(),
                        title: title.into(),
                        depth: depth.into(),
                        body: body.into(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            }
            projection::sync_relation_from_file(&ctx, "PRD-001", "SPEC-001", "based_on")
                .await
                .unwrap();
        });
    }
}

#[test]
fn context_estimate_and_validation_preserve_reports() {
    let f = Fixture::new();
    f.seed();
    let context = f.pair(&["context", "prd-analysis-plan"], 0);
    assert_eq!(context["artifact"]["title"], "Analysis plan");
    assert_eq!(context["graph"]["depends_on"], json!(["SPEC-001"]));
    assert_eq!(context["validation"]["passed"], false);
    assert!(context["validation"]["must_errors"].as_u64().unwrap() > 0);
    let estimate = f.pair(&["estimate", "prd-analysis-plan"], 0);
    let result = &estimate["result"];
    let ids: Vec<_> = result["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["FR-001", "FR-002", "P1.1", "P1.2"]);
    assert_eq!(result["artifact_title"], "Analysis plan");
    assert!(result["total_score"].as_f64().unwrap() > 0.0);
    let report = f.pair(&["validate", "prd-broken-check"], 1);
    let result = &report["results"][0];
    assert_eq!(result["artifact_id"], "PRD-004");
    assert_eq!(result["passed"], false);
    assert_eq!(result["depth"], "Deep");
    assert!(
        result["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["rule_id"] == "prd-problem-exists"
                && v["severity"] == "Must"
                && !v["message"].as_str().unwrap().is_empty())
    );
    for (command, selector, branch, exit, expected) in [
        ("context", "prd-analysis-plan", 0, 0, &context),
        ("estimate", "prd-analysis-plan", 1, 0, &estimate),
        ("validate", "prd-broken-check", 0, 1, &report),
    ] {
        for version in [1, 2] {
            let flag = if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            };
            let output = f.run(&[command, selector, flag]);
            assert_eq!(output.status.code(), Some(exit));
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                if version == 1 {
                    &value
                } else {
                    &value["result"]
                },
                expected
            );
            assert_eq!(
                std::fs::read_to_string(f.ws().join("prds/PRD-001-analysis-plan.md")).unwrap(),
                PLAN
            );
            assert_eq!(
                std::fs::read_to_string(f.ws().join("prds/PRD-004-broken-proposal.md")).unwrap(),
                BROKEN
            );
            json_contract_capture::record(
                command,
                branch,
                version,
                &output,
                exit,
                b"",
                "canonical report inputs remain unchanged",
            );
        }
    }
}

#[test]
fn strict_health_is_a_completed_nonzero_report() {
    let f = Fixture::new();
    f.ok(&["new", "prd", "Strict Blind Spot"]);
    f.ok(&["activate", "PRD-001", "--force"]);
    let report = f.pair(&["health", "--strict"], 1);
    assert_eq!(report["exit_code"], 1);
    assert!(
        report["blind_spots"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["id"] == "PRD-001" && v["title"] == "Strict Blind Spot")
    );
    let advisory = f.pair(&["health"], 0);
    assert!(advisory.get("exit_code").is_none());
    let prds = f.ws().join("prds");
    let source = std::fs::read_dir(&prds)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let source_bytes = std::fs::read(&source).unwrap();
    for (strict, branch, exit) in [(false, 0, 0), (true, 1, 1)] {
        for version in [1, 2] {
            let mut args = vec!["health"];
            if strict {
                args.push("--strict");
            }
            args.push(if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            });
            let output = f.run(&args);
            assert_eq!(output.status.code(), Some(exit));
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if version == 1 {
                &value
            } else {
                &value["result"]
            };
            assert!(
                result["blind_spots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["id"] == "PRD-001")
            );
            assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
            json_contract_capture::record(
                "health",
                branch,
                version,
                &output,
                exit,
                b"",
                "active canonical decision remains unchanged",
            );
        }
    }
    let empty = Fixture::new();
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = empty.run(&["health", "--strict", flag]);
        assert_eq!(output.status.code(), Some(0));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 1 {
            &value
        } else {
            &value["result"]
        };
        assert_eq!(result["exit_code"], 0);
        assert_eq!(
            std::fs::read_dir(empty.ws().join("prds"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
                .count(),
            0
        );
        json_contract_capture::record(
            "health",
            2,
            version,
            &output,
            0,
            b"",
            "empty workspace remains without decisions",
        );
    }
}

fn without_phase_times(mut value: Value) -> Value {
    if let Some(object) = value.as_object_mut() {
        object.remove("advanced_at");
        if let Some(history) = object.get_mut("history").and_then(Value::as_array_mut) {
            for entry in history {
                entry.as_object_mut().unwrap().remove("at");
            }
        }
    }
    value
}

#[test]
fn phase_advance_and_history_match_on_independent_workspaces() {
    let a = Fixture::new();
    let b = Fixture::new();
    a.seed();
    b.seed();
    let absent_v1 = a.run(&["phase", "prd-analysis-plan", "--json"]);
    let absent_v2 = b.run(&["phase", "prd-analysis-plan", "--json-version=2"]);
    let absent1: Value = serde_json::from_slice(&absent_v1.stdout).unwrap();
    let absent2: Value = serde_json::from_slice(&absent_v2.stdout).unwrap();
    assert_eq!(absent1["current_phase"], "unknown");
    assert_eq!(absent2["result"]["current_phase"], "unknown");
    assert!(
        !a.ws().join("state").exists()
            || std::fs::read_dir(a.ws().join("state"))
                .unwrap()
                .next()
                .is_none()
    );
    assert!(
        !b.ws().join("state").exists()
            || std::fs::read_dir(b.ws().join("state"))
                .unwrap()
                .next()
                .is_none()
    );
    json_contract_capture::record(
        "phase",
        1,
        1,
        &absent_v1,
        0,
        b"",
        "no advisory phase file exists",
    );
    json_contract_capture::record(
        "phase",
        1,
        2,
        &absent_v2,
        0,
        b"",
        "no advisory phase file exists",
    );
    let before = a.pair(&["phase", "prd-analysis-plan"], 0);
    assert_eq!(before["current_phase"], "unknown");
    assert_eq!(before["history"], json!([]));
    let advance_v1 = a.run(&[
        "phase-advance",
        "prd-analysis-plan",
        "--to",
        "shape",
        "--reason",
        "approved plan",
        "--json",
    ]);
    let advance_v2 = b.run(&[
        "phase-advance",
        "prd-analysis-plan",
        "--to",
        "shape",
        "--reason",
        "approved plan",
        "--json-version=2",
    ]);
    assert_eq!(advance_v1.status.code(), Some(0));
    assert_eq!(advance_v2.status.code(), Some(0));
    let v1: Value = serde_json::from_slice(&advance_v1.stdout).unwrap();
    let envelope: Value = serde_json::from_slice(&advance_v2.stdout).unwrap();
    let v2 = envelope["result"].clone();
    assert_eq!(without_phase_times(v1), without_phase_times(v2.clone()));
    assert_eq!(v2["current_phase"], "shape");
    assert_eq!(v2["history_entries"], 1);
    assert_eq!(v2["reason"], "approved plan");
    assert_eq!(v2["suggested_next"], "validate");
    let phase_v1 = a.run(&["phase", "prd-analysis-plan", "--json"]);
    let phase_v2 = b.run(&["phase", "prd-analysis-plan", "--json-version=2"]);
    let first: Value = serde_json::from_slice(&phase_v1.stdout).unwrap();
    let phase_envelope: Value = serde_json::from_slice(&phase_v2.stdout).unwrap();
    let second = phase_envelope["result"].clone();
    assert_eq!(
        without_phase_times(first),
        without_phase_times(second.clone())
    );
    assert_eq!(second["history"][0]["from"], Value::Null);
    assert_eq!(second["history"][0]["to"], "shape");
    assert_eq!(second["history"][0]["reason"], "approved plan");
    json_contract_capture::record(
        "phase-advance",
        0,
        1,
        &advance_v1,
        0,
        b"",
        "phase history persisted in workspace a",
    );
    json_contract_capture::record(
        "phase-advance",
        0,
        2,
        &advance_v2,
        0,
        b"",
        "phase history persisted in workspace b",
    );
    json_contract_capture::record(
        "phase",
        0,
        1,
        &phase_v1,
        0,
        b"",
        "persisted shape phase was read",
    );
    json_contract_capture::record(
        "phase",
        0,
        2,
        &phase_v2,
        0,
        b"",
        "persisted shape phase was read",
    );
}

#[test]
fn recall_and_log_keep_content_filters_and_order() {
    let f = Fixture::new();
    f.ok(&[
        "remember",
        "Alpha PostgreSQL BodyNeedle",
        "--category",
        "convention",
    ]);
    f.ok(&["remember", "Beta SQLite BodyNeedle", "--category", "fact"]);
    f.ok(&["new", "note", "BodyNeedle note"]);
    let memories = f.pair(
        &["recall", "bodyneedle", "--category", "FACT", "--limit", "1"],
        0,
    );
    assert_eq!(memories["memories"].as_array().unwrap().len(), 1);
    assert_eq!(memories["memories"][0]["id"], "MEM-002");
    assert_eq!(memories["memories"][0]["category"], "fact");
    assert_eq!(memories["memories"][0]["text"], "Beta SQLite BodyNeedle");
    f.seed();
    let ws = f.ws();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let _lock = forgeplan_core::workspace::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = AuxiliaryStore::open_history_or_create(&ws).await.unwrap();
        for (timestamp, new_value) in [
            ("2099-01-01T10:00:00+00:00", "first"),
            ("2099-01-01T10:01:00+00:00", "second"),
        ] {
            store
                .log_change(&ChangeLogEntry {
                    timestamp: timestamp.into(),
                    artifact_id: "PRD-001".into(),
                    canonical_key: Some("prd-analysis-plan".into()),
                    action: "update".into(),
                    source: "acceptance".into(),
                    field: Some("title".into()),
                    old_value: None,
                    new_value: Some(new_value.into()),
                    commit_hash: None,
                })
                .await
                .unwrap();
        }
    });
    let log = f.pair(
        &["log", "PRD-001", "--source", "acceptance", "--limit", "1"],
        0,
    );
    let entries = log["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["new_value"], "second");
    assert_eq!(entries[0]["field"], "title");
    assert_eq!(entries[0]["source"], "acceptance");
    for (command, args, expected) in [
        (
            "recall",
            &["recall", "bodyneedle", "--category", "FACT", "--limit", "1"][..],
            &memories,
        ),
        (
            "log",
            &["log", "PRD-001", "--source", "acceptance", "--limit", "1"][..],
            &log,
        ),
    ] {
        for version in [1, 2] {
            let mut args = args.to_vec();
            args.push(if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            });
            let output = f.run(&args);
            assert_eq!(output.status.code(), Some(0));
            let value: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                if version == 1 {
                    &value
                } else {
                    &value["result"]
                },
                expected
            );
            assert_eq!(
                std::fs::read_to_string(f.ws().join("prds/PRD-001-analysis-plan.md")).unwrap(),
                PLAN
            );
            json_contract_capture::record(
                command,
                0,
                version,
                &output,
                0,
                b"",
                "canonical source remains unchanged after read",
            );
        }
    }
}

#[test]
fn playbook_and_plugin_registry_have_positive_v2_results() {
    let f = Fixture::new();
    let dir = f.ws().join("playbooks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("demo.yaml"), PLAYBOOK).unwrap();
    let path = Path::new(".forgeplan/playbooks/demo.yaml")
        .to_str()
        .unwrap();
    let validation = f.pair(&["playbook", "validate", path], 0);
    assert_eq!(validation["passed"], true);
    assert_eq!(validation["name"], "demo-json");
    assert_eq!(validation["steps_count"], 1);
    let show = f.pair(&["playbook", "show", "demo-json"], 0);
    assert_eq!(show["playbook"]["title"], "Sample demo-json");
    assert_eq!(show["playbook"]["steps"][0]["id"], "only-step");
    assert_eq!(show["playbook"]["steps"][0]["input"]["query"], "hello");
    let list = f.pair(&["plugins", "list"], 0);
    assert!(
        list["installed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["info"]["name"] == "forgeplan")
    );
    let info = f.pair(&["plugins", "info", "c4-architecture"], 0);
    assert_eq!(info["info"]["name"], "c4-architecture");
    assert_eq!(info["info"]["version_req"], ">=1.0");
    assert_eq!(
        info["info"]["install_command"],
        "/plugin install c4-architecture@claude-code-workflows"
    );
    assert_eq!(info["installed"], Value::Null);
    for (command, args) in [
        ("playbook list", &["playbook", "list"][..]),
        ("playbook show", &["playbook", "show", "demo-json"][..]),
        ("playbook validate", &["playbook", "validate", path][..]),
        ("plugins list", &["plugins", "list"][..]),
        ("plugins info", &["plugins", "info", "c4-architecture"][..]),
    ] {
        let mut v1_args = args.to_vec();
        v1_args.push("--json");
        let mut v2_args = args.to_vec();
        v2_args.push("--json-version=2");
        let v1 = f.run(&v1_args);
        let v2 = f.run(&v2_args);
        assert_eq!(v1.status.code(), Some(0));
        assert_eq!(v2.status.code(), Some(0));
        let legacy: Value = serde_json::from_slice(&v1.stdout).unwrap();
        let versioned: Value = serde_json::from_slice(&v2.stdout).unwrap();
        assert_eq!(versioned["result"], legacy);
        assert_eq!(
            std::fs::read_to_string(dir.join("demo.yaml")).unwrap(),
            PLAYBOOK
        );
        json_contract_capture::record(
            command,
            0,
            1,
            &v1,
            0,
            b"",
            "playbook fixture remains unchanged",
        );
        json_contract_capture::record(
            command,
            0,
            2,
            &v2,
            0,
            b"",
            "playbook fixture remains unchanged",
        );
    }
}

#[test]
fn fpf_check_retains_custom_graph_policy() {
    let f = Fixture::new();
    f.seed();
    let mut config = forgeplan_core::workspace::load_config(&f.ws()).unwrap();
    config.fpf = Some(FpfConfig {
        rules: vec![
            Rule {
                name: "linked-draft".into(),
                priority: 7,
                condition: Condition {
                    kind: Some(ValueMatch::Single("prd".into())),
                    status: Some(ValueMatch::Single("draft".into())),
                    link_count: Some(NumericExpr::Eq(1.0)),
                    ..Default::default()
                },
                action: ActionType::Investigate,
                message: Some("Inspect the linked draft.".into()),
            },
            Rule {
                name: "active-policy".into(),
                priority: 9,
                condition: Condition {
                    status: Some(ValueMatch::Single("active".into())),
                    ..Default::default()
                },
                action: ActionType::Exploit,
                message: Some("Act on the active policy.".into()),
            },
        ],
        ..Default::default()
    });
    std::fs::write(
        f.ws().join("config.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();
    let check = f.pair(&["fpf", "check", "PRD-001"], 0);
    assert_eq!(check["artifact_id"], "prd-analysis-plan");
    assert_eq!(check["winning"]["name"], "linked-draft");
    assert_eq!(check["winning"]["priority"], 7);
    assert_eq!(check["winning"]["action"], "INVESTIGATE");
    assert_eq!(check["unmatched"], json!(["active-policy"]));
    let config_before = std::fs::read(f.ws().join("config.yaml")).unwrap();
    let source = f.ws().join("prds/PRD-001-analysis-plan.md");
    let source_before = std::fs::read(&source).unwrap();
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f.run(&["fpf", "check", "PRD-001", flag]);
        assert_eq!(output.status.code(), Some(0));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 1 {
            &value
        } else {
            &value["result"]
        };
        assert_eq!(result["winning"]["name"], "linked-draft");
        assert_eq!(
            std::fs::read(f.ws().join("config.yaml")).unwrap(),
            config_before
        );
        assert_eq!(std::fs::read(&source).unwrap(), source_before);
        json_contract_capture::record(
            "fpf check",
            0,
            version,
            &output,
            0,
            b"",
            "rule config and canonical source remain unchanged",
        );
    }
}

#[test]
fn ingest_rule_failures_preserve_v1_and_withhold_v2_inputs() {
    let f = Fixture::new();
    std::fs::create_dir(f.root.join("sources")).unwrap();
    std::fs::write(
        f.root.join("sources/SECRET_PATH.md"),
        "---\nname: Example\n---\n\n# Example\n\nBody.\n",
    )
    .unwrap();
    std::fs::write(
        f.root.join("mapping.yaml"),
        r#"
schema_version: "1.0"
name: test
title: test
compat_spec_version: "^1.0"
source_kind: c4-documentation
target_kind: forge
sources:
  - pattern: "sources/*.md"
    type: markdown
    parser: front_matter_plus_sections
rules:
  - id: SECRET_RULE
    when:
      file_glob: "**/sources/*.md"
    target: { kind: note }
    fields:
      title: "{{ SECRET_VARIABLE }}"
    sources_section:
      include: true
"#,
    )
    .unwrap();
    let notes = f.ws().join("notes");
    let before = std::fs::read_dir(&notes).unwrap().count();
    for dry in [true, false] {
        let mut args = vec!["ingest", "--mapping", "mapping.yaml", "--source", "sources"];
        if dry {
            args.push("--dry-run");
        }
        let mut v1_args = args.clone();
        v1_args.push("--json");
        let mut v2_args = args;
        v2_args.push("--json-version=2");
        let v1 = f.run(&v1_args);
        let v2 = f.run(&v2_args);
        let exit = if dry { 0 } else { 1 };
        assert_eq!(v1.status.code(), Some(exit));
        assert_eq!(v2.status.code(), Some(exit));
        let legacy: Value = serde_json::from_slice(&v1.stdout).unwrap();
        let envelope: Value = serde_json::from_slice(&v2.stdout).unwrap();
        assert_eq!(legacy["errors"][0]["rule_id"], "SECRET_RULE");
        assert_eq!(envelope["ok"], true);
        let safe = &envelope["result"];
        assert_eq!(
            safe["errors"],
            json!([{"code":"rule_failed","error_index":0}])
        );
        assert_eq!(safe["draft_count"], 0);
        assert_eq!(safe["committed_count"], 0);
        assert_eq!(safe["committed_ids"], json!([]));
        assert_eq!(safe["rule_error_count"], 1);
        if !dry {
            assert_eq!(safe["completed_links"], json!([]));
            assert_eq!(safe["failed_operation"], Value::Null);
        }
        for secret in ["SECRET_RULE", "SECRET_PATH", "SECRET_VARIABLE"] {
            assert!(!String::from_utf8_lossy(&v2.stdout).contains(secret));
            assert!(!String::from_utf8_lossy(&v2.stderr).contains(secret));
        }
        assert_eq!(std::fs::read_dir(&notes).unwrap().count(), before);
        let branch = if dry { 1 } else { 2 };
        json_contract_capture::record("ingest", branch, 1, &v1, exit, b"", "no note committed");
        json_contract_capture::record(
            "ingest",
            branch,
            2,
            &v2,
            exit,
            b"",
            "no note committed and inputs withheld",
        );
    }
}

/// Exact `require_llm_config` diagnostic this fixture must produce.
///
/// The fixture's `.forgeplan/config.yaml` is the untouched `forgeplan init`
/// template, whose `llm:` block is commented out, so the missing-block
/// message is the whole `Fix:` remediation text. Declared here from the
/// message contract, never copied from a process run and never produced by
/// calling production formatting on the expectation side.
const MISSING_LLM_DIAGNOSTIC: &str = concat!(
    "LLM not configured. Missing `llm:` block in .forgeplan/config.yaml.\n",
    "Fix: add either an HTTP provider with `api_key_env`, or an explicit ",
    "subscription CLI provider with its stock login\n",
    "Copy-paste (OpenAI subscription via Codex CLI):\n",
    "\n",
    "# .forgeplan/config.yaml\n",
    "llm:\n",
    "  provider: codex-cli\n",
    "  model: \"\"\n",
    "\n",
    "# one-time stock CLI login\n",
    "codex login\n",
    "\n",
    "API alternative: set `provider: openai`, `model: gpt-5-mini`, ",
    "`api_key_env: OPENAI_API_KEY`, then export that key from ",
    ".forgeplan/secrets.env"
);

#[test]
fn reason_fpf_save_without_provider_refuses_before_note_creation() {
    let f = Fixture::new();
    f.seed();
    let notes = f.ws().join("notes");
    let before = std::fs::read_dir(&notes).unwrap().count();
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f.run(&["reason", "prd-analysis-plan", "--fpf", "--save", flag]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.ends_with(b"\n"));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["ok"], false);
        if version == 1 {
            assert_eq!(value["error"], "LLM not configured");
        } else {
            assert_eq!(value["error"]["code"], "llm_not_configured");
            assert_eq!(value["error"]["message"], "LLM not configured");
            assert_eq!(value["meta"]["v"], 2);
        }
        // Full sanitized diagnostic first; v1 additionally prints the short
        // top-level `Error:` line from the main error path, v2 exits inside
        // the command after the diagnostic.
        let expected_stderr = if version == 1 {
            format!("Error: {MISSING_LLM_DIAGNOSTIC}\nError: LLM not configured\n")
        } else {
            format!("Error: {MISSING_LLM_DIAGNOSTIC}\n")
        };
        assert_eq!(output.stderr.as_slice(), expected_stderr.as_bytes());
        assert_eq!(std::fs::read_dir(&notes).unwrap().count(), before);
        json_contract_capture::record(
            "reason",
            2,
            version,
            &output,
            1,
            expected_stderr.as_bytes(),
            "provider refusal precedes note creation; note count unchanged",
        );
    }
}

/// Exercise a real OS execution denial, not a fabricated provider response.
#[cfg(unix)]
#[test]
fn reason_local_cli_execution_denied_reports_provider_failure() {
    use std::os::unix::fs::PermissionsExt;

    fn artifact_files(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fn collect(
            root: &Path,
            dir: &Path,
            files: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&path).unwrap(),
                    );
                }
            }
        }
        let mut files = std::collections::BTreeMap::new();
        for dir in forgeplan_core::workspace::ARTIFACT_DIRS {
            collect(root, &root.join(dir), &mut files);
        }
        files
    }

    let f = Fixture::new();
    f.seed();
    let llm: serde_yaml::Value = serde_yaml::from_str("provider: codex-cli\nmodel: ''\n").unwrap();
    install_live_llm(&f, &llm);
    let home = f.temp.path().join("home").canonicalize().unwrap();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let executable = bin.join("codex");
    std::fs::write(&executable, b"not executable\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = artifact_files(&f.ws());
    let config_before = std::fs::read(f.ws().join("config.yaml")).unwrap();
    let diagnostic = concat!(
        "ForgePlan local CLI provider: reusing a stock CLI login under your vendor subscription. ",
        "Personal/local development only — not for production, shared, or CI environments. ",
        "Usage draws from the vendor plan and is subject to its terms; ForgePlan does not extract tokens or spoof client identity.\n",
        "Error: ADI reasoning failed: codex-cli provider: failed to invoke `codex`: ",
        "dispatch transport error: subprocess spawn failed for `<HOME>/bin/codex`: ",
        "Permission denied (os error 13). run `codex login`.\n",
        "Fix: local provider `codex-cli` is unavailable — run codex login; then retry `forgeplan reason PRD-001`\n"
    );
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f
            .command(&["reason", "prd-analysis-plan", "--save", flag])
            .env("HOME", &home)
            .env("PATH", &bin)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("FORGEPLAN_LOCAL_LLM_PROVIDER_ACTIVE")
            .env_remove("FORGEPLAN_LLM_PROVIDER")
            .env_remove("FORGEPLAN_LLM_MODEL")
            .env_remove("FORGEPLAN_LLM_BASE_URL")
            .env_remove("FORGEPLAN_LLM_MAX_TOKENS")
            .env_remove("FORGEPLAN_LLM_API_KEY_ENV")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.ends_with(b"\n"));
        let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
        let expected = if version == 1 {
            json!({"ok": false, "error": "LLM call failed"})
        } else {
            json!({"ok": false, "error": {"code": "llm_call_failed", "message": "LLM call failed", "details": {}}, "meta": {"v": 2}})
        };
        assert_eq!(actual, expected);
        let stderr = if version == 1 {
            format!("{diagnostic}Error: LLM call failed\n")
        } else {
            diagnostic.to_string()
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        assert_eq!(artifact_files(&f.ws()), before);
        assert_eq!(
            std::fs::read(f.ws().join("config.yaml")).unwrap(),
            config_before
        );
        assert_eq!(
            std::fs::read(&executable).unwrap().as_slice(),
            b"not executable\n"
        );
        json_contract_capture::record(
            "reason",
            3,
            version,
            &output,
            1,
            stderr.as_bytes(),
            "provider execution denied; artifact files and configuration unchanged",
        );
    }
}

#[cfg(not(windows))]
#[test]
fn score_all_reports_a_real_legacy_alias_failure_and_a_healthy_score() {
    let f = Fixture::new();
    let ws = f.ws();
    let fixtures = [
        (
            "PRD-001-numeric.md",
            "PRD-001",
            "PRD-001",
            "Numeric",
            "---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Numeric\ndepth: standard\n---\n\nNumeric body.\n",
        ),
        (
            "PRD-001-holder.md",
            "PRD-001",
            "prd-alias-holder",
            "Holder",
            "---\nid: PRD-001\nslug: prd-alias-holder\nkind: prd\nstatus: active\ntitle: Holder\ndepth: standard\n---\n\nHolder body.\n",
        ),
        (
            "PRD-002-healthy.md",
            "PRD-002",
            "prd-healthy",
            "Healthy",
            "---\nid: PRD-002\nslug: prd-healthy\nkind: prd\nstatus: active\ntitle: Healthy\ndepth: standard\n---\n\nHealthy body.\n",
        ),
    ];
    let cache_error = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let guard = forgeplan_core::workspace::acquire_workspace_lock(&ws)
            .await
            .unwrap();
        let store = LanceStore::open_for_write(&ws, &guard).await.unwrap();
        for (path, id, key, title, body) in fixtures {
            std::fs::write(ws.join("prds").join(path), body).unwrap();
            let ctx = MutationContext::new(&ws, &guard, Some(&store));
            projection::sync_artifact_from_file(
                &ctx,
                &NewArtifact {
                    canonical_key: key.into(),
                    id: id.into(),
                    kind: "prd".into(),
                    status: "active".into(),
                    title: title.into(),
                    depth: "standard".into(),
                    body: body.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        let error = store
            .resolve_canonical_key(&guard, "PRD-001")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            store
                .resolve_canonical_key(&guard, "prd-healthy")
                .await
                .unwrap()
                .as_deref(),
            Some("prd-healthy")
        );
        error
    });
    assert!(!forgeplan_core::constellation::facade::workspace_is_migrated(&ws));
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f.run(&["score", "--all", flag]);
        assert_eq!(output.status.code(), Some(0));
        assert!(output.stdout.ends_with(b"\n"));
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            assert_eq!(value["ok"], true);
            &value["result"]
        } else {
            &value
        };
        assert!(
            result["results"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == "PRD-002")
        );
        assert!(
            result["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == "PRD-001")
        );
        if version == 2 {
            assert!(
                result["errors"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["error"] == "scoring failed")
            );
        }
        let expected_stderr = format!("  Warning: could not score PRD-001: {cache_error}\n");
        assert_eq!(output.stderr.as_slice(), expected_stderr.as_bytes());
        json_contract_capture::record(
            "score",
            0,
            version,
            &output,
            0,
            expected_stderr.as_bytes(),
            "healthy score and ambiguous legacy cache error are both present",
        );
    }
}

fn install_live_llm(f: &Fixture, llm: &serde_yaml::Value) {
    let config_path = f.ws().join("config.yaml");
    let mut config: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
    config
        .as_mapping_mut()
        .unwrap()
        .insert(serde_yaml::Value::String("llm".into()), llm.clone());
    std::fs::write(&config_path, serde_yaml::to_string(&config).unwrap()).unwrap();
}

/// Explicit live lane: the tester supplies an approved provider configuration.
#[test]
#[ignore = "requires FORGEPLAN_REAL_LLM_CONFIG and authorization for the approved provider"]
fn real_reason_fpf_save_commits_a_linked_note_in_both_versions() {
    let llm = LiveReasonProvider::load();
    for version in [1, 2] {
        let f = Fixture::new();
        f.seed();
        install_live_llm(&f, &llm.config);
        let source = f.ws().join("prds/PRD-001-analysis-plan.md");
        let source_hash =
            forgeplan_core::artifact::identity_repair::sha256_hex(&std::fs::read(&source).unwrap());
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f.run(&["reason", "prd-analysis-plan", "--fpf", "--save", flag]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "live provider reason did not complete"
        );
        let value: Value =
            serde_json::from_slice(&output.stdout).expect("reason emitted one JSON document");
        let result = if version == 1 {
            &value
        } else {
            assert_eq!(value["ok"], true);
            &value["result"]
        };
        assert_eq!(result["artifact_id"], "PRD-001");
        let notes = published_notes(&f.ws().join("notes"));
        assert_eq!(notes.len(), 1);
        let note = std::fs::read_to_string(&notes[0]).unwrap();
        assert!(note.contains("informs"));
        assert!(note.contains("prd-analysis-plan"));
        let exported = f.run(&["export", "--json-version=2"]);
        assert_eq!(exported.status.code(), Some(0));
        let bundle: Value = serde_json::from_slice(&exported.stdout).unwrap();
        let note_record = bundle["result"]["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|artifact| {
                artifact["kind"] == "note" && artifact["title"] == "ADI analysis of PRD-001"
            })
            .expect("export includes the committed ADI note");
        let note_key = note_record["canonical_key"].as_str().unwrap();
        assert!(
            bundle["result"]["relations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|edge| edge["source_key"] == note_key
                    && edge["target_key"] == "prd-analysis-plan"
                    && edge["relation"] == "informs")
        );
        assert_eq!(
            forgeplan_core::artifact::identity_repair::sha256_hex(&std::fs::read(&source).unwrap()),
            source_hash
        );
        let stderr = llm.stderr(
            "  No FPF sections found (run `forgeplan fpf ingest` first)\n",
            "",
        );
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        json_contract_capture::record(
            "reason",
            5,
            version,
            &output,
            0,
            stderr.as_bytes(),
            "one ADI note and link committed; source unchanged",
        );
    }
}

#[cfg(all(unix, not(feature = "semantic-search")))]
#[test]
#[ignore = "requires approved live provider; no-semantic lane exercises committed drain failure"]
fn real_reason_fpf_save_reports_committed_note_when_legacy_drain_fails() {
    let llm = LiveReasonProvider::load();
    for version in [1, 2] {
        let f = Fixture::new();
        f.seed();
        install_live_llm(&f, &llm.config);
        let config_path = f.ws().join("config.yaml");
        let mut config: serde_yaml::Value =
            serde_yaml::from_slice(&std::fs::read(&config_path).unwrap()).unwrap();
        config.as_mapping_mut().unwrap().insert(
            serde_yaml::Value::String("embedding".into()),
            serde_yaml::from_str("model: bge-m3").unwrap(),
        );
        std::fs::write(&config_path, serde_yaml::to_string(&config).unwrap()).unwrap();
        let ws = f.ws().canonicalize().unwrap();
        let home = f.temp.path().join("home").canonicalize().unwrap();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(
                forgeplan_core::constellation::runtime::setup_semantic_authority(
                    &ws,
                    &home,
                    std::time::Instant::now() + std::time::Duration::from_secs(120),
                ),
            )
            .unwrap();
        assert!(!forgeplan_core::constellation::facade::workspace_is_migrated(&ws));
        let source = ws.join("prds/PRD-001-analysis-plan.md");
        let source_hash =
            forgeplan_core::artifact::identity_repair::sha256_hex(&std::fs::read(&source).unwrap());
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f.run(&["reason", "prd-analysis-plan", "--fpf", "--save", flag]);
        assert_eq!(
            output.status.code(),
            Some(1),
            "expected committed drain failure"
        );
        let value: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
        assert_eq!(value["ok"], false);
        let notes = published_notes(&ws.join("notes"));
        assert_eq!(notes.len(), 1);
        let note = std::fs::read_to_string(&notes[0]).unwrap();
        assert!(note.contains("informs") && note.contains("prd-analysis-plan"));
        let exported = f.run(&["export", "--json-version=2"]);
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
        assert_eq!(
            forgeplan_core::artifact::identity_repair::sha256_hex(&std::fs::read(&source).unwrap()),
            source_hash
        );
        let prefix = llm.stderr(
            "  No FPF sections found (run `forgeplan fpf ingest` first)\n",
            "",
        );
        let stderr = if version == 2 {
            assert_eq!(value["error"]["code"], "save_failed");
            let details = &value["error"]["details"];
            assert_eq!(details["stage"], "drain");
            assert_eq!(details["note_state"], "committed");
            assert_eq!(details["note_id"], note_id);
            assert_eq!(details["note_key"], note_key);
            assert_eq!(details["link_state"], "committed");
            assert_eq!(details["drain_state"], "failed");
            format!("{prefix}Error: reason save failed at drain\n")
        } else {
            let message = format!(
                "reason note {note_id} ({note_key}) and link committed; semantic drain failed"
            );
            assert_eq!(value["error"], message);
            format!("{prefix}Error: {message}\n")
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        if version == 2 {
            json_contract_capture::record_stage(
                "reason",
                (6, "drain"),
                version,
                &output,
                1,
                stderr.as_bytes(),
                "note and link committed; source unchanged; drain failed",
            );
        } else {
            json_contract_capture::record(
                "reason",
                6,
                version,
                &output,
                1,
                stderr.as_bytes(),
                "note and link committed; source unchanged; drain failed",
            );
        }
    }
}

#[cfg(unix)]
#[test]
#[ignore = "requires approved live provider and an unprivileged filesystem user"]
fn real_reason_fpf_save_reports_note_creation_failure() {
    use std::os::unix::fs::PermissionsExt;
    let llm = LiveReasonProvider::load();
    for version in [1, 2] {
        let f = Fixture::new();
        f.seed();
        install_live_llm(&f, &llm.config);
        let source = f.ws().join("prds/PRD-001-analysis-plan.md");
        let source_bytes = std::fs::read(&source).unwrap();
        let notes = f.ws().join("notes");
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o500)).unwrap();
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = f.run(&["reason", "prd-analysis-plan", "--fpf", "--save", flag]);
        std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "note creation must fail before commit"
        );
        let value: Value = serde_json::from_slice(&output.stdout).expect("one JSON document");
        assert_eq!(value["ok"], false);
        assert_eq!(std::fs::read(&source).unwrap(), source_bytes);
        assert!(published_notes(&notes).is_empty());
        let prefix = llm.stderr(
            "  No FPF sections found (run `forgeplan fpf ingest` first)\n",
            "",
        );
        let stderr = if version == 2 {
            assert_eq!(value["error"]["code"], "save_failed");
            assert_eq!(value["error"]["details"]["stage"], "creation");
            assert_eq!(value["error"]["details"]["note_state"], "unknown");
            assert_eq!(value["error"]["details"]["link_state"], "not_started");
            assert_eq!(value["error"]["details"]["drain_state"], "not_started");
            format!("{prefix}Error: reason save failed at creation\n")
        } else {
            assert_eq!(value["error"], "reason save failed during note creation");
            format!("{prefix}Error: reason save failed during note creation\n")
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_bytes());
        if version == 2 {
            json_contract_capture::record_stage(
                "reason",
                (6, "creation"),
                version,
                &output,
                1,
                stderr.as_bytes(),
                "note directory remains empty and canonical source is unchanged",
            );
        } else {
            json_contract_capture::record(
                "reason",
                6,
                version,
                &output,
                1,
                stderr.as_bytes(),
                "note directory remains empty and canonical source is unchanged",
            );
        }
    }
}
