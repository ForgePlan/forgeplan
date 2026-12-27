//! Additional independent captures for catalog branches not covered elsewhere.
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;

fn run(root: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forgeplan"))
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("HF_HUB_OFFLINE", "1")
        .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1")
        .env("NO_COLOR", "1")
        .env_remove("FORGEPLAN_JSON")
        .env_remove("FORGEPLAN_WORKSPACE")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .unwrap()
}

fn init(root: &Path, home: &Path) {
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
    fs::create_dir_all(home).unwrap();
    let output = run(&root, home, &["init", "-y"]);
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

#[test]
fn context_reports_unscored_note_and_scored_evidence_states() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    let fixtures = [
        (
            "notes/NOTE-001-context.md",
            "note-context",
            "NOTE-001",
            "note",
            "draft",
            1,
            "A clear note with no linked evidence.\n",
        ),
        (
            "evidence/EVID-001-context.md",
            "evid-context-draft",
            "EVID-001",
            "evidence",
            "draft",
            2,
            "## Verdict\n\nverdict: supports\ncongruence_level: 3\nevidence_type: measurement\n\n## Summary\n\nA measured observation supports the decision.\n",
        ),
        (
            "evidence/EVID-002-context.md",
            "evid-context-active",
            "EVID-002",
            "evidence",
            "active",
            3,
            "## Verdict\n\nverdict: supports\ncongruence_level: 3\nevidence_type: measurement\n\n## Summary\n\nA measured observation supports the decision.\n",
        ),
    ];
    for (relative, key, id, kind, status, _, body) in &fixtures {
        let text = format!(
            "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: Context fixture\nslug: {key}\ndepth: standard\n---\n\n{body}"
        );
        fs::write(root.join(".forgeplan").join(relative), text).unwrap();
    }
    for (relative, key, id, _, _, branch, _) in &fixtures {
        let path = root.join(".forgeplan").join(relative);
        let original = fs::read(&path).unwrap();
        for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
            let output = run(&root, &home, &["context", key, flag]);
            assert_eq!(
                output.status.code(),
                Some(0),
                "context {key}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.stderr.is_empty());
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if version == 2 {
                &document["result"]
            } else {
                &document
            };
            assert_eq!(result["artifact"]["id"], *id);
            assert_eq!(result["validation"]["must_errors"], 0);
            assert_eq!(result["graph"]["evidence"], serde_json::json!([]));
            let score = result["artifact"]["r_eff"].as_f64().unwrap();
            let action = result["_next_action"].as_str().unwrap();
            match branch {
                1 => {
                    assert_eq!(score, 0.0);
                    assert!(action.starts_with("forgeplan new evidence "));
                }
                2 => {
                    assert!(score > 0.0);
                    assert_eq!(action, format!("forgeplan activate {key}"));
                }
                3 => {
                    assert!(score > 0.0);
                    assert_eq!(action, format!("forgeplan score {key}"));
                }
                _ => unreachable!(),
            }
            assert_eq!(fs::read(&path).unwrap(), original);
            json_contract_capture::record(
                "context",
                *branch,
                version,
                &output,
                0,
                b"",
                "validated selected score, action and unchanged canonical bytes",
            );
        }
    }
}

#[test]
fn fpf_check_missing_workspace_is_an_explicit_failure() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["fpf", "check", "PRD-001", flag]);
        assert_eq!(output.status.code(), Some(1));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["ok"], false);
        let stderr: &[u8] = if version == 2 {
            assert_eq!(document["error"]["code"], "internal");
            b"Error: internal: command failed\n"
        } else {
            assert_eq!(
                document["error"],
                "No .forgeplan/ found. Run `forgeplan init` first."
            );
            b"Error: No .forgeplan/ found. Run `forgeplan init` first.\n"
        };
        assert!(!root.join(".forgeplan").exists());
        assert!(!home.join(".forgeplan").exists());
        json_contract_capture::record(
            "fpf check",
            2,
            version,
            &output,
            1,
            stderr,
            "missing workspace was not created",
        );
    }
}

#[test]
fn fpf_check_reports_a_typed_missing_selector_without_mutating_workspace() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    let config = root.join(".forgeplan/config.yaml");
    let before = fs::read(&config).unwrap();
    let artifacts_before = artifact_tree(&root.join(".forgeplan"));
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(&root, &home, &["fpf", "check", "PRD-999", flag]);
        assert_eq!(output.status.code(), Some(3));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["ok"], false);
        let stderr: &[u8] = if version == 2 {
            assert_eq!(document["error"]["code"], "not_found");
            assert_eq!(document["error"]["details"]["input"], "PRD-999");
            assert_eq!(
                document["error"]["details"]["candidates"],
                serde_json::json!([])
            );
            b""
        } else {
            assert_eq!(
                document["error"],
                "Artifact 'PRD-999' not found\nFix: forgeplan list"
            );
            b"Error: Artifact 'PRD-999' not found\nFix: forgeplan list\n"
        };
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(artifact_tree(&root.join(".forgeplan")), artifacts_before);
        assert_eq!(output.stderr, stderr);
        json_contract_capture::record(
            "fpf check",
            3,
            version,
            &output,
            3,
            stderr,
            "unresolved selector left empty workspace unchanged",
        );
    }
}

