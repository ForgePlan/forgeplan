use assert_cmd::Command;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;

struct Fixture {
    temp: TempDir,
    checkout: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let checkout = temp.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let home = fixture_home(&checkout);
        fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { temp, checkout }
    }

    fn path(&self) -> &Path {
        &self.checkout
    }
}

fn fixture_home(root: &Path) -> PathBuf {
    // Managed indexing and semantic setup require user state outside the checkout.
    root.with_file_name("home")
}

fn fixture_process(root: &Path) -> std::process::Command {
    let home = fixture_home(root);
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_forgeplan"));
    command
        .current_dir(root)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("TMPDIR", root)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CACHE_HOME", home.join(".cache"))
        .env("HF_HUB_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env_remove("FORGEPLAN_JSON")
        .env_remove("FORGEPLAN_WORKSPACE")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_COUNT");
    command
}

fn fixture_command(root: &Path) -> Command {
    Command::from_std(fixture_process(root))
}

fn run(root: &Path, args: &[&str]) -> Output {
    fixture_command(root).args(args).output().unwrap()
}

fn init(root: &Path) {
    let root = root.canonicalize().unwrap();
    // Init may succeed without creating anything if it finds an ancestor project.
    assert!(
        root.ancestors()
            .skip(1)
            .all(|parent| { !parent.join(".forgeplan").exists() && !parent.join(".git").exists() }),
        "fixture root must be outside an existing workspace or worktree: {root:?}"
    );
    let workspace = root.join(".forgeplan");
    assert!(
        !workspace.exists(),
        "fixture must start empty: {workspace:?}"
    );
    let output = run(&root, &["init", "-y"]);
    assert!(
        output.status.success(),
        "init in {root:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        workspace.join("config.yaml").is_file(),
        "init did not create the fixture workspace at {workspace:?}"
    );
}

fn run_with_json_env(root: &Path, args: &[&str], value: &str) -> Output {
    fixture_command(root)
        .args(args)
        .env("FORGEPLAN_JSON", value)
        .output()
        .unwrap()
}

#[test]
fn selection_errors_and_explicit_override_precede_mutation() {
    let tmp = Fixture::new();
    for args in [
        &["session", "--reset", "--json-version"][..],
        &["session", "--reset", "--json-version=3"][..],
        &["session", "--reset", "--json-version=1", "--json-version=1"][..],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2));
        let error = document(&output);
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .starts_with("invalid_json_selection: ")
        );
        assert!(!tmp.path().join(".forgeplan").exists());
    }
    let invalid = run_with_json_env(tmp.path(), &["session", "--reset"], "invalid");
    assert_eq!(invalid.status.code(), Some(2));
    assert!(
        document(&invalid)["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid_json_selection: ")
    );
    let explicit = run_with_json_env(tmp.path(), &["session", "--reset", "--json"], "invalid");
    assert_eq!(explicit.status.code(), Some(2));
    assert!(
        document(&explicit)["error"]
            .as_str()
            .unwrap()
            .starts_with("unsupported_json_operation: ")
    );
    assert!(!tmp.path().join(".forgeplan").exists());
}

#[test]
fn version_two_mutation_refusal_is_typed_and_precedes_workspace_open() {
    let tmp = Fixture::new();
    for args in [
        &["session", "--reset", "--json-version=2"][..],
        &["coverage", "--backfill", "--json-version", "2"][..],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2));
        let value = document(&output);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "unsupported_json_operation");
        assert_eq!(value["meta"]["v"], 2);
        assert!(!tmp.path().join(".forgeplan").exists());
    }
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("stdout must contain exactly one JSON document")
}

fn snapshot(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
    fn visit(
        root: &Path,
        dir: &Path,
        files: &mut std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    ) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if path.is_dir() {
                files.insert(relative, None);
                visit(root, &path, files);
            } else {
                files.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(root, root, &mut files);
    files
}

#[test]
fn reset_and_backfill_refuse_before_mutating_workspace() {
    let tmp = Fixture::new();
    let ws = tmp.path().join(".forgeplan");
    fs::create_dir_all(ws.join("prds")).unwrap();
    let session = ws.join("session.yaml");
    let artifact = ws.join("prds/PRD-001-example.md");
    let config = ws.join("config.yaml");
    fs::write(&session, b"phase: coding\nactive_artifact: PRD-001\n").unwrap();
    fs::write(
        &artifact,
        b"---\nid: PRD-001\ntitle: Example\n---\n\nBody\n",
    )
    .unwrap();
    fs::write(&config, b"project_name: test\n").unwrap();
    fs::create_dir_all(ws.join("lance")).unwrap();
    fs::write(ws.join("lance/index-marker"), b"original index bytes").unwrap();
    let before = snapshot(&ws);
    for args in [
        ["session", "--reset", "--json"],
        ["coverage", "--backfill", "--json"],
    ] {
        let output = run(tmp.path(), &args);
        assert_eq!(output.status.code(), Some(2));
        let value = document(&output);
        assert_eq!(value["ok"], false);
        assert!(
            value["error"]
                .as_str()
                .unwrap()
                .starts_with("unsupported_json_operation: ")
        );
        assert!(!output.stderr.is_empty());
        assert_eq!(snapshot(&ws), before);
        if args[0] == "session" {
            json_contract_capture::record("session", 1, 1, &output, 2, b"Error: unsupported_json_operation: machine output is not supported for this operation\n", "workspace bytes remain unchanged");
        }
    }
    for args in [
        ["session", "--reset", "--json-version=2"],
        ["coverage", "--backfill", "--json-version=2"],
    ] {
        let output = run(tmp.path(), &args);
        assert_eq!(output.status.code(), Some(2));
        let value = document(&output);
        assert_eq!(value["error"]["code"], "unsupported_json_operation");
        assert_eq!(value["meta"]["v"], 2);
        assert_eq!(snapshot(&ws), before);
        if args[0] == "session" {
            json_contract_capture::record("session", 1, 2, &output, 2, b"Error: unsupported_json_operation: machine output is not supported for this operation\n", "workspace bytes remain unchanged");
        }
    }
}

#[test]
fn coverage_backfill_refusal_preserves_initialized_workspace() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    let before = snapshot(&workspace);
    for version in [1, 2] {
        let flag = if version == 1 {
            "--json"
        } else {
            "--json-version=2"
        };
        let output = run(tmp.path(), &["coverage", "--backfill", flag]);
        assert_eq!(output.status.code(), Some(2));
        let value = document(&output);
        assert_eq!(value["ok"], false);
        if version == 1 {
            assert_eq!(
                value["error"],
                "unsupported_json_operation: machine output is not supported for this operation"
            );
        } else {
            assert_eq!(value["error"]["code"], "unsupported_json_operation");
            assert_eq!(value["error"]["details"], serde_json::json!({}));
            assert_eq!(value["meta"]["v"], 2);
        }
        assert_eq!(snapshot(&workspace), before);
        json_contract_capture::record(
            "coverage",
            1,
            version,
            &output,
            2,
            b"Error: unsupported_json_operation: machine output is not supported for this operation\n",
            "initialized workspace bytes remain unchanged",
        );
    }
}

#[test]
fn coverage_backfill_refusal_preserves_eligible_workspace() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    let artifact = workspace.join("prds/PRD-001-eligible.md");
    fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    fs::write(
        &artifact,
        b"---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Eligible active decision\nslug: prd-eligible-active\ndepth: standard\n---\n\nA current decision with no declared affected files.\n",
    )
    .unwrap();
    let reindex = run(tmp.path(), &["reindex"]);
    assert!(
        reindex.status.success(),
        "reindex failed: {}",
        String::from_utf8_lossy(&reindex.stderr)
    );
    let help = run(tmp.path(), &["coverage", "--help"]);
    assert!(help.status.success());
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("Not supported with --json or --json-version"));

    let before = snapshot(&workspace);

    for (flag, version) in [("--json", 1), ("--json-version=2", 2)] {
        let output = run(tmp.path(), &["coverage", "--backfill", flag]);
        assert_eq!(output.status.code(), Some(2));
        let value = document(&output);
        assert_eq!(value["ok"], false);
        if version == 1 {
            assert_eq!(
                value["error"],
                "unsupported_json_operation: machine output is not supported for this operation"
            );
        } else {
            assert_eq!(value["error"]["code"], "unsupported_json_operation");
            assert_eq!(value["meta"]["v"], 2);
        }
        assert_eq!(snapshot(&workspace), before);
    }
}

#[test]
fn refused_mutations_do_not_initialize_a_missing_workspace() {
    let tmp = Fixture::new();
    for args in [
        ["session", "--reset", "--json"],
        ["coverage", "--backfill", "--json"],
    ] {
        let output = run(tmp.path(), &args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(document(&output)["ok"], false);
        assert!(!tmp.path().join(".forgeplan").exists());
    }
}

#[test]
fn session_json_is_one_success_document_and_plain_reset_persists_idle() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    fs::write(
        workspace.join("session.yaml"),
        b"phase: coding\nactive_artifact: PRD-001\nroute_depth: standard\nphase_started_at: '2026-01-01T00:00:00Z'\n",
    )
    .unwrap();

    let status = run(tmp.path(), &["session", "--json"]);
    assert_eq!(status.status.code(), Some(0));
    assert!(status.stderr.is_empty());
    let state = document(&status);
    assert_eq!(state["phase"], "coding");
    assert_eq!(state["active_artifact"], "PRD-001");
    assert_eq!(state["route_depth"], "standard");
    assert_eq!(state["phase_started_at"], "2026-01-01T00:00:00Z");
    assert_eq!(state["history_count"], 0);
    assert_eq!(state["_next_action"], state["next_action"]);

    let reset = run(tmp.path(), &["session", "--reset"]);
    assert_eq!(reset.status.code(), Some(0));
    assert!(reset.stderr.is_empty());
    let output = String::from_utf8(reset.stdout).unwrap();
    assert!(output.starts_with("  Session reset to Idle\n"));
    assert!(output.contains("forgeplan route \"<your task>\""));

    let after = run(tmp.path(), &["session", "--json"]);
    assert_eq!(after.status.code(), Some(0));
    assert!(after.stderr.is_empty());
    let state = document(&after);
    assert_eq!(state["phase"], "idle");
    assert!(state["active_artifact"].is_null());
    assert!(state["route_depth"].is_null());
    assert!(state["phase_started_at"].is_null());
    let persisted = forgeplan_core::session::SessionState::load(&workspace);
    assert_eq!(persisted.phase, forgeplan_core::session::Phase::Idle);
    assert!(persisted.active_artifact.is_none());
    assert!(persisted.route_depth.is_none());
    assert!(persisted.phase_started_at.is_none());
}

#[test]
fn release_notes_native_json_reports_failures_without_adopting_v2() {
    let tmp = Fixture::new();
    let missing = "No .forgeplan/ found. Run `forgeplan init` first.";
    for args in [
        &["release-notes", "--output", "json"][..],
        &["release-notes", "--output=json", "--json-version=1"][..],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            document(&output),
            serde_json::json!({"ok": false, "error": missing})
        );
        assert_eq!(output.stderr, format!("Error: {missing}\n").as_bytes());
    }
    let plain = run(tmp.path(), &["release-notes"]);
    assert_eq!(plain.status.code(), Some(1));
    assert!(plain.stdout.is_empty());
    let v2 = run(
        tmp.path(),
        &["release-notes", "--output=json", "--json-version=2"],
    );
    assert_eq!(v2.status.code(), Some(2));
    assert_eq!(document(&v2)["error"]["code"], "unsupported_json_operation");
    assert!(!tmp.path().join(".forgeplan").exists());
}

#[test]
fn parser_errors_emit_one_json_document_and_help_remains_text() {
    let tmp = Fixture::new();
    for args in [
        &["get", "--json"][..],
        &["session", "--json", "--unknown"][..],
        &["phase-advance", "PRD-001", "--to", "invalid", "--json"][..],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(document(&output)["ok"], false);
        assert!(!output.stderr.is_empty());
    }
    let invalid_v2 = run(
        tmp.path(),
        &[
            "phase-advance",
            "PRD-001",
            "--to",
            "invalid",
            "--json-version=2",
        ],
    );
    assert_eq!(invalid_v2.status.code(), Some(2));
    assert_eq!(document(&invalid_v2)["error"]["code"], "invalid_arguments");
    assert!(!invalid_v2.stderr.is_empty());
    let help = run(tmp.path(), &["session", "--json", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
    let version = run(tmp.path(), &["--version"]);
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains("forgeplan"));
    let help_with_invalid_env = run_with_json_env(
        tmp.path(),
        &["session", "--json-version=2", "--help"],
        "invalid",
    );
    assert!(help_with_invalid_env.status.success());
    assert!(String::from_utf8_lossy(&help_with_invalid_env.stdout).contains("Usage:"));
}

#[cfg(unix)]
#[test]
fn non_utf8_positional_argument_keeps_clap_error_and_json_contract() {
    use std::os::unix::ffi::OsStringExt;
    let tmp = Fixture::new();
    let output = fixture_command(tmp.path())
        .arg("get")
        .arg(std::ffi::OsString::from_vec(vec![0xff]))
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(document(&output)["ok"], false);
    assert!(!output.stderr.is_empty());
}

#[test]
fn literal_terminator_does_not_select_json() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["session", "--", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
    let missing_value = run(tmp.path(), &["list", "--tag", "--", "--json"]);
    assert_eq!(missing_value.status.code(), Some(2));
    assert!(missing_value.stdout.is_empty());
}

#[test]
fn legacy_list_and_status_keep_their_existing_shapes() {
    let tmp = Fixture::new();
    init(tmp.path());
    let list = run(tmp.path(), &["list", "--json"]);
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert!(document(&list).is_array());
    let status = run(tmp.path(), &["status", "--json"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value = document(&status);
    assert!(value["project"].is_string());
    assert!(value["workspace"].is_string());
    assert!(value["total"].is_number());
    assert!(value["by_kind"].is_array());
    assert!(value["by_status"].is_array());
}

#[test]
fn activity_v2_wraps_the_legacy_report_and_explicit_version_overrides_env() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    let before = snapshot(&workspace);
    let legacy = run(tmp.path(), &["activity", "--json"]);
    assert!(
        legacy.status.success(),
        "{}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    let versioned = run_with_json_env(tmp.path(), &["activity", "--json-version=2"], "invalid");
    assert!(
        versioned.status.success(),
        "{}",
        String::from_utf8_lossy(&versioned.stderr)
    );
    let value = document(&versioned);
    assert_eq!(value["ok"], true);
    assert_eq!(value["meta"]["v"], 2);
    assert_eq!(value["result"], document(&legacy));
    assert_eq!(value["result"]["entries"], serde_json::json!([]));
    assert_eq!(
        value["result"]["_next_action"],
        "forgeplan activity --since-hours 720"
    );
    assert!(legacy.stderr.is_empty());
    assert!(versioned.stderr.is_empty());
    assert_eq!(snapshot(&workspace), before);
    json_contract_capture::record(
        "activity",
        0,
        1,
        &legacy,
        0,
        b"",
        "empty activity report preserves workspace",
    );
    json_contract_capture::record(
        "activity",
        0,
        2,
        &versioned,
        0,
        b"",
        "empty activity report preserves workspace",
    );
}

#[test]
fn invalid_selector_on_unsupported_mutation_never_initializes_workspace() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["init", "-y", "--json-version=3"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        document(&output)["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid_json_selection: ")
    );
    assert!(!tmp.path().join(".forgeplan").exists());
    let output = run(tmp.path(), &["init", "-y", "--json-version=1"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        document(&output)["error"]
            .as_str()
            .unwrap()
            .starts_with("unsupported_json_operation: ")
    );
    assert!(!tmp.path().join(".forgeplan").exists());
}

#[test]
fn option_value_that_looks_like_json_does_not_select_machine_output() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["list", "--tag=--json"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
    let missing_value = run(tmp.path(), &["list", "--tag", "--json"]);
    assert_eq!(missing_value.status.code(), Some(2));
    assert!(
        document(&missing_value)["error"]
            .as_str()
            .unwrap()
            .starts_with("invalid_arguments:")
    );
}

#[test]
fn activity_stats_and_claims_keep_reports_inside_version_two() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    let before = snapshot(&workspace);
    for command in ["activity-stats", "claims"] {
        let legacy = run(tmp.path(), &[command, "--json"]);
        assert!(
            legacy.status.success(),
            "{}",
            String::from_utf8_lossy(&legacy.stderr)
        );
        let versioned = run(tmp.path(), &[command, "--json-version", "2"]);
        assert!(
            versioned.status.success(),
            "{}",
            String::from_utf8_lossy(&versioned.stderr)
        );
        let value = document(&versioned);
        assert_eq!(value["ok"], true);
        assert_eq!(value["meta"]["v"], 2);
        assert_eq!(value["result"], document(&legacy));
        let (field, hint) = if command == "claims" {
            ("claims", "forgeplan dispatch --agents 2")
        } else {
            ("stats", "forgeplan activity-stats --since-hours 720")
        };
        assert_eq!(value["result"][field], serde_json::json!([]));
        assert_eq!(value["result"]["_next_action"], hint);
        assert!(legacy.stderr.is_empty());
        assert!(versioned.stderr.is_empty());
        assert_eq!(snapshot(&workspace), before);
        json_contract_capture::record(command, 0, 1, &legacy, 0, b"", "empty report is preserved");
        json_contract_capture::record(
            command,
            0,
            2,
            &versioned,
            0,
            b"",
            "empty report is preserved",
        );
    }
}

#[test]
fn version_two_workspace_error_is_one_typed_failure() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["activity", "--json-version=2"]);
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "activity_io_error");
    assert_eq!(value["error"]["details"], serde_json::json!({}));
    assert_eq!(value["meta"]["v"], 2);
}

