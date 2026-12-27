//! E2E for `forgeplan constellation get KEY@qualifier --snapshot <id>`.
//!
//! The contract under test: `parse_qualified_ref` already splits `KEY@q`
//! before the snapshot arm runs — the qualifier must narrow the pinned
//! source set exactly as it does the live one. A qualifier that names no
//! pinned entry errors; it never widens silently back to every source.
//! HOME is pinned so the per-user registry is hermetic, matching
//! `cli_constellation_rebind.rs`.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn forgeplan() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

/// Pin HOME (and the Windows/XDG twins) so `dirs::home_dir()` — and with
/// it the constellation registry — is the test's own directory.
fn home_env<'a>(cmd: &'a mut Command, home: &Path) -> &'a mut Command {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_DATA_HOME", home)
}

fn constellation(home: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    let mut full = vec!["constellation"];
    full.extend_from_slice(args);
    home_env(forgeplan().args(&full), home).assert()
}

/// A git checkout holding a `.forgeplan` with one ADR — the only shape a
/// snapshot can pin. `title` lands in the file bytes, so each source's
/// answer at the same `ADR-001` id is distinguishable by content.
fn snapshot_source(root: &Path, home: &Path, title: &str) {
    std::fs::create_dir_all(root).unwrap();
    home_env(forgeplan().args(["init", "-y"]), home)
        .current_dir(root)
        .assert()
        .success();
    home_env(forgeplan().args(["new", "adr", title]), home)
        .current_dir(root)
        .assert()
        .success();
    // The lance tables are derived state — they must not inflate the
    // pinned tree (or a later `.git` object count).
    std::fs::write(root.join(".gitignore"), ".forgeplan/lance/\n").unwrap();
    let git = |args: &[&str]| {
        home_env(Command::new("git").arg("-C").arg(root).args(args), home)
            .assert()
            .success();
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@t"]);
    git(&["config", "user.name", "t"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "init"]);
}

fn workspace_image(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn visit(root: &Path, dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
        if !dir.is_dir() {
            return;
        }
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, files);
            } else if path.is_file() {
                files.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(path).unwrap(),
                ));
            }
        }
    }

    let mut files = Vec::new();
    visit(root, root, &mut files);
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}