fn git_output(root: &Path, home: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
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
        "git fixture query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn fixture_git(root: &Path, home: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_COUNT")
        .status()
        .unwrap();
    assert!(status.success(), "git fixture preparation failed");
}

#[test]
fn federated_get_reports_live_and_pinned_misses_and_ambiguities() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    let mut files = Vec::new();
    let mut roots = Vec::new();
    for (slug, label) in [("prd-alpha", "Alpha"), ("prd-beta", "Beta")] {
        let root = temp.path().join(slug);
        fs::create_dir_all(&root).unwrap();
        init(&root, &home);
        let path = root.join(".forgeplan/prds/PRD-001-shared.md");
        let body = format!(
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: {label}\nslug: {slug}\ndepth: standard\n---\n\n{label} source bytes.\n"
        );
        fs::write(&path, &body).unwrap();
        fixture_git(&root, &home, &["init", "-q"]);
        fixture_git(&root, &home, &["add", "-A"]);
        fixture_git(
            &root,
            &home,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        );
        roots.push(root);
        files.push((path, body));
    }
    assert!(
        run(&roots[0], &home, &["constellation", "create", "fixture"])
            .status
            .success()
    );
    for root in &roots {
        assert!(
            run(
                &roots[0],
                &home,
                &[
                    "constellation",
                    "add",
                    root.join(".forgeplan").to_str().unwrap()
                ]
            )
            .status
            .success()
        );
    }
    let pin = run(&roots[0], &home, &["constellation", "snapshot"]);
    assert!(pin.status.success());
    let snapshot_output = String::from_utf8(pin.stdout).unwrap();
    let snapshot = snapshot_output.split_whitespace().nth(1).unwrap();
    assert!(snapshot.starts_with("snap-"));
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        for (selector, pinned, branch, expected) in [
            ("PRD-001", false, 1, "ambiguous"),
            ("PRD-999", false, 2, "not_found"),
            ("PRD-999", true, 3, "not_found"),
            ("prd-alpha", true, 4, "found"),
            ("PRD-001", true, 5, "ambiguous"),
        ] {
            let mut args = vec!["constellation", "get", selector];
            if pinned {
                args.extend(["--snapshot", snapshot]);
            }
            args.push(flag);
            let output = run(&roots[0], &home, &args);
            assert_eq!(output.status.code(), Some(0));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if version == 2 {
                &document["result"]
            } else {
                &document
            };
            assert_eq!(result["result"], expected);
            if expected == "ambiguous" {
                assert_eq!(result["sources"].as_array().unwrap().len(), 2);
            } else if expected == "found" {
                assert_eq!(result["body"], files[0].1);
                assert_eq!(result["relative_path"], "prds/PRD-001-shared.md");
            } else {
                assert_eq!(result["id"], selector);
            }
            for (path, body) in &files {
                assert_eq!(fs::read_to_string(path).unwrap(), *body);
            }
            json_contract_capture::record(
                "constellation get",
                branch,
                version,
                &output,
                0,
                b"",
                "two independently committed source files remain unchanged",
            );
        }
    }
}

