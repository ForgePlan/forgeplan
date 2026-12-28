//! Additional independent captures for catalog branches not covered elsewhere.
use forgeplan_core::artifact::frontmatter::MAX_ARTIFACT_NUMBER;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

#[path = "support/json_contract_capture.rs"]
mod json_contract_capture;

fn run(root: &Path, home: &Path, args: &[&str]) -> Output {
    run_with_pathspec_environment(root, home, args, false)
}

fn run_with_pathspec_environment(
    root: &Path,
    home: &Path,
    args: &[&str],
    inherit_icase_pathspecs: bool,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_forgeplan"));
    command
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
        .env_remove("GIT_INDEX_FILE");
    if inherit_icase_pathspecs {
        command.env("GIT_ICASE_PATHSPECS", "1");
    }
    command.output().unwrap()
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
        .env("USERPROFILE", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("global-git-config"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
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
        .env("USERPROFILE", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("global-git-config"))
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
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
        let dir = root.join(".forgeplan").join("prds");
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
                let relative_path = path.strip_prefix(&root).unwrap().display().to_string();
                let message = format!(
                    "CRIT-2 invariant violation: pre-set assigned_number on new artifact 'prd-new-item' (file: {relative_path})"
                );
                if version == 2 {
                    assert_eq!(document["error"]["code"], "invariant_violation");
                } else {
                    assert_eq!(document["error"], message);
                }
                format!(
                    "INVARIANT VIOLATION: New artifact {relative_path} in HEAD has pre-set assigned_number: 7 (only CI bot may assign numbers after merge)\n{message}\n"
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
                    let collisions = result["collisions"].as_array().unwrap();
                    assert!(!collisions.is_empty());
                    if scenario == "collision" {
                        let expected_conflict = Path::new(".forgeplan")
                            .join("prds")
                            .join("prd-other.md")
                            .display()
                            .to_string();
                        assert!(
                            collisions.iter().any(|collision| {
                                collision["conflicts_with_base_path"] == expected_conflict
                            }),
                            "report must name the actual competing workspace path: {collisions:?}"
                        );
                    }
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
fn ci_assignment_preview_plain_markdown_exact_path_is_a_collision_not_an_identity_error() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );

    let path = workspace.join(".forgeplan/prds/prd-plain-markdown.md");
    fs::write(&path, "----\nOrdinary Markdown without frontmatter\n").unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/prd-bare-markdown.md"),
        "---\n\n# Notes\n\nOrdinary prose.\n",
    )
    .unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/prd-fenced-markdown.md"),
        "---\n\n```yaml\nid: example\n```\nOrdinary prose.\n",
    )
    .unwrap();
    let long_prose = format!(
        "---\n{}For this report, id: is an example label.\n",
        "Ordinary report prose.\n".repeat(4_000)
    );
    fs::write(
        workspace.join(".forgeplan/prds/prd-long-markdown.md"),
        &long_prose,
    )
    .unwrap();
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(
        &workspace,
        &home,
        &["commit", "-qm", "plain Markdown base file"],
    );
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );

    fs::write(
        workspace.join(".forgeplan/prds/README.md"),
        "---\n\n~~~yaml\nid: example\n~~~\nOrdinary prose.\n",
    )
    .unwrap();
    fs::write(workspace.join(".forgeplan/prds/REPORT.md"), &long_prose).unwrap();
    fs::write(
        &path,
        "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: prd-plain-markdown\nslug: prd-plain-markdown\npredicted_number: null\nassigned_number: null\ndepth: standard\n---\n\nNew artifact.\n",
    )
    .unwrap();
    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["summary"]["exit_code"], 1);
    assert_eq!(document["collisions"].as_array().unwrap().len(), 1);
}

#[test]
fn ci_assignment_preview_detects_duplicate_slugs_with_tab_crlf_delimiters() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(&workspace, &home, &["commit", "-qm", "empty preview base"]);
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );

    for (filename, id) in [
        ("prd-duplicate-a.md", "PRD-001"),
        ("prd-duplicate-b.md", "PRD-002"),
    ] {
        fs::write(
            workspace.join(".forgeplan/prds").join(filename),
            format!(
                "---\t\r\nid: {id}\r\nkind: prd\r\nstatus: draft\r\ntitle: Duplicate\r\nslug: prd-duplicate-tab\r\npredicted_number: null\r\nassigned_number: null\r\ndepth: standard\r\n---\r\n\r\nCandidate.\r\n"
            ),
        )
        .unwrap();
    }

    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["summary"]["exit_code"], 1);
    let collisions = document["collisions"].as_array().unwrap();
    assert_eq!(collisions.len(), 2);
    assert!(document["assignments"].as_array().unwrap().is_empty());
    let path_a = workspace
        .join(".forgeplan/prds/prd-duplicate-a.md")
        .to_string_lossy()
        .into_owned();
    let path_b = workspace
        .join(".forgeplan/prds/prd-duplicate-b.md")
        .to_string_lossy()
        .into_owned();
    let collision_a = collisions
        .iter()
        .find(|collision| collision["path"] == path_a)
        .unwrap();
    let collision_b = collisions
        .iter()
        .find(|collision| collision["path"] == path_b)
        .unwrap();
    assert_eq!(
        collision_a["conflicts_with_base_path"],
        ".forgeplan/prds/prd-duplicate-b.md"
    );
    assert_eq!(
        collision_b["conflicts_with_base_path"],
        ".forgeplan/prds/prd-duplicate-a.md"
    );
}