#[test]
fn doctor_reports_invalid_config_reason_without_leaking_source_details() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let invalid_root = tmp.path().join("invalid-source");
    let type_invalid_root = tmp.path().join("type-invalid-source");
    let healthy_root = tmp.path().join("healthy-source");
    std::fs::create_dir_all(&home).unwrap();
    snapshot_source(&invalid_root, &home, "Invalid source");
    snapshot_source(&type_invalid_root, &home, "Type-invalid source");
    snapshot_source(&healthy_root, &home, "Healthy source");

    let invalid_workspace = invalid_root.join(".forgeplan");
    let type_invalid_workspace = type_invalid_root.join(".forgeplan");
    let healthy_workspace = healthy_root.join(".forgeplan");
    let canonical_invalid_root = invalid_root.canonicalize().unwrap();
    let canonical_type_invalid_root = type_invalid_root.canonicalize().unwrap();
    let canonical_healthy_root = healthy_root.canonicalize().unwrap();
    let invalid_source_id = forgeplan_core::constellation::federation::spec_source_id(
        &forgeplan_core::constellation::federation::SourceSpec::new(invalid_workspace.clone()),
    )
    .unwrap();
    let type_invalid_source_id = forgeplan_core::constellation::federation::spec_source_id(
        &forgeplan_core::constellation::federation::SourceSpec::new(type_invalid_workspace.clone()),
    )
    .unwrap();
    let healthy_source_id = forgeplan_core::constellation::federation::spec_source_id(
        &forgeplan_core::constellation::federation::SourceSpec::new(healthy_workspace.clone()),
    )
    .unwrap();
    let registry_file = forgeplan_core::constellation::registry::registry_path(&home);
    constellation(&home, &["create", "doctor-check"]).success();
    for workspace in [
        &invalid_workspace,
        &type_invalid_workspace,
        &healthy_workspace,
    ] {
        constellation(
            &home,
            &["add", workspace.to_str().unwrap(), "--to", "doctor-check"],
        )
        .success();
    }

    let sentinel = "CONFIG_SECRET_SENTINEL_587";
    let type_sentinel = "TYPE_INVALID_CONFIG_SENTINEL_587";
    let malformed_config = format!("config_value: [{sentinel}");
    let raw_parser_error = serde_yaml::from_str::<serde_yaml::Value>(&malformed_config)
        .unwrap_err()
        .to_string();
    std::fs::write(invalid_workspace.join("config.yaml"), &malformed_config).unwrap();
    std::fs::write(
        type_invalid_workspace.join("config.yaml"),
        format!("embedding:\n  chunk_size: {type_sentinel}\n"),
    )
    .unwrap();
    std::fs::write(
        healthy_workspace.join("adrs/ADR-200-healthy.md"),
        "---\nid: ADR-200\nkind: adr\nstatus: accepted\ntitle: Healthy hit\n---\n\nhealthyneedle survives\n",
    )
    .unwrap();

    let registry_before = std::fs::read(&registry_file).unwrap();
    let invalid_workspace_before = workspace_image(&invalid_workspace);
    let type_invalid_workspace_before = workspace_image(&type_invalid_workspace);
    let healthy_workspace_before = workspace_image(&healthy_workspace);

    let doctor = constellation(&home, &["doctor"]).success();
    let stdout = String::from_utf8_lossy(&doctor.get_output().stdout);
    let stderr = String::from_utf8_lossy(&doctor.get_output().stderr);
    let output = format!("{stdout}{stderr}");
    let lines: Vec<_> = stdout.lines().collect();
    for source_id in [&invalid_source_id, &type_invalid_source_id] {
        let header = format!("unavailable [doctor-check] {source_id} @ unknown");
        let unavailable_line = lines
            .iter()
            .position(|line| *line == header)
            .expect("each invalid source is associated with its exact src: id");
        let reason: serde_json::Value =
            serde_json::from_str(lines[unavailable_line + 1].trim()).unwrap();
        assert_eq!(
            reason,
            serde_json::json!({
                "class": "incomplete_content",
                "relative_path": null,
                "detail": "invalid workspace configuration"
            })
        );
    }
    assert!(lines.iter().any(|line| {
        line.starts_with(&format!("healthy [doctor-check] {healthy_source_id} @ "))
    }));
    assert!(
        !output.contains(canonical_invalid_root.to_str().unwrap()),
        "{output}"
    );
    assert!(
        !output.contains(canonical_type_invalid_root.to_str().unwrap()),
        "{output}"
    );
    assert!(
        !output.contains(canonical_healthy_root.to_str().unwrap()),
        "{output}"
    );
    assert!(!output.contains(&sentinel), "{output}");
    assert!(!output.contains(&type_sentinel), "{output}");
    assert!(!output.contains("config_value"), "{output}");
    assert!(!output.contains(&raw_parser_error), "{output}");
    assert!(!output.contains("invalid config.yaml"), "{output}");
    assert_eq!(registry_before, std::fs::read(&registry_file).unwrap());
    assert_eq!(
        invalid_workspace_before,
        workspace_image(&invalid_workspace)
    );
    assert_eq!(
        type_invalid_workspace_before,
        workspace_image(&type_invalid_workspace)
    );
    assert_eq!(
        healthy_workspace_before,
        workspace_image(&healthy_workspace)
    );

    let strict = constellation(&home, &["search", "healthyneedle", "--json"]).failure();
    let strict_json: serde_json::Value =
        serde_json::from_slice(&strict.get_output().stdout).unwrap();
    assert_eq!(
        strict_json,
        serde_json::json!({"ok": false, "error": "source_unavailable"})
    );

    let partial = constellation(
        &home,
        &["search", "healthyneedle", "--allow-partial", "--json"],
    )
    .success();
    let partial_json: serde_json::Value =
        serde_json::from_slice(&partial.get_output().stdout).unwrap();
    assert_eq!(partial_json["partial"], true);
    assert!(
        partial_json["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["title"] == "Healthy hit"),
        "{partial_json}"
    );
    assert_eq!(
        partial_json["failures"],
        serde_json::json!([
            {"path": ".", "reason": "source unavailable"},
            {"path": ".", "reason": "source unavailable"}
        ])
    );
    let partial_diagnostics = partial_json["diagnostics"]["sources"].as_array().unwrap();
    for source_id in [&invalid_source_id, &type_invalid_source_id] {
        let failed_source = partial_diagnostics
            .iter()
            .find(|source| source["source_id"] == *source_id)
            .expect("failed source diagnostics retain the source id");
        assert_eq!(
            failed_source["diagnostics"],
            serde_json::json!([{
                "class": "incomplete_content",
                "relative_path": null,
                "detail": "source unavailable"
            }])
        );
        assert!(
            !failed_source
                .to_string()
                .contains("invalid workspace configuration")
        );
        assert!(!failed_source.to_string().contains("config.yaml"));
    }
    assert!(
        partial_json["hits"].as_array().unwrap().iter().any(|hit| {
            hit["title"] == "Healthy hit"
                && hit["source"]["source_id"] == healthy_source_id
                && hit["relative_path"] == "adrs/ADR-200-healthy.md"
        }),
        "{partial_json}"
    );
    assert!(!partial_json.to_string().contains(&sentinel));
    assert!(!partial_json.to_string().contains("config.yaml"));
    assert!(
        !partial_json
            .to_string()
            .contains(invalid_root.to_str().unwrap())
    );
    assert!(
        !partial_json
            .to_string()
            .contains(type_invalid_root.to_str().unwrap())
    );
}