#[test]
fn ci_assignment_reports_success_collision_and_preassigned_invariant() {
    for scenario in ["success", "collision", "invariant"] {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        let dir = root.join(".forgeplan/prds");
        fs::create_dir_all(&root).unwrap();
        init(&root, &home);
        fixture_git(&root, &home, &["init", "-q"]);
        let base = dir.join("PRD-001-existing.md");
        let base_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Existing\nslug: prd-existing\npredicted_number: 1\nassigned_number: 1\ndepth: standard\n---\n\nExisting base artifact.\n";
        fs::write(&base, base_bytes).unwrap();
        fixture_git(
            &root,
            &home,
            &["add", "-f", ".forgeplan/prds/PRD-001-existing.md"],
        );
        fixture_git(
            &root,
            &home,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "base",
            ],
        );
        if scenario == "invariant" {
            fixture_git(
                &root,
                &home,
                &["update-ref", "refs/remotes/origin/dev", "HEAD"],
            );
        }
        let path = dir.join("prd-new-item.md");
        let assigned = if scenario == "invariant" { "7" } else { "null" };
        let text = format!(
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: New item\nslug: prd-new-item\npredicted_number: 2\nassigned_number: {assigned}\ndepth: standard\n---\n\nA new artifact.\n"
        );
        fs::write(&path, &text).unwrap();
        if scenario == "success" {
            fixture_git(
                &root,
                &home,
                &["add", "-f", ".forgeplan/prds/prd-new-item.md"],
            );
            fixture_git(
                &root,
                &home,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-qm",
                    "committed preview candidate",
                ],
            );
        }
        let duplicate = dir.join("prd-other.md");
        if scenario == "collision" {
            fs::write(&duplicate, "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Conflicting key\nslug: prd-new-item\npredicted_number: 3\nassigned_number: null\ndepth: standard\n---\n\nA competing artifact.\n").unwrap();
        }
        let before = fs::read(&path).unwrap();
        let duplicate_before = if duplicate.exists() {
            Some(fs::read(&duplicate).unwrap())
        } else {
            None
        };
        for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
            let output = run(
                &root,
                &home,
                &["ci-assign-id", "--base", "HEAD", "--dry-run", flag],
            );
            let exit = match scenario {
                "success" => 0,
                "collision" => 1,
                _ => 4,
            };
            assert_eq!(output.status.code(), Some(exit));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let stderr = if scenario == "invariant" {
                let message = "CRIT-2 invariant violation: pre-set assigned_number on new artifact 'prd-new-item' (file: .forgeplan/prds/prd-new-item.md)";
                if version == 2 {
                    assert_eq!(document["error"]["code"], "invariant_violation");
                } else {
                    assert_eq!(document["error"], message);
                }
                format!(
                    "INVARIANT VIOLATION: New artifact .forgeplan/prds/prd-new-item.md in HEAD has pre-set assigned_number: 7 (only CI bot may assign numbers after merge)\n{message}\n"
                )
            } else {
                let result = if version == 2 {
                    &document["result"]
                } else {
                    &document
                };
                assert_eq!(result["base"], "HEAD");
                assert_eq!(result["summary"]["exit_code"], exit);
                if scenario == "success" {
                    assert!(
                        result["collisions"].as_array().unwrap().is_empty(),
                        "an artifact committed in the selected base must not collide with itself"
                    );
                    assert!(result["assignments"].as_array().unwrap().iter().any(
                        |row| row["slug"] == "prd-new-item" && row["action"] == "would_assign"
                    ));
                    assert!(
                        result["assignments"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|row| row["slug"] == "prd-existing"
                                && row["action"] == "skipped_already_assigned")
                    );
                } else {
                    assert!(!result["collisions"].as_array().unwrap().is_empty());
                }
                String::new()
            };
            assert_eq!(output.stderr, stderr.as_bytes());
            assert_eq!(fs::read(&base).unwrap().as_slice(), base_bytes);
            assert_eq!(fs::read(&path).unwrap(), before);
            if let Some(expected) = &duplicate_before {
                assert_eq!(&fs::read(&duplicate).unwrap(), expected);
            }
            let branch = match scenario {
                "success" => 4,
                "collision" => 3,
                _ => 2,
            };
            json_contract_capture::record(
                "ci-assign-id",
                branch,
                version,
                &output,
                exit,
                stderr.as_bytes(),
                "dry-run candidates and base bytes remain unchanged",
            );
        }
    }
}

