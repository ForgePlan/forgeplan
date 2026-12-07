use assert_cmd::Command;
use forgeplan_core::workspace::{acquire_workspace_lock, lock::acquire_workspace_read_lock};
use serde_json::Value;
use std::path::Path;
use tempfile::TempDir;

fn cli() -> Command {
    Command::cargo_bin("forgeplan").unwrap()
}

fn workspace() -> TempDir {
    let tmp = TempDir::new().unwrap();
    cli()
        .args(["init", "-y"])
        .current_dir(tmp.path())
        .assert()
        .success();
    tmp
}

fn bare_workspace() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join(".forgeplan");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("config.yaml"), "{}\n").unwrap();
    tmp
}

fn prepare_read_fixture(root: &Path) {
    if cfg!(unix) {
        cli().arg("index").current_dir(root).assert().success();
    }
}

fn assert_read_fixture_not_indexed_on_windows(root: &Path) {
    if cfg!(windows) {
        assert!(
            !root.join(".forgeplan/lance").exists(),
            "read created an index in a Markdown-only workspace"
        );
    }
}

fn document(root: &Path, path: &str, frontmatter: &str) {
    let path = root.join(".forgeplan").join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("---\n{frontmatter}\n---\n\nBody\n")).unwrap();
}
fn image(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    fn visit(root: &Path, directory: &Path, files: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
        let mut entries: Vec<_> = std::fs::read_dir(directory)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                files.push((relative, b"<directory>".to_vec()));
                visit(root, &path, files);
            } else if kind.is_file() {
                files.push((relative, std::fs::read(path).unwrap()));
            } else if kind.is_symlink() {
                files.push((
                    relative,
                    std::fs::read_link(path)
                        .unwrap()
                        .to_string_lossy()
                        .as_bytes()
                        .to_vec(),
                ));
            }
        }
        files.sort_by(|left, right| left.0.cmp(&right.0));
    }

    let mut files = Vec::new();
    visit(root, root, &mut files);
    files
}