#[test]
fn plugins_doctor_findings_are_a_report_not_a_transport_error() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["plugins", "doctor", "--json-version=2"]);
    assert!(matches!(output.status.code(), Some(0 | 1)));
    let value = document(&output);
    assert_eq!(value["ok"], true);
    assert!(value["result"]["ok"].is_array());
    assert!(value["result"]["missing"].is_array());
    assert!(value["result"]["outdated"].is_array());
    let missing = value["result"]["missing"].as_array().unwrap();
    assert!(
        missing.len() >= 2,
        "empty fixture home has no optional plugins"
    );
    assert!(value["result"]["outdated"].as_array().unwrap().is_empty());
    for bucket in ["ok", "missing", "outdated"] {
        assert!(
            value["result"][bucket]
                .as_array()
                .unwrap()
                .windows(2)
                .all(|pair| {
                    pair[0]["name"].as_str().unwrap() < pair[1]["name"].as_str().unwrap()
                }),
            "{bucket} is not ordered by plugin name"
        );
    }
    assert_eq!(
        value["result"]["_next_action"],
        missing[0]["install_command"]
    );
    let exit = 1;
    assert_eq!(output.status.code(), Some(exit));
    let legacy = run(tmp.path(), &["plugins", "doctor", "--json"]);
    assert_eq!(legacy.status.code(), Some(exit));
    assert_eq!(document(&legacy), value["result"]);
    assert!(output.stderr.is_empty());
    assert!(legacy.stderr.is_empty());
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "plugins doctor",
        0,
        1,
        &legacy,
        exit,
        b"",
        "workspace remains uncreated",
    );
    json_contract_capture::record(
        "plugins doctor",
        0,
        2,
        &output,
        exit,
        b"",
        "workspace remains uncreated",
    );
}

#[test]
fn unknown_plugin_retains_legacy_refusal_details_in_v2() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &["plugins", "info", "__no_such_plugin__", "--json-version=2"],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "plugin_not_found");
    assert_eq!(
        value["error"]["details"]["_next_action"],
        "forgeplan plugins list"
    );
    assert!(
        value["error"]["details"]["error"]
            .as_str()
            .unwrap()
            .contains("__no_such_plugin__")
    );
    assert!(!output.stderr.is_empty());
    let legacy = run(
        tmp.path(),
        &["plugins", "info", "__no_such_plugin__", "--json"],
    );
    assert_eq!(legacy.status.code(), Some(2));
    assert_eq!(document(&legacy)["_next_action"], "forgeplan plugins list");
    assert!(!tmp.path().join(".forgeplan").exists());
    let stderr = b"Error: plugin '__no_such_plugin__' not in registry\n";
    json_contract_capture::record(
        "plugins info",
        1,
        1,
        &legacy,
        2,
        stderr,
        "workspace remains uncreated",
    );
    json_contract_capture::record(
        "plugins info",
        1,
        2,
        &output,
        2,
        stderr,
        "workspace remains uncreated",
    );
}

#[test]
fn migrate_dry_run_missing_workspace_emits_one_legacy_error() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["migrate-dry-run", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert!(value["error"].as_str().unwrap().contains("workspace"));
    assert!(!output.stderr.is_empty());
    assert!(!tmp.path().join(".forgeplan").exists());
    let stderr = format!(
        "Error: No .forgeplan/ workspace found from {}\n",
        fs::canonicalize(tmp.path()).unwrap().display()
    );
    json_contract_capture::record(
        "migrate-dry-run",
        1,
        1,
        &output,
        2,
        stderr.as_bytes(),
        "workspace remains absent",
    );
}

#[test]
fn environment_selection_and_explicit_legacy_override() {
    let tmp = Fixture::new();
    init(tmp.path());
    let implicit_v1 = run_with_json_env(tmp.path(), &["activity"], "1");
    assert!(implicit_v1.status.success());
    let legacy = document(&implicit_v1);
    assert!(legacy["entries"].is_array());
    let explicit_v1 = run_with_json_env(tmp.path(), &["activity", "--json"], "2");
    assert!(explicit_v1.status.success());
    assert_eq!(document(&explicit_v1), legacy);
    let implicit_v2 = run_with_json_env(tmp.path(), &["activity"], "2");
    assert!(implicit_v2.status.success());
    assert_eq!(document(&implicit_v2)["result"], legacy);
    assert!(implicit_v1.stderr.is_empty());
    assert!(explicit_v1.stderr.is_empty());
    assert!(implicit_v2.stderr.is_empty());
}

#[test]
fn migrate_dry_run_v2_reports_missing_workspace_and_preserves_output_file_format() {
    let tmp = Fixture::new();
    let missing = run(tmp.path(), &["migrate-dry-run", "--json-version=2"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(document(&missing)["error"]["code"], "workspace_unavailable");
    assert!(!tmp.path().join(".forgeplan").exists());
    let stderr = format!(
        "Error: No .forgeplan/ workspace found from {}\n",
        fs::canonicalize(tmp.path()).unwrap().display()
    );
    assert_eq!(missing.stderr, stderr.as_bytes());
    assert!(!tmp.path().join("report.json").exists());
    json_contract_capture::record(
        "migrate-dry-run",
        1,
        2,
        &missing,
        2,
        stderr.as_bytes(),
        "workspace remains absent",
    );
    init(tmp.path());
    let artifacts = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&artifacts);
    let output = run(
        tmp.path(),
        &[
            "migrate-dry-run",
            "--json-version=2",
            "--output",
            "report.json",
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = document(&output);
    let file: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("report.json")).unwrap()).unwrap();
    assert_eq!(response["ok"], true);
    assert_eq!(response["result"], file);
    assert_eq!(file["schema_version"], 1);
    assert_eq!(output.stderr, b"Wrote JSON report to report.json\n");
    assert_eq!(snapshot(&artifacts), before);
    json_contract_capture::record(
        "migrate-dry-run",
        0,
        2,
        &output,
        0,
        b"Wrote JSON report to report.json\n",
        "output file contains the unwrapped report",
    );
}

#[test]
fn migrate_secrets_reports_workspace_failure_and_dry_run_without_writes() {
    let tmp = Fixture::new();
    let missing = run(tmp.path(), &["migrate-secrets", "--json"]);
    assert_eq!(missing.status.code(), Some(2));
    assert_eq!(document(&missing)["ok"], false);
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record("migrate-secrets", 1, 1, &missing, 2, b"Error: no `.forgeplan/` workspace found in current dir or any parent.\nFix: cd into a forgeplan workspace, or run `forgeplan init` to create one.\n", "workspace remains absent");
    assert_eq!(missing.stderr, b"Error: no `.forgeplan/` workspace found in current dir or any parent.\nFix: cd into a forgeplan workspace, or run `forgeplan init` to create one.\n");
    let ws = tmp.path().join(".forgeplan");
    init(tmp.path());
    let before = snapshot(&ws);
    let output = run(tmp.path(), &["migrate-secrets", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let value = document(&output);
    assert_eq!(value["applied"], false);
    assert!(value["entries"].is_array());
    assert_eq!(snapshot(&ws), before);
    assert!(
        value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["status"] != "conflict")
    );
    json_contract_capture::record(
        "migrate-secrets",
        0,
        1,
        &output,
        0,
        b"",
        "dry run preserves workspace bytes",
    );
}

#[test]
fn ci_assign_id_invalid_git_ref_keeps_exit_three_and_json_error() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["ci-assign-id", "--base", "..", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("invalid --base ref")
    );
    assert!(!output.stderr.is_empty());
    assert!(!tmp.path().join(".forgeplan").exists());
    let versioned = run(
        tmp.path(),
        &["ci-assign-id", "--base", "..", "--json-version=2"],
    );
    assert_eq!(versioned.status.code(), Some(3));
    let value = document(&versioned);
    assert_eq!(value["error"]["code"], "invalid_git_ref");
    assert_eq!(value["error"]["details"]["ref_kind"], "base");
    assert_eq!(value["error"]["details"]["ref_value"], "..");
    let stderr = b"ci-assign-id: invalid --base ref: validate_git_ref: ref must not contain '..' (got \"..\")\n";
    json_contract_capture::record(
        "ci-assign-id",
        0,
        1,
        &output,
        3,
        stderr,
        "invalid ref precedes workspace creation",
    );
    json_contract_capture::record(
        "ci-assign-id",
        0,
        2,
        &versioned,
        3,
        stderr,
        "invalid ref precedes workspace creation",
    );
    let empty = run(tmp.path(), &["ci-assign-id", "--json-version=2"]);
    assert_eq!(empty.status.code(), Some(2));
    let value = document(&empty);
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"]["summary"]["exit_code"], 2);
    assert_eq!(value["result"]["assignments"], serde_json::json!([]));
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "ci-assign-id",
        1,
        2,
        &empty,
        2,
        b"",
        "no candidates and workspace remains absent",
    );
}

#[test]
fn ingest_missing_mapping_emits_legacy_refusal_and_stderr() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &[
            "ingest",
            "--mapping",
            "missing.yml",
            "--source",
            ".",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("mapping file not found")
    );
    assert_eq!(value["fix"], "forgeplan plugins list");
    assert!(!output.stderr.is_empty());
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "ingest",
        3,
        1,
        &output,
        2,
        b"Error: mapping file not found: missing.yml\nFix: forgeplan plugins list\n",
        "missing mapping leaves workspace uncreated",
    );
}

#[test]
fn playbook_list_retains_legacy_report_shape() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["playbook", "list", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = document(&output);
    assert!(value["playbooks"].is_array());
    assert!(value.get("_next_action").is_some());
    let versioned = run(tmp.path(), &["playbook", "list", "--json-version=2"]);
    assert!(
        versioned.status.success(),
        "{}",
        String::from_utf8_lossy(&versioned.stderr)
    );
    assert_eq!(document(&versioned)["result"], value);
    json_contract_capture::record(
        "playbook list",
        0,
        1,
        &output,
        0,
        b"",
        "discovered playbooks match across versions",
    );
    json_contract_capture::record(
        "playbook list",
        0,
        2,
        &versioned,
        0,
        b"",
        "discovered playbooks match across versions",
    );
}

#[test]
fn reconcile_ids_invalid_recovery_options_fail_before_workspace_writes() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["reconcile-ids", "--rollback", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("--rollback needs --recover")
    );
    assert!(!output.stderr.is_empty());
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "reconcile-ids",
        1,
        1,
        &output,
        2,
        b"Error: --rollback needs --recover <transaction-id>\n",
        "invalid recovery options leave workspace uncreated",
    );
}

#[test]
fn reconcile_repair_modes_return_json_when_workspace_is_missing() {
    let tmp = Fixture::new();
    let before = snapshot(tmp.temp.path());
    for args in [
        &["reconcile-ids", "--plan-out", "plan.json", "--json"][..],
        &["reconcile-ids", "--apply-plan", "plan.json", "--json"][..],
        &["reconcile-ids", "--recover", "missing", "--json"][..],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2));
        let value = document(&output);
        assert_eq!(value["ok"], false);
        assert!(!value["error"].as_str().unwrap().is_empty());
        assert!(!output.stderr.is_empty());
        assert_eq!(snapshot(tmp.temp.path()), before);
    }
}

#[test]
fn migrate_secrets_failed_apply_keeps_legacy_json_and_backup() {
    let tmp = Fixture::new();
    let ws = tmp.path().join(".forgeplan");
    init(tmp.path());
    let path = ws.join("secrets.env");
    let original = b"# fixture secret file\n";
    fs::write(&path, original).unwrap();
    let output = fixture_command(tmp.path())
        .args(["migrate-secrets", "--apply", "--json"])
        .env("OPENAI_API_KEY", "fixture'not-a-real-secret")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert!(value["error"].as_str().unwrap().contains("single quote"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture'not-a-real-secret"));
    assert_eq!(output.stderr, b"Error: migration apply failed: key OPENAI_API_KEY contains a single quote; refusing to write to avoid shell quoting ambiguity\nFix: check write permissions on .forgeplan/, retry.\n");
    assert_eq!(fs::read(path).unwrap(), original);
    let backups: Vec<_> = fs::read_dir(&ws)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("secrets.env.bak-")
        })
        .collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read(&backups[0]).unwrap(), original);
    json_contract_capture::record("migrate-secrets", 2, 1, &output, 1, b"Error: migration apply failed: key OPENAI_API_KEY contains a single quote; refusing to write to avoid shell quoting ambiguity\nFix: check write permissions on .forgeplan/, retry.\n", "original and backup both retain their bytes");
}