#[test]
fn ci_assignment_preview_uses_local_dev_without_mutating_git_state() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    let origin = temp.path().join("origin.git");
    let writer = temp.path().join("writer");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    let status = Command::new("git")
        .args(["init", "--bare", "--quiet", "--initial-branch=dev"])
        .arg(&origin)
        .status()
        .unwrap();
    assert!(status.success(), "initialize preview remote");
    init(&root, &home);

    fixture_git(&root, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(
        &root,
        &home,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    let base_path = root.join(".forgeplan/prds/PRD-001-existing.md");
    let base_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Existing\nslug: prd-existing\npredicted_number: 1\nassigned_number: 1\ndepth: standard\n---\n\nExisting base artifact.\n";
    fs::write(&base_path, base_bytes).unwrap();
    fixture_git(&root, &home, &["add", "-A"]);
    fixture_git(
        &root,
        &home,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );

    fixture_git(&root, &home, &["push", "-u", "origin", "dev"]);
    fixture_git(&root, &home, &["fetch", "--quiet", "origin", "dev"]);

    let candidate_path = root.join(".forgeplan/prds/prd-new-item.md");
    let candidate_bytes = b"---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: New item\nslug: prd-new-item\npredicted_number: 2\nassigned_number: null\ndepth: standard\n---\n\nA new artifact.\n";
    fs::write(&candidate_path, candidate_bytes).unwrap();

    let local_dev_before = git_output(&root, &home, &["rev-parse", "refs/remotes/origin/dev"]);

    let status = Command::new("git")
        .args(["clone", "--quiet"])
        .arg(&origin)
        .arg(&writer)
        .status()
        .unwrap();
    assert!(status.success(), "clone preview remote writer");
    let remote_artifact = writer.join(".forgeplan/prds/PRD-002-remote.md");
    fs::create_dir_all(remote_artifact.parent().unwrap()).unwrap();
    fs::write(
        &remote_artifact,
        b"---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Remote\nslug: prd-remote\npredicted_number: 2\nassigned_number: 2\ndepth: standard\n---\n\nRemote artifact.\n",
    )
    .unwrap();
    fixture_git(&writer, &home, &["add", "-A"]);
    fixture_git(
        &writer,
        &home,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "advance remote dev",
        ],
    );
    fixture_git(&writer, &home, &["push", "origin", "dev"]);
    assert_ne!(
        git_output(&writer, &home, &["rev-parse", "HEAD"]),
        local_dev_before,
        "disposable remote must advance beyond the preview checkout"
    );

    let index_before = fs::read(root.join(".git/index")).unwrap();
    let refs_before = git_output(
        &root,
        &home,
        &["for-each-ref", "--format=%(refname)=%(objectname)"],
    );
    let fetch_head_before = fs::read(root.join(".git/FETCH_HEAD")).unwrap();
    let artifacts_before = artifact_tree(&root.join(".forgeplan"));
    let head_before = git_output(&root, &home, &["rev-parse", "HEAD"]);

    let output = run(
        &root,
        &home,
        &[
            "ci-assign-id",
            "--base",
            "origin/dev",
            "--dry-run",
            "--pr",
            "507",
            "--json",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["pr"], 507);
    assert_eq!(document["dry_run"], true);
    assert_eq!(document["summary"]["exit_code"], 0);
    assert!(
        document["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|assignment| assignment["slug"] == "prd-new-item"
                && assignment["assigned_number"] == 2
                && assignment["action"] == "would_assign"),
        "preview should use stale local origin/dev rather than fetch the advanced remote"
    );

    assert_eq!(fs::read(&candidate_path).unwrap(), candidate_bytes);
    assert_eq!(fs::read(&base_path).unwrap(), base_bytes);
    assert_eq!(artifact_tree(&root.join(".forgeplan")), artifacts_before);
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index_before);
    assert_eq!(
        git_output(
            &root,
            &home,
            &["for-each-ref", "--format=%(refname)=%(objectname)"]
        ),
        refs_before
    );
    assert_eq!(
        fs::read(root.join(".git/FETCH_HEAD")).unwrap(),
        fetch_head_before
    );
    assert_eq!(
        git_output(&root, &home, &["rev-parse", "HEAD"]),
        head_before
    );

    // A newer local origin/dev contributes collision knowledge, while HEAD
    // remains the selected base for the numeric floor.
    fixture_git(&root, &home, &["fetch", "--quiet", "origin", "dev"]);
    fixture_git(&root, &home, &["tag", "origin/dev", "HEAD"]);
    let tracking_commit = String::from_utf8_lossy(&git_output(
        &root,
        &home,
        &["rev-parse", "refs/remotes/origin/dev"],
    ))
    .trim()
    .to_owned();
    assert_eq!(
        forgeplan_core::git::resolve_local_commit(&root, "origin/dev").unwrap(),
        tracking_commit,
        "the default shorthand must resolve the qualified tracking ref, not a same-named tag"
    );
    let collision_candidate = root.join(".forgeplan/prds/prd-remote-copy.md");
    fs::write(
        &collision_candidate,
        b"---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Remote copy\nslug: prd-remote\npredicted_number: 3\nassigned_number: null\ndepth: standard\n---\n\nRemote collision candidate.\n",
    )
    .unwrap();
    let artifacts_before_collision_preview = artifact_tree(&root.join(".forgeplan"));
    let index_before_collision_preview = fs::read(root.join(".git/index")).unwrap();
    let refs_before_collision_preview = git_output(
        &root,
        &home,
        &["for-each-ref", "--format=%(refname)=%(objectname)"],
    );
    let fetch_head_before_collision_preview = fs::read(root.join(".git/FETCH_HEAD")).unwrap();
    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["base"], "HEAD");
    assert_eq!(document["summary"]["exit_code"], 1);
    assert!(
        document["collisions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|collision| collision["slug"] == "prd-remote")
    );
    assert!(
        document["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|assignment| assignment["slug"] == "prd-new-item"
                && assignment["max_in_base"] == 1
                && assignment["action"] == "would_assign"),
        "the numeric floor must come from the older selected HEAD"
    );
    assert_eq!(
        artifact_tree(&root.join(".forgeplan")),
        artifacts_before_collision_preview
    );
    assert_eq!(
        fs::read(root.join(".git/index")).unwrap(),
        index_before_collision_preview
    );
    assert_eq!(
        git_output(
            &root,
            &home,
            &["for-each-ref", "--format=%(refname)=%(objectname)"]
        ),
        refs_before_collision_preview
    );
    assert_eq!(
        fs::read(root.join(".git/FETCH_HEAD")).unwrap(),
        fetch_head_before_collision_preview
    );
    assert_eq!(
        git_output(&root, &home, &["rev-parse", "HEAD"]),
        head_before
    );
}