/// Two sources both claiming `ADR-001` at one snapshot: an unqualified
/// get is `ambiguous`, a path-fragment or `src:` qualifier answers only
/// the named source's pinned bytes, and an unknown qualifier fails.
#[test]
fn get_at_a_snapshot_honours_the_source_qualifier() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ws_alpha = tmp.path().join("src-alpha");
    let ws_beta = tmp.path().join("src-beta");
    std::fs::create_dir_all(&home).unwrap();
    snapshot_source(&ws_alpha, &home, "Alpha answer");
    snapshot_source(&ws_beta, &home, "Beta answer");

    constellation(&home, &["create", "demo"]).success();
    constellation(
        &home,
        &["add", &ws_alpha.join(".forgeplan").display().to_string()],
    )
    .success();
    constellation(
        &home,
        &["add", &ws_beta.join(".forgeplan").display().to_string()],
    )
    .success();

    let out = constellation(&home, &["snapshot"]).success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    let snap_id = stdout
        .split_whitespace()
        .nth(1)
        .expect("the snapshot output names its id")
        .to_string();
    assert!(snap_id.starts_with("snap-"), "{stdout}");

    // Unqualified: both sources claim ADR-001 — ambiguous, and the output
    // lists each claim's pinned `src:` id.
    let out = constellation(&home, &["get", "ADR-001", "--snapshot", &snap_id]).success();
    let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(stdout.contains("claimed by 2 sources"), "{stdout}");
    let beta_src = stdout
        .lines()
        .find(|l| l.contains("beta-answer"))
        .expect("the beta claim is listed")
        .trim()
        .trim_end_matches(')')
        .rsplit('(')
        .next()
        .unwrap()
        .trim()
        .to_string();
    assert!(beta_src.starts_with("src:"), "{beta_src}");
    let alpha_src = stdout
        .lines()
        .find(|l| l.contains("alpha-answer"))
        .expect("the alpha claim is listed")
        .trim()
        .trim_end_matches(')')
        .rsplit('(')
        .next()
        .unwrap()
        .trim()
        .to_string();

    // The `src:` qualifier is a PREFIX match on the pinned id — the same
    // `starts_with` reading `specs_matching` gives the live arm. The
    // shortest prefix that names beta alone narrows exactly like the full
    // id; the shared `src:` scheme prefix matches every pinned source, so
    // the read stays `ambiguous` rather than silently picking a winner.
    let prefix_len = (1..=beta_src.len())
        .find(|n| !alpha_src.starts_with(&beta_src[..*n]))
        .expect("two distinct src ids diverge");
    constellation(
        &home,
        &[
            "get",
            &format!("ADR-001@{}", &beta_src[..prefix_len]),
            "--snapshot",
            &snap_id,
        ],
    )
    .success()
    .stdout(predicate::str::contains("Beta answer"))
    .stdout(predicate::str::contains("Alpha answer").not());

    constellation(&home, &["get", "ADR-001@src:", "--snapshot", &snap_id])
        .success()
        .stdout(predicate::str::contains("claimed by 2 sources"));

    // A path-fragment qualifier answers only alpha's pinned bytes.
    constellation(&home, &["get", "ADR-001@src-alpha", "--snapshot", &snap_id])
        .success()
        .stdout(predicate::str::contains("Alpha answer"))
        .stdout(predicate::str::contains("Beta answer").not());

    // A pinned `src:` id qualifier answers only beta's pinned bytes.
    constellation(
        &home,
        &[
            "get",
            &format!("ADR-001@{beta_src}"),
            "--snapshot",
            &snap_id,
        ],
    )
    .success()
    .stdout(predicate::str::contains("Beta answer"))
    .stdout(predicate::str::contains("Alpha answer").not());

    // A nonmatching qualifier must fail closed with no checkout paths in the output.
    let missing = tmp.path().join("no-such-source");
    let qualified = format!("ADR-001@{}", missing.display());
    let args = ["get", &qualified, "--snapshot", &snap_id];
    constellation(&home, &args)
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::eq("Error: source_unavailable\n"));

    let machine = constellation(
        &home,
        &["get", &qualified, "--snapshot", &snap_id, "--json"],
    )
    .failure()
    .stderr(predicate::eq("Error: source_unavailable\n"));
    let body: serde_json::Value = serde_json::from_slice(&machine.get_output().stdout).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"ok": false, "error": "source_unavailable"})
    );
}