#[test]
fn missing_playbook_refusal_is_json_with_diagnostic() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &["playbook", "show", "__missing_playbook__", "--json"],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["passed"], false);
    assert_eq!(value["target"], "__missing_playbook__");
    assert!(!output.stderr.is_empty());
    let versioned = run(
        tmp.path(),
        &[
            "playbook",
            "show",
            "__missing_playbook__",
            "--json-version=2",
        ],
    );
    assert_eq!(versioned.status.code(), Some(2));
    let failure = document(&versioned);
    assert_eq!(failure["error"]["code"], "playbook_target_not_found");
    assert_eq!(failure["error"]["details"], value);
    assert!(!versioned.stderr.is_empty());
}

#[test]
fn migrate_secrets_v2_failure_reports_confirmed_backup_without_secret() {
    let tmp = Fixture::new();
    let ws = tmp.path().join(".forgeplan");
    init(tmp.path());
    let path = ws.join("secrets.env");
    let original = b"# fixture secret file\n";
    fs::write(&path, original).unwrap();
    let output = fixture_command(tmp.path())
        .args(["migrate-secrets", "--apply", "--json-version=2"])
        .env("OPENAI_API_KEY", "fixture'not-a-real-secret")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["error"]["code"], "secrets_apply_failed");
    let details = &value["error"]["details"];
    assert_eq!(details["stage"], "validate_value");
    assert_eq!(details["backup_state"], "committed");
    assert_eq!(details["destination_state"], "not_modified");
    assert_eq!(details["temp_state"], "not_created");
    assert!(details["temp_path"].is_null());
    let backup = std::path::PathBuf::from(details["backup_path"].as_str().unwrap());
    assert!(backup.starts_with(ws.canonicalize().unwrap()));
    assert_eq!(fs::read(backup).unwrap(), original);
    assert_eq!(fs::read(path).unwrap(), original);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture'not-a-real-secret"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture'not-a-real-secret"));
    assert_eq!(output.stderr, b"Error: migration apply failed: key OPENAI_API_KEY contains a single quote; refusing to write to avoid shell quoting ambiguity\nFix: check write permissions on .forgeplan/, retry.\n");
    json_contract_capture::record("migrate-secrets", 2, 2, &output, 1, b"Error: migration apply failed: key OPENAI_API_KEY contains a single quote; refusing to write to avoid shell quoting ambiguity\nFix: check write permissions on .forgeplan/, retry.\n", "original and committed backup retain their bytes");
}

#[test]
fn spool_creation_failure_emits_only_a_prepublication_error() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    let before = snapshot(&workspace);
    let missing_temp = tmp.path().join("missing-temp-directory");
    let output = fixture_command(tmp.path())
        .args(["activity", "--json-version=2"])
        .env("TMPDIR", &missing_temp)
        .env("TEMP", &missing_temp)
        .env("TMP", &missing_temp)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "internal");
    assert_eq!(value["error"]["message"], "machine response unavailable");
    assert_eq!(value["error"]["details"], serde_json::json!({}));
    assert_eq!(value["meta"]["v"], 2);
    assert_eq!(output.stderr, b"Error: internal: command failed\n");
    assert_eq!(snapshot(&workspace), before);
}

#[test]
fn playbook_v2_refuses_unconfirmed_execution_before_workspace_changes() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &["playbook", "run", "example", "--json-version=2"],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["error"]["code"], "playbook_confirmation_required");
    assert_eq!(
        value["error"]["details"]["error"],
        "playbook run requires --yes confirmation"
    );
    assert!(!tmp.path().join(".forgeplan").exists());
}

#[test]
fn restore_and_undo_report_missing_receipts_as_typed_refusals() {
    let tmp = Fixture::new();
    init(tmp.path());
    for command in ["restore", "undo-last"] {
        for version in [1u8, 2] {
            let flag = if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            };
            let args: &[&str] = if command == "restore" {
                &["restore", "PRD-999", flag]
            } else {
                &["undo-last", flag]
            };
            let output = run(tmp.path(), args);
            assert_eq!(output.status.code(), Some(1), "{command} v{version}");
            let value = document(&output);
            let expected_error: &str = if command == "restore" {
                "No non-consumed receipt found for PRD-999"
            } else {
                "No non-consumed destructive op in the last 24 hour(s)"
            };
            let expected_next: &str = if command == "restore" {
                "forgeplan activity --tool forgeplan_delete,forgeplan_supersede,forgeplan_deprecate --since-hours 720"
            } else {
                "forgeplan undo-last --within-hours 720"
            };
            assert_eq!(value["ok"], false, "{command} v{version}");
            if version == 1 {
                assert_eq!(
                    value,
                    serde_json::json!({
                        "ok": false,
                        "error": expected_error,
                        "_next_action": expected_next
                    }),
                    "{command} v{version}"
                );
            } else {
                assert_eq!(
                    value["error"]["code"], "receipt_not_found",
                    "{command} v{version}"
                );
                assert_eq!(
                    value["error"]["details"]["_next_action"], expected_next,
                    "{command} v{version}"
                );
            }
            assert!(!output.stderr.is_empty());
            let stderr: &[u8] = if command == "restore" {
                b"Error: No non-consumed receipt found for PRD-999\n"
            } else {
                b"Error: No non-consumed destructive op in the last 24 hour(s)\n"
            };
            assert_eq!(output.stderr.as_slice(), stderr, "{command} v{version}");
            json_contract_capture::record(
                command,
                0,
                version,
                &output,
                1,
                stderr,
                "no non-consumed receipt exists",
            );
        }
    }
}

#[test]
fn malformed_secrets_never_appear_in_v2_error_payload() {
    let tmp = Fixture::new();
    let ws = tmp.path().join(".forgeplan");
    init(tmp.path());
    fs::write(ws.join("secrets.env"), b"fixture-secret-without-equals\n").unwrap();
    let before = snapshot(&ws);
    let output = run(tmp.path(), &["migrate-secrets", "--json-version=2"]);
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["error"]["code"], "secrets_load_failed");
    assert_eq!(value["error"]["details"], serde_json::json!({}));
    assert_eq!(
        output.stderr,
        b"Error: failed to read .forgeplan/secrets.env\nFix: inspect the file manually, or remove malformed lines.\n"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture-secret-without-equals"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture-secret-without-equals"));
    assert_eq!(snapshot(&ws), before);
}

#[test]
fn machine_playbook_returns_skill_handoff_and_does_not_run_dependent_step() {
    let tmp = Fixture::new();
    init(tmp.path());
    fs::write(
        tmp.path().join("skills.yaml"),
        "\
schema_version: '1.0'
name: handoff-example
title: Handoff example
steps:
  - id: request-skill
    delegate_to:
      type: skill
      name: skill-one
      pack: sample-pack
    input: {task: sentinel-private-value}
    produces_at: reports/result.md
  - id: dependent
    delegate_to:
      type: skill
      name: skill-two
    requires: [request-skill]
",
    )
    .unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let refused = run(tmp.path(), &["playbook", "run", "skills.yaml", flag]);
        assert_eq!(refused.status.code(), Some(2));
        let body = document(&refused);
        if version == 2 {
            assert_eq!(body["error"]["code"], "playbook_confirmation_required");
        } else {
            assert_eq!(body["error"], "playbook run requires --yes confirmation");
        }
        assert!(
            !tmp.path()
                .join(".forgeplan/journal/playbook-runs.jsonl")
                .exists()
        );
        json_contract_capture::record(
            "playbook run",
            0,
            version,
            &refused,
            2,
            b"Error: playbook run requires --yes confirmation\n",
            "confirmation refusal created no journal",
        );

        let bad_step = run(
            tmp.path(),
            &[
                "playbook",
                "run",
                "skills.yaml",
                "--yes",
                "--step",
                "0",
                flag,
            ],
        );
        assert_eq!(bad_step.status.code(), Some(2));
        let body = document(&bad_step);
        if version == 2 {
            assert_eq!(body["error"]["code"], "playbook_invalid_step");
        } else {
            assert!(
                body["error"]
                    .as_str()
                    .unwrap()
                    .contains("--step out of range")
            );
        }
        assert!(
            !tmp.path()
                .join(".forgeplan/journal/playbook-runs.jsonl")
                .exists()
        );
        json_contract_capture::record(
            "playbook run",
            1,
            version,
            &bad_step,
            2,
            b"Error: --step out of range: requested 0, playbook has 2 step(s) (1..=2)\n",
            "invalid step created no journal",
        );
        let missing = run(
            tmp.path(),
            &["playbook", "run", "missing-playbook-0391", "--yes", flag],
        );
        assert_eq!(missing.status.code(), Some(2));
        let body = document(&missing);
        if version == 2 {
            assert_eq!(body["error"]["code"], "playbook_target_not_found");
        } else {
            assert_eq!(body["passed"], false);
        }
        assert!(
            !tmp.path()
                .join(".forgeplan/journal/playbook-runs.jsonl")
                .exists()
        );
        json_contract_capture::record("playbook run", 4, version, &missing, 2, b"Error: no playbook named `missing-playbook-0391` and no file at that path\nFix: forgeplan playbook list\n", "missing target created no journal");
    }
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let dry = run(
            tmp.path(),
            &[
                "playbook",
                "run",
                "skills.yaml",
                "--dry-run",
                "--step",
                "2",
                flag,
            ],
        );
        assert_eq!(dry.status.code(), Some(0));
        let body = document(&dry);
        let payload = if version == 2 { &body["result"] } else { &body };
        assert_eq!(payload["dry_run"], true);
        assert_eq!(payload["steps"].as_array().unwrap().len(), 1);
        assert_eq!(payload["steps"][0]["index"], 2);
        assert_eq!(payload["steps"][0]["id"], "dependent");
        assert!(
            !tmp.path()
                .join(".forgeplan/journal/playbook-runs.jsonl")
                .exists()
        );
        assert!(!tmp.path().join("reports/result.md").exists());
        json_contract_capture::record(
            "playbook run",
            2,
            version,
            &dry,
            0,
            b"",
            "dry run selected the original second step without creating a journal or output",
        );
    }
    let output = run(
        tmp.path(),
        &[
            "playbook",
            "run",
            "skills.yaml",
            "--yes",
            "--json-version=2",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["ok"], true);
    let report = &value["result"]["report"];
    assert_eq!(report["success"], 0);
    assert_eq!(report["failed"], 0);
    assert_eq!(report["handoffs"], 1);
    assert_eq!(report["skipped"], 1);
    assert_eq!(report["per_step"][0]["status"], "handoff");
    assert_eq!(report["per_step"][0]["skill_request"]["name"], "skill-one");
    assert_eq!(
        report["per_step"][0]["skill_request"]["pack"],
        "sample-pack"
    );
    assert!(
        report["per_step"][0]["skill_request"]["input_yaml"]
            .as_str()
            .unwrap()
            .contains("sentinel-private-value")
    );
    assert!(
        report["per_step"][0]["skill_request"]
            .get("input_withheld")
            .is_none()
    );
    assert_eq!(
        report["per_step"][0]["skill_request"]["produces_at"],
        "reports/result.md"
    );
    assert!(!tmp.path().join("reports/result.md").exists());
    assert_eq!(report["per_step"][1]["status"], "skipped");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("[skill-invoke]"));
    assert!(
        tmp.path()
            .join(".forgeplan/journal/playbook-runs.jsonl")
            .is_file()
    );
    json_contract_capture::record(
        "playbook run",
        3,
        2,
        &output,
        1,
        b"",
        "handoff journal persisted and dependent output was not created",
    );
    let legacy = run(
        tmp.path(),
        &["playbook", "run", "skills.yaml", "--yes", "--json"],
    );
    assert_eq!(legacy.status.code(), Some(1));
    let legacy_value = document(&legacy);
    assert_eq!(legacy_value["report"]["handoffs"], 1);
    assert_eq!(legacy_value["report"]["per_step"][1]["status"], "skipped");
    assert!(!tmp.path().join("reports/result.md").exists());
    json_contract_capture::record(
        "playbook run",
        3,
        1,
        &legacy,
        1,
        b"",
        "handoff journal persisted and dependent output was not created",
    );
}