#[test]
fn ci_assignment_success_commits_the_number_and_renamed_file() {
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        let dir = root.join(".forgeplan/prds");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        fixture_git(&root, &home, &["init", "-q"]);
        let base = dir.join("PRD-001-existing.md");
        let original = "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Existing\nslug: prd-existing\npredicted_number: 1\nassigned_number: 1\ndepth: standard\n---\n\nExisting base artifact.\n";
        fs::write(&base, original).unwrap();
        fixture_git(&root, &home, &["add", "-A"]);
        fixture_git(
            &root,
            &home,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "base",
            ],
        );
        let source = dir.join("prd-new-item.md");
        fs::write(&source, "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: New item\nslug: prd-new-item\npredicted_number: 2\nassigned_number: null\ndepth: standard\n---\n\nA new artifact.\n").unwrap();
        let output = run(&root, &home, &["ci-assign-id", "--base", "HEAD", flag]);
        assert_eq!(output.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["summary"]["exit_code"], 0);
        assert!(
            result["assignments"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["slug"] == "prd-new-item"
                    && row["assigned_number"] == 2
                    && row["action"] == "renamed_and_assigned")
        );
        let committed = dir.join("PRD-002-new-item.md");
        assert!(!source.exists());
        let text = fs::read_to_string(committed).unwrap();
        let (fm, body) = forgeplan_core::artifact::frontmatter::parse_frontmatter(&text).unwrap();
        assert_eq!(
            forgeplan_core::artifact::frontmatter::assigned_number_from_frontmatter(&fm),
            Some(2)
        );
        assert_eq!(body.trim(), "A new artifact.");
        assert_eq!(fs::read_to_string(&base).unwrap(), original);
        json_contract_capture::record(
            "ci-assign-id",
            4,
            version,
            &output,
            0,
            b"",
            "new numbered file committed and original base source unchanged",
        );
    }
}

#[test]
fn migrate_secrets_v2_empty_environment_is_a_read_only_report() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    let secrets = root.join(".forgeplan/secrets.env");
    let before = if secrets.exists() {
        Some(fs::read(&secrets).unwrap())
    } else {
        None
    };
    let output = run(&root, &home, &["migrate-secrets", "--json-version=2"]);
    assert_eq!(output.status.code(), Some(0));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["ok"], true);
    let result = &document["result"];
    assert_eq!(result["applied"], false);
    assert_eq!(result["added_count"], 0);
    let entries = result["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert!(
        entries
            .iter()
            .all(|entry| entry["status"] == "absent_in_env" && entry["value_len"].is_null())
    );
    let after = if secrets.exists() {
        Some(fs::read(&secrets).unwrap())
    } else {
        None
    };
    assert_eq!(before, after);
    json_contract_capture::record(
        "migrate-secrets",
        0,
        2,
        &output,
        0,
        b"",
        "absent fixture keys did not modify or create secrets",
    );
}

#[test]
fn migrate_dry_run_v1_scans_one_source_without_modifying_it() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    let source = root.join(".forgeplan/prds/PRD-001-scan.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Scan report\nslug: prd-scan-report\ndepth: standard\n---\n\nA source to scan without writing.\n";
    fs::write(&source, bytes).unwrap();
    let output = run(&root, &home, &["migrate-dry-run", "--json"]);
    assert_eq!(output.status.code(), Some(0));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["total_artifacts"], 1);
    assert_eq!(result["scan_errors"], serde_json::json!([]));
    assert_eq!(result["summary"]["total_collisions"], 0);
    assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
    json_contract_capture::record(
        "migrate-dry-run",
        0,
        1,
        &output,
        0,
        b"",
        "single canonical source remains unchanged",
    );
}

#[test]
fn migrate_dry_run_output_targeting_a_directory_is_a_write_failure() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    let source = root.join(".forgeplan/prds/PRD-001-scan.md");
    let bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Scan report\nslug: prd-scan-report\ndepth: standard\n---\n\nA source to scan without writing.\n";
    fs::write(&source, bytes).unwrap();
    // Real workspace scan first; --output then names an existing directory,
    // so the report write fails on the filesystem itself.
    let report_dir = root.join("report-out");
    fs::create_dir(&report_dir).unwrap();
    let config_before = fs::read(root.join(".forgeplan/config.yaml")).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(
            &root,
            &home,
            &[
                "migrate-dry-run",
                "--output",
                report_dir.to_str().unwrap(),
                flag,
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.ends_with(b"\n"));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        // The platform errno behind the write failure is not frozen: only
        // the envelope shape and the stdout/stderr agreement are pinned.
        let stderr: Vec<u8> = if version == 2 {
            assert_eq!(
                document,
                serde_json::json!({
                    "ok": false,
                    "error": {"code": "internal", "message": "command failed", "details": {}},
                    "meta": {"v": 2}
                })
            );
            b"Error: internal: command failed\n".to_vec()
        } else {
            let object = document.as_object().expect("legacy error object");
            assert_eq!(object.len(), 2);
            assert_eq!(document["ok"], false);
            let message = document["error"]
                .as_str()
                .expect("legacy error carries a message");
            assert!(!message.is_empty(), "write failure must name the error");
            format!("Error: {message}\n").into_bytes()
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_slice());
        // The directory rejected the write: it still exists and holds no
        // report, and the scanned workspace files are untouched.
        assert_eq!(fs::read_dir(&report_dir).unwrap().count(), 0);
        assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
        assert_eq!(
            fs::read(root.join(".forgeplan/config.yaml")).unwrap(),
            config_before
        );
        json_contract_capture::record(
            "migrate-dry-run",
            2,
            version,
            &output,
            1,
            &stderr,
            "output directory rejected the report write; scanned sources unchanged",
        );
    }
}