#[test]
fn ci_assignment_preview_rejects_malformed_selected_base_floor() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );

    let damaged_floor = workspace.join(".forgeplan/prds/PRD-090-damaged-floor.md");
    fs::write(
        &damaged_floor,
        "--- # Metadata\n\"id\": PRD-090\n\"kind\": prd\n\"slug\": prd-damaged-floor\n\"assigned_number\": \"90\n",
    )
    .unwrap();
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(
        &workspace,
        &home,
        &["commit", "-qm", "malformed selected floor"],
    );
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );

    fs::remove_file(damaged_floor).unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/prd-new-after-damaged-floor.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: New PRD\nslug: prd-new-after-damaged-floor\npredicted_number: null\nassigned_number: null\ndepth: standard\n---\n\nCandidate.\n",
    )
    .unwrap();
    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("malformed declared frontmatter"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("would_assign"));
}

#[test]
fn ci_assignment_preview_rejects_malformed_assigned_worktree_candidate() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );

    let assigned_path = workspace.join(".forgeplan/prds/PRD-003-assigned.md");
    fs::write(
        &assigned_path,
        "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Assigned\nslug: prd-assigned\npredicted_number: 3\nassigned_number: 3\ndepth: standard\n---\n\nAssigned.\n",
    )
    .unwrap();
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(
        &workspace,
        &home,
        &["commit", "-qm", "assigned candidate base"],
    );
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );

    fs::write(
        &assigned_path,
        "---\nid: PRD-003\nkind: prd\nstatus: draft\nslug: prd-assigned\npredicted_number: 3\nassigned_number: 3\n",
    )
    .unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/prd-new.md"),
        "---\nid: PRD-004\nkind: prd\nstatus: draft\ntitle: New PRD\nslug: prd-new\npredicted_number: null\nassigned_number: null\ndepth: standard\n---\n\nCandidate.\n",
    )
    .unwrap();
    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("malformed declared frontmatter"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("would_assign"));
}

#[test]
fn ci_assignment_preview_rejects_invalid_assigned_number_in_selected_floor() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );

    let damaged_floor = workspace.join(".forgeplan/prds/PRD-090-invalid-floor.md");
    fs::write(
        &damaged_floor,
        "---\nid: PRD-090\nkind: prd\nstatus: draft\nslug: prd-invalid-floor\nassigned_number: \"90\"\n---\n\nInvalid number.\n",
    )
    .unwrap();
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(
        &workspace,
        &home,
        &["commit", "-qm", "invalid selected floor number"],
    );
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );
    fs::remove_file(damaged_floor).unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/prd-next.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Next\nslug: prd-next\npredicted_number: null\nassigned_number: null\ndepth: standard\n---\n\nCandidate.\n",
    )
    .unwrap();

    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("assigned_number must be null or an integer"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("would_assign"));
}

#[test]
fn ci_assignment_preview_rejects_invalid_assigned_number_in_worktree() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );

    let assigned_path = workspace.join(".forgeplan/prds/PRD-003-assigned.md");
    fs::write(
        &assigned_path,
        "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Assigned\nslug: prd-assigned\npredicted_number: 3\nassigned_number: 3\ndepth: standard\n---\n\nAssigned.\n",
    )
    .unwrap();
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(
        &workspace,
        &home,
        &["commit", "-qm", "assigned candidate base"],
    );
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );
    fs::write(
        &assigned_path,
        "---\nid: PRD-003\nkind: prd\nstatus: draft\ntitle: Assigned\nslug: prd-assigned\npredicted_number: 3\nassigned_number: \"3\"\ndepth: standard\n---\n\nAssigned.\n",
    )
    .unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/prd-next.md"),
        "---\nid: PRD-004\nkind: prd\nstatus: draft\ntitle: Next\nslug: prd-next\npredicted_number: null\nassigned_number: null\ndepth: standard\n---\n\nCandidate.\n",
    )
    .unwrap();

    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("assigned_number must be null or an integer"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("would_assign"));
}