#[test]
fn human_playbook_preserves_existing_skill_harness_trace() {
    let tmp = Fixture::new();
    init(tmp.path());
    fs::write(
        tmp.path().join("skill.yaml"),
        "\
schema_version: '1.0'
name: human-skill
title: Human skill
steps:
  - id: request
    delegate_to: { type: skill, name: skill-one, pack: sample-pack }
",
    )
    .unwrap();
    let output = run(tmp.path(), &["playbook", "run", "skill.yaml", "--yes"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("[skill-invoke] /sample-pack/skill-one")
    );
}

#[cfg(unix)]
#[test]
fn ci_assign_id_v2_distinguishes_preflight_refusal_from_partial_apply() {
    use std::os::unix::fs::symlink;
    for symlink_source in [true, false] {
        let tmp = Fixture::new();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .env("HOME", fixture_home(root))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_CONFIG_GLOBAL")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_AUTHOR_DATE")
                .env_remove("GIT_COMMITTER_DATE")
                .env("XDG_CONFIG_HOME", fixture_home(root).join(".config"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init"]);
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ]);
        init(root);
        let dir = root.join(".forgeplan/prds");
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("prd-a.md");
        fs::write(&first, "---\nid: PRD-001\nkind: prd\ntitle: First\nslug: prd-a\npredicted_number: 1\nassigned_number: null\nstatus: draft\n---\n\nfirst\n").unwrap();
        let second_body = "---\nid: PRD-002\nkind: prd\ntitle: Second\nslug: prd-z\npredicted_number: 2\nassigned_number: null\nstatus: draft\n---\n\nsecond\n";
        let protected = if symlink_source {
            let target = root.join("symlink-target.md");
            fs::write(&target, second_body).unwrap();
            symlink(&target, dir.join("prd-z.md")).unwrap();
            target
        } else {
            fs::write(dir.join("prd-z.md"), second_body).unwrap();
            let target = dir.join("PRD-002-z.md");
            fs::write(&target, "---\nid: PRD-900\nkind: prd\ntitle: Rename blocker\nstatus: draft\n---\n\nexisting target\n").unwrap();
            target
        };
        let protected_before = fs::read(&protected).unwrap();
        let before = snapshot(&dir);
        let output = run(
            root,
            &["ci-assign-id", "--base", "HEAD", "--json-version=2"],
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "symlink_source={symlink_source}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value = document(&output);
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "internal");
        assert_eq!(fs::read(&protected).unwrap(), protected_before);
        if symlink_source {
            assert_eq!(
                snapshot(&dir),
                before,
                "preflight refusal must not assign or rename any artifact"
            );
            assert!(
                fs::symlink_metadata(dir.join("prd-z.md"))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        } else {
            let details = &value["error"]["details"];
            assert_eq!(details["stage"], "apply_plan", "response={value}");
            assert_eq!(details["current_slug"], "prd-z");
            assert_eq!(details["frontmatter_state"], "committed");
            assert_eq!(details["rename_state"], "not_attempted");
            let completed = details["completed"].as_array().unwrap();
            assert_eq!(completed.len(), 1);
            assert_eq!(completed[0]["slug"], "prd-a");
            assert!(!first.exists());
            assert!(
                fs::read_to_string(dir.join("PRD-001-a.md"))
                    .unwrap()
                    .contains("assigned_number: 1")
            );
            assert!(
                fs::read_to_string(dir.join("prd-z.md"))
                    .unwrap()
                    .contains("assigned_number: 2")
            );
        }
    }
}

fn fixture_prd(root: &Path) -> std::path::PathBuf {
    fs::read_dir(root.join(".forgeplan/prds"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .expect("new must create a PRD in the fixture workspace")
}

#[test]
fn restore_and_undo_v1_refuse_occupied_restore_target() {
    for command in ["restore", "undo-last"] {
        let tmp = Fixture::new();
        let root = tmp.path();
        init(root);
        assert!(
            run(root, &["new", "prd", "Restore collision"])
                .status
                .success()
        );
        let artifact = fixture_prd(root);
        let mut replacement = fs::read(&artifact).unwrap();
        assert!(run(root, &["delete", "PRD-001", "--yes"]).status.success());
        assert!(!artifact.exists());
        replacement.extend_from_slice(b"\nReplacement content.\n");
        fs::write(&artifact, &replacement).unwrap();
        let receipt = fs::read_dir(root.join(".forgeplan/trash"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("receipt-")
            })
            .unwrap();
        let receipt_before = fs::read(&receipt).unwrap();
        let args: &[&str] = if command == "restore" {
            &["restore", "PRD-001", "--json"]
        } else {
            &["undo-last", "--json"]
        };
        let output = run(root, args);
        assert_eq!(output.status.code(), Some(1));
        let value = document(&output);
        assert_eq!(value["ok"], false);
        assert_eq!(
            value["error"],
            "Artifact 'PRD-001' already exists — cannot restore over it."
        );
        assert_eq!(fs::read(&artifact).unwrap(), replacement);
        assert_eq!(fs::read(&receipt).unwrap(), receipt_before);
        json_contract_capture::record(
            command,
            2,
            1,
            &output,
            1,
            "Error: Artifact 'PRD-001' already exists — cannot restore over it.\n".as_bytes(),
            "occupied target and unconsumed receipt retain their bytes",
        );
    }
}

#[test]
fn restore_and_undo_publish_success_and_consume_receipt() {
    for command in ["restore", "undo-last"] {
        for version in [1u8, 2] {
            let tmp = Fixture::new();
            let root = tmp.path();
            init(root);
            let created = run(root, &["new", "prd", "Committed restoration"]);
            assert!(
                created.status.success(),
                "new: {}",
                String::from_utf8_lossy(&created.stderr)
            );
            let artifact = fixture_prd(root);
            let artifact_bytes = fs::read(&artifact).unwrap();
            let deleted = run(root, &["delete", "PRD-001", "--yes"]);
            assert!(
                deleted.status.success(),
                "delete: {}",
                String::from_utf8_lossy(&deleted.stderr)
            );
            assert!(!artifact.exists(), "{command} v{version} after delete");
            let receipt_path = fs::read_dir(root.join(".forgeplan/trash"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("receipt-")
                })
                .expect("delete must create a receipt");
            let receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
            let expected_id = receipt["snapshot"]["id"].as_str().unwrap().to_owned();
            let trash = root.join(".forgeplan/trash");
            let markers = |dir: &std::path::Path| {
                fs::read_dir(dir)
                    .unwrap()
                    .filter(|entry| {
                        entry
                            .as_ref()
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("consumed-")
                    })
                    .count()
            };
            assert_eq!(markers(&trash), 0, "{command} v{version} before restore");
            let unconsumed = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(forgeplan_core::undo::read_receipt(&receipt_path))
                .unwrap();
            assert!(
                !unconsumed.consumed,
                "{command} v{version}: receipt must be unconsumed before the run"
            );
            let flag = if version == 1 {
                "--json"
            } else {
                "--json-version=2"
            };
            let args: &[&str] = if command == "restore" {
                &["restore", "PRD-001", flag]
            } else {
                &["undo-last", flag]
            };
            let migrated = forgeplan_core::constellation::facade::workspace_is_migrated(
                &root.join(".forgeplan"),
            );
            let output = run(root, args);
            assert!(
                output.status.success(),
                "{command} v{version}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let value = document(&output);
            let payload = if version == 1 {
                &value
            } else {
                &value["result"]
            };
            assert_eq!(value["ok"], true, "{command} v{version}");
            assert_eq!(payload["restored"], expected_id, "{command} v{version}");
            assert_eq!(payload["op_reversed"], "delete", "{command} v{version}");
            if command == "undo-last" {
                assert_eq!(payload["receipt_id"], receipt["receipt_id"]);
            }
            assert_eq!(fs::read(&artifact).unwrap(), artifact_bytes);
            assert_eq!(markers(&trash), 1, "{command} v{version} after restore");
            let consumed_receipt = tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(forgeplan_core::undo::read_receipt(&receipt_path))
                .unwrap();
            assert!(
                consumed_receipt.consumed,
                "{command} v{version}: successful restore must consume the receipt"
            );
            assert_eq!(consumed_receipt.receipt_id, receipt["receipt_id"]);
            assert_eq!(consumed_receipt.snapshot.id, expected_id);
            let repeated = run(root, args);
            assert_eq!(
                repeated.status.code(),
                Some(1),
                "{command} v{version}: {}",
                String::from_utf8_lossy(&repeated.stderr)
            );
            let repeated_value = document(&repeated);
            let expected_error: &str = if command == "restore" {
                "No non-consumed receipt found for PRD-001"
            } else {
                "No non-consumed destructive op in the last 24 hour(s)"
            };
            let expected_next: &str = if command == "restore" {
                "forgeplan activity --tool forgeplan_delete,forgeplan_supersede,forgeplan_deprecate --since-hours 720"
            } else {
                "forgeplan undo-last --within-hours 720"
            };
            if version == 1 {
                assert_eq!(
                    repeated_value,
                    serde_json::json!({
                        "ok": false,
                        "error": expected_error,
                        "_next_action": expected_next
                    }),
                    "{command} v{version}"
                );
            } else {
                assert_eq!(
                    repeated_value["error"]["code"], "receipt_not_found",
                    "{command} v{version}"
                );
                assert_eq!(
                    repeated_value["error"]["details"]["_next_action"], expected_next,
                    "{command} v{version}"
                );
            }
            let success_stderr: &[u8] = if migrated {
                b"note: derived index reconciliation follows the canonical mutation\n"
            } else {
                b""
            };
            assert_eq!(
                output.stderr.as_slice(),
                success_stderr,
                "{command} v{version}"
            );
            json_contract_capture::record(
                command,
                1,
                version,
                &output,
                0,
                success_stderr,
                "restored artifact exists and receipt is consumed",
            );
            let stderr: &[u8] = if command == "restore" {
                b"Error: No non-consumed receipt found for PRD-001\n"
            } else {
                b"Error: No non-consumed destructive op in the last 24 hour(s)\n"
            };
            assert_eq!(repeated.stderr.as_slice(), stderr, "{command} v{version}");
            assert_eq!(fs::read(&artifact).unwrap(), artifact_bytes);
            assert_eq!(markers(&trash), 1, "{command} v{version} after retry");
            json_contract_capture::record(
                command,
                0,
                version,
                &repeated,
                1,
                stderr,
                "restored artifact exists and receipt is consumed",
            );
        }
    }
}

#[test]
fn decay_reports_expired_linked_evidence_with_real_degradation() {
    let tmp = Fixture::new();
    init(tmp.path());
    let artifact = tmp.path().join(".forgeplan/prds/PRD-001-decay-fixture.md");
    fs::write(
        &artifact,
        "---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Decay fixture\n\
         slug: prd-decay-fixture\ndepth: standard\n\
         links:\n  - target: EVID-001\n    relation: informs\n---\n\n\
         ## Summary\n\nOne decision whose only evidence has expired.\n",
    )
    .unwrap();
    let pack = tmp
        .path()
        .join(".forgeplan/evidence/EVID-001-expired-run.md");
    fs::write(
        &pack,
        "---\nid: EVID-001\nkind: evidence\nstatus: active\ntitle: Expired run\n\
         depth: standard\nvalid_until: 2000-01-01\n---\n\n\
         verdict: supports\ncongruence_level: 3\nevidence_type: measurement\n",
    )
    .unwrap();
    let artifact_bytes = fs::read(&artifact).unwrap();
    let pack_bytes = fs::read(&pack).unwrap();

    let v1 = run(tmp.path(), &["decay", "--json"]);
    let v2 = run(tmp.path(), &["decay", "--json-version=2"]);
    assert!(
        v1.status.success(),
        "decay v1: {}",
        String::from_utf8_lossy(&v1.stderr)
    );
    assert!(
        v2.status.success(),
        "decay v2: {}",
        String::from_utf8_lossy(&v2.stderr)
    );
    assert!(
        v1.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&v1.stderr)
    );
    assert!(
        v2.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&v2.stderr)
    );

    let value = document(&v1);
    assert_eq!(value["total_affected"], 1);
    let entries = value["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry["artifact_id"], "PRD-001");
    assert_eq!(entry["artifact_title"], "Decay fixture");
    let current = entry["current_r_eff"].as_f64().unwrap();
    let fresh = entry["fresh_r_eff"].as_f64().unwrap();
    let drop = entry["r_eff_drop"].as_f64().unwrap();
    assert_eq!(current, 0.1, "expired pack scores 0.1, not absent");
    assert_eq!(
        fresh, 1.0,
        "fresh R_eff is the unexpired CL3 supports score"
    );
    assert!(
        fresh > current,
        "expired evidence must degrade R_eff: fresh {fresh} vs current {current}"
    );
    assert!(
        (drop - (fresh - current)).abs() < 1e-9,
        "drop is fresh minus current"
    );
    let expired = entry["expired_evidence"].as_array().unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0]["id"], "EVID-001");
    assert_eq!(expired[0]["valid_until"], "2000-01-01");
    assert!(expired[0]["days_expired"].as_i64().unwrap() > 0);
    assert!(expired[0]["score"].as_f64().unwrap() > 0.0);
    let next_action = value["_next_action"].as_str().unwrap();
    assert!(
        next_action.contains("1 artifact(s) with decayed evidence"),
        "{next_action}"
    );
    assert!(next_action.contains("Worst: `PRD-001`"), "{next_action}");
    assert_eq!(document(&v2)["result"], value);
    assert_eq!(fs::read(&artifact).unwrap(), artifact_bytes);
    assert_eq!(fs::read(&pack).unwrap(), pack_bytes);

    let state = "linked expired evidence pack and canonical artifact retain their bytes";
    json_contract_capture::record("decay", 1, 1, &v1, 0, b"", state);
    json_contract_capture::record("decay", 1, 2, &v2, 0, b"", state);
}

#[test]
fn reconcile_plan_legacy_report_and_plan_file_remain_distinct_json_documents() {
    let tmp = Fixture::new();
    init(tmp.path());
    let workspace = tmp.path().join(".forgeplan");
    let before = snapshot(&workspace);
    let output = run(
        tmp.path(),
        &["reconcile-ids", "--plan-out", "repair-plan.json", "--json"],
    );
    assert!(
        matches!(output.status.code(), Some(0 | 1)),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = document(&output);
    assert_eq!(report["mode"], "plan");
    assert_eq!(report["plan_path"], "repair-plan.json");
    assert!(report.get("result").is_none());
    let plan: Value =
        serde_json::from_slice(&fs::read(tmp.path().join("repair-plan.json")).unwrap()).unwrap();
    assert_eq!(plan["version"], 1);
    assert_eq!(plan["digest"], report["digest"]);
    assert!(plan.get("result").is_none());
    assert_eq!(report["unresolved"], 0);
    assert_eq!(report["sidecar_conflicts"], serde_json::json!([]));
    assert!(plan.get("sidecar_conflicts").is_none());
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    assert_eq!(snapshot(&workspace), before);
    json_contract_capture::record(
        "reconcile-ids",
        2,
        1,
        &output,
        0,
        b"",
        "published plan digest matches the report",
    );
}

#[test]
fn coverage_legacy_report_remains_a_single_unwrapped_document() {
    let tmp = Fixture::new();
    init(tmp.path());
    fs::create_dir(tmp.path().join("src")).unwrap();
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let output = run(tmp.path(), &["coverage", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = document(&output);
    assert!(value["total_modules"].as_u64().unwrap() >= 1);
    assert!(
        value["modules"]
            .as_array()
            .unwrap()
            .iter()
            .any(|module| module["path"] == "src")
    );
    assert!(value["_next_action"].is_string());
    assert!(value.get("result").is_none());
    let output_v2 = run(tmp.path(), &["coverage", "--json-version=2"]);
    assert!(
        output_v2.status.success(),
        "{}",
        String::from_utf8_lossy(&output_v2.stderr)
    );
    let value_v2 = document(&output_v2);
    assert_eq!(value_v2["ok"], true);
    assert_eq!(value_v2["result"], value);
    assert_eq!(
        fs::read(tmp.path().join("src/main.rs")).unwrap(),
        b"fn main() {}\n"
    );
    json_contract_capture::record(
        "coverage",
        0,
        1,
        &output,
        0,
        b"",
        "source module is unchanged",
    );
    json_contract_capture::record(
        "coverage",
        0,
        2,
        &output_v2,
        0,
        b"",
        "source module is unchanged",
    );
}

#[test]
fn coverage_uses_current_canonical_decision_instead_of_stale_index() {
    let tmp = Fixture::new();
    let root = tmp.path();
    init(root);
    let output = run(root, &["new", "adr", "Fresh canonical decision"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    let path = fs::read_dir(root.join(".forgeplan/adrs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .expect("new adr must create canonical markdown");
    let original = fs::read_to_string(&path).unwrap();
    let (frontmatter, _) = original
        .split_once("\n---\n")
        .expect("canonical frontmatter");
    assert!(frontmatter.contains("status: draft"));
    let frontmatter = frontmatter.replacen("status: draft", "status: active", 1);
    fs::write(
        &path,
        format!(
            "{frontmatter}\n---\n\n# Fresh canonical decision\n\n## Affected Files\n\n- src/**\n"
        ),
    )
    .unwrap();
    let output = run(root, &["coverage", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = document(&output);
    let module = value["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|module| module["path"] == "src")
        .expect("source module");
    assert_eq!(module["decisions"].as_array().unwrap().len(), 1);
    assert_eq!(value["covered_modules"], 1);
    let output_v2 = run(root, &["coverage", "--json-version=2"]);
    assert!(
        output_v2.status.success(),
        "{}",
        String::from_utf8_lossy(&output_v2.stderr)
    );
    assert_eq!(document(&output_v2)["result"], value);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("status: active")
    );
    json_contract_capture::record(
        "coverage",
        0,
        2,
        &output_v2,
        0,
        b"",
        "current canonical decision covers the source module",
    );
}

#[test]
fn coverage_reports_invalid_captured_configuration_as_one_error() {
    let tmp = Fixture::new();
    let root = tmp.path();
    init(root);
    let config = root.join(".forgeplan/config.yaml");
    fs::write(&config, b"invalid: [\n").unwrap();
    let before = fs::read(&config).unwrap();
    let output = run(root, &["coverage", "--json"]);
    assert!(!output.status.success());
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert!(value["error"].is_string());
    assert_eq!(fs::read(&config).unwrap(), before);
    let output_v2 = run(root, &["coverage", "--json-version=2"]);
    assert!(!output_v2.status.success());
    let value_v2 = document(&output_v2);
    assert_eq!(value_v2["ok"], false);
    assert_eq!(value_v2["error"]["code"], "internal");
    assert_eq!(value_v2["error"]["details"], serde_json::json!({}));
    assert_eq!(value_v2["meta"]["v"], 2);
    assert_eq!(fs::read(config).unwrap(), before);
}

#[test]
fn reason_without_llm_emits_one_legacy_error_before_any_save() {
    let tmp = Fixture::new();
    let root = tmp.path();
    init(root);
    let created = run(root, &["new", "prd", "Reason fixture"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let before_notes = snapshot(&root.join(".forgeplan/notes"));
    let output = run(root, &["reason", "PRD-001", "--save", "--json"]);
    assert!(!output.status.success());
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("LLM not configured")
    );
    assert_eq!(snapshot(&root.join(".forgeplan/notes")), before_notes);
    let versioned = run(root, &["reason", "PRD-001", "--save", "--json-version=2"]);
    assert!(!versioned.status.success());
    let value = document(&versioned);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "llm_not_configured");
    assert_eq!(snapshot(&root.join(".forgeplan/notes")), before_notes);
}

#[test]
fn session_status_v2_wraps_the_unchanged_v1_result() {
    let tmp = Fixture::new();
    let legacy = run(tmp.path(), &["session", "--json"]);
    let versioned = run(tmp.path(), &["session", "--json-version=2"]);
    assert!(legacy.status.success());
    assert!(versioned.status.success());
    let v1 = document(&legacy);
    let v2 = document(&versioned);
    assert_eq!(v2["ok"], true);
    assert_eq!(v2["meta"]["v"], 2);
    assert_eq!(v2["result"], v1);
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "session",
        0,
        1,
        &legacy,
        0,
        b"",
        "missing workspace remains uncreated",
    );
    json_contract_capture::record(
        "session",
        0,
        2,
        &versioned,
        0,
        b"",
        "missing workspace remains uncreated",
    );
}

#[test]
fn invalid_arguments_v2_do_not_echo_supplied_values() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &["session", "--json-version=2", "--secret-input-do-not-echo"],
    );
    assert!(!output.status.success());
    let value = document(&output);
    assert_eq!(value["error"]["code"], "invalid_arguments");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-input-do-not-echo"));
}

#[test]
fn ingest_missing_input_v2_does_not_expose_path() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &[
            "ingest",
            "--mapping",
            "secret-path-do-not-echo",
            "--source",
            ".",
            "--json-version=2",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["error"]["code"], "ingest_missing_input");
    assert_eq!(
        value["error"]["details"],
        serde_json::json!({
            "error": "mapping file not found",
            "fix": "forgeplan plugins list",
            "_next_action": null,
        }),
    );
    assert_eq!(output.stderr, b"Error: ingest input or processing failed\n");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-path-do-not-echo"));
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "ingest",
        3,
        2,
        &output,
        2,
        b"Error: ingest input or processing failed\n",
        "missing input leaves workspace uncreated",
    );
}

#[test]
fn reconcile_invalid_mode_v2_refuses_before_opening_workspace() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &["reconcile-ids", "--rollback", "--json-version=2"],
    );
    assert_eq!(output.status.code(), Some(2));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "invalid_reconcile_options");
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "reconcile-ids",
        1,
        2,
        &output,
        2,
        b"Error: identity reconciliation failed\n",
        "invalid recovery options leave workspace uncreated",
    );
}

#[test]
fn reconcile_v2_workspace_failure_redacts_stderr_and_preserves_v1() {
    let tmp = Fixture::new();
    let v2 = run(
        tmp.path(),
        &[
            "reconcile-ids",
            "--workspace",
            "SECRET_REPAIR_PATH",
            "--json-version=2",
        ],
    );
    assert_eq!(v2.status.code(), Some(2));
    assert_eq!(document(&v2)["error"]["code"], "reconcile_workspace_failed");
    assert!(!String::from_utf8_lossy(&v2.stdout).contains("SECRET_REPAIR_PATH"));
    assert!(!String::from_utf8_lossy(&v2.stderr).contains("SECRET_REPAIR_PATH"));
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "reconcile-ids",
        13,
        2,
        &v2,
        2,
        b"Error: identity reconciliation failed\n",
        "missing workspace remains uncreated and path is redacted",
    );
    let v1 = run(
        tmp.path(),
        &[
            "reconcile-ids",
            "--workspace",
            "SECRET_REPAIR_PATH",
            "--json",
        ],
    );
    assert!(
        document(&v1)["error"]
            .as_str()
            .unwrap()
            .contains("SECRET_REPAIR_PATH")
    );
}