#[cfg(feature = "semantic-search")]
#[test]
#[ignore = "requires an existing prewarmed disposable FORGEPLAN_MODEL_CACHE"]
fn semantic_search_captures_managed_v1_and_identity_v5_readiness() {
    let cache = std::env::var_os("FORGEPLAN_MODEL_CACHE")
        .expect("prewarmed disposable model cache is required");
    assert!(Path::new(&cache).is_dir());
    for managed in [false, true] {
        for version in if managed { &[1][..] } else { &[1, 2][..] } {
            let temp = TempDir::new().unwrap();
            let root = temp.path().join("project");
            let home = temp.path().join("home");
            fs::create_dir_all(&root).unwrap();
            init(&root, &home);
            let source = root.join(".forgeplan/notes/NOTE-001-observatory.md");
            let bytes = b"---\nid: NOTE-001\nkind: note\nstatus: draft\ntitle: Violet observatory\nslug: note-violet-observatory\ndepth: standard\n---\n\nA violet observatory studies distant nebulae and stellar spectra.\n";
            fs::write(&source, bytes).unwrap();
            if managed {
                assert!(
                    run(&root, &home, &["index"]).status.success(),
                    "managed lexical setup failed"
                );
            }
            assert_eq!(
                forgeplan_core::constellation::facade::workspace_is_migrated(
                    &root.join(".forgeplan")
                ),
                managed
            );
            assert!(
                run(&root, &home, &["setup", "--semantic"]).status.success(),
                "semantic authority and prewarmed model setup failed"
            );
            let flag = if *version == 1 {
                "--json"
            } else {
                "--json-version=2"
            };
            let output = run(
                &root,
                &home,
                &[
                    "search",
                    "violet observatory distant nebulae",
                    "--semantic",
                    flag,
                ],
            );
            assert_eq!(output.status.code(), Some(0));
            let document: Value = serde_json::from_slice(&output.stdout).unwrap();
            let result = if *version == 2 {
                &document["result"]
            } else {
                &document
            };
            assert_eq!(result["semantic_available"], true);
            assert_eq!(
                result["index"],
                if managed {
                    "constellation"
                } else {
                    "identity-v5"
                }
            );
            assert!(result["eligible_rows"].as_u64().unwrap() > 0);
            assert!(result["expected_rows"].as_u64().unwrap() > 0);
            assert!(
                result["results"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["id"] == "NOTE-001")
            );
            if !managed && *version == 2 {
                for key in [
                    "profile_digest",
                    "model_snapshot_digest",
                    "legacy_source_digest",
                ] {
                    assert!(result[key].as_str().is_some_and(|value| !value.is_empty()));
                }
                for key in [
                    "pinned_artifacts_version",
                    "pinned_relations_version",
                    "pinned_evidence_version",
                ] {
                    assert!(result[key].is_number());
                }
            }
            assert_eq!(fs::read(&source).unwrap().as_slice(), bytes.as_slice());
            json_contract_capture::record(
                "search",
                if managed { 2 } else { 3 },
                *version,
                &output,
                0,
                b"",
                "real semantic readiness and canonical source remain verified",
            );
        }
    }
}