#[test]
#[cfg(unix)]
fn v5_reindex_updates_external_body_without_rewriting_canonical_markdown() {
    let tmp = workspace();
    cli()
        .args(["new", "note", "Reindex canonical identity"])
        .current_dir(tmp.path())
        .assert()
        .success();
    let output = cli()
        .args(["list", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let records: Value = serde_json::from_slice(&output.stdout).unwrap();
    let created = records
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["title"] == "Reindex canonical identity")
        .unwrap();
    let key = created["canonical_key"].as_str().unwrap();
    let path = std::fs::read_dir(tmp.path().join(".forgeplan/notes"))
        .unwrap()
        .find_map(|entry| {
            let path = entry.unwrap().path();
            (path.extension().is_some_and(|extension| extension == "md")).then_some(path)
        })
        .unwrap();
    let original = std::fs::read_to_string(&path).unwrap();
    let edited = format!("{original}\nExternallyEditedCanonicalBody_20261110\n");
    std::fs::write(&path, &edited).unwrap();
    cli()
        .arg("reindex")
        .current_dir(tmp.path())
        .assert()
        .success();
    let output = cli()
        .args(["get", key, "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fetched: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(fetched["canonical_key"], key);
    assert!(
        fetched["body"]
            .as_str()
            .unwrap()
            .contains("ExternallyEditedCanonicalBody_20261110")
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
    let history = cli()
        .args(["log", key, "--source", "reindex", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(history.status.success());
    let history: Value = serde_json::from_slice(&history.stdout).unwrap();
    let updates: Vec<_> = history["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["action"] == "update")
        .collect();
    assert_eq!(
        updates.len(),
        1,
        "the indexed body transition needs one audit receipt"
    );
    cli()
        .arg("reindex")
        .current_dir(tmp.path())
        .assert()
        .success();
    let repeated = cli()
        .args(["log", key, "--source", "reindex", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(repeated.status.success());
    let repeated: Value = serde_json::from_slice(&repeated.stdout).unwrap();
    assert_eq!(
        repeated["entries"], history["entries"],
        "unchanged reindex must not fabricate another mutation"
    );
}

#[test]
fn validate_explicit_selectors_keep_typed_errors_and_canonical_identity() {
    let tmp = bare_workspace();
    for (selector, code) in [("PRD-123", 3), ("bad/selector", 1)] {
        let output = cli()
            .args(["validate", selector, "--json"])
            .current_dir(tmp.path())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{selector}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("No artifacts found"));
    }
    for key in ["prd-alpha", "prd-beta"] {
        document(
            tmp.path(),
            &format!("prds/{key}.md"),
            &format!("id: PRD-001\nslug: {key}\nkind: prd\nstatus: draft\ntitle: {key}"),
        );
    }
    prepare_read_fixture(tmp.path());
    let ambiguous = cli()
        .args(["validate", "PRD-001", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(ambiguous.status.code(), Some(5));
    let stderr = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        stderr.contains("prd-alpha") && stderr.contains("prd-beta"),
        "{stderr}"
    );
    let output = cli()
        .args(["validate", "prd-alpha", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["artifact_id"], "PRD-001");
    assert_eq!(results[0]["id"], "PRD-001");
    assert_eq!(results[0]["canonical_key"], "prd-alpha");
    assert_read_fixture_not_indexed_on_windows(tmp.path());
}

#[test]
fn tree_resolves_normalized_parent_and_rejects_ambiguous_parent() {
    let tmp = bare_workspace();
    document(
        tmp.path(),
        "epics/EPIC-001-main.md",
        "id: EPIC-001\nslug: epic-main\nkind: epic\nstatus: draft\ntitle: Main",
    );
    document(
        tmp.path(),
        "rfcs/RFC-001-child.md",
        "id: RFC-001\nslug: rfc-child\nkind: rfc\nstatus: draft\ntitle: Child\nparent_epic: epic-1",
    );
    prepare_read_fixture(tmp.path());
    let output = cli()
        .args(["tree", "epic-main", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        json["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["canonical_key"] == "rfc-child")
    );
    document(
        tmp.path(),
        "epics/EPIC-001-other.md",
        "id: EPIC-001\nslug: epic-other\nkind: epic\nstatus: draft\ntitle: Other",
    );
    let output = cli()
        .args(["tree", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("epic-main") && stderr.contains("epic-other"),
        "{stderr}"
    );
    assert_read_fixture_not_indexed_on_windows(tmp.path());
}

#[test]
fn tree_preserves_valid_unresolved_structural_parent() {
    let tmp = bare_workspace();
    document(
        tmp.path(),
        "rfcs/RFC-001-child.md",
        "id: RFC-001\nslug: rfc-child\nkind: rfc\nstatus: draft\ntitle: Child\nparent_epic: RFC-A01",
    );
    document(
        tmp.path(),
        "rfcs/RFC-002-remote.md",
        "id: RFC-002\nslug: rfc-remote\nkind: rfc\nstatus: draft\ntitle: Remote\nparent_epic: EPIC-001@remote",
    );
    prepare_read_fixture(tmp.path());
    let output = cli()
        .args(["tree", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let roots: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        roots
            .as_array()
            .unwrap()
            .iter()
            .any(|root| root["canonical_key"] == "rfc-child")
    );
    assert!(
        roots
            .as_array()
            .unwrap()
            .iter()
            .any(|root| root["canonical_key"] == "rfc-remote")
    );
    assert_read_fixture_not_indexed_on_windows(tmp.path());
}

#[test]
fn keyword_search_applies_composite_filters_before_limit() {
    let tmp = bare_workspace();
    document(
        tmp.path(),
        "prds/PRD-001-draft.md",
        "id: PRD-001\nslug: prd-draft\nkind: prd\nstatus: draft\ndepth: deep\ntitle: Needle",
    );
    document(
        tmp.path(),
        "prds/PRD-002-active.md",
        "id: PRD-002\nslug: prd-active\nkind: prd\nstatus: active\ndepth: deep\ntitle: Needle",
    );
    document(
        tmp.path(),
        "prds/PRD-003-standard.md",
        "id: PRD-003\nslug: prd-standard\nkind: prd\nstatus: active\ndepth: standard\ntitle: Needle",
    );
    document(
        tmp.path(),
        "prds/PRD-004-active.md",
        "id: PRD-004\nslug: prd-active-two\nkind: prd\nstatus: active\ndepth: deep\ntitle: Needle",
    );
    prepare_read_fixture(tmp.path());
    let output = cli()
        .args([
            "search",
            "Needle",
            "--keyword",
            "--status",
            "active",
            "--depth",
            "deep",
            "--limit",
            "1",
            "--json",
        ])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert!(
        ["prd-active", "prd-active-two"].contains(&results[0]["canonical_key"].as_str().unwrap())
    );
    assert_eq!(
        json["_next_action"],
        format!(
            "forgeplan get {}",
            results[0]["canonical_key"].as_str().unwrap()
        )
    );
    let output = cli()
        .args(["search", "Needle", "--keyword", "--limit", "4", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let unfiltered: Value = serde_json::from_slice(&output.stdout).unwrap();
    let first_status = unfiltered["results"][0]["status"].as_str().unwrap();
    let excluded_first = if first_status == "active" {
        "draft"
    } else {
        "active"
    };
    let output = cli()
        .args([
            "search",
            "Needle",
            "--keyword",
            "--status",
            excluded_first,
            "--limit",
            "1",
            "--json",
        ])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let filtered: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(filtered["results"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["results"][0]["status"], excluded_first);
    assert_read_fixture_not_indexed_on_windows(tmp.path());
}

#[cfg(not(feature = "semantic-search"))]
#[test]
fn semantic_search_never_returns_lexical_hits_when_backend_is_unavailable() {
    let tmp = bare_workspace();
    document(
        tmp.path(),
        "prds/PRD-001-alpha.md",
        "id: PRD-001\nslug: prd-alpha\nkind: prd\nstatus: draft\ntitle: Needle",
    );
    prepare_read_fixture(tmp.path());
    let output = cli()
        .args(["search", "Needle", "--semantic", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("prd-alpha"));
    assert_read_fixture_not_indexed_on_windows(tmp.path());
}

#[test]
fn dispatch_uses_captured_frontmatter_and_resolves_epic_aliases() {
    let tmp = bare_workspace();
    document(
        tmp.path(),
        "epics/epic-work.md",
        "id: EPIC-001\nslug: epic-work\nkind: epic\nstatus: active\ntitle: Work",
    );
    for (key, parent, file) in [
        ("prd-alpha", "EPIC-001", "src/alpha.rs"),
        ("prd-beta", "epic-work", "src/beta.rs"),
    ] {
        document(
            tmp.path(),
            &format!("prds/{key}.md"),
            &format!(
                "id: PRD-001\nslug: {key}\nkind: prd\nstatus: draft\ntitle: Renamed {key}\n\
                 parent_epic: {parent}\naffected_files: [{file}]"
            ),
        );
    }
    prepare_read_fixture(tmp.path());
    let output = cli()
        .args(["dispatch", "--agents", "2", "--epic", "EPIC-001", "--json"])
        .current_dir(tmp.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let plan: Value = serde_json::from_slice(&output).unwrap();
    let mut keys: Vec<_> = plan["canonical_buckets"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|bucket| bucket.as_array().unwrap().iter())
        .map(|key| key.as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["prd-alpha", "prd-beta"], "{plan}");
    assert_eq!(plan["skipped_parse_errors"], 0);
    assert!(plan["serial_queue"].as_array().unwrap().is_empty());
    assert_read_fixture_not_indexed_on_windows(tmp.path());
}

async fn legacy_dispatch_workspace(blocked: bool) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let ws = forgeplan_core::workspace::init_workspace(tmp.path(), "legacy-dispatch").unwrap();
    let guard = forgeplan_core::workspace::acquire_workspace_lock(&ws)
        .await
        .unwrap();
    let store = forgeplan_core::db::store::LanceStore::init_new(&ws, &guard)
        .await
        .unwrap();
    let ctx = forgeplan_core::projection::MutationContext::new(&ws, &guard, Some(&store));
    for (key, id, kind) in [
        ("prd-claimed", "PRD-001", "prd"),
        ("prd-free", "PRD-002", "prd"),
    ]
    .into_iter()
    .chain(blocked.then_some(("rfc-pending", "RFC-001", "rfc")))
    {
        forgeplan_core::projection::create_artifact_with_projection(
            &ctx,
            &forgeplan_core::db::store::NewArtifact {
                canonical_key: key.into(),
                id: id.into(),
                kind: kind.into(),
                status: "draft".into(),
                title: key.into(),
                body: "Dispatch work.".into(),
                depth: "standard".into(),
                author: None,
                parent_epic: None,
                valid_until: None,
                tags: Vec::new(),
            },
        )
        .await
        .unwrap();
    }
    if blocked {
        for key in ["prd-claimed", "prd-free"] {
            forgeplan_core::projection::add_link_with_projection(
                &ctx,
                key,
                "rfc-pending",
                "based_on",
            )
            .await
            .unwrap();
        }
    }
    drop(store);
    drop(guard);
    tmp
}

fn make_legacy_dispatch_claim(root: &Path) -> std::path::PathBuf {
    cli()
        .args(["claim", "prd-claimed", "--agent", "legacy-worker", "--json"])
        .current_dir(root)
        .assert()
        .success();
    let dir = root.join(".forgeplan/claims");
    let keyed = forgeplan_core::artifact::sidecar::sidecar_path(&dir, "prd-claimed", "yaml");
    let mut claim: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(&keyed).unwrap()).unwrap();
    claim.as_mapping_mut().unwrap().remove("canonical_key");
    let legacy = dir.join("PRD-001.yaml");
    std::fs::write(&legacy, serde_yaml::to_string(&claim).unwrap()).unwrap();
    std::fs::remove_file(keyed).unwrap();
    legacy
}

#[tokio::test]
#[cfg(unix)]
async fn dispatch_keeps_a_legacy_claim_out_of_every_queue_without_migrating_it() {
    for blocked in [false, true] {
        let tmp = legacy_dispatch_workspace(blocked).await;
        let claim_path = make_legacy_dispatch_claim(tmp.path());
        let before = std::fs::read(&claim_path).unwrap();
        let sources = [
            tmp.path().join(".forgeplan/prds/prd-claimed.md"),
            tmp.path().join(".forgeplan/prds/prd-free.md"),
        ];
        let source_before = sources.each_ref().map(|path| std::fs::read(path).unwrap());
        let output = cli()
            .args(["dispatch", "--agents", "2", "--kind", "prd", "--json"])
            .current_dir(tmp.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let plan: Value = serde_json::from_slice(&output).unwrap();
        let planned: Vec<_> = plan["canonical_buckets"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|bucket| bucket.as_array().unwrap().iter())
            .map(|key| key.as_str().unwrap())
            .chain(
                plan["serial_queue"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|entry| entry["canonical_key"].as_str().unwrap()),
            )
            .collect();
        assert_eq!(planned, ["prd-free"], "{plan}");
        if blocked {
            assert!(
                plan["serial_queue"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["canonical_key"] == "prd-free"
                        && entry["reason"].as_str().unwrap().contains("rfc-pending")),
                "unclaimed blocked work must remain visible: {plan}"
            );
        }
        assert_eq!(plan["claimed_count"], 1);
        assert_eq!(std::fs::read(&claim_path).unwrap(), before);
        assert!(
            !tmp.path()
                .join(".forgeplan/claims/prd-claimed.yaml")
                .exists()
        );
        assert_eq!(
            sources.each_ref().map(|path| std::fs::read(path).unwrap()),
            source_before
        );
    }
}

#[tokio::test]
#[cfg(unix)]
async fn dispatch_refuses_ambiguous_legacy_claims_without_reassigning_them() {
    let tmp = legacy_dispatch_workspace(false).await;
    let claim_path = make_legacy_dispatch_claim(tmp.path());
    let before = std::fs::read(&claim_path).unwrap();
    document(
        tmp.path(),
        "prds/prd-free.md",
        "id: PRD-001\nslug: prd-free\nkind: prd\nstatus: draft\ntitle: Other owner",
    );
    let output = cli()
        .args(["dispatch", "--agents", "2", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("prd-claimed") && error.contains("prd-free"),
        "{error}"
    );
    assert_eq!(std::fs::read(&claim_path).unwrap(), before);
    assert!(
        !tmp.path()
            .join(".forgeplan/claims/prd-claimed.yaml")
            .exists()
    );
}

#[tokio::test]
#[cfg(unix)]
async fn dispatch_refuses_a_legacy_source_key_collision_without_picking_metadata() {
    let tmp = legacy_dispatch_workspace(false).await;
    document(
        tmp.path(),
        "prds/conflict.md",
        "id: PRD-003\nslug: prd-claimed\nkind: prd\nstatus: draft\ntitle: Other\n\
         affected_files: [src/unrelated.rs]",
    );
    let first = tmp.path().join(".forgeplan/prds/prd-claimed.md");
    let conflict = tmp.path().join(".forgeplan/prds/conflict.md");
    let before = [
        std::fs::read(&first).unwrap(),
        std::fs::read(&conflict).unwrap(),
    ];
    let output = cli()
        .args(["dispatch", "--agents", "2", "--json"])
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("prds/prd-claimed.md") && error.contains("prds/conflict.md"),
        "{error}"
    );
    assert_eq!(std::fs::read(&first).unwrap(), before[0]);
    assert_eq!(std::fs::read(&conflict).unwrap(), before[1]);
}

#[test]
#[cfg(unix)]
fn legacy_export_import_can_delete_and_restore_one_document_without_changing_the_other() {
    let source = workspace();
    let target = workspace();
    for _ in 0..2 {
        cli()
            .args(["new", "note", "Еженедельный обзор", "--allow-duplicate"])
            .current_dir(source.path())
            .assert()
            .success();
    }
    let output = cli()
        .args(["list", "--json"])
        .current_dir(source.path())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let documents: Vec<Value> = serde_json::from_slice(&output).unwrap();
    assert_eq!(documents.len(), 2);
    let deleted_key = documents[0]["canonical_key"].as_str().unwrap();
    let survivor_key = documents[1]["canonical_key"].as_str().unwrap();
    assert_ne!(deleted_key, survivor_key);

    let bundle = source.path().join("export.json");
    cli()
        .arg("export")
        .arg("--output")
        .arg(&bundle)
        .current_dir(source.path())
        .assert()
        .success();
    cli()
        .arg("import")
        .arg(&bundle)
        .current_dir(target.path())
        .assert()
        .success();
    let notes = target.path().join(".forgeplan/notes");
    let deleted_path = notes.join(format!("{deleted_key}.md"));
    let survivor_path = notes.join(format!("{survivor_key}.md"));
    let deleted_bytes = std::fs::read(&deleted_path).unwrap();
    let survivor_bytes = std::fs::read(&survivor_path).unwrap();

    cli()
        .args(["delete", deleted_key, "--yes"])
        .current_dir(target.path())
        .assert()
        .success();
    assert!(!deleted_path.exists());
    cli()
        .args(["get", deleted_key, "--json"])
        .current_dir(target.path())
        .assert()
        .code(3);
    assert_eq!(std::fs::read(&survivor_path).unwrap(), survivor_bytes);

    cli()
        .args(["restore", deleted_key])
        .current_dir(target.path())
        .assert()
        .success();
    assert_eq!(std::fs::read(&deleted_path).unwrap(), deleted_bytes);
    assert_eq!(std::fs::read(&survivor_path).unwrap(), survivor_bytes);
    for (key, original) in [(deleted_key, &documents[0]), (survivor_key, &documents[1])] {
        let output = cli()
            .args(["get", key, "--json"])
            .current_dir(target.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let restored: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(restored["canonical_key"], key);
        assert_eq!(restored["id"], original["id"]);
        assert_eq!(restored["title"], original["title"]);
    }
}

#[test]
#[cfg(unix)]
fn full_source_import_normalizes_author_without_changing_source_or_blocking_delete_restore() {
    let target = workspace();
    for (id, key, author, expected_author) in [
        (
            "NOTE-010",
            "note-spaced-author",
            "\" Eli Rum \"",
            Some("Eli Rum"),
        ),
        ("NOTE-011", "note-empty-author", "\"\"", None),
    ] {
        let source = format!(
            "---\nid: {id}\nkind: note\nslug: {key}\nstatus: draft\ntitle: {key}\n\
             depth: tactical\nauthor: {author}\ncustom_field: retained\n---\n\n\
             Source document retained through deletion and restoration.\n"
        );
        let bundle = target.path().join(format!("{key}.json"));
        std::fs::write(
            &bundle,
            serde_json::to_vec(&serde_json::json!({"artifacts": [{
                "id": id,
                "canonical_key": key,
                "kind": "note",
                "status": "draft",
                "title": "Envelope title",
                "body": source,
            }]}))
            .unwrap(),
        )
        .unwrap();
        cli()
            .arg("import")
            .arg(&bundle)
            .current_dir(target.path())
            .assert()
            .success();
        let path = target
            .path()
            .join(".forgeplan/notes")
            .join(format!("{key}.md"));
        assert_eq!(std::fs::read(&path).unwrap(), source.as_bytes());
        let output = cli()
            .args(["get", key, "--json"])
            .current_dir(target.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let imported: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(imported["title"], key);
        assert_eq!(
            imported["author"],
            expected_author.map(Value::from).unwrap_or(Value::Null)
        );
        cli()
            .args(["delete", key, "--yes"])
            .current_dir(target.path())
            .assert()
            .success();
        assert!(!path.exists());
        cli()
            .args(["restore", key])
            .current_dir(target.path())
            .assert()
            .success();
        assert_eq!(std::fs::read(&path).unwrap(), source.as_bytes());
    }
}

const HISTORICAL_PRD: &str = "prds/PRD-001-auth.md";
const HISTORICAL_RFC: &str = "rfcs/RFC-001-design.md";

async fn reviewed_v4_workspace(
    root: &Path,
) -> (
    std::path::PathBuf,
    [forgeplan_core::db::store::ArtifactRecord; 2],
) {
    use forgeplan_core::{artifact::frontmatter::parse_frontmatter, db::store::LanceStore};

    let ws = forgeplan_core::db::migrate::populated_identity_v4_workspace_for_test(root)
        .await
        .unwrap();
    // The historical table fixture does not install workspace configuration.
    // Repair needs a valid config even when no semantic backend is configured.
    std::fs::write(ws.join("config.yaml"), "{}\n").unwrap();
    // The historical table fixture predates the ordinary workspace lock.
    // Seed it through writer admission before inspecting its existing rows.
    let permit = acquire_workspace_lock(&ws).await.unwrap();
    let store = LanceStore::open(&ws).await.unwrap();
    let rows = [
        store
            .legacy_record_by_display_id(&permit, "PRD-001")
            .await
            .unwrap()
            .unwrap(),
        store
            .legacy_record_by_display_id(&permit, "RFC-001")
            .await
            .unwrap()
            .unwrap(),
    ];
    for (path, row) in [HISTORICAL_PRD, HISTORICAL_RFC].into_iter().zip(&rows) {
        let text = std::fs::read_to_string(ws.join(path)).unwrap();
        let (frontmatter, body) = parse_frontmatter(&text).unwrap();
        for (field, indexed) in [
            ("id", &row.id),
            ("kind", &row.kind),
            ("status", &row.status),
            ("title", &row.title),
        ] {
            assert_eq!(
                frontmatter.get(field).and_then(|value| value.as_str()),
                Some(indexed.as_str()),
                "{path}: historical row differs from Markdown in {field}",
            );
        }
        assert_eq!(row.body, body, "{path}: historical indexed body");
        assert!(
            chrono::DateTime::parse_from_rfc3339(&row.created_at).is_ok(),
            "{path}: invalid historical creation time {:?}",
            row.created_at,
        );
    }
    (ws, rows)
}

#[tokio::test]
#[cfg(unix)]
async fn legacy_repair_refuses_to_guess_the_owner_of_an_ambiguous_indexed_relation() {
    let root = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let (ws, _) = reviewed_v4_workspace(root.path()).await;
    // Both PRDs claim the edge, but the indexed PRD is still the only
    // match for its historical payload.
    std::fs::write(
        ws.join("prds/PRD-001-auth-policy.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: active\ntitle: Authentication Policy\nslug: prd-auth-system\nlinks:\n  - target: RFC-001\n    relation: informs\n---\n\nPreserve session identity across credential rotation.\n",
    )
    .unwrap();
    let document_count = forgeplan_core::artifact::identity_repair::census_workspace(&ws)
        .unwrap()
        .documents
        .len();
    let plan_path = root.path().join("reviewed-plan.json");
    let plan_arg = plan_path.to_str().unwrap();
    cli()
        .args(["reconcile-ids", "--plan-out", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .assert()
        .success();
    let apply = cli()
        .args(["reconcile-ids", "--apply-plan", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&apply.stdout);
    let stderr = String::from_utf8_lossy(&apply.stderr);
    assert_eq!(
        apply.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}",
    );
    let report: Value = serde_json::from_slice(&apply.stdout)
        .unwrap_or_else(|error| panic!("{error}\nstdout: {stdout}\nstderr: {stderr}"));
    assert_eq!(
        report["observed_status"], "canonical_committed/index_pending",
        "{report}",
    );
    assert_eq!(report["reconciliation_confirmed"], false, "{report}");
    assert_ne!(report["ready"], true, "{report}");
    assert!(
        report["reconciliation_error"]
            .as_str()
            .is_some_and(|error| {
                error.contains(
                    r#"legacy relation "PRD-001" -> "RFC-001" cannot be attributed uniquely"#,
                )
            }),
        "expected the indexed edge attribution failure: {report}\nstderr: {stderr}",
    );
    let transaction_id = report["transaction_id"].as_str().unwrap();
    let journal =
        forgeplan_core::artifact::identity_repair::inspect_repair_journal(&ws, transaction_id)
            .unwrap();
    assert_eq!(
        journal.status,
        forgeplan_core::artifact::identity_repair::JournalStatus::CanonicalCommittedIndexPending,
    );
    let pending = forgeplan_core::artifact::identity_repair::census_workspace(&ws).unwrap();
    assert_eq!(pending.documents.len(), document_count);
    let refused_write = cli()
        .args(["new", "note", "Must not bypass unresolved repair"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(!refused_write.status.success());
    let after = forgeplan_core::artifact::identity_repair::census_workspace(&ws).unwrap();
    assert_eq!(after.inventory_digest, pending.inventory_digest);
}

#[tokio::test]
#[cfg(unix)]
async fn approved_reviewed_repair_preserves_documents_and_reports_index_readiness() {
    fn physical_image(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        fn visit(root: &Path, dir: &Path, image: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    image.push((relative, b"<directory>".to_vec()));
                    visit(root, &path, image);
                } else if kind.is_file() {
                    image.push((relative, std::fs::read(&path).unwrap()));
                } else if kind.is_symlink() {
                    image.push((
                        relative,
                        std::fs::read_link(&path)
                            .unwrap()
                            .to_string_lossy()
                            .as_bytes()
                            .to_vec(),
                    ));
                }
            }
        }
        let mut image = Vec::new();
        visit(root, root, &mut image);
        image.sort_by(|left, right| left.0.cmp(&right.0));
        image
    }
    let root = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let (ws, historical_rows) = reviewed_v4_workspace(root.path()).await;
    // Keep the historical evidence owner (PRD-001) unique. The reviewed
    // PRD-002 collision and RFC-001 collision still need explicit decisions.
    let legacy_documents = [
        (
            "prds/PRD-002-a.md",
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: First PRD\n---\n\nFirst PRD body.\n",
        ),
        (
            "prds/PRD-002-b.md",
            "---\nid: PRD-002\nkind: prd\nstatus: draft\ntitle: Second PRD\n---\n\nSecond PRD body.\n",
        ),
        (
            "rfcs/RFC-001-a.md",
            "---\nid: RFC-001\nkind: rfc\nstatus: draft\ntitle: First RFC\n---\n\nFirst RFC body.\n",
        ),
        (
            "rfcs/RFC-001-b.md",
            "---\nid: RFC-001\nkind: rfc\nstatus: draft\ntitle: Second RFC\n---\n\nSecond RFC body.\n",
        ),
    ];
    for (path, content) in legacy_documents {
        std::fs::write(ws.join(path), content).unwrap();
    }
    for kind in ["adrs", "notes"] {
        std::fs::create_dir_all(ws.join(kind)).unwrap();
    }
    let reference_path = "adrs/ADR-099-links.md";
    let reference = "---\nid: ADR-099\nkind: adr\nstatus: active\ntitle: Reviewed references\nslug: adr-reviewed-references\nlinks:\n  - target: PRD-002\n    relation: informs\n  - target: RFC-001\n    relation: based_on\n---\n\nReferences requiring an explicit owner.\n";
    std::fs::write(ws.join(reference_path), reference).unwrap();
    let modern_path = "notes/NOTE-099-modern.md";
    let modern = "---\nid: NOTE-099\nkind: note\nstatus: active\ntitle: Stable modern key\nslug: note-stable-key\n---\n\nKeep this document unchanged.\n";
    std::fs::write(ws.join(modern_path), modern).unwrap();
    let decisions_dir = ws.join("identity-repair");
    std::fs::create_dir_all(&decisions_dir).unwrap();
    let source_hash = forgeplan_core::artifact::identity_repair::sha256_hex(reference.as_bytes());
    let historical_prd_hash = forgeplan_core::artifact::identity_repair::sha256_hex(
        &std::fs::read(ws.join(HISTORICAL_PRD)).unwrap(),
    );
    let decisions = serde_json::json!({
        "version": 1,
        "decisions": [
            {
                "source_path": reference_path,
                "occurrence": 0,
                "source_sha256": source_hash,
                "field": "links",
                "from": "PRD-002",
                "target_path": "prds/PRD-002-a.md"
            },
            {
                "source_path": reference_path,
                "occurrence": 1,
                "source_sha256": source_hash,
                "field": "links",
                "from": "RFC-001",
                "target_path": "rfcs/RFC-001-b.md"
            },
            {
                "source_path": HISTORICAL_PRD,
                "occurrence": 0,
                "source_sha256": historical_prd_hash,
                "field": "links",
                "from": "RFC-001",
                "target_path": HISTORICAL_RFC
            }
        ]
    });
    std::fs::write(
        decisions_dir.join("decisions.json"),
        serde_json::to_vec_pretty(&decisions).unwrap(),
    )
    .unwrap();

    let before_plan = physical_image(&ws);
    let plan_path = root.path().join("approved-plan.json");
    let plan_arg = plan_path.to_str().unwrap();
    cli()
        .args(["reconcile-ids", "--plan-out", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .assert()
        .success();
    assert_eq!(
        physical_image(&ws),
        before_plan,
        "read-only repair plan changed the workspace"
    );
    let plan: Value = serde_json::from_slice(&std::fs::read(&plan_path).unwrap()).unwrap();
    let sources = plan["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 5, "{plan}");
    let source_paths: std::collections::BTreeSet<_> = sources
        .iter()
        .map(|source| source["relative_path"].as_str().unwrap())
        .collect();
    assert_eq!(
        source_paths,
        [
            "prds/PRD-002-a.md",
            "prds/PRD-002-b.md",
            "rfcs/RFC-001-a.md",
            "rfcs/RFC-001-b.md",
            HISTORICAL_RFC,
        ]
        .into_iter()
        .collect(),
        "{plan}",
    );
    let keys: std::collections::BTreeMap<_, _> = sources
        .iter()
        .map(|source| {
            (
                source["relative_path"].as_str().unwrap().to_string(),
                source["new_key"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let references = plan["references"].as_array().unwrap();
    assert_eq!(references.len(), 3, "{plan}");
    assert_eq!(
        references
            .iter()
            .map(|reference| (
                reference["source_path"].as_str().unwrap(),
                reference["occurrence"].as_u64().unwrap(),
                reference["field"].as_str().unwrap(),
                reference["from"].as_str().unwrap(),
            ))
            .collect::<std::collections::BTreeSet<_>>(),
        [
            (reference_path, 0, "links", "PRD-002"),
            (reference_path, 1, "links", "RFC-001"),
            (HISTORICAL_PRD, 0, "links", "RFC-001"),
        ]
        .into_iter()
        .collect(),
        "{plan}",
    );
    for (source_path, occurrence, target_path) in [
        (reference_path, 0, "prds/PRD-002-a.md"),
        (reference_path, 1, "rfcs/RFC-001-b.md"),
        (HISTORICAL_PRD, 0, HISTORICAL_RFC),
    ] {
        assert!(
            references.iter().any(|reference| {
                reference["source_path"] == source_path
                    && reference["occurrence"].as_u64() == Some(occurrence)
                    && reference["to"] == keys[target_path]
                    && reference["mapping"][target_path] == keys[target_path]
            }),
            "{plan}"
        );
    }

    let apply = cli()
        .args(["reconcile-ids", "--apply-plan", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&apply.stdout);
    let stderr = String::from_utf8_lossy(&apply.stderr);
    assert_eq!(
        apply.status.code(),
        Some(0),
        "a fully reviewed repair must rebuild its legacy index\nstdout: {stdout}\nstderr: {stderr}",
    );
    let report: Value = serde_json::from_slice(&apply.stdout)
        .unwrap_or_else(|error| panic!("{error}\nstdout: {stdout}\nstderr: {stderr}"));
    assert_eq!(report["observed_status"], "canonical_committed", "{report}");
    assert_eq!(report["reconciliation_confirmed"], true, "{report}");
    assert_eq!(report["index_rebuilt"], true, "{report}");
    assert_eq!(report["ready"], true, "{report}");

    for (path, original) in legacy_documents {
        let bytes = std::fs::read(ws.join(path)).unwrap();
        let content = String::from_utf8(bytes).unwrap();
        let historical_id = original
            .lines()
            .find(|line| line.starts_with("id: "))
            .unwrap();
        assert!(content.lines().any(|line| line == historical_id), "{path}");
        assert_eq!(
            content.split_once("\n---\n\n").unwrap().1,
            original.split_once("\n---\n\n").unwrap().1,
            "{path} body changed during identity repair",
        );
        assert!(
            content.contains(&keys[path]),
            "{path} did not receive its reviewed key",
        );
    }
    let repaired = forgeplan_core::artifact::identity_repair::census_workspace(&ws).unwrap();
    assert_eq!(repaired.documents.len(), 8);
    let observed_paths: std::collections::BTreeSet<_> = repaired
        .documents
        .iter()
        .map(|doc| doc.relative_path.as_str())
        .collect();
    assert_eq!(
        observed_paths,
        [
            HISTORICAL_PRD,
            HISTORICAL_RFC,
            "prds/PRD-002-a.md",
            "prds/PRD-002-b.md",
            "rfcs/RFC-001-a.md",
            "rfcs/RFC-001-b.md",
            reference_path,
            modern_path,
        ]
        .into_iter()
        .collect(),
    );
    let reference_doc = repaired
        .documents
        .iter()
        .find(|doc| doc.relative_path == reference_path)
        .unwrap();
    assert_eq!(reference_doc.links.len(), 2);
    assert_eq!(reference_doc.links[0].occurrence, 0);
    assert_eq!(reference_doc.links[0].target, keys["prds/PRD-002-a.md"]);
    assert_eq!(reference_doc.links[0].relation, "informs");
    assert_eq!(reference_doc.links[1].occurrence, 1);
    assert_eq!(reference_doc.links[1].target, keys["rfcs/RFC-001-b.md"]);
    assert_eq!(reference_doc.links[1].relation, "based_on");
    let repaired_reference = std::fs::read_to_string(ws.join(reference_path)).unwrap();
    assert_eq!(
        repaired_reference.split_once("\n---\n\n").unwrap().1,
        reference.split_once("\n---\n\n").unwrap().1,
        "reference document body must survive repair",
    );
    let modern_doc = repaired
        .documents
        .iter()
        .find(|doc| doc.relative_path == modern_path)
        .unwrap();
    assert_eq!(modern_doc.canonical_key, "note-stable-key");
    assert_eq!(
        std::fs::read(ws.join(modern_path)).unwrap(),
        modern.as_bytes()
    );

    let permit = acquire_workspace_read_lock(&ws).await.unwrap();
    let store = forgeplan_core::db::store::LanceStore::open(&ws)
        .await
        .unwrap();
    assert!(store.uses_identity_v5(), "{report}");
    for (path, before) in [HISTORICAL_PRD, HISTORICAL_RFC]
        .into_iter()
        .zip(historical_rows)
    {
        let key = if path == HISTORICAL_PRD {
            "prd-auth-system"
        } else {
            keys[path].as_str()
        };
        let source = repaired
            .documents
            .iter()
            .find(|doc| doc.relative_path == path)
            .unwrap();
        assert_eq!(source.canonical_key, key, "{path}");
        assert_eq!(source.display_id, before.id, "{path}");
        let canonical = std::fs::read_to_string(ws.join(path)).unwrap();
        let (frontmatter, body) =
            forgeplan_core::artifact::frontmatter::parse_frontmatter(&canonical).unwrap();
        assert_eq!(body, before.body, "{path}");
        assert_eq!(
            frontmatter.get("status").and_then(|value| value.as_str()),
            Some(before.status.as_str()),
            "{path}",
        );
        let indexed = store
            .get_record_by_canonical_key(&permit, key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(indexed.id, before.id, "{path}");
        assert_eq!(indexed.status, before.status, "{path}");
        assert_eq!(indexed.title, before.title, "{path}");
        assert_eq!(indexed.body, canonical, "{path}");
        assert_eq!(indexed.created_at, before.created_at, "{path}");
    }
    let auth = repaired
        .documents
        .iter()
        .find(|doc| doc.relative_path == HISTORICAL_PRD)
        .unwrap();
    assert_eq!(auth.links.len(), 1);
    assert_eq!(auth.links[0].occurrence, 0);
    assert_eq!(auth.links[0].target, keys[HISTORICAL_RFC]);
    assert_eq!(auth.links[0].relation, "informs");
    assert_eq!(
        store
            .get_relations(&permit, &auth.canonical_key)
            .await
            .unwrap(),
        vec![(keys[HISTORICAL_RFC].clone(), "informs".into())],
    );
}

#[tokio::test]
#[cfg(unix)]
async fn stale_identity_plan_refuses_without_workspace_image_changes() {
    let root = workspace();
    let home = TempDir::new().unwrap();
    let ws = root.path().join(".forgeplan");
    document(
        root.path(),
        "prds/PRD-001-a.md",
        "id: PRD-001\nkind: prd\nstatus: draft\ntitle: First",
    );
    document(
        root.path(),
        "prds/PRD-001-b.md",
        "id: PRD-001\nkind: prd\nstatus: draft\ntitle: Second",
    );
    let plan_path = root.path().join("stale-plan.json");
    let plan_arg = plan_path.to_str().unwrap();
    cli()
        .args(["reconcile-ids", "--plan-out", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .assert()
        .success();
    let source = ws.join("prds/PRD-001-a.md");
    std::fs::write(
        &source,
        format!(
            "{}\nChanged after review.\n",
            std::fs::read_to_string(&source).unwrap()
        ),
    )
    .unwrap();
    let guard = forgeplan_core::workspace::acquire_workspace_lock(&ws)
        .await
        .unwrap();
    drop(guard);
    let before = image(&ws);

    let apply = cli()
        .args(["reconcile-ids", "--apply-plan", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .output()
        .unwrap();

    assert_eq!(apply.status.code(), Some(2), "stale plan must be refused");
    assert_eq!(
        image(&ws),
        before,
        "stale-plan refusal changed the workspace image"
    );
}
#[tokio::test]
#[cfg(unix)]
async fn unresolved_reference_plan_refuses_without_workspace_image_changes() {
    let root = workspace();
    let home = TempDir::new().unwrap();
    let ws = root.path().join(".forgeplan");
    std::fs::write(
        ws.join("prds/PRD-001-a.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: First claimant\n---\n\nFirst body remains.\n",
    ).unwrap();
    std::fs::write(
        ws.join("prds/PRD-001-b.md"),
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Second claimant\n---\n\nSecond body remains.\n",
    ).unwrap();
    std::fs::write(
        ws.join("adrs/ADR-099-reference.md"),
        "---\nid: ADR-099\nkind: adr\nstatus: active\ntitle: Ambiguous reference\nlinks:\n  - target: PRD-001\n    relation: informs\n---\n\nReference body remains.\n",
    ).unwrap();
    let plan_path = root.path().join("unresolved-plan.json");
    let plan_arg = plan_path.to_str().unwrap();
    let planned = cli()
        .args(["reconcile-ids", "--plan-out", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(planned.status.code(), Some(1));
    let plan: Value = serde_json::from_slice(&std::fs::read(&plan_path).unwrap()).unwrap();
    assert_eq!(plan["references"].as_array().unwrap().len(), 1, "{plan}");
    assert_eq!(plan["references"][0]["to"], "", "{plan}");
    let before = image(&ws);
    let apply = cli()
        .args(["reconcile-ids", "--apply-plan", plan_arg, "--json"])
        .current_dir(root.path())
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert_eq!(
        apply.status.code(),
        Some(2),
        "unresolved reference must refuse apply"
    );
    assert_eq!(
        image(&ws),
        before,
        "unresolved reference refusal changed the workspace image"
    );
}
#[test]
#[cfg(unix)]
fn managed_update_commits_while_another_index_owner_holds_publication() {
    use forgeplan_core::constellation::manifest::CurrentDescriptor;

    let root = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let command = |args: &[&str]| {
        let mut command = cli();
        command
            .args(args)
            .current_dir(root.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("FORGEPLAN_DISABLE_PLUGIN_DISCOVERY", "1");
        command
    };
    command(&["init", "-y"]).assert().success();
    command(&["new", "note", "Concurrent publication"])
        .assert()
        .success();
    let listed = command(&["list", "--json"]).assert().success();
    let listed: Value = serde_json::from_slice(&listed.get_output().stdout).unwrap();
    let key = listed[0]["canonical_key"].as_str().unwrap();
    let display_id = listed[0]["id"].as_str().unwrap();
    command(&["index"]).assert().success();
    let ws = root.path().join(".forgeplan");
    let index = ws.join("lance").canonicalize().unwrap();
    let current = index.join("CURRENT.json");
    let current_before = std::fs::read(&current).unwrap();
    let published: CurrentDescriptor = serde_json::from_slice(&current_before).unwrap();
    let manifest = index.join(&published.manifest_path);
    let manifest_before = std::fs::read(&manifest).unwrap();
    let digest =
        forgeplan_core::artifact::identity_repair::sha256_hex(index.as_os_str().as_encoded_bytes());
    let owner_path = ws.join(format!(".constellation-owner-{digest}.lock"));
    let owner = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(owner_path)
        .unwrap();
    fs2::FileExt::lock_exclusive(&owner).unwrap();
    let updated_body = "CommittedDuringIndexContention_20261110";
    command(&["update", key, "--body", updated_body])
        .assert()
        .success()
        .stdout(predicates::str::contains(format!("Updated: {display_id}")));
    assert_eq!(
        std::fs::read(&current).unwrap(),
        current_before,
        "update must not publish CURRENT while the index owner is held",
    );
    assert_eq!(
        std::fs::read(&manifest).unwrap(),
        manifest_before,
        "update must not alter the published generation in place",
    );
    let committed = forgeplan_core::artifact::identity_repair::census_workspace(&ws).unwrap();
    assert_eq!(committed.documents.len(), 1);
    assert_eq!(committed.documents[0].canonical_key, key);
    let canonical =
        std::fs::read_to_string(ws.join(&committed.documents[0].relative_path)).unwrap();
    assert!(canonical.contains(updated_body));
    drop(owner);
    command(&["index"]).assert().success();
    let republished: CurrentDescriptor =
        serde_json::from_slice(&std::fs::read(&current).unwrap()).unwrap();
    assert_ne!(republished.generation_id, published.generation_id);
    let fetched = command(&["get", key, "--json"]).assert().success();
    let fetched: Value = serde_json::from_slice(&fetched.get_output().stdout).unwrap();
    assert_eq!(fetched["index"], "constellation");
    assert_eq!(fetched["persisted"], true);
    assert_eq!(fetched["generation_id"], republished.generation_id);
    assert_eq!(fetched["canonical_key"], key);
    assert!(fetched["body"].as_str().unwrap().contains(updated_body));
}

#[cfg(windows)]
#[test]
fn plan_out_refuses_before_mutating_external_output_or_workspace() {
    let root = TempDir::new().unwrap();
    let forgeplan = root.path().join(".forgeplan");
    let prds = forgeplan.join("prds");
    std::fs::create_dir_all(&prds).unwrap();
    std::fs::write(
        prds.join("PRD-001-first.md"),
        "---\nid: PRD-001\nkind: prd\ntitle: First\n---\n\nFirst body.\n",
    )
    .unwrap();
    std::fs::write(
        prds.join("PRD-001-second.md"),
        "---\nid: PRD-001\nkind: prd\ntitle: Second\n---\n\nSecond body.\n",
    )
    .unwrap();
    let workspace_before = image(&forgeplan);
    let absent_plan = root.path().join("absent-plan.json");
    let existing_plan = root.path().join("existing-plan.json");
    let existing_bytes = b"operator-owned plan bytes\n";
    std::fs::write(&existing_plan, existing_bytes).unwrap();

    for (path, should_exist) in [(&absent_plan, false), (&existing_plan, true)] {
        let mut command = cli();
        command
            .args([
                "reconcile-ids",
                "--workspace",
                root.path().to_str().unwrap(),
                "--plan-out",
                path.to_str().unwrap(),
            ])
            .current_dir(root.path());
        if should_exist {
            command.args(["--json", "--json-version=2"]);
        }
        let result = command.output().unwrap();

        assert_eq!(
            result.status.code(),
            Some(2),
            "non-Unix plan publication must be refused: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            String::from_utf8_lossy(&result.stderr)
                .contains("pinned, no-reparse handles with a durable namespace barrier"),
            "the refusal must explain the missing durability guarantee"
        );
        assert_eq!(path.exists(), should_exist);
        if should_exist {
            assert_eq!(std::fs::read(path).unwrap(), existing_bytes);
            let response: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
            assert_eq!(response["ok"], false);
            assert_eq!(response["meta"]["v"], 2);
            assert_eq!(response["error"]["code"], "reconcile_plan_failed");
            assert_eq!(
                response["error"]["details"]["publication_state"],
                "not_started"
            );
        }
        assert_eq!(image(&forgeplan), workspace_before);
        assert!(!forgeplan.join("identity-repair").exists());
        assert!(!forgeplan.join("identity-repair-staging").exists());
    }
}