#[test]
fn ci_assignment_preview_rejects_number_range_exhaustion_across_candidates() {
    let temp = TempDir::new().unwrap();
    let workspace = temp.path().join("workspace");
    let home = temp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    init(&workspace, &home);
    fixture_git(&workspace, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(&workspace, &home, &["config", "user.name", "Fixture"]);
    fixture_git(
        &workspace,
        &home,
        &["config", "user.email", "fixture@example.invalid"],
    );

    let high_floor = workspace.join(".forgeplan/prds/PRD-999999-floor.md");
    fs::write(
        &high_floor,
        format!(
            "--- \t# selected-base floor metadata\r\nid: PRD-999999\r\nkind: prd\r\nstatus: draft\r\ntitle: High floor\r\nslug: prd-high-floor\r\npredicted_number: {}\r\nassigned_number: {}\r\ndepth: standard\r\n---\r\n\r\nHigh floor.\r\n",
            MAX_ARTIFACT_NUMBER - 1,
            MAX_ARTIFACT_NUMBER - 1
        ),
    )
    .unwrap();
    fs::write(
        workspace.join(".forgeplan/prds/PRD-999998-tab-floor.md"),
        format!(
            "---\t\r\nid: PRD-999998\r\nkind: prd\r\nstatus: draft\r\ntitle: Tab floor\r\nslug: prd-tab-floor\r\npredicted_number: {}\r\nassigned_number: {}\r\ndepth: standard\r\n---\r\n\r\nTab floor.\r\n",
            MAX_ARTIFACT_NUMBER - 2,
            MAX_ARTIFACT_NUMBER - 2
        ),
    )
    .unwrap();
    fixture_git(&workspace, &home, &["add", "-A"]);
    fixture_git(&workspace, &home, &["commit", "-qm", "near-maximum floor"]);
    let base = String::from_utf8_lossy(&git_output(&workspace, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &workspace,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &base],
    );
    for slug in ["prd-next-a", "prd-next-b"] {
        fs::write(
            workspace.join(format!(".forgeplan/prds/{slug}.md")),
            format!(
                "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: {slug}\nslug: {slug}\npredicted_number: null\nassigned_number: null\ndepth: standard\n---\n\nCandidate.\n"
            ),
        )
        .unwrap();
    }

    let output = run(
        &workspace,
        &home,
        &["ci-assign-id", "--base", &base, "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(4),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let error = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(error.contains("maximum artifact number"), "{error}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("would_assign"));
}

#[test]
fn ci_assignment_preview_resolves_nested_workspace_against_selected_base_from_any_cwd() {
    let temp = TempDir::new().unwrap();
    let repository = temp.path().join("repo");
    let workspace = repository.join("nested workspace");
    let home = temp.path().join("home");
    let unrelated = temp.path().join("unrelated");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&unrelated).unwrap();
    fs::create_dir_all(&home).unwrap();
    init(&workspace, &home);
    fixture_git(&repository, &home, &["init", "-q", "--initial-branch=dev"]);
    for (key, value) in [
        ("user.name", "Fixture"),
        ("user.email", "fixture@example.invalid"),
    ] {
        fixture_git(&repository, &home, &["config", key, value]);
    }

    let artifact = |id: &str, slug: &str, number: &str, body: &str| {
        format!(
            "---\nid: {id}\nkind: evidence\nstatus: draft\ntitle: {slug}\nslug: {slug}\npredicted_number: {number}\nassigned_number: {number}\ndepth: standard\n---\n\n{body}\n"
        )
    };
    let ordinary_path = workspace.join(".forgeplan/evidence/EVID-006-ordinary.md");
    let ordinary = artifact("EVID-006", "evid-ordinary", "6", "Original body.");
    fs::write(&ordinary_path, &ordinary).unwrap();
    let floor_path = workspace.join(".forgeplan/evidence/EVID-007-floor.md");
    fs::write(
        &floor_path,
        artifact("EVID-007", "evid-floor", "7", "Selected-base floor."),
    )
    .unwrap();
    let prd_artifact = |id: &str, slug: &str, number: &str, body: &str| {
        format!(
            "---\nid: {id}\nkind: prd\nstatus: draft\ntitle: {slug}\nslug: {slug}\npredicted_number: {number}\nassigned_number: {number}\ndepth: standard\n---\n\n{body}\n"
        )
    };
    fs::write(
        workspace.join(".forgeplan/prds/PRD-007-floor.md"),
        prd_artifact("PRD-007", "prd-floor", "7", "Nested PRD floor."),
    )
    .unwrap();
    let root_evidence_dir = repository.join(".forgeplan/evidence");
    let sibling_evidence_dir = repository.join("sibling/.forgeplan/evidence");
    let root_notes_dir = repository.join(".forgeplan/notes");
    let sibling_notes_dir = repository.join("sibling/.forgeplan/notes");
    for directory in [
        &root_evidence_dir,
        &sibling_evidence_dir,
        &root_notes_dir,
        &sibling_notes_dir,
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    fs::write(
        root_evidence_dir.join("root-high.md"),
        artifact("EVID-091", "evid-root-high", "91", "Root floor."),
    )
    .unwrap();
    fs::write(
        sibling_evidence_dir.join("sibling-high.md"),
        artifact("EVID-043", "evid-sibling-high", "43", "Sibling floor."),
    )
    .unwrap();
    let other_workspace_note = "---\nid: NOTE-002\nkind: note\nstatus: draft\ntitle: Outside-only identity\nslug: note-preassigned\npredicted_number: 2\nassigned_number: 2\ndepth: standard\n---\n\nOutside-only bytes.\n";
    fs::write(
        root_notes_dir.join("NOTE-002-preassign.md"),
        other_workspace_note,
    )
    .unwrap();
    fs::write(
        sibling_notes_dir.join("NOTE-002-preassign.md"),
        other_workspace_note,
    )
    .unwrap();
    let root_prd_dir = repository.join(".forgeplan/prds");
    let sibling_prd_dir = repository.join("sibling/.forgeplan/prds");
    fs::create_dir_all(&root_prd_dir).unwrap();
    fs::create_dir_all(&sibling_prd_dir).unwrap();
    fs::write(
        root_prd_dir.join("PRD-091-root.md"),
        prd_artifact("PRD-091", "prd-root-high", "91", "Root PRD floor."),
    )
    .unwrap();
    fs::write(
        sibling_prd_dir.join("PRD-043-sibling.md"),
        prd_artifact("PRD-043", "prd-sibling-high", "43", "Sibling PRD floor."),
    )
    .unwrap();
    fixture_git(&repository, &home, &["add", "-A"]);
    fixture_git(&repository, &home, &["commit", "-qm", "selected base"]);
    let selected_base =
        String::from_utf8_lossy(&git_output(&repository, &home, &["rev-parse", "HEAD"]))
            .trim()
            .to_owned();

    let legacy_path = workspace.join(".forgeplan/evidence/EVID-154 Legacy Ω.md");
    let legacy = artifact("EVID-154", "evid-legacy", "154", "Legacy bytes.");
    fs::write(&legacy_path, &legacy).unwrap();
    let unassigned_path = workspace.join(".forgeplan/evidence/evid-self-match.md");
    let unassigned = artifact("EVID-234", "evid-self-match", "null", "Unassigned bytes.");
    fs::write(&unassigned_path, &unassigned).unwrap();
    let new_prd_path = workspace.join(".forgeplan/prds/prd-selected-floor.md");
    let new_prd = prd_artifact(
        "PRD-008",
        "prd-selected-floor",
        "null",
        "Number must come from the selected nested base.",
    );
    fs::write(&new_prd_path, &new_prd).unwrap();
    let worktree_prd_path = workspace.join(".forgeplan/prds/PRD-004-worktree-floor.md");
    fs::write(
        &worktree_prd_path,
        prd_artifact(
            "PRD-004",
            "prd-worktree-floor",
            "4",
            "Lower current-worktree floor.",
        ),
    )
    .unwrap();
    let origin_prd_path = workspace.join(".forgeplan/prds/PRD-013-origin-floor.md");
    fs::write(
        &origin_prd_path,
        prd_artifact(
            "PRD-013",
            "prd-origin-floor",
            "13",
            "Newer origin/dev floor.",
        ),
    )
    .unwrap();
    fixture_git(&repository, &home, &["add", "-A"]);
    fixture_git(&repository, &home, &["commit", "-qm", "published upstream"]);
    let upstream = String::from_utf8_lossy(&git_output(&repository, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();
    fixture_git(
        &repository,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &upstream],
    );
    fs::remove_file(&legacy_path).unwrap();
    fs::remove_file(&origin_prd_path).unwrap();
    fs::remove_file(&floor_path).unwrap();

    let changed_ordinary = artifact("EVID-006", "evid-ordinary", "6", "Body changed in PR.");
    fs::write(&ordinary_path, &changed_ordinary).unwrap();

    let command = [
        "ci-assign-id",
        "--base",
        selected_base.as_str(),
        "--dry-run",
        "--json",
    ];
    let absolute_workspace = workspace.to_str().unwrap();
    let mut unrelated_args = command.to_vec();
    unrelated_args.extend(["--workspace", absolute_workspace]);
    let run_preview_readonly_with_pathspec =
        |cwd: &Path, args: &[&str], inherit_icase_pathspecs| {
            let artifact_bytes = artifact_tree(&workspace.join(".forgeplan"));
            let index = fs::read(repository.join(".git/index")).unwrap();
            let raw_head = fs::read(repository.join(".git/HEAD")).unwrap();
            let head = git_output(&repository, &home, &["rev-parse", "HEAD"]);
            let refs = git_output(
                &repository,
                &home,
                &["for-each-ref", "--format=%(refname)=%(objectname)"],
            );
            let fetch_head = fs::read(repository.join(".git/FETCH_HEAD")).ok();
            let output = run_with_pathspec_environment(cwd, &home, args, inherit_icase_pathspecs);
            assert_eq!(
                artifact_tree(&workspace.join(".forgeplan")),
                artifact_bytes,
                "preview must not rewrite artifacts"
            );
            assert_eq!(
                fs::read(repository.join(".git/index")).unwrap(),
                index,
                "preview must not update the index"
            );
            assert_eq!(fs::read(repository.join(".git/HEAD")).unwrap(), raw_head);
            assert_eq!(git_output(&repository, &home, &["rev-parse", "HEAD"]), head);
            assert_eq!(
                git_output(
                    &repository,
                    &home,
                    &["for-each-ref", "--format=%(refname)=%(objectname)"]
                ),
                refs
            );
            assert_eq!(
                fs::read(repository.join(".git/FETCH_HEAD")).ok(),
                fetch_head
            );
            output
        };
    let run_preview_readonly =
        |cwd: &Path, args: &[&str]| run_preview_readonly_with_pathspec(cwd, args, false);
    let unrelated_output = run_preview_readonly(&unrelated, &unrelated_args);
    assert_eq!(
        unrelated_output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&unrelated_output.stderr)
    );
    let nested_output = run_preview_readonly(&workspace, &command);
    assert_eq!(
        nested_output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&nested_output.stderr)
    );
    let unrelated_json: Value = serde_json::from_slice(&unrelated_output.stdout).unwrap();
    let nested_json: Value = serde_json::from_slice(&nested_output.stdout).unwrap();
    let assignments_with_relative_paths = |json: &Value, root: &Path| {
        let canonical_root = fs::canonicalize(root).unwrap();
        json["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let mut row = row.clone();
                let path = fs::canonicalize(Path::new(row["path"].as_str().unwrap())).unwrap();
                let relative = path
                    .strip_prefix(&canonical_root)
                    .expect("reported assignment path must be within the workspace");
                row["path"] = relative.display().to_string().into();
                row
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        assignments_with_relative_paths(&unrelated_json, &workspace),
        assignments_with_relative_paths(&nested_json, &workspace)
    );
    let pathspec_output = run_preview_readonly_with_pathspec(&unrelated, &unrelated_args, true);
    assert_eq!(
        pathspec_output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&pathspec_output.stderr)
    );
    let pathspec_json: Value = serde_json::from_slice(&pathspec_output.stdout).unwrap();
    assert_eq!(
        assignments_with_relative_paths(&unrelated_json, &workspace),
        assignments_with_relative_paths(&pathspec_json, &workspace),
        "inherited pathspec controls must not alter preview tree lookups"
    );
    let assignments = unrelated_json["assignments"].as_array().unwrap();
    let assignment = |slug: &str| {
        assignments
            .iter()
            .find(|row| row["slug"] == slug)
            .unwrap_or_else(|| panic!("missing assignment for {slug}: {assignments:?}"))
    };
    assert_eq!(
        assignment("evid-ordinary")["action"],
        "skipped_already_assigned"
    );
    assert_eq!(
        assignment("evid-ordinary")["max_in_base"],
        7,
        "the selected nested base, not root/sibling/origin-dev, sets the floor"
    );

    assert_eq!(assignment("evid-self-match")["action"], "would_assign");
    assert_eq!(
        assignment("evid-self-match")["max_in_base"],
        7,
        "worktree 6/4 and origin/dev 154/13 must not set the selected-base floor"
    );
    assert_eq!(assignment("evid-self-match")["assigned_number"], 8);
    assert_eq!(assignment("prd-selected-floor")["action"], "would_assign");
    assert_eq!(assignment("prd-selected-floor")["max_in_base"], 7);
    assert_eq!(assignment("prd-selected-floor")["assigned_number"], 8);
    assert!(unrelated_json["collisions"].as_array().unwrap().is_empty());

    #[cfg(unix)]
    {
        let alias = temp.path().join("workspace alias");
        std::os::unix::fs::symlink(&workspace, &alias).unwrap();
        let mut alias_args = command.to_vec();
        alias_args.extend(["--workspace", alias.to_str().unwrap()]);
        let alias_output = run_preview_readonly(&unrelated, &alias_args);
        assert_eq!(
            alias_output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&alias_output.stderr)
        );
        let alias_json: Value = serde_json::from_slice(&alias_output.stdout).unwrap();
        assert_eq!(
            assignments_with_relative_paths(&alias_json, &alias),
            assignments_with_relative_paths(&unrelated_json, &workspace)
        );
    }

    fs::write(&legacy_path, &legacy).unwrap();
    let workspace_tree_before = artifact_tree(&workspace.join(".forgeplan"));
    let legacy_output = run_preview_readonly(&unrelated, &unrelated_args);
    assert_eq!(
        legacy_output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&legacy_output.stderr)
    );
    let legacy_json: Value = serde_json::from_slice(&legacy_output.stdout).unwrap();
    let legacy_assignment = legacy_json["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "evid-legacy")
        .expect("restored legacy artifact is present in the preview");
    assert_eq!(legacy_assignment["action"], "skipped_already_assigned");

    let duplicate_path = workspace.join(".forgeplan/evidence/duplicate-legacy.md");
    fs::write(&duplicate_path, legacy.as_bytes()).unwrap();
    let duplicate_blob_path = temp.path().join("duplicate-assigned-artifact.md");
    fs::write(&duplicate_blob_path, legacy.as_bytes()).unwrap();
    let duplicate_blob_oid = String::from_utf8_lossy(&git_output(
        &repository,
        &home,
        &["hash-object", "-w", duplicate_blob_path.to_str().unwrap()],
    ))
    .trim()
    .to_owned();
    let duplicate_cacheinfo = format!(
        "100644,{duplicate_blob_oid},nested workspace/.forgeplan/evidence/duplicate-legacy.md"
    );
    fixture_git(
        &repository,
        &home,
        &["update-index", "--add", "--cacheinfo", &duplicate_cacheinfo],
    );
    fixture_git(
        &repository,
        &home,
        &["commit", "-qm", "add duplicate assigned slug claim"],
    );
    let duplicate_commit =
        String::from_utf8_lossy(&git_output(&repository, &home, &["rev-parse", "HEAD"]))
            .trim()
            .to_owned();
    fixture_git(
        &repository,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &duplicate_commit],
    );
    let duplicate_output = run_preview_readonly(&unrelated, &unrelated_args);
    assert_eq!(
        duplicate_output.status.code(),
        Some(4),
        "two unchanged preassigned workspace files cannot claim the same canonical key"
    );
    fixture_git(
        &repository,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &upstream],
    );
    fs::remove_file(&duplicate_path).unwrap();

    let changed_legacy = artifact("EVID-154", "evid-legacy", "154", "Legacy body changed.");
    fs::write(&legacy_path, &changed_legacy).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4),
        "divergent legacy filename requires its exact committed bytes"
    );
    fs::write(&legacy_path, &legacy).unwrap();

    let cleared_legacy = artifact("EVID-154", "evid-legacy", "null", "Cleared assignment.");
    fs::write(&legacy_path, &cleared_legacy).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4),
        "clearing a committed assignment must not make it assignable again"
    );
    fs::write(&legacy_path, &legacy).unwrap();

    #[cfg(unix)]
    {
        let outside = temp.path().join("cleared-assignment-symlink.md");
        fs::write(&outside, &cleared_legacy).unwrap();
        fs::remove_file(&legacy_path).unwrap();
        std::os::unix::fs::symlink(&outside, &legacy_path).unwrap();
        assert_eq!(
            run_preview_readonly(&unrelated, &unrelated_args)
                .status
                .code(),
            Some(4),
            "a symlink cannot turn a cleared committed assignment into an absent identity"
        );
        fs::remove_file(&legacy_path).unwrap();
        fs::write(&legacy_path, &legacy).unwrap();
    }

    let changed_number = artifact("EVID-006", "evid-ordinary", "8", "Changed assigned number.");
    fs::write(&ordinary_path, &changed_number).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4)
    );
    fs::write(&ordinary_path, &changed_ordinary).unwrap();

    let new_preassignment = workspace.join(".forgeplan/evidence/evid-new-preassignment.md");
    fs::write(
        &new_preassignment,
        artifact(
            "EVID-012",
            "evid-new-preassignment",
            "12",
            "New preassignment.",
        ),
    )
    .unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4)
    );
    fs::remove_file(&new_preassignment).unwrap();

    let moved_legacy_path = workspace.join(".forgeplan/evidence/moved-legacy.md");
    fs::rename(&legacy_path, &moved_legacy_path).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4)
    );
    fs::rename(&moved_legacy_path, &legacy_path).unwrap();

    let case_only_path = workspace.join(".forgeplan/evidence/evid-154 legacy Ω.md");
    let case_rename_path = workspace.join(".forgeplan/evidence/case-rename-intermediate.md");
    fs::rename(&legacy_path, &case_rename_path).unwrap();
    fs::rename(&case_rename_path, &case_only_path).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4),
        "case-only filename changes cannot establish committed identity"
    );
    fs::rename(&case_only_path, &case_rename_path).unwrap();
    fs::rename(&case_rename_path, &legacy_path).unwrap();

    #[cfg(unix)]
    {
        let outside = temp.path().join("outside-artifact.md");
        fs::write(&outside, &legacy).unwrap();
        fs::remove_file(&legacy_path).unwrap();
        std::os::unix::fs::symlink(&outside, &legacy_path).unwrap();
        assert_eq!(
            run_preview_readonly(&unrelated, &unrelated_args)
                .status
                .code(),
            Some(4)
        );
        fs::remove_file(&legacy_path).unwrap();
        fs::write(&legacy_path, &legacy).unwrap();
    }

    let note_path = workspace.join(".forgeplan/notes/NOTE-002-preassign.md");
    fs::write(&note_path, other_workspace_note).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(4),
        "root/sibling blobs cannot establish identity for an empty nested kind listing"
    );
    fixture_git(
        &repository,
        &home,
        &["update-ref", "-d", "refs/remotes/origin/dev"],
    );
    let without_tracking_ref = run_preview_readonly(&unrelated, &unrelated_args);
    assert_eq!(without_tracking_ref.status.code(), Some(0));
    let no_tracking_json: Value = serde_json::from_slice(&without_tracking_ref.stdout).unwrap();
    assert!(
        no_tracking_json["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["slug"] == "note-preassigned"
                && row["action"] == "skipped_already_assigned")
    );
    fixture_git(
        &repository,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &upstream],
    );
    fs::remove_file(&note_path).unwrap();

    let duplicate = workspace.join(".forgeplan/evidence/evid-self-match-copy.md");
    fs::write(&duplicate, &unassigned).unwrap();
    assert_eq!(
        run_preview_readonly(&unrelated, &unrelated_args)
            .status
            .code(),
        Some(1)
    );
    fs::remove_file(&duplicate).unwrap();

    #[cfg(unix)]
    {
        let forgeplan_dir = workspace.join(".forgeplan");
        let saved_forgeplan = workspace.join(".forgeplan.saved");
        fs::rename(&forgeplan_dir, &saved_forgeplan).unwrap();
        std::os::unix::fs::symlink(&saved_forgeplan, &forgeplan_dir).unwrap();
        assert_eq!(
            run_preview_readonly(&unrelated, &unrelated_args)
                .status
                .code(),
            Some(4),
            "a symlinked workspace artifact root must not establish identity"
        );
        fs::remove_file(&forgeplan_dir).unwrap();
        fs::rename(&saved_forgeplan, &forgeplan_dir).unwrap();

        let evidence_dir = forgeplan_dir.join("evidence");
        let saved_evidence = forgeplan_dir.join("evidence.saved");
        fs::rename(&evidence_dir, &saved_evidence).unwrap();
        std::os::unix::fs::symlink(&saved_evidence, &evidence_dir).unwrap();
        assert_eq!(
            run_preview_readonly(&unrelated, &unrelated_args)
                .status
                .code(),
            Some(4),
            "a symlinked kind directory must not establish identity"
        );
        fs::remove_file(&evidence_dir).unwrap();
        fs::rename(&saved_evidence, &evidence_dir).unwrap();

        let outside = temp.path().join("committed-symlink-target.md");
        fs::write(&outside, &legacy).unwrap();
        let blob_oid = String::from_utf8_lossy(&git_output(
            &repository,
            &home,
            &["hash-object", "-w", outside.to_str().unwrap()],
        ))
        .trim()
        .to_owned();
        let cacheinfo =
            format!("120000,{blob_oid},nested workspace/.forgeplan/evidence/EVID-154 Legacy Ω.md");
        fixture_git(
            &repository,
            &home,
            &["update-index", "--add", "--cacheinfo", &cacheinfo],
        );
        fixture_git(
            &repository,
            &home,
            &["commit", "-qm", "commit symlink artifact"],
        );
        let symlink_commit =
            String::from_utf8_lossy(&git_output(&repository, &home, &["rev-parse", "HEAD"]))
                .trim()
                .to_owned();
        fixture_git(
            &repository,
            &home,
            &["update-ref", "refs/remotes/origin/dev", &symlink_commit],
        );
        fs::remove_file(&legacy_path).unwrap();
        fs::write(&legacy_path, &legacy).unwrap();
        assert_eq!(
            run_preview_readonly(&unrelated, &unrelated_args)
                .status
                .code(),
            Some(4),
            "a committed symlink cannot authorize a regular worktree file"
        );
        fixture_git(
            &repository,
            &home,
            &["update-ref", "refs/remotes/origin/dev", &upstream],
        );
    }

    assert_eq!(
        fs::read(&ordinary_path).unwrap(),
        changed_ordinary.as_bytes()
    );
    assert_eq!(fs::read(&legacy_path).unwrap(), legacy.as_bytes());
    assert_eq!(fs::read(&unassigned_path).unwrap(), unassigned.as_bytes());
    assert_eq!(
        artifact_tree(&workspace.join(".forgeplan")),
        workspace_tree_before
    );
}