#[test]
fn identity_plan_apply_and_journal_inspection_report_committed_repair() {
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        let home = temp.path().join("home");
        fs::create_dir_all(&root).unwrap();
        init(&root, &home);
        let dir = root.join(".forgeplan/prds");
        let first = dir.join("PRD-001-first.md");
        let second = dir.join("PRD-001-second.md");
        let first_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: First repair candidate\ndepth: standard\n---\n\nFirst canonical source.\n";
        let second_bytes = b"---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Second repair candidate\ndepth: standard\n---\n\nSecond canonical source.\n";
        fs::write(&first, first_bytes).unwrap();
        fs::write(&second, second_bytes).unwrap();
        let plan = root.join("repair-plan.json");
        let plan_arg = plan.to_str().unwrap();
        let planned = run(
            &root,
            &home,
            &["reconcile-ids", "--plan-out", plan_arg, flag],
        );
        assert_eq!(
            planned.status.code(),
            Some(0),
            "repair planning refused the fixture"
        );
        assert_eq!(fs::read(&first).unwrap().as_slice(), first_bytes.as_slice());
        assert_eq!(
            fs::read(&second).unwrap().as_slice(),
            second_bytes.as_slice()
        );
        assert!(plan.is_file());
        let applied = run(
            &root,
            &home,
            &["reconcile-ids", "--apply-plan", plan_arg, flag],
        );
        assert_eq!(
            applied.status.code(),
            Some(0),
            "repair apply or index reconciliation failed"
        );
        let document: Value = serde_json::from_slice(&applied.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["mode"], "apply");
        assert_eq!(result["reconciliation_confirmed"], true);
        let transaction = result["transaction_id"].as_str().unwrap();
        assert!(transaction.starts_with("repair-"));
        let first_text = fs::read_to_string(&first).unwrap();
        let second_text = fs::read_to_string(&second).unwrap();
        let (first_fm, first_body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&first_text).unwrap();
        let (second_fm, second_body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&second_text).unwrap();
        let first_key =
            forgeplan_core::artifact::frontmatter::slug_from_frontmatter(&first_fm).unwrap();
        let second_key =
            forgeplan_core::artifact::frontmatter::slug_from_frontmatter(&second_fm).unwrap();
        assert_ne!(first_key, second_key);
        assert_eq!(first_body.trim(), "First canonical source.");
        assert_eq!(second_body.trim(), "Second canonical source.");
        json_contract_capture::record(
            "reconcile-ids",
            3,
            version,
            &applied,
            0,
            b"",
            "both distinct repaired identities and preserved canonical bodies were observed",
        );
        let inspected = run(
            &root,
            &home,
            &["reconcile-ids", "--recover", transaction, flag],
        );
        assert_eq!(inspected.status.code(), Some(0));
        let document: Value = serde_json::from_slice(&inspected.stdout).unwrap();
        let result = if version == 2 {
            &document["result"]
        } else {
            &document
        };
        assert_eq!(result["transaction_id"], transaction);
        assert_eq!(result["rolled_back"], false);
        assert_eq!(fs::read_to_string(&first).unwrap(), first_text);
        assert_eq!(fs::read_to_string(&second).unwrap(), second_text);
        json_contract_capture::record(
            "reconcile-ids",
            12,
            version,
            &inspected,
            0,
            b"",
            "journal inspection left repaired canonical files unchanged",
        );
        let refused = run(
            &root,
            &home,
            &[
                "reconcile-ids",
                "--recover",
                transaction,
                "--reconcile-index",
                flag,
            ],
        );
        assert_eq!(refused.status.code(), Some(2));
        let document: Value = serde_json::from_slice(&refused.stdout).unwrap();
        assert_eq!(document["ok"], false);
        let message = format!(
            "transaction {transaction} is not awaiting index reconciliation (CanonicalCommitted)"
        );
        let stderr = if version == 2 {
            assert_eq!(document["error"]["code"], "invalid_journal_status");
            "Error: identity reconciliation failed\n".to_string()
        } else {
            assert_eq!(document["error"], message);
            format!("Error: {message}\n")
        };
        assert_eq!(fs::read_to_string(&first).unwrap(), first_text);
        assert_eq!(fs::read_to_string(&second).unwrap(), second_text);
        json_contract_capture::record(
            "reconcile-ids",
            13,
            version,
            &refused,
            2,
            stderr.as_bytes(),
            "completed journal refused redundant index reconciliation without changing repaired files",
        );
    }
}

/// Relative path → bytes for every file under the workspace artifact dirs.
fn artifact_tree(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut files = std::collections::BTreeMap::new();
    for dir in forgeplan_core::workspace::ARTIFACT_DIRS {
        let base = root.join(dir);
        if !base.is_dir() {
            continue;
        }
        let mut stack = vec![base];
        while let Some(current) = stack.pop() {
            for entry in fs::read_dir(&current).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(&path).unwrap(),
                    );
                }
            }
        }
    }
    files
}

/// A real SPEC-004 mapping: one note rule over `sources/*.md`.
const INGEST_MAPPING: &str = r#"schema_version: "1.0"
name: json-acceptance
title: JSON acceptance mapping
compat_spec_version: "^1.0"
source_kind: c4-documentation
target_kind: forge
sources:
  - pattern: "sources/*.md"
    type: markdown
    parser: front_matter_plus_sections
rules:
  - id: fixture-note
    when:
      file_glob: "**/sources/*.md"
    target: { kind: note }
    fields:
      title: "{{ front_matter.name | default(value=\"Untitled\") }}"
    sources_section:
      include: true
"#;