#[test]
fn score_all_empty_v2_preserves_the_legacy_report() {
    let tmp = Fixture::new();
    init(tmp.path());
    let prds = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&prds);
    let legacy = run(tmp.path(), &["score", "--all", "--json"]);
    let versioned = run(tmp.path(), &["score", "--all", "--json-version=2"]);
    assert!(
        legacy.status.success(),
        "{}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    assert!(
        versioned.status.success(),
        "{}",
        String::from_utf8_lossy(&versioned.stderr)
    );
    let value = document(&versioned);
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"], document(&legacy));
    assert_eq!(value["result"]["results"], serde_json::json!([]));
    assert_eq!(value["result"]["errors"], serde_json::json!([]));
    assert_eq!(snapshot(&prds), before);
    assert!(legacy.stderr.is_empty());
    assert!(versioned.stderr.is_empty());
    json_contract_capture::record(
        "score",
        0,
        1,
        &legacy,
        0,
        b"",
        "workspace contains no decisions",
    );
    json_contract_capture::record(
        "score",
        0,
        2,
        &versioned,
        0,
        b"",
        "workspace contains no decisions",
    );
}

#[test]
fn migrated_read_commands_and_nested_fpf_rules_use_v2_envelopes() {
    let tmp = Fixture::new();
    init(tmp.path());
    for (legacy_args, v2_args) in [
        (&["list", "--json"][..], &["list", "--json-version=2"][..]),
        (
            &["fpf", "rules", "--json"][..],
            &["fpf", "rules", "--json-version=2"][..],
        ),
    ] {
        let legacy = run(tmp.path(), legacy_args);
        let versioned = run(tmp.path(), v2_args);
        assert!(
            legacy.status.success(),
            "{}",
            String::from_utf8_lossy(&legacy.stderr)
        );
        assert!(
            versioned.status.success(),
            "{}",
            String::from_utf8_lossy(&versioned.stderr)
        );
        let value = document(&versioned);
        assert_eq!(value["ok"], true);
        assert_eq!(value["meta"]["v"], 2);
        assert_eq!(value["result"], document(&legacy));
        if legacy_args[0] == "fpf" {
            json_contract_capture::record(
                "fpf rules",
                0,
                1,
                &legacy,
                0,
                b"",
                "v2 preserves the active rules report",
            );
            json_contract_capture::record(
                "fpf rules",
                0,
                2,
                &versioned,
                0,
                b"",
                "v2 preserves the active rules report",
            );
        }
    }
}

#[test]
fn search_and_anomalies_emit_v2_results_and_sanitized_failures() {
    let tmp = Fixture::new();
    init(tmp.path());
    let v1 = run(tmp.path(), &["search", "absent", "--keyword", "--json"]);
    let v2 = run(
        tmp.path(),
        &["search", "absent", "--keyword", "--json-version=2"],
    );
    assert!(v1.status.success());
    assert!(v2.status.success());
    assert_eq!(document(&v2)["result"], document(&v1));
    assert_eq!(document(&v1)["results"], serde_json::json!([]));
    json_contract_capture::record(
        "search",
        0,
        1,
        &v1,
        0,
        b"",
        "workspace has no matching records",
    );
    json_contract_capture::record(
        "search",
        0,
        2,
        &v2,
        0,
        b"",
        "workspace has no matching records",
    );
    let legacy_anomalies = run(tmp.path(), &["anomalies", "--json"]);
    let versioned_anomalies = run(tmp.path(), &["anomalies", "--json-version=2"]);
    assert!(legacy_anomalies.status.success());
    assert!(versioned_anomalies.status.success());
    assert_eq!(
        document(&versioned_anomalies)["result"],
        document(&legacy_anomalies)
    );
    assert!(
        tmp.path()
            .join(".forgeplan/anomalies-journal.jsonl")
            .is_file()
    );
    json_contract_capture::record(
        "anomalies",
        0,
        1,
        &legacy_anomalies,
        0,
        b"",
        "anomaly report is a completed result",
    );
    json_contract_capture::record(
        "anomalies",
        0,
        2,
        &versioned_anomalies,
        0,
        b"",
        "anomaly report is a completed result",
    );
    for args in [
        &["search", "absent", "--keyword", "--json-version=2"][..],
        &["search", "absent", "--json-version=2"][..],
        &["anomalies", "--json-version=2"][..],
    ] {
        let output = run(tmp.path(), args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value = document(&output);
        assert_eq!(value["ok"], true);
        assert_eq!(value["meta"]["v"], 2);
        assert!(value["result"].is_object());
        if args[0] == "search" && args.len() == 3 {
            assert_eq!(value["result"]["results"], serde_json::json!([]));
            json_contract_capture::record(
                "search",
                5,
                2,
                &output,
                0,
                b"",
                "empty smart search has no matches",
            );
        }
    }
    let output = run(
        tmp.path(),
        &[
            "anomalies",
            "--since",
            "secret-not-a-date",
            "--json-version=2",
        ],
    );
    assert!(!output.status.success());
    let failure = document(&output);
    assert_eq!(failure["ok"], false);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("secret-not-a-date"));
}

#[test]
fn get_and_dispatch_v2_preserve_reports_and_classify_missing_selector() {
    let tmp = Fixture::new();
    init(tmp.path());
    let created = run(tmp.path(), &["new", "prd", "JSON fixture"]);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let sources = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&sources);
    let legacy_output = run(tmp.path(), &["get", "PRD-001", "--json"]);
    let versioned = run(tmp.path(), &["get", "PRD-001", "--json-version=2"]);
    assert!(legacy_output.status.success());
    assert!(versioned.status.success());
    let mut value = document(&versioned);
    assert_eq!(value["ok"], true);
    assert_eq!(value["result"]["index"], "canonical");
    assert!(value["result"]["generation_id"].is_null());
    assert_eq!(value["result"]["persisted"], false);
    let legacy = document(&legacy_output);
    let object = value["result"].as_object_mut().unwrap();
    for key in [
        "index",
        "generation_id",
        "snapshot_id",
        "source_set_digest",
        "persisted",
    ] {
        assert!(
            legacy.get(key).is_none(),
            "v1 must omit {key} for an unpersisted selection"
        );
        assert!(object.remove(key).is_some(), "v2 must expose {key}");
    }
    assert_eq!(value["result"], legacy);
    assert_eq!(snapshot(&sources), before);
    json_contract_capture::record(
        "get",
        0,
        1,
        &legacy_output,
        0,
        b"",
        "canonical source is unchanged",
    );
    json_contract_capture::record(
        "get",
        1,
        2,
        &versioned,
        0,
        b"",
        "canonical source is unchanged",
    );

    let dispatch = run(
        tmp.path(),
        &["dispatch", "--agents", "2", "--json-version=2"],
    );
    assert!(
        dispatch.status.success(),
        "{}",
        String::from_utf8_lossy(&dispatch.stderr)
    );
    let plan = document(&dispatch);
    assert_eq!(plan["ok"], true);
    assert_eq!(plan["result"]["agent_count"], 2);
    assert!(plan["result"]["buckets"].is_array());
    let dispatch_v1 = run(tmp.path(), &["dispatch", "--agents", "2", "--json"]);
    assert_eq!(dispatch_v1.status.code(), Some(0));
    assert_eq!(document(&dispatch_v1)["agent_count"], 2);
    assert_eq!(snapshot(&sources), before);
    json_contract_capture::record(
        "dispatch",
        0,
        1,
        &dispatch_v1,
        0,
        b"",
        "canonical source is unchanged",
    );
    json_contract_capture::record(
        "dispatch",
        0,
        2,
        &dispatch,
        0,
        b"",
        "canonical source is unchanged",
    );

    let missing = run(tmp.path(), &["get", "PRD-404", "--json-version=2"]);
    assert_eq!(missing.status.code(), Some(3));
    let failure = document(&missing);
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["error"]["code"], "not_found");
    assert_eq!(failure["error"]["details"]["input"], "PRD-404");
    assert_eq!(
        failure["error"]["details"]["candidates"],
        serde_json::json!([])
    );
    assert_eq!(snapshot(&sources), before);
    json_contract_capture::record(
        "get",
        3,
        2,
        &missing,
        3,
        b"",
        "missing selector did not alter canonical source",
    );
}