#[test]
fn ci_assignment_preview_accepts_exact_legacy_blob_without_mutating_git_state() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    let origin = temp.path().join("origin.git");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    fixture_git(
        temp.path(),
        &home,
        &[
            "init",
            "--bare",
            "--quiet",
            "--initial-branch=dev",
            origin.to_str().unwrap(),
        ],
    );
    init(&root, &home);
    fixture_git(&root, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(
        &root,
        &home,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );

    let base_path = root.join(".forgeplan/evidence/EVID-001-anchor.md");
    let base_bytes = b"---\nid: EVID-001\nkind: evidence\nstatus: draft\ntitle: Anchor\nslug: evid-anchor\npredicted_number: 1\nassigned_number: 1\ndepth: standard\n---\n\nAnchor evidence.\n";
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
            "baseline",
        ],
    );
    let selected_base = String::from_utf8_lossy(&git_output(&root, &home, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned();

    let candidate_path = root.join(
        ".forgeplan/evidence/EVID-154-adr-020-shipped-terminal-status-evidence-excluded-from-r-eff-min-3-surfaces-tested-prd-177-chain-recovers.md",
    );
    let candidate_bytes = b"---\nid: EVID-154\nkind: evidence\nstatus: draft\ntitle: Legacy evidence path\nslug: evid-adr-020-shipped-terminal-status-evidence-excluded-from-r-eff-min-3\npredicted_number: 154\nassigned_number: 154\ndepth: standard\n---\n\nPreviously numbered artifact.\n";
    fs::write(&candidate_path, candidate_bytes).unwrap();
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
            "published legacy artifact",
        ],
    );
    fixture_git(&root, &home, &["push", "-u", "origin", "dev"]);
    fixture_git(
        &root,
        &home,
        &["update-ref", "refs/remotes/origin/dev", "HEAD"],
    );

    let index_before = fs::read(root.join(".git/index")).unwrap();
    let refs_before = git_output(
        &root,
        &home,
        &["for-each-ref", "--format=%(refname)=%(objectname)"],
    );
    let head_before = git_output(&root, &home, &["rev-parse", "HEAD"]);
    let fetch_head = root.join(".git/FETCH_HEAD");
    let fetch_head_before = fs::read(&fetch_head).ok();
    let artifact_tree_before = artifact_tree(&root.join(".forgeplan"));

    let output = run(
        &root,
        &home,
        &[
            "ci-assign-id",
            "--base",
            &selected_base,
            "--dry-run",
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
    assert_eq!(document["dry_run"], true);
    assert_eq!(document["pr"], 0);
    assert!(
        document["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["slug"]
                == "evid-adr-020-shipped-terminal-status-evidence-excluded-from-r-eff-min-3"
                && row["assigned_number"] == 154
                && row["action"] == "skipped_already_assigned"),
        "byte-identical legacy artifact on local origin/dev should be a no-op"
    );
    assert!(document["collisions"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(&candidate_path).unwrap(), candidate_bytes);
    assert_eq!(
        artifact_tree(&root.join(".forgeplan")),
        artifact_tree_before
    );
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
        git_output(&root, &home, &["rev-parse", "HEAD"]),
        head_before
    );
    fixture_git(
        &root,
        &home,
        &["update-ref", "refs/remotes/origin/dev", &selected_base],
    );
    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        failure["error"]
            .as_str()
            .is_some_and(|message| message.starts_with("CRIT-2 invariant violation:")),
        "selected-base membership must not substitute for origin/dev lineage: {failure}"
    );
    fixture_git(
        &root,
        &home,
        &["update-ref", "refs/remotes/origin/dev", "HEAD"],
    );

    assert_eq!(fs::read(fetch_head).ok(), fetch_head_before);

    let apply_output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", &selected_base, "--json"],
    );
    assert_eq!(apply_output.status.code(), Some(4));
    let apply_failure: Value = serde_json::from_slice(&apply_output.stdout).unwrap();
    assert!(
        apply_failure["error"]
            .as_str()
            .is_some_and(|message| message.starts_with("CRIT-2 invariant violation:")),
        "apply must keep rejecting the legacy preassignment: {apply_failure}"
    );
    assert_eq!(fs::read(&candidate_path).unwrap(), candidate_bytes);

    let changed_bytes = b"---\nid: EVID-154\nkind: evidence\nstatus: draft\ntitle: Legacy evidence path\nslug: evid-adr-020-shipped-terminal-status-evidence-excluded-from-r-eff-min-3\npredicted_number: 154\nassigned_number: 154\ndepth: standard\n---\n\nChanged after publication.\n";
    fs::write(&candidate_path, changed_bytes).unwrap();
    let output = run(
        &root,
        &home,
        &[
            "ci-assign-id",
            "--base",
            &selected_base,
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        failure["error"]
            .as_str()
            .is_some_and(|message| message.starts_with("CRIT-2 invariant violation:")),
        "changed bytes must remain an invariant violation: {failure}"
    );
    assert_eq!(fs::read(&candidate_path).unwrap(), changed_bytes);

    fs::write(&candidate_path, candidate_bytes).unwrap();
    let moved_path = root.join(".forgeplan/evidence/legacy-copy.md");
    fs::rename(&candidate_path, &moved_path).unwrap();
    let output = run(
        &root,
        &home,
        &[
            "ci-assign-id",
            "--base",
            &selected_base,
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(4));
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        failure["error"]
            .as_str()
            .is_some_and(|message| message.starts_with("CRIT-2 invariant violation:")),
        "moved bytes must remain an invariant violation: {failure}"
    );
    assert_eq!(fs::read(&moved_path).unwrap(), candidate_bytes);
}