#[test]
fn ingest_without_parsed_sources_is_an_empty_completed_report() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    fs::write(root.join("mapping.yaml"), INGEST_MAPPING).unwrap();
    // Real valid mapping, empty input directory: no source parses at all,
    // so the current producer reports its empty completed payload.
    let sources = root.join("sources");
    fs::create_dir(&sources).unwrap();
    let workspace = root.join(".forgeplan");
    let before = artifact_tree(&workspace);
    let config_before = fs::read(workspace.join("config.yaml")).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(
            &root,
            &home,
            &[
                "ingest",
                "--mapping",
                "mapping.yaml",
                "--source",
                "sources",
                flag,
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.ends_with(b"\n"));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let payload = serde_json::json!({
            "drafts": [],
            "skipped": [],
            "errors": [],
            "written": [],
            "_next_action": null
        });
        let expected = if version == 2 {
            serde_json::json!({"ok": true, "result": payload.clone(), "meta": {"v": 2}})
        } else {
            payload
        };
        assert_eq!(document, expected);
        assert_eq!(output.stderr.as_slice(), b"");
        assert_eq!(artifact_tree(&workspace), before);
        assert_eq!(
            fs::read(workspace.join("config.yaml")).unwrap(),
            config_before
        );
        assert_eq!(fs::read_dir(&sources).unwrap().count(), 0);
        json_contract_capture::record(
            "ingest",
            0,
            version,
            &output,
            0,
            b"",
            "empty source set produced the empty completed report without artifact changes",
        );
    }
}

/// Engine/workspace/lock/allocation/planning/storage/admission failure after
/// valid input: mapping and source parse and the engine applies, then the
/// guarded store open refuses genuinely damaged Lance manifests before
/// LanceDB reads them — a real storage failure, not an input refusal.
#[test]
fn ingest_refuses_a_damaged_index_manifest_after_valid_input() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    fs::create_dir_all(&root).unwrap();
    init(&root, &home);
    fs::write(root.join("mapping.yaml"), INGEST_MAPPING).unwrap();
    let sources = root.join("sources");
    fs::create_dir(&sources).unwrap();
    let source_bytes = b"---\nname: Fixture source\n---\n\n# Fixture\n\nBody text.\n";
    fs::write(sources.join("doc.md"), source_bytes).unwrap();
    let lance = root.join(".forgeplan/lance");
    let mut manifests = 0;
    for entry in fs::read_dir(&lance).unwrap() {
        let table = entry.unwrap().path();
        if !table.is_dir() || table.extension().and_then(|ext| ext.to_str()) != Some("lance") {
            continue;
        }
        let versions = table.join("_versions");
        if !versions.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&versions).unwrap() {
            let manifest = entry.unwrap().path();
            if manifest.is_file() {
                fs::write(&manifest, b"bad").unwrap();
                manifests += 1;
            }
        }
    }
    assert!(manifests > 0, "init must leave at least one Lance manifest");
    let workspace = root.join(".forgeplan");
    let before = artifact_tree(&workspace);
    let config_before = fs::read(workspace.join("config.yaml")).unwrap();
    for (version, flag) in [(1, "--json"), (2, "--json-version=2")] {
        let output = run(
            &root,
            &home,
            &[
                "ingest",
                "--mapping",
                "mapping.yaml",
                "--source",
                "sources",
                flag,
            ],
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.ends_with(b"\n"));
        let document: Value = serde_json::from_slice(&output.stdout).unwrap();
        let stderr: Vec<u8> = if version == 2 {
            assert_eq!(
                document,
                serde_json::json!({
                    "ok": false,
                    "error": {"code": "internal", "message": "command failed", "details": {}},
                    "meta": {"v": 2}
                })
            );
            b"Error: internal: command failed\n".to_vec()
        } else {
            let object = document.as_object().expect("legacy error object");
            assert_eq!(object.len(), 2);
            assert_eq!(document["ok"], false);
            let message = document["error"]
                .as_str()
                .expect("legacy error carries a message");
            assert!(
                message.starts_with("Corrupt Lance manifest for table ")
                    && message.contains(".lance/_versions/")
                    && message.ends_with(" is 3 bytes and cannot hold a Lance footer"),
                "unexpected storage refusal: {message}"
            );
            format!("Error: {message}\n").into_bytes()
        };
        assert_eq!(output.stderr.as_slice(), stderr.as_slice());
        assert_eq!(artifact_tree(&workspace), before);
        assert_eq!(
            fs::read(workspace.join("config.yaml")).unwrap(),
            config_before
        );
        assert_eq!(
            fs::read(sources.join("doc.md")).unwrap().as_slice(),
            source_bytes.as_slice()
        );
        json_contract_capture::record(
            "ingest",
            4,
            version,
            &output,
            1,
            &stderr,
            "damaged index manifest refused after valid input; no artifact written",
        );
    }
}