#[test]
fn get_v2_ambiguous_selector_reports_all_canonical_candidates() {
    let tmp = Fixture::new();
    init(tmp.path());
    let prds = tmp.path().join(".forgeplan/prds");
    for (slug, title) in [("prd-alpha", "Alpha"), ("prd-beta", "Beta")] {
        fs::write(
            prds.join(format!("{slug}.md")),
            format!("---\nid: PRD-017\nslug: {slug}\nkind: prd\ntitle: {title}\nstatus: draft\ndepth: standard\n---\n\nBody.\n"),
        ).unwrap();
    }
    let output = run(tmp.path(), &["get", "PRD-017", "--json-version=2"]);
    assert_eq!(output.status.code(), Some(5));
    let error = document(&output);
    assert_eq!(error["error"]["code"], "ambiguous");
    assert_eq!(error["error"]["details"]["input"], "PRD-017");
    let candidates = error["error"]["details"]["candidates"].as_array().unwrap();
    let keys: std::collections::BTreeSet<_> = candidates
        .iter()
        .map(|candidate| candidate["canonical_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["prd-alpha", "prd-beta"].into_iter().collect());
    assert!(candidates.iter().all(|candidate| {
        candidate["relative_path"]
            .as_str()
            .is_some_and(|path| !Path::new(path).is_absolute())
    }));
}

#[test]
fn get_managed_generation_keeps_v1_metadata_and_matches_v2() {
    let tmp = Fixture::new();
    init(tmp.path());
    for args in [&["new", "prd", "Managed JSON fixture"][..], &["index"][..]] {
        let output = run(tmp.path(), args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let sources = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&sources);
    let v1 = run(tmp.path(), &["get", "PRD-001", "--json"]);
    let v2 = run(tmp.path(), &["get", "PRD-001", "--json-version=2"]);
    assert!(
        v1.status.success(),
        "{}",
        String::from_utf8_lossy(&v1.stderr)
    );
    assert!(
        v2.status.success(),
        "{}",
        String::from_utf8_lossy(&v2.stderr)
    );
    let legacy = document(&v1);
    assert_eq!(legacy["index"], "constellation");
    assert!(legacy["generation_id"].as_str().is_some());
    assert_eq!(legacy["persisted"], true);
    assert_eq!(document(&v2)["result"], legacy);
    assert_eq!(snapshot(&sources), before);
    json_contract_capture::record(
        "get",
        2,
        1,
        &v1,
        0,
        b"",
        "published generation answers without changing source",
    );
    json_contract_capture::record(
        "get",
        2,
        2,
        &v2,
        0,
        b"",
        "published generation answers without changing source",
    );
}

#[test]
fn explicit_semantic_setup_without_workspace_creates_no_authority() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["setup", "--semantic"]);
    assert!(!output.status.success());
    assert!(!tmp.path().join(".forgeplan").exists());
    assert!(
        !fixture_home(tmp.path())
            .join(".forgeplan-semantic")
            .exists()
    );
}

#[test]
fn parser_contract_semantic_setup_rejects_conflicting_flags() {
    let tmp = Fixture::new();
    let plain = run(
        tmp.path(),
        &["setup", "--skip-model", "--skip-alias", "--skip-hooks"],
    );
    assert!(plain.status.success(), "{plain:?}");
    assert!(String::from_utf8_lossy(&plain.stdout).contains("Skipping the model download"));

    for flag in ["--skip-model", "--skip-alias", "--skip-hooks"] {
        let output = run(tmp.path(), &["setup", "--semantic", flag]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{flag}: {stderr}");
        assert!(
            stderr.contains("cannot be used with") && stderr.contains(flag),
            "{stderr}"
        );
    }
    assert!(!tmp.path().join(".forgeplan").exists());
    assert!(
        !fixture_home(tmp.path())
            .join(".forgeplan-semantic")
            .exists()
    );
}

#[test]
fn parser_contract_vector_repair_requires_its_own_index_mode() {
    let tmp = Fixture::new();
    let workspace = forgeplan_core::workspace::init_workspace(tmp.path(), "parser-contract")
        .expect("create a Markdown workspace without a legacy store");
    fs::create_dir(workspace.join("lance")).unwrap();
    let current = workspace.join("lance/CURRENT.json");
    assert!(!current.exists());
    let repair = run(
        tmp.path(),
        &["index", "--repair-vectors", "--deadline-secs", "12"],
    );
    let stderr = String::from_utf8_lossy(&repair.stderr);
    assert_eq!(repair.status.code(), Some(1), "{stderr}");
    let expected = if cfg!(windows) {
        "durable handle-relative Windows namespace operations are unavailable"
    } else {
        "vector repair requires an existing published generation"
    };
    assert!(stderr.contains(expected), "{stderr}");

    for (mode, value) in [
        ("--list", None),
        ("--generations", None),
        ("--gc", Some("1")),
        ("--embed-profile", Some("profile")),
    ] {
        let mut args = vec!["index", "--repair-vectors", mode];
        args.extend(value);
        let output = run(tmp.path(), &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{mode}: {stderr}");
        assert!(
            stderr.contains("cannot be used with") && stderr.contains(mode),
            "{stderr}"
        );
    }
    assert!(
        !current.exists(),
        "repair refusal must not publish an index"
    );
}

#[cfg(windows)]
#[test]
fn parser_contract_windows_init_refuses_legacy_before_leaving_workspace_state() {
    let tmp = Fixture::new();
    let output = run(tmp.path(), &["init", "-y"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("legacy identity initialization is unavailable on Windows"),
        "{stderr}"
    );
    assert!(!tmp.path().join(".forgeplan").exists());
    assert!(!tmp.path().join(".gitignore").exists());
}

#[test]
fn constellation_v2_preserves_federated_reports_and_measures_pack_envelope() {
    let tmp = Fixture::new();
    init(tmp.path());
    for args in [
        &["new", "prd", "Federation JSON fixture"][..],
        &["constellation", "create", "fixture"][..],
        &["constellation", "add", ".forgeplan"][..],
    ] {
        let output = run(tmp.path(), args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let sources = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&sources);
    for args in [
        &["constellation", "get", "PRD-001"][..],
        &["constellation", "search", "Federation"][..],
        &["constellation", "graph"][..],
        &["constellation", "impact", "PRD-001"][..],
    ] {
        let mut legacy_args = args.to_vec();
        legacy_args.push("--json");
        let mut v2_args = args.to_vec();
        v2_args.push("--json-version=2");
        let legacy = run(tmp.path(), &legacy_args);
        let v2 = run(tmp.path(), &v2_args);
        assert!(
            legacy.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&legacy.stderr)
        );
        assert!(
            v2.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&v2.stderr)
        );
        let legacy_value = document(&legacy);
        let value_v2 = document(&v2);
        assert_eq!(value_v2["ok"], true);
        assert_eq!(value_v2["meta"]["v"], 2);
        assert_eq!(value_v2["result"], legacy_value, "{args:?}");
        if args[1] == "get" {
            assert_eq!(legacy_value["result"], "found");
            assert_eq!(legacy_value["source"]["path"], ".");
            assert_eq!(legacy_value["source"]["channel"], "markdown");
            assert!(
                legacy_value["source"]["source_id"]
                    .as_str()
                    .unwrap()
                    .starts_with("src:")
            );
            assert!(
                !legacy_value["source"]["version_key"]
                    .as_str()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                legacy_value["sources"],
                serde_json::json!([legacy_value["source"]])
            );
            assert_eq!(legacy_value["failures"], serde_json::json!([]));
            assert_eq!(legacy_value["partial"], false);
            assert!(legacy_value.get("relative_path").is_none());
        }
        assert_eq!(snapshot(&sources), before);
        let command = format!("constellation {}", args[1]);
        json_contract_capture::record(
            &command,
            0,
            1,
            &legacy,
            0,
            b"",
            "registered source remains unchanged",
        );
        json_contract_capture::record(
            &command,
            0,
            2,
            &v2,
            0,
            b"",
            "registered source remains unchanged",
        );
    }
    let pack = run(
        tmp.path(),
        &["constellation", "pack", "Federation", "--json-version=2"],
    );
    assert!(
        pack.status.success(),
        "{}",
        String::from_utf8_lossy(&pack.stderr)
    );
    let value = document(&pack);
    assert_eq!(value["ok"], true);
    assert_eq!(value["meta"]["v"], 2);
    let receipt = &value["result"]["receipt"];
    assert_eq!(receipt["used_tokens"], pack.stdout.len().div_ceil(4));
    assert_eq!(
        receipt["units"],
        value["result"]["units"].as_array().unwrap().len()
    );
    assert_eq!(receipt["measured_bytes"], pack.stdout.len());
    assert!(pack.stdout.len() as u64 <= receipt["byte_cap"].as_u64().unwrap());
    assert!(receipt["used_tokens"].as_u64().unwrap() <= receipt["budget_tokens"].as_u64().unwrap());
    assert_eq!(pack.stdout.last(), Some(&b'\n'));
    assert!(tmp.path().join(".forgeplan/prds").is_dir());
    json_contract_capture::record(
        "constellation pack",
        0,
        2,
        &pack,
        0,
        b"",
        "canonical source remains present",
    );
}

#[test]
fn constellation_v2_failures_are_typed_and_do_not_echo_sensitive_inputs() {
    let tmp = Fixture::new();
    init(tmp.path());
    for args in [
        &["new", "prd", "Federation JSON fixture"][..],
        &["constellation", "create", "fixture"][..],
        &["constellation", "add", ".forgeplan"][..],
    ] {
        let output = run(tmp.path(), args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let invalid = run(
        tmp.path(),
        &[
            "constellation",
            "pack",
            "Federation",
            "--budget",
            "0",
            "--json-version=2",
        ],
    );
    assert!(!invalid.status.success());
    assert_eq!(document(&invalid)["error"]["code"], "invalid_pack_options");
    let cursor = run(
        tmp.path(),
        &[
            "constellation",
            "pack",
            "Federation",
            "--cursor",
            "secret-cursor",
            "--json-version=2",
        ],
    );
    assert!(!cursor.status.success());
    assert_eq!(document(&cursor)["error"]["code"], "invalid_cursor");
    assert!(!String::from_utf8_lossy(&cursor.stdout).contains("secret-cursor"));
    let stale_cursor = format!("1.{}", "0".repeat(64));
    let stale = run(
        tmp.path(),
        &[
            "constellation",
            "pack",
            "Federation",
            "--cursor",
            &stale_cursor,
            "--json-version=2",
        ],
    );
    assert!(!stale.status.success());
    assert_eq!(document(&stale)["error"]["code"], "invalid_cursor");
    assert!(!String::from_utf8_lossy(&stale.stdout).contains(&stale_cursor));
    let unmatched = run(
        tmp.path(),
        &[
            "constellation",
            "get",
            "PRD-001@secret-qualifier",
            "--json-version=2",
        ],
    );
    assert!(!unmatched.status.success());
    assert_eq!(document(&unmatched)["error"]["code"], "internal");
    assert!(!String::from_utf8_lossy(&unmatched.stdout).contains("secret-qualifier"));
}

#[test]
fn constellation_impact_v2_ambiguity_is_one_structured_failure() {
    let tmp = Fixture::new();
    init(tmp.path());
    for (slug, title) in [("prd-alpha", "Alpha"), ("prd-beta", "Beta")] {
        fs::write(
            tmp.path().join(format!(".forgeplan/prds/{slug}.md")),
            format!("---\nid: PRD-017\nslug: {slug}\nkind: prd\ntitle: {title}\nstatus: draft\ndepth: standard\n---\n\nBody.\n"),
        ).unwrap();
    }
    for args in [
        &["constellation", "create", "fixture"][..],
        &["constellation", "add", ".forgeplan"][..],
    ] {
        let output = run(tmp.path(), args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let output = run(
        tmp.path(),
        &["constellation", "impact", "PRD-017", "--json-version=2"],
    );
    assert_eq!(output.status.code(), Some(5));
    let value = document(&output);
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"]["code"], "ambiguous");
    assert_eq!(value["error"]["details"]["input"], "PRD-017");
    let candidates = value["error"]["details"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|candidate| {
        candidate["relative_path"]
            .as_str()
            .is_some_and(|path| !Path::new(path).is_absolute())
    }));
    assert!(!String::from_utf8_lossy(&output.stdout).contains(tmp.path().to_str().unwrap()));
}

#[test]
fn ingest_v2_rule_errors_are_safe_in_dry_run_and_partial_report() {
    let tmp = Fixture::new();
    init(tmp.path());
    fs::create_dir_all(tmp.path().join("sources")).unwrap();
    fs::write(
        tmp.path().join("sources/SECRET_PATH.md"),
        "---\nname: Example\n---\n\n# Example\n\nBody.\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("mapping.yaml"),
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
    for dry_run in [true, false] {
        let mut args = vec!["ingest", "--mapping", "mapping.yaml", "--source", "sources"];
        if dry_run {
            args.push("--dry-run");
        }
        let mut v1_args = args.clone();
        v1_args.push("--json");
        let mut v2_args = args;
        v2_args.push("--json-version=2");
        let v1 = run(tmp.path(), &v1_args);
        let v2 = run(tmp.path(), &v2_args);
        assert_eq!(v1.status.code(), v2.status.code());
        let legacy = document(&v1);
        let versioned = document(&v2);
        let errors = versioned["result"]["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0],
            serde_json::json!({"code":"rule_failed","error_index":0})
        );
        assert_eq!(legacy["errors"][0]["rule_id"], "SECRET_RULE");
        assert!(
            legacy["errors"][0]["source_path"]
                .as_str()
                .unwrap()
                .contains("SECRET_PATH")
        );
        assert!(legacy["errors"][0]["message"].is_string());
        for secret in ["SECRET_RULE", "SECRET_PATH", "SECRET_VARIABLE"] {
            assert!(!String::from_utf8_lossy(&v2.stdout).contains(secret));
            assert!(!String::from_utf8_lossy(&v2.stderr).contains(secret));
        }
    }
}

#[test]
fn ingest_v2_partial_rule_failure_reports_only_committed_state() {
    let tmp = Fixture::new();
    init(tmp.path());
    let target = run(tmp.path(), &["new", "note", "Link target"]);
    assert!(
        target.status.success(),
        "{}",
        String::from_utf8_lossy(&target.stderr)
    );
    let target_list = run(tmp.path(), &["list", "--json"]);
    assert!(target_list.status.success());
    let target_key = document(&target_list)
        .as_array()
        .unwrap()
        .iter()
        .find(|artifact| artifact["title"] == "Link target")
        .unwrap()["canonical_key"]
        .as_str()
        .unwrap()
        .to_owned();
    fs::create_dir_all(tmp.path().join("sources")).unwrap();
    for (name, body) in [
        (
            "GOOD_SECRET_PATH.md",
            "---\nname: good\n---\n\nGood body.\n",
        ),
        ("BAD_SECRET_PATH.md", "---\nname: bad\n---\n\nBad body.\n"),
    ] {
        fs::write(tmp.path().join("sources").join(name), body).unwrap();
    }
    fs::write(
        tmp.path().join("mapping.yaml"),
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
  - id: GOOD_SECRET_RULE
    when:
      file_glob: "**/sources/GOOD_SECRET_PATH.md"
    target: { kind: note }
    fields:
      title: "Committed finding"
    sources_section:
      include: true
    links:
      - target_artifact_id: NOTE-001
        relation: based_on
      - target_artifact_id: "UNCOMMITTED_SECRET_TARGET@"
        relation: informs
  - id: BAD_SECRET_RULE
    when:
      file_glob: "**/sources/BAD_SECRET_PATH.md"
    target: { kind: note }
    fields:
      title: "{{ SECRET_VARIABLE }}"
    sources_section:
      include: true
"#,
    )
    .unwrap();

    let output = run(
        tmp.path(),
        &[
            "ingest",
            "--mapping",
            "mapping.yaml",
            "--source",
            "sources",
            "--json-version=2",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stderr.is_empty(),
        "V2 failure details belong only in the safe JSON report"
    );
    let value = document(&output);
    assert_eq!(value["ok"], true);
    let report = &value["result"];
    assert_eq!(report["draft_count"], 1);
    assert_eq!(report["committed_count"], 1);
    assert_eq!(report["rule_error_count"], 1);
    let id = report["committed_ids"][0].as_str().unwrap();
    assert_eq!(report["drafts"], serde_json::json!([{"id": id}]));
    assert_eq!(report["written"][0]["id"], id);
    assert!(report["written"][0].get("rule_id").is_none());
    assert!(report["written"][0].get("source_path").is_none());
    assert_eq!(
        report["errors"],
        serde_json::json!([{"code":"rule_failed","error_index":0}])
    );
    let target_path = tmp
        .path()
        .join(".forgeplan")
        .join("notes")
        .join(format!("{target_key}.md"));
    assert!(
        target_path.is_file(),
        "target note is in the actual workspace"
    );
    let fetched = run(tmp.path(), &["get", id, "--json-version=2"]);
    assert!(
        fetched.status.success(),
        "{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let fetched_value = document(&fetched);
    let source_key = fetched_value["result"]["canonical_key"].as_str().unwrap();
    let committed_path = tmp
        .path()
        .join(".forgeplan")
        .join("notes")
        .join(format!("{source_key}.md"));
    assert!(
        committed_path.is_file(),
        "committed note is in the actual workspace"
    );
    let notes: Vec<_> = fs::read_dir(tmp.path().join(".forgeplan").join("notes"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != ".gitkeep")
        .collect();
    assert_eq!(notes.len(), 2, "target and committed note remain published");
    assert!(notes.contains(&format!("{source_key}.md")));
    assert!(notes.contains(&format!("{target_key}.md")));
    let outbound = fetched_value["result"]["links"]["outbound"]
        .as_array()
        .unwrap();
    assert_eq!(outbound.len(), 1, "the successful first link is committed");
    assert_eq!(outbound[0]["target_key"], target_key);
    assert_eq!(outbound[0]["relation"], "based_on");
    assert_eq!(
        report["completed_links"],
        serde_json::json!([{"source": source_key, "input_withheld": true}])
    );
    assert_eq!(
        report["failed_operation"],
        serde_json::json!({"stage":"link_write","state":"unknown","input_withheld":true})
    );
    assert_eq!(
        report["write_errors"],
        serde_json::json!(["ingest write or reconciliation failed"])
    );
    for secret in [
        "GOOD_SECRET_RULE",
        "BAD_SECRET_RULE",
        "GOOD_SECRET_PATH",
        "BAD_SECRET_PATH",
        "SECRET_VARIABLE",
        "Good body.",
        "Bad body.",
        "UNCOMMITTED_SECRET_TARGET",
        "UNCOMMITTED_SECRET_TARGET@",
        "based_on",
    ] {
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains(secret),
            "{secret}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(secret),
            "{secret}"
        );
    }
    json_contract_capture::record(
        "ingest",
        2,
        2,
        &output,
        1,
        b"",
        "one draft and one link committed before the failed link",
    );
}

#[test]
fn ingest_v2_dry_run_rule_failure_withholds_uncommitted_draft_details() {
    fn workspace_image(
        root: &std::path::Path,
    ) -> std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>> {
        fn visit(
            root: &std::path::Path,
            dir: &std::path::Path,
            image: &mut std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
        ) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(root).unwrap().to_owned();
                if path.is_dir() {
                    image.insert(relative, None);
                    visit(root, &path, image);
                } else {
                    image.insert(relative, Some(fs::read(path).unwrap()));
                }
            }
        }
        let mut image = std::collections::BTreeMap::new();
        visit(root, root, &mut image);
        image
    }
    let tmp = Fixture::new();
    init(tmp.path());
    fs::create_dir_all(tmp.path().join("sources")).unwrap();
    fs::write(
        tmp.path().join("sources/GOOD_SECRET_PATH.md"),
        "---\nname: good\n---\n\nGood body.\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("sources/BAD_SECRET_PATH.md"),
        "---\nname: bad\n---\n\nBad body.\n",
    )
    .unwrap();
    fs::write(
        tmp.path().join("mapping.yaml"),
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
  - id: GOOD_SECRET_RULE
    when:
      file_glob: "**/sources/GOOD_SECRET_PATH.md"
    target: { kind: note }
    fields:
      title: "Good candidate"
    sources_section:
      include: true
    links:
      - target_artifact_id: UNCOMMITTED_SECRET_TARGET
        relation: based_on
  - id: BAD_SECRET_RULE
    when:
      file_glob: "**/sources/BAD_SECRET_PATH.md"
    target: { kind: note }
    fields:
      title: "{{ SECRET_VARIABLE }}"
    sources_section:
      include: true
"#,
    )
    .unwrap();

    let before = workspace_image(tmp.path());
    let args = [
        "ingest",
        "--mapping",
        "mapping.yaml",
        "--source",
        "sources",
        "--dry-run",
    ];
    let mut v1_args = args.to_vec();
    v1_args.push("--json");
    let mut v2_args = args.to_vec();
    v2_args.push("--json-version=2");
    let v1 = run(tmp.path(), &v1_args);
    let output = run(tmp.path(), &v2_args);
    assert!(
        v1.status.success(),
        "{}",
        String::from_utf8_lossy(&v1.stderr)
    );
    assert_eq!(output.status.code(), v1.status.code());
    assert_eq!(output.status.code(), Some(0));
    let value = document(&output);
    assert_eq!(value["ok"], true);
    let report = &value["result"];
    assert_eq!(report["draft_count"], 1);
    assert_eq!(report["committed_count"], 0);
    assert_eq!(report["committed_ids"], serde_json::json!([]));
    assert_eq!(report["drafts"], serde_json::json!([]));
    assert_eq!(
        report["errors"],
        serde_json::json!([{"code":"rule_failed","error_index":0}])
    );
    assert_eq!(report["rule_error_count"], 1);
    assert_eq!(
        workspace_image(tmp.path()),
        before,
        "V1 and V2 dry-run preserve the entire initialized workspace, including .gitkeep"
    );
    for secret in [
        "GOOD_SECRET_RULE",
        "BAD_SECRET_RULE",
        "GOOD_SECRET_PATH",
        "BAD_SECRET_PATH",
        "SECRET_VARIABLE",
        "Good body.",
        "Bad body.",
        "UNCOMMITTED_SECRET_TARGET",
        "based_on",
    ] {
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains(secret),
            "{secret}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains(secret),
            "{secret}"
        );
    }
    json_contract_capture::record(
        "ingest",
        1,
        1,
        &v1,
        0,
        b"",
        "dry run preserves the workspace despite a rule error",
    );
    json_contract_capture::record(
        "ingest",
        1,
        2,
        &output,
        0,
        b"",
        "dry run preserves the workspace despite a rule error",
    );
}

#[test]
fn ingest_invalid_mapping_v2_never_echoes_parser_input_or_paths() {
    let tmp = Fixture::new();
    let mapping = "SECRET_MAPPING.yaml";
    let source = "SECRET_SOURCE.md";
    let mapping_bytes = b"source_kind: SECRET_YAML_VALUE\n";
    let source_bytes = b"Source file is not reached with an invalid mapping.\n";
    fs::write(tmp.path().join(mapping), mapping_bytes).unwrap();
    fs::write(tmp.path().join(source), source_bytes).unwrap();

    let v2 = run(
        tmp.path(),
        &[
            "ingest",
            "--mapping",
            mapping,
            "--source",
            source,
            "--json-version=2",
        ],
    );
    assert_eq!(v2.status.code(), Some(2));
    assert_eq!(
        document(&v2),
        serde_json::json!({
            "ok": false,
            "error": {
                "code": "ingest_mapping_invalid",
                "message": "ingest input or processing failed",
                "details": {
                    "error": "invalid mapping YAML",
                    "fix": "edit mapping to match SPEC-004 schema",
                    "_next_action": null,
                },
            },
            "meta": { "v": 2 },
        }),
    );
    assert_eq!(v2.stderr, b"Error: ingest input or processing failed\n");

    let v1 = run(
        tmp.path(),
        &["ingest", "--mapping", mapping, "--source", source, "--json"],
    );
    assert_eq!(v1.status.code(), Some(2));
    let legacy = document(&v1);
    let error = legacy["error"].as_str().unwrap();
    assert!(error.contains("SECRET_YAML_VALUE"));
    let fix = format!("edit {mapping} to match SPEC-004 schema");
    assert_eq!(legacy["fix"], fix);
    assert_eq!(
        v1.stderr,
        format!("Error: {error}\nFix: {fix}\n").as_bytes()
    );
    assert_eq!(fs::read(tmp.path().join(mapping)).unwrap(), mapping_bytes);
    assert_eq!(fs::read(tmp.path().join(source)).unwrap(), source_bytes);
    assert!(!tmp.path().join(".forgeplan").exists());
}

/// The designated real-model lane supplies a prewarmed, disposable model cache.
/// No test fallback or mock may stand in for this CLI/MCP execution chain.
#[cfg(feature = "semantic-search")]
#[tokio::test]
async fn real_model_cli_and_mcp_queries_settle_after_each_edit() {
    use forgeplan_core::constellation::{
        capture::{CaptureLimits, SourceEntry},
        facade::open_rooted_canonical_read,
        jobs::{DEFAULT_BODY_PREFIX_CHARS, embedding_input_digest},
        lance_tables::open_table_at_version,
        publisher::binding_for,
        storage::{self, IndexProtocolState, PinnedGeneration},
    };
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    fn published(root: &Path) -> (Vec<u8>, PinnedGeneration) {
        let index = root.join(".forgeplan/lance");
        let current = fs::read(index.join("CURRENT.json")).unwrap();
        let descriptor = serde_json::from_slice(&current).unwrap();
        let pinned = storage::pin_generation_read(&index, &descriptor).unwrap();
        (current, pinned)
    }

    fn source_entry<'a>(published: &'a PinnedGeneration, key: &str) -> &'a SourceEntry {
        published
            .manifest()
            .source_entries
            .iter()
            .find(|entry| entry.canonical_key == key)
            .unwrap_or_else(|| panic!("missing published source entry for {key}"))
    }

    fn replace_body(path: &Path, body: &str) {
        let original = fs::read_to_string(path).unwrap();
        assert!(original.starts_with("---\n"));
        let end = original[3..].find("\n---").unwrap() + 7;
        let replacement = format!("{}\n\n{}\n", &original[..end], body);
        assert_ne!(original, replacement);
        fs::write(path, replacement).unwrap();
    }

    async fn assert_ready_publication(root: &Path, published: &PinnedGeneration, keys: [&str; 2]) {
        let workspace = root.join(".forgeplan");
        let index = workspace.join("lance");
        let descriptor = published.descriptor();
        let manifest = published.manifest();
        let profile = descriptor
            .profile_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap();
        assert_eq!(descriptor.source_set_digest, manifest.source_set_digest);
        assert!(manifest.pending_jobs.is_empty());
        let IndexProtocolState::Active(marker) = storage::read_marker(&index).unwrap() else {
            panic!("semantic search must publish on the active managed index");
        };
        assert_eq!(marker.checkout_id, descriptor.checkout_id);
        assert_eq!(marker.index_epoch, descriptor.index_epoch);
        let version = descriptor.effective_artifacts_version(manifest).unwrap();
        let artifacts = open_table_at_version(&index, &marker, "artifacts", version)
            .await
            .unwrap();
        assert_eq!(
            artifacts.count_rows_where("true").await.unwrap(),
            keys.len()
        );
        for key in keys {
            // The manifest records canonical source identity, not vector readiness.
            // Prove the exact binding on the artifacts table that CURRENT pins.
            let entry = source_entry(published, key);
            assert_eq!(entry.checkout_id, descriptor.checkout_id);
            assert_eq!(entry.index_epoch, descriptor.index_epoch);
            let binding = binding_for(entry, profile).unwrap();
            let bytes = fs::read(workspace.join(&entry.relative_path)).unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            let (frontmatter, body) =
                forgeplan_core::artifact::frontmatter::parse_frontmatter(text).unwrap();
            assert_eq!(
                binding.source_digest,
                forgeplan_core::artifact::identity_repair::sha256_hex(&bytes),
                "{key}"
            );
            assert_eq!(
                binding.input_digest,
                embedding_input_digest(
                    frontmatter["title"].as_str().unwrap(),
                    &body,
                    DEFAULT_BODY_PREFIX_CHARS,
                ),
                "{key}"
            );
            let path = entry.relative_path.replace('\'', "''");
            let predicate = format!(
                "{} AND relative_path = '{path}' AND semantic_state = 'ready' AND embedding IS NOT NULL",
                binding.predicate()
            );
            assert_eq!(
                artifacts.count_rows_where(&predicate).await.unwrap(),
                1,
                "generation {} must pin a ready vector for {binding:?}",
                published.generation_id()
            );
        }
    }

    async fn assert_cli_snapshot(
        workspace: &Path,
        published: &PinnedGeneration,
        result: &Value,
        expected_first_key: &str,
    ) {
        let basis = open_rooted_canonical_read(workspace, CaptureLimits::default())
            .await
            .unwrap();
        assert!(basis.is_persisted());
        assert_eq!(basis.descriptor(), Some(published.descriptor()));
        let source_digest = basis.census().source_set_digest();
        assert_eq!(result["snapshot_id"], source_digest);
        assert_eq!(result["source_set_digest"], source_digest);
        assert_eq!(result["results"][0]["canonical_key"], expected_first_key);
    }

    fn assert_swap(previous: &PinnedGeneration, settled: &PinnedGeneration, keys: [&str; 2]) {
        assert_ne!(
            previous.descriptor().source_set_digest,
            settled.descriptor().source_set_digest
        );
        assert_eq!(
            previous.descriptor().profile_id,
            settled.descriptor().profile_id
        );
        for key in keys {
            let old = source_entry(previous, key);
            let new = source_entry(settled, key);
            assert_eq!(old.relative_path, new.relative_path, "{key}");
            assert_ne!(old.source_digest, new.source_digest, "{key}");
            assert_ne!(old.input_digest, new.input_digest, "{key}");
        }
    }

    let cache = std::env::var_os("FORGEPLAN_MODEL_CACHE").expect(
        "real-model lane requires FORGEPLAN_MODEL_CACHE pointing to a prewarmed disposable cache",
    );
    assert!(
        Path::new(&cache).is_dir(),
        "real-model cache must already exist"
    );
    let tmp = Fixture::new();
    init(tmp.path());
    for args in [
        &["new", "note", "First semantic document"][..],
        &["new", "note", "Second semantic document"][..],
        // Select managed storage explicitly; semantic setup preserves a legacy V5 layout.
        &["index"][..],
        &["setup", "--semantic"][..],
        &[
            "update",
            "NOTE-001",
            "--body",
            "A violet observatory studies distant nebulae.",
        ][..],
        &[
            "update",
            "NOTE-002",
            "--body",
            "A marine laboratory examines coral reef ecosystems.",
        ][..],
    ] {
        let output = run(tmp.path(), args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let cli_output = run(
        tmp.path(),
        &[
            "search",
            "violet observatory studies distant nebulae",
            "--semantic",
            "--json-version=2",
        ],
    );
    assert!(
        cli_output.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_output.stderr)
    );
    let cli = document(&cli_output);
    assert_eq!(cli["ok"], true);
    assert_eq!(cli["result"]["semantic_available"], true);
    assert_eq!(cli["result"]["index"], "constellation");
    assert_eq!(cli["result"]["persisted"], true);
    assert_eq!(
        cli["result"]["results"][0]["id"], "NOTE-001",
        "astronomy must rank the astronomy document first: {cli}"
    );
    let initial_hits = cli["result"]["results"].as_array().unwrap();
    let first_key = initial_hits
        .iter()
        .find(|hit| hit["id"] == "NOTE-001")
        .unwrap()["canonical_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let second_key = initial_hits
        .iter()
        .find(|hit| hit["id"] == "NOTE-002")
        .unwrap()["canonical_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let keys = [first_key.as_str(), second_key.as_str()];
    let (initial_current, initial_publication) = published(tmp.path());
    assert_ready_publication(tmp.path(), &initial_publication, keys).await;
    let workspace = tmp.path().join(".forgeplan");
    assert_cli_snapshot(&workspace, &initial_publication, &cli["result"], &first_key).await;
    let first_path = workspace.join(&source_entry(&initial_publication, &first_key).relative_path);
    let second_path =
        workspace.join(&source_entry(&initial_publication, &second_key).relative_path);
    assert_ne!(first_path, second_path);
    json_contract_capture::record(
        "search",
        2,
        2,
        &cli_output,
        0,
        b"",
        "real model ranks the expected source and both ready inputs bind to canonical bytes",
    );
    replace_body(
        &first_path,
        "A marine laboratory examines coral reef ecosystems.",
    );
    replace_body(
        &second_path,
        "A violet observatory studies distant nebulae.",
    );
    assert_eq!(published(tmp.path()).0, initial_current);
    let cli_after = run(
        tmp.path(),
        &[
            "search",
            "violet observatory studies distant nebulae",
            "--semantic",
            "--json-version=2",
        ],
    );
    assert!(
        cli_after.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_after.stderr)
    );
    let cli_after = document(&cli_after);
    assert_eq!(cli_after["result"]["semantic_available"], true);
    assert_eq!(cli_after["result"]["index"], "constellation");
    assert_eq!(cli_after["result"]["persisted"], true);
    assert_eq!(
        cli_after["result"]["results"][0]["id"], "NOTE-002",
        "the astronomy ranking must follow the swapped content: {cli_after}"
    );
    let (_, updated_publication) = published(tmp.path());
    assert_swap(&initial_publication, &updated_publication, keys);
    assert_ready_publication(tmp.path(), &updated_publication, keys).await;
    assert_cli_snapshot(
        &workspace,
        &updated_publication,
        &cli_after["result"],
        &second_key,
    )
    .await;
    let child = fixture_process(tmp.path())
        .arg("serve")
        .env("FORGEPLAN_MODEL_CACHE", &cache)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ChildGuard(child);
    let mut input = child.0.stdin.take().unwrap();
    let output = child.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let send = |input: &mut std::process::ChildStdin, value: Value| {
        serde_json::to_writer(&mut *input, &value).unwrap();
        input.write_all(b"\n").unwrap();
        input.flush().unwrap();
    };
    let receive = |id: u64| -> Value {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .expect("MCP response deadline");
            let line = receiver
                .recv_timeout(remaining)
                .expect("MCP response missing");
            let message: Value = serde_json::from_str(&line).expect("MCP output must be JSON-RPC");
            if message["id"] == id {
                return message;
            }
        }
    };
    send(
        &mut input,
        serde_json::json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"semantic-contract","version":"1"}}
        }),
    );
    assert!(receive(1).get("result").is_some());
    send(
        &mut input,
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
    let assert_marine_ranking = |input: &mut std::process::ChildStdin,
                                 id: u64,
                                 expected: &str,
                                 key: &str| {
        send(
            input,
            serde_json::json!({
                "jsonrpc":"2.0","id":id,"method":"tools/call",
                "params":{"name":"forgeplan_search","arguments":{"query":"marine laboratory coral reef ecosystems","mode":"semantic"}}
            }),
        );
        let response = receive(id);
        assert!(response.get("error").is_none(), "{response}");
        assert_ne!(response["result"]["isError"], true, "{response}");
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("MCP search JSON text");
        let result: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["coverage"]["semantic"], true);
        assert_eq!(result["coverage"]["lexical"], false);
        assert_eq!(result["coverage"]["graph"], false);
        assert_eq!(
            result["results"][0]["id"], expected,
            "MCP marine ranking must follow the current content: {result}"
        );
        assert_eq!(result["results"][0]["canonical_key"], key);
    };

    // Keep the server and query fixed on both sides of the second external swap.
    assert_marine_ranking(&mut input, 2, "NOTE-001", &first_key);
    let (before_mcp_current, before_mcp_publication) = published(tmp.path());
    replace_body(&first_path, "A violet observatory studies distant nebulae.");
    replace_body(
        &second_path,
        "A marine laboratory examines coral reef ecosystems.",
    );
    assert_eq!(published(tmp.path()).0, before_mcp_current);
    assert_marine_ranking(&mut input, 3, "NOTE-002", &second_key);
    let (_, mcp_publication) = published(tmp.path());
    assert_swap(&before_mcp_publication, &mcp_publication, keys);
    assert_ready_publication(tmp.path(), &mcp_publication, keys).await;
}

#[test]
fn versioned_pack_pages_reject_cross_version_cursors_and_respect_caps() {
    let tmp = Fixture::new();
    init(tmp.path());
    let prds = tmp.path().join(".forgeplan/prds");
    for number in 1..=30 {
        let document = format!(
            "---\nid: PRD-{number:03}\nslug: prd-item-{number}\nkind: prd\nstatus: active\ntitle: Retry item {number}\ndepth: standard\n---\n\n## Retry\n\nRetry entry {number}: {}\n",
            "bounded retries preserve recovery. ".repeat(8),
        );
        fs::write(prds.join(format!("prd-item-{number}.md")), document).unwrap();
    }
    let original_sources = snapshot(&prds);
    assert!(
        run(tmp.path(), &["constellation", "create", "pages"])
            .status
            .success()
    );
    assert!(
        run(tmp.path(), &["constellation", "add", ".forgeplan"])
            .status
            .success()
    );
    let request = |flag: &str, cap: &str, cursor: Option<&str>| {
        let mut args = vec![
            "constellation",
            "pack",
            "retry",
            "--budget",
            "1000",
            "--byte-cap",
            cap,
            flag,
        ];
        if let Some(cursor) = cursor {
            args.extend(["--cursor", cursor]);
        }
        run(tmp.path(), &args)
    };
    let v1 = request("--json", "4000", None);
    let v2 = request("--json-version=2", "4000", None);
    assert_eq!(v1.status.code(), Some(0));
    assert_eq!(v2.status.code(), Some(0));
    let legacy = document(&v1);
    let versioned = document(&v2);
    let legacy_cursor = legacy["next_cursor"]
        .as_str()
        .expect("legacy fixture must produce a real continuation");
    let versioned_cursor = versioned["result"]["next_cursor"]
        .as_str()
        .expect("v2 fixture must produce a real continuation");
    assert!(!legacy["units"].as_array().unwrap().is_empty());
    assert!(!versioned["result"]["units"].as_array().unwrap().is_empty());
    assert_eq!(legacy["receipt"]["measured_bytes"], v1.stdout.len());
    assert_eq!(
        versioned["result"]["receipt"]["measured_bytes"],
        v2.stdout.len()
    );
    assert!(v1.stdout.len() <= 4000 && v2.stdout.len() <= 4000);
    let page = request("--json-version=2", "4000", Some(versioned_cursor));
    assert_eq!(page.status.code(), Some(0));
    let page_value = document(&page);
    assert!(!page_value["result"]["units"].as_array().unwrap().is_empty());
    assert_ne!(
        page_value["result"]["units"][0]["unit_id"],
        versioned["result"]["units"][0]["unit_id"]
    );
    assert_eq!(
        page_value["result"]["receipt"]["measured_bytes"],
        page.stdout.len()
    );
    let wrong_v2 = request("--json-version=2", "4000", Some(legacy_cursor));
    let wrong_v1 = request("--json", "4000", Some(versioned_cursor));
    assert_ne!(wrong_v2.status.code(), Some(0));
    assert_ne!(wrong_v1.status.code(), Some(0));
    assert_eq!(document(&wrong_v2)["error"]["code"], "invalid_cursor");
    assert!(!String::from_utf8_lossy(&wrong_v1.stdout).contains(versioned_cursor));
    assert_eq!(snapshot(&prds), original_sources);
    json_contract_capture::record(
        "constellation pack",
        0,
        1,
        &v1,
        0,
        b"",
        "30 source documents remain intact and real continuation was returned",
    );
    json_contract_capture::record(
        "constellation pack",
        0,
        2,
        &v2,
        0,
        b"",
        "30 source documents remain intact and real continuation advanced",
    );
    for number in 2..=30 {
        fs::remove_file(prds.join(format!("prd-item-{number}.md"))).unwrap();
    }
    let boundary_source = snapshot(&prds);
    let probe = request("--json-version=2", "4000", None);
    assert_eq!(probe.status.code(), Some(0));
    let single = document(&probe);
    assert_eq!(single["result"]["units"].as_array().unwrap().len(), 1);
    assert!(single["result"]["next_cursor"].is_null());
    let required_bytes = probe.stdout.len();
    // Keep the cap's decimal width unchanged while measuring the full envelope and LF.
    assert!(required_bytes > 1000 && required_bytes < 4000);
    for cap in [required_bytes - 1, required_bytes, required_bytes + 1] {
        let value = cap.to_string();
        let output = request("--json-version=2", &value, None);
        let result = document(&output);
        if cap < required_bytes {
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(result["error"]["code"], "insufficient_budget");
            assert!(result.get("result").is_none());
        } else {
            assert_eq!(output.status.code(), Some(0));
            assert_eq!(result["result"]["units"], single["result"]["units"]);
            assert!(result["result"]["next_cursor"].is_null());
            assert_eq!(output.stdout.len(), required_bytes);
            assert_eq!(
                result["result"]["receipt"]["measured_bytes"],
                required_bytes
            );
            assert_eq!(
                result["result"]["receipt"]["used_tokens"],
                required_bytes.div_ceil(4)
            );
            assert_eq!(output.stdout.last(), Some(&b'\n'));
        }
    }
    assert_eq!(snapshot(&prds), boundary_source);
}

#[cfg(not(feature = "semantic-search"))]
#[test]
fn semantic_feature_disabled_is_an_explicit_failure_in_both_versions() {
    let tmp = Fixture::new();
    init(tmp.path());
    let prds = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&prds);
    let v1 = run(tmp.path(), &["search", "fixture", "--semantic", "--json"]);
    let v2 = run(
        tmp.path(),
        &["search", "fixture", "--semantic", "--json-version=2"],
    );
    assert_eq!(v1.status.code(), Some(1));
    assert_eq!(v2.status.code(), Some(1));
    assert!(
        document(&v1)["error"]
            .as_str()
            .unwrap()
            .starts_with("semantic_unavailable:")
    );
    let error = document(&v2);
    assert_eq!(error["error"]["code"], "semantic_unavailable");
    assert_eq!(error["error"]["details"], serde_json::json!({}));
    assert_eq!(snapshot(&prds), before);
    let v1_stderr = b"Error: Semantic search requires a binary built with the `semantic-search` feature.\nFix: cargo install --git https://github.com/ForgePlan/forgeplan --features semantic-search\n";
    json_contract_capture::record(
        "search",
        6,
        1,
        &v1,
        1,
        v1_stderr,
        "canonical sources remain unchanged",
    );
    json_contract_capture::record(
        "search",
        6,
        2,
        &v2,
        1,
        b"",
        "canonical sources remain unchanged",
    );
}