#[test]
fn ci_assignment_preview_skips_only_exact_unchanged_unassigned_base_blob() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().join("project");
    let home = temp.path().join("home");
    let origin = temp.path().join("origin.git");
    let writer = temp.path().join("writer");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    fixture_git(
        temp.path(),
        &home,
        &[
            "init",
            "--bare",
            "--quiet",
            "--initial-branch=dev",
            origin.to_str().unwrap(),
        ],
    );
    init(&root, &home);
    fixture_git(&root, &home, &["init", "-q", "--initial-branch=dev"]);
    fixture_git(
        &root,
        &home,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );

    let anchor_path = root.join(".forgeplan/evidence/EVID-233-anchor.md");
    let anchor_bytes = b"---\nid: EVID-233\nkind: evidence\nstatus: draft\ntitle: Anchor\nslug: evid-anchor\npredicted_number: 233\nassigned_number: 233\ndepth: standard\n---\n\nAnchor evidence.\n";
    let candidate_path =
        root.join(".forgeplan/evidence/evid-managed-mcp-get-list-publication-6e27490a05.md");
    let candidate_bytes = b"---\nid: EVID-234\nkind: evidence\nstatus: draft\ntitle: MCP publication\nslug: evid-managed-mcp-get-list-publication-6e27490a05\npredicted_number: 234\nassigned_number: null\ndepth: standard\n---\n\nUnassigned published artifact.\n";
    fs::write(&anchor_path, anchor_bytes).unwrap();
    fs::write(&candidate_path, candidate_bytes).unwrap();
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
            "publish unassigned artifact",
        ],
    );
    fixture_git(&root, &home, &["push", "-u", "origin", "dev"]);
    fixture_git(
        &root,
        &home,
        &["update-ref", "refs/remotes/origin/dev", "HEAD"],
    );

    let index_before = fs::read(root.join(".git/index")).unwrap();
    let refs_before = git_output(
        &root,
        &home,
        &["for-each-ref", "--format=%(refname)=%(objectname)"],
    );
    let head_before = git_output(&root, &home, &["rev-parse", "HEAD"]);
    let fetch_head = root.join(".git/FETCH_HEAD");
    let fetch_head_before = fs::read(&fetch_head).ok();
    let artifact_tree_before = artifact_tree(&root.join(".forgeplan"));

    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        document["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |row| row["slug"] == "evid-managed-mcp-get-list-publication-6e27490a05"
                    && row["assigned_number"] == 234
                    && row["action"] == "would_assign"
            ),
        "unchanged unassigned base artifact should remain an ordinary preview assignment"
    );
    assert!(document["collisions"].as_array().unwrap().is_empty());
    assert_eq!(fs::read(&candidate_path).unwrap(), candidate_bytes);
    assert_eq!(
        artifact_tree(&root.join(".forgeplan")),
        artifact_tree_before
    );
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
        git_output(&root, &home, &["rev-parse", "HEAD"]),
        head_before
    );
    let edited_anchor_bytes = b"---\nid: EVID-233\nkind: evidence\nstatus: draft\ntitle: Anchor\nslug: evid-anchor\npredicted_number: 233\nassigned_number: 233\ndepth: standard\n---\n\nEdited body with the same assigned identity.\n";
    fs::write(&anchor_path, edited_anchor_bytes).unwrap();
    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "body-only edits preserve a matching assigned identity"
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        document["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["slug"] == "evid-anchor" && row["action"] == "skipped_already_assigned"),
        "prior assigned identity should be skipped after body-only edits"
    );
    fs::write(&anchor_path, anchor_bytes).unwrap();

    let newly_assigned_bytes = b"---\nid: EVID-234\nkind: evidence\nstatus: draft\ntitle: MCP publication\nslug: evid-managed-mcp-get-list-publication-6e27490a05\npredicted_number: 234\nassigned_number: 234\ndepth: standard\n---\n\nUnassigned published artifact.\n";
    fs::write(&candidate_path, newly_assigned_bytes).unwrap();
    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(output.status.code(), Some(4));
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        failure["error"]
            .as_str()
            .is_some_and(|message| message.starts_with("CRIT-2 invariant violation:")),
        "new assigned_number must not inherit identity from an unassigned published blob: {failure}"
    );
    fs::write(&candidate_path, candidate_bytes).unwrap();

    let duplicate_path =
        root.join(".forgeplan/evidence/evid-managed-mcp-get-list-publication-6e27490a05-copy.md");
    fs::write(
        &duplicate_path,
        b"---\nid: EVID-235\nkind: evidence\nstatus: draft\ntitle: Duplicate MCP publication\nslug: evid-managed-mcp-get-list-publication-6e27490a05\npredicted_number: 235\nassigned_number: null\ndepth: standard\n---\n\nDuplicate workspace claim.\n",
    )
    .unwrap();
    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let failure: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failure["summary"]["exit_code"], 1);
    assert_eq!(failure["collisions"].as_array().unwrap().len(), 2);
    fs::remove_file(duplicate_path).unwrap();

    assert_eq!(fs::read(&fetch_head).ok(), fetch_head_before);

    let changed_bytes = b"---\nid: EVID-234\nkind: evidence\nstatus: draft\ntitle: MCP publication\nslug: evid-managed-mcp-get-list-publication-6e27490a05\npredicted_number: 234\nassigned_number: null\ndepth: standard\n---\n\nChanged after publication.\n";
    fs::write(&candidate_path, changed_bytes).unwrap();
    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["summary"]["exit_code"], 1);
    assert_eq!(document["collisions"].as_array().unwrap().len(), 1);
    fs::write(&candidate_path, candidate_bytes).unwrap();

    fixture_git(
        temp.path(),
        &home,
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            writer.to_str().unwrap(),
        ],
    );
    let other_path =
        writer.join(".forgeplan/evidence/EVID-999-managed-mcp-get-list-publication-6e27490a05.md");
    fs::write(&other_path, candidate_bytes).unwrap();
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
            "add another matching base path",
        ],
    );
    fixture_git(&writer, &home, &["push", "origin", "dev"]);
    fixture_git(&root, &home, &["fetch", "--quiet", "origin", "dev"]);

    let output = run(
        &root,
        &home,
        &["ci-assign-id", "--base", "HEAD", "--dry-run", "--json"],
    );
    assert_eq!(output.status.code(), Some(1));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["summary"]["exit_code"], 1);
    let collisions = document["collisions"].as_array().unwrap();
    assert_eq!(collisions.len(), 1);
    assert_eq!(
        collisions[0]["conflicts_with_base_path"],
        ".forgeplan/evidence/EVID-999-managed-mcp-get-list-publication-6e27490a05.md"
    );
    assert_eq!(fs::read(&candidate_path).unwrap(), candidate_bytes);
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
    fixture_git(
        temp.path(),
        &home,
        &[
            "init",
            "--bare",
            "--quiet",
            "--initial-branch=dev",
            origin.to_str().unwrap(),
        ],
    );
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

    fixture_git(
        temp.path(),
        &home,
        &[
            "clone",
            "--quiet",
            origin.to_str().unwrap(),
            writer.to_str().unwrap(),
        ],
    );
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
        &["ci-assign-id", "--dry-run", "--pr", "507", "--json"],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["base"], "origin/dev");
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

    // The local tracking ref is newer than HEAD; a same-name tag points back
    // to HEAD and must not shadow the exact tracking ref in the default base.
    fixture_git(&root, &home, &["fetch", "--quiet", "origin", "dev"]);
    fixture_git(&root, &home, &["tag", "refs/remotes/origin/dev", "HEAD"]);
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
    let output = run(&root, &home, &["ci-assign-id", "--dry-run", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["base"], "origin/dev");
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
                && assignment["max_in_base"] == 2
                && assignment["assigned_number"] == 3
                && assignment["action"] == "would_assign"),
        "the default numeric floor must come from the exact local origin/dev ref"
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
        let dir = root.join(".forgeplan").join("prds");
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
        let dir = root.join(".forgeplan").join("prds");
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