#[test]
fn live_and_snapshot_get_name_all_canonical_claimants_in_json_and_text() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("source");
    std::fs::create_dir_all(&home).unwrap();
    snapshot_source(&root, &home, "Unrelated decision");
    let fp = root.join(".forgeplan");
    for (file, id, title) in [
        ("ADR-101-first.md", "ADR-101", "First claimant"),
        ("ADR-102-second.md", "ADR-102", "Second claimant"),
    ] {
        std::fs::write(
            fp.join("adrs").join(file),
            format!(
                "---\nid: {id}\nslug: adr-shared\nkind: adr\nstatus: active\ntitle: {title}\n---\n\n{title} body.\n"
            ),
        )
        .unwrap();
    }
    for args in [
        vec!["add", "-A"],
        vec!["commit", "-qm", "collision fixture"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }
    constellation(&home, &["create", "demo"]).success();
    constellation(&home, &["add", fp.to_str().unwrap()]).success();
    let first_before = std::fs::read(fp.join("adrs/ADR-101-first.md")).unwrap();
    let second_before = std::fs::read(fp.join("adrs/ADR-102-second.md")).unwrap();
    let registry_file = forgeplan_core::constellation::registry::registry_path(&home);
    let registry_before = std::fs::read(&registry_file).unwrap();
    fn file_image(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        fn visit(root: &Path, dir: &Path, files: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
            if !dir.exists() {
                return;
            }
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, files);
                } else if path.is_file() {
                    files.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&path).unwrap(),
                    ));
                }
            }
        }
        let mut files = Vec::new();
        visit(root, root, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }
    let index_before = file_image(&fp.join("lance"));
    let doctor = constellation(&home, &["doctor"]).success();
    let diagnostic = String::from_utf8_lossy(&doctor.get_output().stdout);
    assert!(diagnostic.contains("searchable-conflicted"), "{diagnostic}");
    assert!(diagnostic.contains("adrs/ADR-101-first.md"), "{diagnostic}");
    assert!(
        diagnostic.contains("adrs/ADR-102-second.md"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("not_checked"), "{diagnostic}");
    assert!(
        diagnostic.contains("reconcile-ids --workspace . --check-only --json"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("Report only"), "{diagnostic}");
    assert!(
        diagnostic.contains("unavailable uniqueness control"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains(root.to_str().unwrap()));
    assert_eq!(
        first_before,
        std::fs::read(fp.join("adrs/ADR-101-first.md")).unwrap()
    );
    assert_eq!(
        second_before,
        std::fs::read(fp.join("adrs/ADR-102-second.md")).unwrap()
    );
    assert_eq!(registry_before, std::fs::read(registry_file).unwrap());
    assert_eq!(index_before, file_image(&fp.join("lance")));
    let snapshot = constellation(&home, &["snapshot"]).success();
    let stdout = String::from_utf8_lossy(&snapshot.get_output().stdout);
    let snapshot_id = stdout.split_whitespace().nth(1).unwrap();
    for snapshot in [None, Some(snapshot_id)] {
        let mut expected_group = None;
        for query in ["claimant", "unrelated", "no-such-result"] {
            let mut search_args = vec!["search", query, "--limit", "1", "--json"];
            if let Some(id) = snapshot {
                search_args.extend(["--snapshot", id]);
            }
            let search = constellation(&home, &search_args).success();
            let json: serde_json::Value =
                serde_json::from_slice(&search.get_output().stdout).unwrap();
            assert_eq!(json["diagnostics"]["version"], 1);
            let source = &json["diagnostics"]["sources"][0];
            assert_eq!(source["observed_group_count"], 1);
            assert!(
                source["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d["class"] == "canonical_collision"
                        && d["claimants"].as_array().unwrap().len() == 2)
            );
            let group = source["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .find(|diagnostic| diagnostic["class"] == "canonical_collision")
                .unwrap();
            assert_eq!(group["canonical_key"], "adr-shared");
            let claimants = group["claimants"].as_array().unwrap();
            for path in ["adrs/ADR-101-first.md", "adrs/ADR-102-second.md"] {
                assert!(
                    claimants
                        .iter()
                        .any(|claimant| claimant["relative_path"] == path)
                );
            }
            if let Some(expected) = &expected_group {
                assert_eq!(
                    group, expected,
                    "collision details must not depend on ranking"
                );
            } else {
                expected_group = Some(group.clone());
            }
            if query == "claimant" {
                assert_eq!(json["hits"][0]["conflicting"], true);
                assert_eq!(json["hits"][0]["source"]["path"], ".");
            } else if query == "unrelated" {
                assert_eq!(json["hits"].as_array().unwrap().len(), 1, "{json}");
                assert_ne!(json["hits"][0]["canonical_key"], "adr-shared");
                assert_eq!(json["hits"][0]["conflicting"], false);
            } else {
                assert!(json["hits"].as_array().unwrap().is_empty());
            }
            assert!(
                !String::from_utf8_lossy(&search.get_output().stdout)
                    .contains(root.to_str().unwrap())
            );
        }
        let mut args = vec!["get", "adr-shared"];
        if let Some(id) = snapshot {
            args.extend(["--snapshot", id]);
        }
        let human = constellation(&home, &args).code(4);
        let stderr = String::from_utf8_lossy(&human.get_output().stderr);
        for claimant in [
            "First claimant",
            "Second claimant",
            "adrs/ADR-101-first.md",
            "adrs/ADR-102-second.md",
        ] {
            assert!(stderr.contains(claimant), "{stderr}");
        }
        args.push("--json");
        let json = constellation(&home, &args).code(4);
        let response: serde_json::Value =
            serde_json::from_slice(&json.get_output().stdout).unwrap();
        assert_eq!(response["error"], "conflicting_canonical_key");
        assert_eq!(response["input"], "adr-shared");
        let candidates = response["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        for (id, title, path) in [
            ("ADR-101", "First claimant", "adrs/ADR-101-first.md"),
            ("ADR-102", "Second claimant", "adrs/ADR-102-second.md"),
        ] {
            assert!(candidates.iter().any(|candidate| {
                candidate["canonical_key"] == "adr-shared"
                    && candidate["display_id"] == id
                    && candidate["title"] == title
                    && candidate["relative_path"]
                        .as_str()
                        .is_some_and(|value| value != path && value.ends_with(path))
            }));
        }
    }
    assert_eq!(
        first_before,
        std::fs::read(fp.join("adrs/ADR-101-first.md")).unwrap()
    );
    assert_eq!(
        second_before,
        std::fs::read(fp.join("adrs/ADR-102-second.md")).unwrap()
    );
    assert_eq!(index_before, file_image(&fp.join("lance")));
}

#[test]
fn live_and_pinned_search_return_exact_four_hits_with_source_provenance() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    constellation(&home, &["create", "four"]).success();

    let first = tmp.path().join("source-first");
    let second = tmp.path().join("source-second");
    snapshot_source(&first, &home, "First seed");
    snapshot_source(&second, &home, "Second seed");
    let first_workspace = first.join(".forgeplan");
    let second_workspace = second.join(".forgeplan");
    let documents = [
        (
            &first_workspace,
            "adrs/ADR-101-first.md",
            "---\nid: ADR-101\nslug: adr-shared\nkind: adr\nstatus: accepted\ntitle: First same-key claimant\n---\n\nfederatedneedle first payload.\n",
        ),
        (
            &first_workspace,
            "adrs/ADR-102-second.md",
            "---\nid: ADR-102\nslug: adr-shared\nkind: adr\nstatus: accepted\ntitle: Second same-key claimant\n---\n\nfederatedneedle second payload.\n",
        ),
        (
            &first_workspace,
            "adrs/ADR-103-legacy.md",
            "---\nid: ADR-103\nkind: adr\nstatus: accepted\ntitle: Same-source legacy-key match\n---\n\nfederatedneedle third payload.\n",
        ),
        (
            &second_workspace,
            "adrs/ADR-103-overlap.md",
            "---\nid: ADR-103\nslug: adr-display-overlap\nkind: adr\nstatus: accepted\ntitle: Cross-project display overlap\n---\n\nfederatedneedle fourth payload.\n",
        ),
    ];
    for (workspace, relative, bytes) in documents {
        std::fs::write(workspace.join(relative), bytes).unwrap();
    }
    for root in [&first, &second] {
        home_env(
            Command::new("git").arg("-C").arg(root).args(["add", "-A"]),
            &home,
        )
        .assert()
        .success();
        home_env(
            Command::new("git").arg("-C").arg(root).args([
                "commit",
                "-qm",
                "add federation fixtures",
            ]),
            &home,
        )
        .assert()
        .success();
    }
    constellation(
        &home,
        &["add", first_workspace.to_str().unwrap(), "--to", "four"],
    )
    .success();
    constellation(
        &home,
        &["add", second_workspace.to_str().unwrap(), "--to", "four"],
    )
    .success();

    fn file_image(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn visit(root: &Path, dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, files);
                } else if path.is_file() {
                    files.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&path).unwrap(),
                    ));
                }
            }
        }
        let mut files = Vec::new();
        visit(root, root, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }
    let first_before = file_image(&first_workspace);
    let second_before = file_image(&second_workspace);
    let registry_path = forgeplan_core::constellation::registry::registry_path(&home);
    let registry_before = std::fs::read(&registry_path).unwrap();

    let live_human =
        constellation(&home, &["search", "federatedneedle", "--limit", "10"]).success();
    let live_text = String::from_utf8_lossy(&live_human.get_output().stdout);
    for (_, relative, _) in documents {
        assert!(live_text.contains(relative), "{live_text}");
    }

    let snapshot = constellation(&home, &["snapshot"]).success();
    let snapshot_stdout = String::from_utf8_lossy(&snapshot.get_output().stdout);
    let snapshot_id = snapshot_stdout.split_whitespace().nth(1).unwrap();
    let expected = [
        ("adr-shared", "adrs/ADR-101-first.md", "ADR-101", true),
        ("adr-shared", "adrs/ADR-102-second.md", "ADR-102", true),
        ("ADR-103", "adrs/ADR-103-legacy.md", "ADR-103", false),
        (
            "adr-display-overlap",
            "adrs/ADR-103-overlap.md",
            "ADR-103",
            false,
        ),
    ];
    let expected_pairs: std::collections::BTreeSet<_> = expected
        .iter()
        .map(|(key, path, _, _)| (*key, *path))
        .collect();
    let snapshot_lock_path = home
        .join(".forgeplan/snapshots")
        .join(format!("{snapshot_id}.yaml"));
    let lock: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(snapshot_lock_path).unwrap()).unwrap();
    let pinned_oids = lock["sources"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|source| source["git_oid"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(pinned_oids.len(), 2);
    let oid_for = |root: &Path| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let first_oid = oid_for(&first);
    let second_oid = oid_for(&second);
    let mut second_pin = None;
    for snapshot_id in [None, Some(snapshot_id)] {
        let mut human_args = vec!["search", "federatedneedle", "--limit", "10"];
        if let Some(id) = snapshot_id {
            human_args.extend(["--snapshot", id]);
        }
        let human = constellation(&home, &human_args).success();
        let text = String::from_utf8_lossy(&human.get_output().stdout);
        let lower = text.to_ascii_lowercase();
        assert!(lower.contains("collision"), "{text}");
        assert!(lower.contains("coverage"), "{text}");
        for (_, relative, _, _) in expected {
            assert!(text.contains(relative), "{text}");
        }

        let mut json_args = vec!["search", "federatedneedle", "--limit", "10", "--json"];
        if let Some(id) = snapshot_id {
            json_args.extend(["--snapshot", id]);
        }
        let output = constellation(&home, &json_args).success();
        let response: serde_json::Value =
            serde_json::from_slice(&output.get_output().stdout).unwrap();
        let hits = response["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 4, "{response}");
        let actual_pairs: std::collections::BTreeSet<_> = hits
            .iter()
            .map(|hit| {
                (
                    hit["canonical_key"].as_str().unwrap().to_string(),
                    hit["relative_path"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let expected_owned: std::collections::BTreeSet<_> = expected_pairs
            .iter()
            .map(|(key, path)| ((*key).to_string(), (*path).to_string()))
            .collect();
        assert_eq!(actual_pairs, expected_owned, "{response}");
        let mut versions_by_source = std::collections::BTreeMap::new();
        let actual_source_ids: std::collections::BTreeSet<_> = hits
            .iter()
            .map(|hit| {
                assert_eq!(hit["source"]["path"], ".");
                assert_eq!(
                    hit["source"]["channel"],
                    if snapshot_id.is_some() {
                        "pinned_git"
                    } else {
                        "markdown"
                    }
                );
                let version = hit["source"]["version_key"].as_str().unwrap();
                assert!(!version.is_empty());
                let source_id = hit["source"]["source_id"].as_str().unwrap().to_string();
                if let Some(previous) =
                    versions_by_source.insert(source_id.clone(), version.to_string())
                {
                    assert_eq!(previous, version);
                }
                if snapshot_id.is_some() {
                    let path = hit["relative_path"].as_str().unwrap();
                    let expected_oid = if path == "adrs/ADR-103-overlap.md" {
                        &second_oid
                    } else {
                        &first_oid
                    };
                    assert!(
                        version.starts_with(&format!("{expected_oid}:")),
                        "{path}: {version}"
                    );
                }
                source_id
            })
            .collect();
        assert_eq!(actual_source_ids.len(), 2, "{response}");
        for hit in hits {
            let path = hit["relative_path"].as_str().unwrap();
            let source_id = hit["source"]["source_id"].as_str().unwrap();
            let version = hit["source"]["version_key"].as_str().unwrap();
            let matching_lines: Vec<_> = text
                .lines()
                .filter(|line| {
                    line.contains(path) && line.contains(source_id) && line.contains(version)
                })
                .collect();
            assert_eq!(matching_lines.len(), 1, "{path}: {text}");
            let path = hit["relative_path"].as_str().unwrap();
            let (_, _, display_id, conflicting) = expected
                .iter()
                .find(|(_, candidate_path, _, _)| *candidate_path == path)
                .unwrap();
            assert_eq!(hit["display_id"], *display_id, "{hit}");
            assert_eq!(hit["conflicting"], *conflicting, "{hit}");
        }
        let source_for_path: std::collections::BTreeMap<_, _> = hits
            .iter()
            .map(|hit| {
                (
                    hit["relative_path"].as_str().unwrap(),
                    hit["source"]["source_id"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            source_for_path["adrs/ADR-101-first.md"],
            source_for_path["adrs/ADR-103-legacy.md"],
        );
        assert_ne!(
            source_for_path["adrs/ADR-101-first.md"],
            source_for_path["adrs/ADR-103-overlap.md"],
        );
        if snapshot_id.is_some() {
            second_pin = hits
                .iter()
                .find(|hit| hit["relative_path"] == "adrs/ADR-103-overlap.md")
                .map(|hit| hit["source"].clone());
        }
    }
    assert_eq!(first_before, file_image(&first_workspace));
    assert_eq!(second_before, file_image(&second_workspace));
    assert_eq!(registry_before, std::fs::read(registry_path).unwrap());

    let second_pin = second_pin.expect("successful read from the second pin");
    std::fs::remove_dir_all(&second_workspace).unwrap();
    let args = [
        "search",
        "federatedneedle",
        "--snapshot",
        snapshot_id,
        "--json",
    ];
    let strict = constellation(&home, &args).failure();
    let strict: serde_json::Value = serde_json::from_slice(&strict.get_output().stdout).unwrap();
    assert_eq!(
        strict,
        serde_json::json!({"ok": false, "error": "source_unavailable"})
    );
    let mut v2_args = args.to_vec();
    v2_args.push("--json-version=2");
    let strict = constellation(&home, &v2_args).failure();
    let strict: serde_json::Value = serde_json::from_slice(&strict.get_output().stdout).unwrap();
    assert_eq!(strict["ok"], false);
    assert_eq!(strict["error"]["code"], "constellation_source_unavailable");
    assert!(strict.get("result").is_none());
    assert!(!strict.to_string().contains("source-second"), "{strict}");

    let first_missing = |query, hits| {
        let mut args = vec![
            "search",
            query,
            "--snapshot",
            snapshot_id,
            "--allow-partial",
            "--json",
        ];
        let v1 = constellation(&home, &args).success();
        let v1: serde_json::Value = serde_json::from_slice(&v1.get_output().stdout).unwrap();
        args.push("--json-version=2");
        let v2 = constellation(&home, &args).success();
        let v2: serde_json::Value = serde_json::from_slice(&v2.get_output().stdout).unwrap();
        assert_eq!(
            v2,
            serde_json::json!({"ok": true, "result": &v1, "meta": {"v": 2}})
        );
        assert_eq!(v1["partial"], true);
        assert_eq!(v1["hits"].as_array().unwrap().len(), hits);
        assert_eq!(v1["sources"].as_array().unwrap().len(), 1);
        assert_eq!(
            v1["failures"],
            serde_json::json!([{"path": ".", "reason": "source unavailable"}])
        );
        assert!(!v1.to_string().contains("source-second"), "{v1}");
        v1["diagnostics"].clone()
    };
    let diagnostics = first_missing("federatedneedle", 3);
    assert_eq!(first_missing("no-such-result", 0), diagnostics);
    let entries = diagnostics["sources"].as_array().unwrap();
    assert_eq!(diagnostics["version"], 1);
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| entry["coverage"] == "complete" && entry["observed_group_count"] == 1)
    );
    let missing = entries
        .iter()
        .find(|entry| entry["coverage"] == "unavailable")
        .expect("outage is not a miss or an unpinned source");
    assert_eq!(
        *missing,
        serde_json::json!({
            "source_id": &second_pin["source_id"],
            "version": &second_pin["version_key"],
            "coverage": "unavailable",
            "observed_group_count": 0,
            "details_complete": false,
            "diagnostics": [{
                "class": "incomplete_content",
                "relative_path": null,
                "detail": "source unavailable",
            }],
        })
    );
}

#[test]
fn live_and_pinned_strict_partial_reads_preserve_diagnostics_and_do_not_write() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let required_root = tmp.path().join("required");
    let optional_root = tmp.path().join("optional");
    std::fs::create_dir_all(&home).unwrap();
    snapshot_source(&required_root, &home, "Coverage source");
    let required_workspace = required_root.join(".forgeplan");
    for (name, contents) in [
        (
            "ADR-101-first.md",
            "---\nid: ADR-101\nslug: adr-shared-key\nkind: adr\nstatus: accepted\ntitle: First claimant\n---\n\nclaimantneedle first\n",
        ),
        (
            "ADR-102-second.md",
            "---\nid: ADR-102\nslug: adr-shared-key\nkind: adr\nstatus: accepted\ntitle: Second claimant\n---\n\nclaimantneedle second\n",
        ),
        (
            "ADR-103-links.md",
            "---\nid: ADR-103\nkind: adr\nstatus: accepted\ntitle: Links warning\nlinks: invalid\n---\n\ndiagnosticneedle remains searchable\n",
        ),
    ] {
        std::fs::write(required_workspace.join("adrs").join(name), contents).unwrap();
    }
    std::fs::write(
        required_workspace.join("adrs/ADR-105-old.md"),
        "---\nid: ADR-105\nkind: adr\nstatus: accepted\ntitle: Old unrelated\n---\n\nrevisionneedle old\n",
    )
    .unwrap();
    std::fs::write(
        required_workspace.join("adrs/ADR-104-corrupt.md"),
        b"---\nid: [\n",
    )
    .unwrap();
    home_env(
        Command::new("git")
            .arg("-C")
            .arg(&required_root)
            .args(["add", "-A"]),
        &home,
    )
    .assert()
    .success();
    home_env(
        Command::new("git").arg("-C").arg(&required_root).args([
            "commit",
            "-qm",
            "coverage fixtures",
        ]),
        &home,
    )
    .assert()
    .success();
    std::fs::create_dir_all(&optional_root).unwrap();
    home_env(forgeplan().args(["init", "-y"]), &home)
        .current_dir(&optional_root)
        .assert()
        .success();
    let optional_workspace = optional_root.join(".forgeplan");
    constellation(&home, &["create", "coverage"]).success();
    constellation(
        &home,
        &[
            "add",
            required_workspace.to_str().unwrap(),
            "--to",
            "coverage",
        ],
    )
    .success();
    constellation(
        &home,
        &[
            "add",
            optional_workspace.to_str().unwrap(),
            "--optional",
            "--to",
            "coverage",
        ],
    )
    .success();

    fn image(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn visit(root: &Path, dir: &Path, files: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, files);
                } else if path.is_file() {
                    files.push((
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&path).unwrap(),
                    ));
                }
            }
        }
        let mut files = Vec::new();
        visit(root, root, &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files
    }
    let registry_path = forgeplan_core::constellation::registry::registry_path(&home);
    let registry_before = std::fs::read(&registry_path).unwrap();
    let required_before = image(&required_workspace);
    let optional_before = image(&optional_workspace);
    let required_source_id = forgeplan_core::constellation::federation::spec_source_id(
        &forgeplan_core::constellation::federation::SourceSpec::new(required_workspace.clone()),
    )
    .unwrap();

    let doctor = constellation(&home, &["doctor"]).success();
    let doctor_stdout = String::from_utf8_lossy(&doctor.get_output().stdout);
    assert!(
        doctor_stdout
            .lines()
            .any(|line| line.starts_with(&format!("partial [coverage] {required_source_id} @ "))),
        "{doctor_stdout}"
    );

    constellation(&home, &["search", "diagnosticneedle"])
        .failure()
        .stderr(predicate::str::contains("source_unavailable"));

    let snapshot_output = constellation(&home, &["snapshot"]).success();
    let snapshot_stdout = String::from_utf8_lossy(&snapshot_output.get_output().stdout);
    let snapshot_id = snapshot_stdout
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let snapshot_lock: serde_yaml::Value = serde_yaml::from_slice(
        &std::fs::read(
            home.join(".forgeplan/snapshots")
                .join(format!("{snapshot_id}.yaml")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(snapshot_lock["sources"].as_sequence().unwrap().len(), 1);
    assert_eq!(snapshot_lock["skipped"].as_sequence().unwrap().len(), 1);

    for snapshot in [None, Some(snapshot_id.as_str())] {
        let mut strict_args = vec!["search", "diagnosticneedle"];
        if let Some(id) = snapshot {
            strict_args.extend(["--snapshot", id]);
        }
        constellation(&home, &strict_args)
            .failure()
            .stderr(predicate::str::contains("source_unavailable"));

        let mut partial_args = vec!["search", "diagnosticneedle", "--allow-partial", "--json"];
        if let Some(id) = snapshot {
            partial_args.extend(["--snapshot", id]);
        }
        let result = constellation(&home, &partial_args).success();
        let response: serde_json::Value =
            serde_json::from_slice(&result.get_output().stdout).unwrap();
        assert_eq!(response["partial"], true, "{response}");
        assert_eq!(response["hits"].as_array().unwrap().len(), 1, "{response}");
        assert_eq!(
            response["hits"][0]["relative_path"],
            "adrs/ADR-103-links.md"
        );
        let diagnostics = response["diagnostics"]["sources"].as_array().unwrap();
        let required = diagnostics
            .iter()
            .find(|source| {
                source["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| diagnostic["class"] == "invalid_links")
            })
            .unwrap();
        assert!(
            required["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["class"] == "incomplete_content")
        );
        assert!(
            required["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| diagnostic["class"] == "canonical_collision"
                    && diagnostic["claimants"].as_array().unwrap().len() == 2)
        );
        let mut zero_args = vec!["search", "no-such-result", "--allow-partial", "--json"];
        if let Some(id) = snapshot {
            zero_args.extend(["--snapshot", id]);
        }
        let zero = constellation(&home, &zero_args).success();
        let zero: serde_json::Value = serde_json::from_slice(&zero.get_output().stdout).unwrap();
        assert_eq!(zero["partial"], true);
        assert!(zero["hits"].as_array().unwrap().is_empty());
        assert!(
            zero["diagnostics"]["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|source| source["coverage"] == "partial")
        );
        if snapshot.is_some() {
            assert_eq!(required["coverage"], "partial");
            let skipped = diagnostics
                .iter()
                .find(|source| source["coverage"] == "skipped")
                .unwrap();
            assert_eq!(skipped.get("version"), Some(&serde_json::Value::Null));
        }
    }
    assert_eq!(image(&required_workspace), required_before);
    assert_eq!(image(&optional_workspace), optional_before);
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry_before);

    std::fs::write(
        required_workspace.join("adrs/ADR-101-first.md"),
        "---\nid: ADR-101\nslug: adr-shared-key\nkind: adr\nstatus: accepted\ntitle: Changed claimant\n---\n\nchanged after pin\n",
    ).unwrap();
    std::fs::remove_file(required_workspace.join("adrs/ADR-105-old.md")).unwrap();
    std::fs::write(
        required_workspace.join("adrs/ADR-106-new.md"),
        "---\nid: ADR-106\nkind: adr\nstatus: accepted\ntitle: New unrelated\n---\n\nrevisionneedle new\n",
    )
    .unwrap();
    let changed_image = image(&required_workspace);
    let live = constellation(
        &home,
        &["search", "claimantneedle", "--allow-partial", "--json"],
    )
    .success();
    let live: serde_json::Value = serde_json::from_slice(&live.get_output().stdout).unwrap();
    assert_eq!(live["hits"].as_array().unwrap().len(), 1, "{live}");
    let pinned = constellation(
        &home,
        &[
            "search",
            "claimantneedle",
            "--snapshot",
            &snapshot_id,
            "--allow-partial",
            "--json",
        ],
    )
    .success();
    let pinned: serde_json::Value = serde_json::from_slice(&pinned.get_output().stdout).unwrap();
    assert_eq!(pinned["hits"].as_array().unwrap().len(), 2, "{pinned}");
    for (snapshot, expected_path) in [
        (None, "adrs/ADR-106-new.md"),
        (Some(snapshot_id.as_str()), "adrs/ADR-105-old.md"),
    ] {
        let mut args = vec!["search", "revisionneedle", "--allow-partial", "--json"];
        if let Some(id) = snapshot {
            args.extend(["--snapshot", id]);
        }
        let response = constellation(&home, &args).success();
        let response: serde_json::Value =
            serde_json::from_slice(&response.get_output().stdout).unwrap();
        let hits = response["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{response}");
        assert_eq!(hits[0]["relative_path"], expected_path);
    }
    assert_eq!(image(&required_workspace), changed_image);
    assert_eq!(image(&optional_workspace), optional_before);
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry_before);
}