#[cfg(feature = "semantic-search")]
#[test]
#[ignore = "requires a prewarmed disposable model cache and authorized semantic setup"]
fn semantic_empty_corpus_reports_zero_eligible_vectors_without_fallback() {
    let cache = std::env::var_os("FORGEPLAN_MODEL_CACHE").expect("prewarmed model cache required");
    assert!(Path::new(&cache).is_dir());
    let tmp = Fixture::new();
    init(tmp.path());
    assert!(run(tmp.path(), &["setup", "--semantic"]).status.success());
    let prds = tmp.path().join(".forgeplan/prds");
    let before = snapshot(&prds);
    let v1 = run(tmp.path(), &["search", "fixture", "--semantic", "--json"]);
    let v2 = run(
        tmp.path(),
        &["search", "fixture", "--semantic", "--json-version=2"],
    );
    assert_eq!(v1.status.code(), Some(1));
    assert_eq!(v2.status.code(), Some(1));
    assert!(
        document(&v1)["error"]
            .as_str()
            .unwrap()
            .contains("no eligible semantic vectors")
    );
    let error = document(&v2);
    assert_eq!(error["error"]["code"], "semantic_unavailable");
    assert_eq!(
        error["error"]["details"],
        serde_json::json!({"eligible_rows":0,"expected_rows":0})
    );
    assert_eq!(snapshot(&prds), before);
    json_contract_capture::record(
        "search",
        6,
        1,
        &v1,
        1,
        b"Error: no eligible semantic vectors (0 of 0 expected rows)\n",
        "empty canonical corpus remains unchanged",
    );
    json_contract_capture::record(
        "search",
        6,
        2,
        &v2,
        1,
        b"",
        "empty canonical corpus remains unchanged",
    );
}

#[test]
fn search_invalid_since_has_closed_generic_failure_before_workspace_open() {
    let tmp = Fixture::new();
    let output = run(
        tmp.path(),
        &[
            "search",
            "fixture",
            "--since",
            "not-a-date",
            "--json-version=2",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let value = document(&output);
    assert_eq!(value["error"]["code"], "search_failed");
    assert_eq!(value["error"]["details"], serde_json::json!({}));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("not-a-date"));
    assert!(!tmp.path().join(".forgeplan").exists());
    json_contract_capture::record(
        "search",
        6,
        2,
        &output,
        1,
        b"Error: search_failed: command failed\n",
        "invalid date refused before workspace access",
    );
}
