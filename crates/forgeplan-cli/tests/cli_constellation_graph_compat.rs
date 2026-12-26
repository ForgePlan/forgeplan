//! Paired CLI graph reads before and after Constellation migration.
//! Artifact prose and canonical Markdown are seeded/asserted as separate data.

#[path = "common/historical_lance.rs"]
mod historical_lance;

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use forgeplan_core::artifact::types::{ArtifactKind, slugify};
use forgeplan_core::db::store::LanceStore;
use serde_json::{Value, json};
use tempfile::TempDir;

fn run(root: &Path, args: &[&str]) -> Output {
    let parent = root.parent().unwrap();
    let home = parent.join("home");
    Command::cargo_bin("forgeplan")
        .unwrap()
        .args(args)
        .current_dir(root)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", &home)
        .env("FORGEPLAN_MODEL_CACHE", parent.join("models"))
        .env("HF_HUB_OFFLINE", "1")
        .env("NO_COLOR", "1")
        .env("CLICOLOR_FORCE", "0")
        .output()
        .unwrap()
}

fn success(root: &Path, args: &[&str]) -> Output {
    let out = run(root, args);
    assert!(
        out.status.success(),
        "forgeplan {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

fn tables(root: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(root.join(".forgeplan/lance"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Every reporting invocation must leave the published pointer and table set alone.
fn read_output(root: &Path, args: &[&str]) -> Output {
    let pointer = root.join(".forgeplan/lance/CURRENT.json");
    let before_pointer = std::fs::read(&pointer).ok();
    let before_tables = tables(root);
    let out = run(root, args);
    assert_eq!(
        std::fs::read(&pointer).ok(),
        before_pointer,
        "{args:?} changed CURRENT.json"
    );
    if before_pointer.is_some() {
        assert_eq!(
            tables(root),
            before_tables,
            "{args:?} changed migrated tables"
        );
    }
    out
}

fn read_ok(root: &Path, args: &[&str]) -> Output {
    let out = read_output(root, args);
    assert!(
        out.status.success(),
        "forgeplan {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    out
}

fn text(root: &Path, args: &[&str]) -> String {
    String::from_utf8(read_ok(root, args).stdout).unwrap()
}

fn document(root: &Path, args: &[&str]) -> Value {
    let out = read_ok(root, args);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "forgeplan {args:?}: {err}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}
/// Reads that follow an offline `.md` edit: RFC-021 lazy-sync may republish
/// CURRENT.json and append a new generation — the pointer/table invariants of
/// `read_output` do not apply. What must still hold: success and no legacy
/// table names created.
fn read_ok_dirty(root: &Path, args: &[&str]) -> Output {
    let out = run(root, args);
    assert!(
        out.status.success(),
        "forgeplan {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    for entry in tables(root) {
        assert!(
            !entry.starts_with("artifacts.lance") && !entry.starts_with("relations.lance"),
            "{args:?} created a legacy table {entry}"
        );
    }
    out
}

fn document_dirty(root: &Path, args: &[&str]) -> Value {
    let out = read_ok_dirty(root, args);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "forgeplan {args:?}: {err}: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn artifact(
    root: &Path,
    id: &str,
    kind: &str,
    status: &str,
    title: &str,
    extra: &str,
    body: &str,
) -> PathBuf {
    let kind_dir = kind.parse::<ArtifactKind>().unwrap().dir_name();
    let path = root
        .join(".forgeplan")
        .join(kind_dir)
        .join(format!("{id}-{}.md", slugify(title)));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!(
            "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: {title}\ndepth: tactical\n\
             created_at: 2026-01-01T00:00:00Z\nupdated_at: 2026-01-01T00:00:00Z\n\
             {extra}---\n\n{body}\n"
        ),
    )
    .unwrap();
    path
}

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("project");
        for path in [
            &root,
            &temp.path().join("home"),
            &temp.path().join("models"),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        Self { _temp: temp, root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

fn paired(seed: fn(&Path)) -> [Fixture; 2] {
    let roots = [Fixture::new(), Fixture::new()];
    for root in &roots {
        historical_lance::init_legacy_workspace(root.path(), "Graph compatibility fixture");
        seed(root.path());
        success(root.path(), &["reindex"]);
        let expected_documents: usize = forgeplan_core::workspace::ARTIFACT_DIRS
            .iter()
            .map(|dir| {
                std::fs::read_dir(root.path().join(".forgeplan").join(dir))
                    .unwrap()
                    .flatten()
                    .filter(|entry| {
                        entry.path().extension().and_then(|ext| ext.to_str()) == Some("md")
                    })
                    .count()
            })
            .sum();
        let indexed_documents = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let workspace = root.path().join(".forgeplan");
                let guard = forgeplan_core::workspace::acquire_workspace_lock(&workspace)
                    .await
                    .unwrap();
                let store = LanceStore::open(&workspace).await.unwrap();
                store.list_records(&guard, None).await.unwrap().len()
            });
        assert_eq!(indexed_documents, expected_documents);
        assert!(
            root.path()
                .join(".forgeplan/lance/artifacts.lance")
                .exists()
        );
    }
    success(roots[1].path(), &["index"]);
    assert!(
        roots[1]
            .path()
            .join(".forgeplan/lance/CURRENT.json")
            .exists()
    );
    assert!(
        !roots[1]
            .path()
            .join(".forgeplan/lance/artifacts.lance")
            .exists()
    );
    assert!(
        !roots[1]
            .path()
            .join(".forgeplan/lance/relations.lance")
            .exists()
    );
    roots
}

fn seed_graph(root: &Path) {
    artifact(
        root,
        "EPIC-001",
        "epic",
        "active",
        "Release",
        "",
        "## Summary\nRelease scope.",
    );
    for (id, status, title) in [
        ("PRD-001", "draft", "Pending"),
        ("PRD-002", "active", "Accepted"),
        ("PRD-003", "deprecated", "Retired"),
        ("PRD-004", "superseded", "Replaced"),
        ("PRD-005", "stale", "Stale"),
    ] {
        let extra = if id == "PRD-001" {
            "parent_epic: EPIC-001\n"
        } else {
            ""
        };
        artifact(
            root,
            id,
            "prd",
            status,
            title,
            extra,
            "## Summary\nA dependency.",
        );
    }
    for (id, target, relation, title) in [
        ("RFC-001", "PRD-001", "based_on", "Blocked work"),
        ("RFC-002", "PRD-002", "based_on", "Active dependency"),
        ("RFC-003", "PRD-003", "based_on", "Retired dependency"),
        ("RFC-004", "PRD-004", "based_on", "Replaced dependency"),
        ("RFC-005", "PRD-005", "refines", "Stale dependency"),
        ("RFC-006", "PRD-001", "informs", "Informational dependency"),
        ("RFC-010", "RFC-011", "based_on", "Cycle one"),
        ("RFC-011", "RFC-010", "based_on", "Cycle two"),
    ] {
        artifact(
            root,
            id,
            "rfc",
            "draft",
            title,
            &format!(
                "parent_epic: EPIC-001\nlinks:\n  - target: {target}\n    relation: {relation}\n"
            ),
            "## Summary\nA linked task.",
        );
    }
    artifact(
        root,
        "RFC-007",
        "rfc",
        "draft",
        "Epic member",
        "parent_epic: EPIC-001\n",
        "A member without explicit links.",
    );
    artifact(
        root,
        "UC-001",
        "use_case",
        "active",
        "Sign in",
        "",
        "## Goal\nSign in.",
    );
    artifact(
        root,
        "HYP-001",
        "hypothesis",
        "active",
        "Verified claim",
        "hypothesis_state: verified\nlinks:\n  - target: UC-001\n    relation: triangulates\n",
        "## Hypothesis\nThe sign-in flow works.",
    );
    artifact(
        root,
        "DM-001",
        "domain_model",
        "active",
        "Identity model",
        "",
        "## Composition\n- UC-001\n- HYP-001",
    );
    artifact(
        root,
        "RFC-012",
        "rfc",
        "active",
        "Resolved cycle A",
        "links:\n  - target: RFC-013\n    relation: based_on\n",
        "## Summary\nCycle A.",
    );
    artifact(
        root,
        "RFC-013",
        "rfc",
        "active",
        "Resolved cycle B",
        "links:\n  - target: RFC-012\n    relation: based_on\n",
        "## Summary\nCycle B.",
    );
    artifact(
        root,
        "RFC-014",
        "rfc",
        "active",
        "Resolved cycle tail",
        "links:\n  - target: RFC-012\n    relation: based_on\n",
        "## Summary\nTail.",
    );
    artifact(
        root,
        "RFC-015",
        "rfc",
        "active",
        "Isolated control",
        "",
        "## Summary\nIsolated.",
    );
}

fn has_edge(doc: &Value, from: &str, to: &str, relation: &str) -> bool {
    doc["edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|edge| edge["from"] == from && edge["to"] == to && edge["relation"] == relation)
}

#[test]
fn graph_preserves_edges_and_parent_epics_on_both_layouts() {
    let roots = paired(seed_graph);
    let before = document(roots[0].path(), &["graph", "--json"]);
    let after = document(roots[1].path(), &["graph", "--json"]);
    assert_eq!(before, after);
    assert!(has_edge(&after, "RFC-001", "PRD-001", "based_on"));
    assert!(has_edge(&after, "RFC-007", "EPIC-001", "belongs_to"));
    assert!(has_edge(&after, "PRD-001", "EPIC-001", "belongs_to"));
    assert!(has_edge(&after, "HYP-001", "UC-001", "triangulates"));
    for root in &roots {
        let filtered = document(root.path(), &["graph", "--brownfield-only", "--json"]);
        assert_eq!(filtered["brownfield_only"], true);
        // JSON has always returned all edges; the flag selects the Mermaid renderer.
        assert_eq!(filtered["edges"], before["edges"]);
    }
}

#[test]
fn blockers_and_order_preserve_resolved_statuses_and_report_cycles() {
    let roots = paired(seed_graph);
    let expected_blocked = json!([
        {"id":"RFC-001","canonical_key":"RFC-001","blocked_by":["PRD-001"],"canonical_blocked_by":["PRD-001"]},
        {"id":"RFC-005","canonical_key":"RFC-005","blocked_by":["PRD-005"],"canonical_blocked_by":["PRD-005"]},
        {"id":"RFC-010","canonical_key":"RFC-010","blocked_by":["RFC-011"],"canonical_blocked_by":["RFC-011"]},
        {"id":"RFC-011","canonical_key":"RFC-011","blocked_by":["RFC-010"],"canonical_blocked_by":["RFC-010"]}
    ]);
    let expected_ready = json!([
        "PRD-001", "PRD-002", "PRD-003", "PRD-004", "PRD-005", "RFC-002", "RFC-003", "RFC-004"
    ]);
    let expected_cycles = json!([
        ["RFC-010", "RFC-011", "RFC-010"],
        ["RFC-012", "RFC-013", "RFC-012"]
    ]);
    let expected_order = json!([
        "PRD-001", "PRD-002", "PRD-003", "PRD-004", "PRD-005", "RFC-001", "RFC-002", "RFC-003",
        "RFC-004", "RFC-005"
    ]);
    for args in [["blocked", "--json"], ["order", "--json"]] {
        let before = document(roots[0].path(), &args);
        let after = document(roots[1].path(), &args);
        assert_eq!(before, after);
        assert_eq!(after["blocked"], expected_blocked);
        assert_eq!(after["ready"], expected_ready);
        assert_eq!(after["cycles"], expected_cycles);
        assert_eq!(after["_next_action"], "forgeplan get RFC-010");
        if args[0] == "order" {
            assert_eq!(after["order"], expected_order);
        }
    }
    for root in &roots {
        for (id, expected) in [
            ("RFC-001", json!(["PRD-001"])),
            ("RFC-002", json!([])),
            ("RFC-003", json!([])),
            ("RFC-004", json!([])),
            ("RFC-005", json!(["PRD-005"])),
            ("RFC-006", json!([])),
            ("RFC-010", json!(["RFC-011"])),
        ] {
            let result = document(root.path(), &["blocked", id, "--json"]);
            assert_eq!(result["id"], id);
            assert_eq!(result["blocked_by"], expected);
            assert_eq!(result["blocked"], !expected.as_array().unwrap().is_empty());
        }
        let blocked = text(root.path(), &["blocked", "RFC-001"]);
        let linked_unrelated = document(root.path(), &["blocked", "RFC-002", "--json"]);
        assert_eq!(linked_unrelated["blocked"], json!(false));
        assert_eq!(linked_unrelated["_next_action"], Value::Null);
        assert!(blocked.contains("RFC-001 is BLOCKED by:"));
        assert!(blocked.contains("PRD-001 (draft)"));
        let resolved = text(root.path(), &["blocked", "RFC-003"]);
        assert!(resolved.contains("NOT blocked") && resolved.contains("Done."));
        let isolated = document(root.path(), &["blocked", "RFC-015", "--json"]);
        assert_eq!(isolated["blocked"], json!(false));
        assert_eq!(isolated["_next_action"], Value::Null);
        let omitted = document(root.path(), &["blocked", "RFC-014", "--json"]);
        assert_eq!(omitted["blocked"], json!(false));
        assert!(
            omitted["_next_action"]
                .as_str()
                .unwrap()
                .starts_with("forgeplan get RFC-014")
        );
        assert!(
            text(root.path(), &["blocked", "RFC-014"]).contains("omitted from dependency order")
        );
        assert!(text(root.path(), &["blocked", "RFC-015"]).contains("NOT blocked"));
        let all_blocked = text(root.path(), &["blocked"]);
        assert!(all_blocked.contains("Cycles detected:"));
        assert!(all_blocked.contains("RFC-005 <- blocked by: PRD-005"));
        let order = text(root.path(), &["order"]);
        assert!(order.contains("Cycles detected:"));
        assert!(order.contains(
            "Omitted from order: 5 structural endpoint(s), including 2 with unresolved direct prerequisites"
        ));
        assert!(order.contains("PRD-003 (deprecated, ready)"));
        assert!(order.contains("PRD-004 (superseded, ready)"));
        assert!(order.contains("RFC-001 (draft, blocked by PRD-001)"));
        assert!(order.contains("Next: forgeplan get RFC-010"));
    }
}

fn find_node<'a>(nodes: &'a [Value], id: &str) -> Option<&'a Value> {
    for node in nodes {
        if node["id"] == id {
            return Some(node);
        }
        if let Some(found) = find_node(node["children"].as_array().unwrap(), id) {
            return Some(found);
        }
    }
    None
}

#[test]
fn tree_keeps_bare_array_shape_hierarchy_depth_and_text_errors() {
    let roots = paired(seed_graph);
    let before = document(roots[0].path(), &["tree", "--json"]);
    let after = document(roots[1].path(), &["tree", "--json"]);
    assert_eq!(before, after);
    let nodes = after
        .as_array()
        .expect("tree stdout must remain a bare JSON array");
    assert!(!nodes.is_empty());
    let epic = find_node(nodes, "EPIC-001").unwrap();
    assert_eq!(epic["title"], "Release");
    assert_eq!(epic["kind"], "epic");
    let pending = find_node(epic["children"].as_array().unwrap(), "PRD-001").unwrap();
    assert!(
        pending["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "RFC-001")
    );
    assert!(
        epic["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "RFC-007")
    );
    assert!(
        !epic["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "RFC-001")
    );
    for root in &roots {
        let out = read_ok(root.path(), &["tree", "--json"]);
        assert!(String::from_utf8_lossy(&out.stderr).contains("Next: forgeplan health"));
        let leaf = document(root.path(), &["tree", "EPIC-001", "--depth", "0", "--json"]);
        assert_eq!(leaf["id"], "EPIC-001");
        assert_eq!(leaf["children"], json!([]));
        let shallow = document(root.path(), &["tree", "EPIC-001", "--depth", "1", "--json"]);
        let prd = find_node(shallow["children"].as_array().unwrap(), "PRD-001").unwrap();
        assert_eq!(prd["children"], json!([]));
        let cycle = document(root.path(), &["tree", "RFC-010", "--depth", "2", "--json"]);
        assert_eq!(cycle["children"][0]["id"], "RFC-011");
        assert_eq!(cycle["children"][0]["children"][0]["id"], "RFC-010");
        assert_eq!(cycle["children"][0]["children"][0]["children"], json!([]));
        let tree = text(root.path(), &["tree", "EPIC-001", "--depth", "2"]);
        assert!(tree.contains("EPIC-001") && tree.contains("PRD-001") && tree.contains("RFC-001"));
        let overview = text(root.path(), &["tree"]);
        assert!(overview.contains("Forgeplan Tree") && overview.contains("artifacts |"));
        let missing = read_output(root.path(), &["tree", "RFC-999"]);
        assert!(!missing.status.success());
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(stderr.contains("not found") && stderr.contains("forgeplan list"));
    }
}

fn seed_dispatch(root: &Path) {
    artifact(
        root,
        "EPIC-001",
        "epic",
        "active",
        "Release",
        "",
        "Release scope.",
    );
    artifact(
        root,
        "EPIC-002",
        "epic",
        "active",
        "Other release",
        "",
        "Other scope.",
    );
    artifact(
        root,
        "PRD-001",
        "prd",
        "draft",
        "Pending",
        "",
        "Pending dependency.",
    );
    artifact(
        root,
        "PRD-002",
        "prd",
        "active",
        "Accepted",
        "",
        "Resolved dependency.",
    );
    for (id, title, status, epic, files, links) in [
        (
            "RFC-001",
            "Alpha",
            "draft",
            "EPIC-001",
            "affected_files: [src/shared.rs]\n",
            "",
        ),
        ("RFC-002", "Beta", "draft", "EPIC-001", "", ""),
        (
            "RFC-003",
            "Blocked",
            "draft",
            "EPIC-001",
            "affected_files: [src/blocked.rs]\n",
            "links:\n  - target: PRD-001\n    relation: based_on\n",
        ),
        (
            "RFC-004",
            "Claimed",
            "draft",
            "EPIC-001",
            "affected_files: [src/claimed.rs]\n",
            "",
        ),
        (
            "RFC-005",
            "Already active",
            "active",
            "EPIC-001",
            "affected_files: [src/active.rs]\n",
            "",
        ),
        (
            "RFC-006",
            "Other epic",
            "draft",
            "EPIC-002",
            "affected_files: [src/other.rs]\n",
            "",
        ),
        ("RFC-007", "No files", "draft", "EPIC-001", "", ""),
        (
            "RFC-008",
            "Ready",
            "draft",
            "EPIC-001",
            "affected_files: src/ready.rs\n",
            "links:\n  - target: PRD-002\n    relation: based_on\n",
        ),
        (
            "RFC-009",
            "Informational",
            "draft",
            "EPIC-001",
            "affected_files: [src/info.rs]\n",
            "links:\n  - target: PRD-001\n    relation: informs\n",
        ),
    ] {
        let body = if id == "RFC-002" {
            "## Affected Files\n- `src/shared.rs`"
        } else {
            "## Summary\nDispatch work."
        };
        artifact(
            root,
            id,
            "rfc",
            status,
            title,
            &format!("parent_epic: {epic}\ndomain: backend\n{files}{links}"),
            body,
        );
    }
}

fn dispatch_json(root: &Path, extra: &[&str]) -> Value {
    let mut args = vec![
        "dispatch", "--agents", "1", "--kind", "rfc", "--epic", "EPIC-001", "--json",
    ];
    args.extend_from_slice(extra);
    let mut result = document(root, &args);
    assert!(
        result["generated_at"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    result.as_object_mut().unwrap().remove("generated_at");
    result
}
fn dispatch_json_dirty(root: &Path, extra: &[&str]) -> Value {
    let mut args = vec![
        "dispatch", "--agents", "1", "--kind", "rfc", "--epic", "EPIC-001", "--json",
    ];
    args.extend_from_slice(extra);
    let mut result = document_dirty(root, &args);
    assert!(
        result["generated_at"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    result.as_object_mut().unwrap().remove("generated_at");
    result
}

fn seed_dispatch_unresolved_prerequisites(root: &Path) {
    artifact(root, "EPIC-001", "epic", "active", "Release", "", "Scope.");
    artifact(
        root,
        "PRD-001",
        "prd",
        "active",
        "Accepted",
        "",
        "Resolved.",
    );
    artifact(
        root,
        "PRD-002",
        "prd",
        "draft",
        "Pending",
        "",
        "Unresolved.",
    );
    artifact(
        root,
        "PRD-003",
        "prd",
        "draft",
        "Also pending",
        "",
        "Unresolved.",
    );
    for (id, title, links) in [
        (
            "RFC-001",
            "Cycle alpha",
            "  - target: RFC-002\n    relation: based_on\n",
        ),
        (
            "RFC-002",
            "Cycle beta",
            "  - target: RFC-001\n    relation: based_on\n",
        ),
        (
            "RFC-003",
            "Mixed parents",
            "  - target: PRD-001\n    relation: based_on\n  - target: PRD-003\n    relation: refines\n  - target: PRD-002\n    relation: supersedes\n",
        ),
        ("RFC-004", "Runnable control", ""),
        (
            "RFC-005",
            "Self loop",
            "  - target: RFC-005\n    relation: based_on\n",
        ),
    ] {
        let links = if links.is_empty() {
            String::new()
        } else {
            format!("links:\n{links}")
        };
        artifact(
            root,
            id,
            "rfc",
            "draft",
            title,
            &format!("parent_epic: EPIC-001\naffected_files: [src/{id}.rs]\n{links}"),
            "Dispatch regression.",
        );
    }
}

#[test]
fn dispatch_blocks_cycles_and_only_names_unresolved_parents_on_both_layouts() {
    let roots = paired(seed_dispatch_unresolved_prerequisites);
    let before = dispatch_json(roots[0].path(), &[]);
    let after = dispatch_json(roots[1].path(), &[]);
    assert_eq!(before, after);
    assert_eq!(after["candidate_count"], 1);
    assert_eq!(after["blocked_count"], 4);
    assert_eq!(after["claimed_count"], 0);
    assert_eq!(after["skipped_parse_errors"], 0);
    assert_eq!(after["buckets"], json!([["RFC-004"]]));
    let serial = after["serial_queue"].as_array().unwrap();
    assert_eq!(serial.len(), 4);
    for (id, reason) in [
        ("RFC-001", "blocked by dependencies: RFC-002"),
        ("RFC-002", "blocked by dependencies: RFC-001"),
        ("RFC-003", "blocked by dependencies: PRD-002, PRD-003"),
        ("RFC-005", "blocked by dependencies: RFC-005"),
    ] {
        assert!(
            serial
                .iter()
                .any(|entry| entry["id"] == id && entry["reason"] == reason)
        );
    }
}

#[test]
fn dispatch_defers_shared_files_across_two_agents() {
    let roots = paired(seed_dispatch);
    for root in &roots {
        success(
            root.path(),
            &["claim", "RFC-004", "--agent", "overlap-regression"],
        );
        let result = document(
            root.path(),
            &[
                "dispatch", "--agents", "2", "--kind", "rfc", "--epic", "EPIC-001", "--json",
            ],
        );
        assert_eq!(result["buckets"][0], json!(["RFC-001", "RFC-009"]));
        assert_eq!(result["buckets"][1], json!(["RFC-008"]));
        assert!(
            result["serial_queue"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| {
                    entry["id"] == "RFC-002"
                        && entry["reason"] == "file overlap >=0.30 with bucket 0"
                })
        );
    }
}

#[test]
fn dispatch_preserves_filters_claims_blockers_and_source_metadata() {
    let roots = paired(seed_dispatch);
    for root in &roots {
        success(
            root.path(),
            &["claim", "RFC-004", "--agent", "fixture-owner"],
        );
    }
    let before = dispatch_json(roots[0].path(), &[]);
    let after = dispatch_json(roots[1].path(), &[]);
    assert_eq!(before, after);
    assert_eq!(after["candidate_count"], 6);
    assert_eq!(after["claimed_count"], 1);
    assert_eq!(after["blocked_count"], 1);
    assert_eq!(after["skipped_parse_errors"], 0);
    assert_eq!(after["buckets"], json!([["RFC-001", "RFC-008", "RFC-009"]]));
    let serial = after["serial_queue"].as_array().unwrap();
    assert!(serial.iter().any(|entry| {
        entry["id"] == "RFC-002" && entry["reason"].as_str().unwrap().contains("overlap")
    }));
    assert!(serial.iter().any(|entry| {
        entry["id"] == "RFC-007" && entry["reason"].as_str().unwrap().contains("affected_files")
    }));
    assert!(serial.iter().any(|entry| {
        entry["id"] == "RFC-003" && entry["reason"] == "blocked by dependencies: PRD-001"
    }));
    assert_eq!(
        after["_next_action"],
        "forgeplan claim RFC-001 --agent agent-0"
    );
    for root in &roots {
        let active = dispatch_json(root.path(), &["--status", "active"]);
        assert_eq!(active["candidate_count"], 1);
        assert_eq!(active["buckets"], json!([["RFC-005"]]));
        let any = dispatch_json(root.path(), &["--status", "any"]);
        assert_eq!(any["candidate_count"], 7);
        assert!(
            any["buckets"][0]
                .as_array()
                .unwrap()
                .contains(&json!("RFC-005"))
        );
        let other = document(
            root.path(),
            &[
                "dispatch", "-n", "2", "-t", "rfc", "--epic", "EPIC-002", "--json",
            ],
        );
        assert_eq!(other["candidate_count"], 1);
        assert_eq!(other["buckets"], json!([["RFC-006"], []]));
        let text = text(
            root.path(),
            &[
                "dispatch", "--agents", "1", "--kind", "rfc", "--epic", "EPIC-001",
            ],
        );
        assert!(text.contains("Dispatch plan") && text.contains("Candidates:        6"));
        assert!(text.contains("blocked by dependencies: PRD-001"));
        for invalid in [
            vec!["dispatch", "--agents", "0"],
            vec!["dispatch", "--agents", "65"],
            vec!["dispatch", "--agents", "1", "--overlap-threshold", "1.5"],
        ] {
            let out = read_output(root.path(), &invalid);
            assert!(!out.status.success());
            assert!(!out.stderr.is_empty());
        }
    }
}

#[test]
fn migrated_reads_see_offline_source_changes_via_lazy_republish() {
    let roots = paired(seed_graph);
    let root = roots[1].path();
    let before = document(root, &["blocked", "RFC-001", "--json"]);
    assert_eq!(before["blocked"], true);
    artifact(
        root,
        "PRD-001",
        "prd",
        "active",
        "Pending",
        "parent_epic: EPIC-001\n",
        "Now resolved offline.",
    );
    artifact(
        root,
        "RFC-007",
        "rfc",
        "draft",
        "Epic member",
        "parent_epic: EPIC-001\nlinks:\n  - target: PRD-002\n    relation: based_on\n",
        "A new offline dependency.",
    );
    // Post-edit reads run through the dirty path — reconcile republished
    // the offline writes into a fresh generation.
    let blocked = document_dirty(root, &["blocked", "RFC-001", "--json"]);
    assert_eq!(blocked["blocked"], false);
    let order = document(root, &["order", "--json"]);
    assert!(
        order["ready"]
            .as_array()
            .unwrap()
            .contains(&json!("RFC-001"))
    );
    let graph = document(root, &["graph", "--json"]);
    assert!(has_edge(&graph, "RFC-007", "PRD-002", "based_on"));
    let tree = document(root, &["tree", "--json"]);
    let nodes = tree.as_array().unwrap();
    assert_eq!(find_node(nodes, "PRD-001").unwrap()["status"], "active");
    let parent = find_node(nodes, "PRD-002").unwrap();
    assert!(
        parent["children"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["id"] == "RFC-007")
    );
}

#[test]
fn migrated_dispatch_uses_republished_frontmatter_after_source_rename_and_edit() {
    let roots = paired(seed_dispatch);
    let root = roots[1].path();
    let before = dispatch_json(root, &[]);
    assert!(
        !before["buckets"][0]
            .as_array()
            .unwrap()
            .contains(&json!("RFC-002"))
    );
    let path = artifact(
        root,
        "RFC-001",
        "rfc",
        "draft",
        "Alpha",
        "parent_epic: EPIC-001\ndomain: backend\naffected_files: [src/offline.rs]\n",
        "Changed offline.",
    );
    std::fs::rename(&path, path.with_file_name("independently-named-source.md")).unwrap();
    let after = dispatch_json_dirty(root, &[]);
    assert_eq!(after["skipped_parse_errors"], 0);
    let bucket = after["buckets"][0].as_array().unwrap();
    assert!(bucket.contains(&json!("RFC-001")) && bucket.contains(&json!("RFC-002")));
    let moved = root.join(".forgeplan/rfcs/independently-named-source.md");
    let original = std::fs::read_to_string(&moved).unwrap();
    std::fs::write(
        &moved,
        original.replace("parent_epic: EPIC-001", "parent_epic: EPIC-002"),
    )
    .unwrap();
    let filtered = dispatch_json_dirty(root, &[]);
    assert_eq!(
        filtered["candidate_count"],
        after["candidate_count"].as_u64().unwrap() - 1
    );
    assert!(
        !filtered["buckets"][0]
            .as_array()
            .unwrap()
            .contains(&json!("RFC-001"))
    );
}

#[test]
fn corrupt_capture_is_an_error_for_every_graph_consumer() {
    let roots = paired(seed_graph);
    let root = roots[1].path();
    std::fs::write(
        root.join(".forgeplan/lance/CURRENT.json"),
        "{ broken pointer",
    )
    .unwrap();
    for args in [
        vec!["graph", "--json"],
        vec!["blocked", "--json"],
        vec!["blocked", "RFC-001", "--json"],
        vec!["order", "--json"],
        vec!["tree", "--json"],
        vec!["dispatch", "--agents", "2", "--json"],
    ] {
        let out = read_output(root, &args);
        assert!(
            !out.status.success(),
            "{args:?} reported a false empty success"
        );
        assert!(!out.stderr.is_empty(), "{args:?} failed silently");
        // P3 JSON envelope: a failed --json read may emit
        // {"ok": false, "error": "…"} on stdout. What is forbidden is a fake
        // report payload — any stdout that parses and is not the envelope.
        let parsed = serde_json::from_slice::<Value>(&out.stdout);
        if let Ok(v) = parsed {
            assert_eq!(
                v["ok"], false,
                "{args:?} emitted a fake report instead of the error envelope"
            );
        }
    }
}
