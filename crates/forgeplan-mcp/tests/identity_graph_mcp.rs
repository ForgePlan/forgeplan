//! The identity graph and the shared identity, seen from the MCP side.
//!
//! SPEC-009 asks two things of the graph and one of the identity:
//!
//! * the graph's node id is the document's CANONICAL KEY and every node is
//!   labelled with its display id and its title — two documents that share
//!   a display id stay two vertices;
//! * the capture and the legacy index are DIFFERENT document sets — the
//!   capture knows each document's relative path, the index does not — but
//!   they must agree on IDENTITY: the same document gets the same canonical
//!   key from both routes.

use std::sync::Arc;

use forgeplan_core::constellation::capture::CaptureLimits;
use forgeplan_core::constellation::facade::{self, MaintainCapability};
use forgeplan_core::db::store::{LanceStore, NewArtifact};
use forgeplan_core::workspace;

mod common;
use common::McpFixture;

/// Seed two documents that carry the SAME display id, linked to each other.
///
/// Their canonical keys differ, so neither is an identity collision: the
/// display id is the alias they share, and it is the alias that must not
/// pick a winner.
fn mint_fixture_key(kind: &str, title: &str) -> String {
    let kind = kind
        .parse::<forgeplan_core::artifact::types::ArtifactKind>()
        .expect("valid artifact kind");
    forgeplan_core::artifact::canonical_key::mint_artifact_key(&kind, title)
        .expect("mint canonical key")
}

async fn seed_two_prds_sharing_one_display_id(
    store: Arc<LanceStore>,
    seed_guard: Arc<workspace::lock::WorkspaceLock>,
) {
    let mut keys = Vec::new();
    for title in ["Alpha", "Beta"] {
        let key = mint_fixture_key("prd", title);
        let body = format!(
            "---\nid: PRD-001\nkind: prd\ntitle: {title}\nslug: {key}\n---\n\n{title} body."
        );
        store
            .create_artifact_for_test(
                &seed_guard,
                &NewArtifact {
                    canonical_key: key.clone(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "draft".to_string(),
                    title: title.to_string(),
                    body,
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed artifact");
        keys.push(key);
    }
    store
        .add_relation_for_test(&seed_guard, &keys[0], &keys[1], "based_on")
        .await
        .expect("seed relation");
}

async fn seed_topology_with_shared_alias(
    store: Arc<LanceStore>,
    guard: Arc<workspace::lock::WorkspaceLock>,
) {
    for (id, title, kind, status) in [
        ("PRD-001", "draft PRD", "prd", "draft"),
        ("PRD-001", "active PRD", "prd", "active"),
        ("RFC-001", "draft dependency", "rfc", "draft"),
        ("RFC-002", "active dependency", "rfc", "draft"),
    ] {
        let key = mint_fixture_key(kind, title);
        let body = format!(
            "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: {title}\nslug: {key}\n---\n\n{title} body."
        );
        store
            .create_artifact_for_test(
                &guard,
                &NewArtifact {
                    canonical_key: key,
                    id: id.to_string(),
                    kind: kind.to_string(),
                    status: status.to_string(),
                    title: title.to_string(),
                    body,
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .expect("seed topology artifact");
    }
    let records = store
        .list_records(&*guard, None)
        .await
        .expect("list topology seeds");
    let prds: Vec<_> = records
        .iter()
        .filter(|record| record.kind == "prd")
        .collect();
    let rfcs: Vec<_> = records
        .iter()
        .filter(|record| record.kind == "rfc")
        .collect();
    let draft_prd = prds
        .iter()
        .find(|record| record.title == "draft PRD")
        .unwrap();
    let active_prd = prds
        .iter()
        .find(|record| record.title == "active PRD")
        .unwrap();
    let draft_rfc = rfcs.iter().find(|record| record.id == "RFC-001").unwrap();
    let active_rfc = rfcs.iter().find(|record| record.id == "RFC-002").unwrap();
    for (from, to) in [
        (&draft_rfc.canonical_key, &draft_prd.canonical_key),
        (&active_rfc.canonical_key, &active_prd.canonical_key),
    ] {
        store
            .add_relation_for_test(&guard, from, to, "based_on")
            .await
            .expect("seed dependency");
    }
}

/// The graph keeps two documents that share a display id apart.
///
/// The node id is the canonical key — the identity — and every node is
/// labelled with its display id AND its title. Two claimants of one display
/// id are two vertices, each with its own title; merging them would lose a
/// document.
#[tokio::test]
async fn the_graph_keeps_two_documents_that_share_a_display_id_apart() {
    let fixture = McpFixture::new_with_seed(seed_two_prds_sharing_one_display_id).await;

    let envelope = fixture
        .call_tool_json("forgeplan_graph", serde_json::json!({}))
        .await;
    let payload = envelope.assert_ok();
    let mermaid = payload["mermaid"].as_str().expect("the graph payload");
    let listed = fixture
        .call_tool_json("forgeplan_list", serde_json::json!({}))
        .await
        .assert_ok()
        .clone();
    let records = listed["artifacts"].as_array().expect("artifact list");
    let key_for = |title: &str| {
        records
            .iter()
            .find(|record| record["title"] == title)
            .unwrap_or_else(|| panic!("missing seeded record {title:?}"))["canonical_key"]
            .as_str()
            .expect("canonical key")
            .to_string()
    };
    let alpha_key = key_for("Alpha");
    let beta_key = key_for("Beta");
    assert_ne!(alpha_key, beta_key);
    let node_id = |label: &str| {
        mermaid
            .lines()
            .find_map(|line| {
                let (node, rendered_label) = line.split_once("[\"")?;
                rendered_label
                    .starts_with(label)
                    .then(|| node.trim().to_string())
            })
            .unwrap_or_else(|| panic!("graph node label {label:?} missing: {mermaid}"))
    };
    let alpha_node = node_id("PRD-001 · Alpha");
    let beta_node = node_id("PRD-001 · Beta");

    assert!(
        mermaid.contains("PRD-001 · Alpha") && mermaid.contains("PRD-001 · Beta"),
        "each claimant must remain a distinct vertex with its title: {mermaid}"
    );
    assert_eq!(
        mermaid.matches("PRD-001 · ").count(),
        2,
        "both documents sharing the display id must remain distinct vertices: {mermaid}"
    );
    assert!(mermaid.contains(&format!("{alpha_node} -->|based_on| {beta_node}")));
    assert!(
        !mermaid.contains(r#""PRD-001["#),
        "the shared display id must never be a node id: {mermaid}"
    );
}

#[tokio::test]
async fn order_and_blocked_use_canonical_keys_for_shared_aliases() {
    let fixture = McpFixture::new_with_seed(seed_topology_with_shared_alias).await;
    let listed = fixture
        .call_tool_json("forgeplan_list", serde_json::json!({}))
        .await
        .assert_ok()
        .clone();
    let records = listed["artifacts"].as_array().expect("artifact list");
    let key_for = |title: &str| {
        records
            .iter()
            .find(|record| record["title"] == title)
            .unwrap_or_else(|| panic!("missing seeded record {title:?}"))["canonical_key"]
            .as_str()
            .expect("canonical key")
            .to_string()
    };
    let draft_key = key_for("draft dependency");
    let active_key = key_for("active dependency");
    let draft_prd_key = key_for("draft PRD");
    let active_prd_key = key_for("active PRD");
    let expected_entry = entry_for_draft(&draft_key, &draft_prd_key);
    let order = fixture
        .call_tool_json("forgeplan_order", serde_json::json!({}))
        .await
        .assert_ok()
        .clone();
    let blocked = order["blocked"].as_array().unwrap();
    let entry = blocked
        .iter()
        .find(|entry| entry["canonical_key"] == draft_key)
        .unwrap();
    assert_eq!(entry["id"], "RFC-001");
    assert_eq!(entry["blocked_by"], serde_json::json!(["PRD-001"]));
    assert_eq!(
        entry["blocked_by_canonical_keys"],
        serde_json::json!([draft_prd_key])
    );
    assert!(
        !blocked
            .iter()
            .any(|entry| entry["canonical_key"] == active_key)
    );
    assert!(
        order["ready_canonical_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == &active_key)
    );
    assert!(
        order["order"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "RFC-001")
    );

    let all = fixture
        .call_tool_json("forgeplan_blocked", serde_json::json!({}))
        .await
        .assert_ok()
        .clone();
    assert!(
        all["blocked"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry == &expected_entry)
    );
    let target = fixture
        .call_tool_json("forgeplan_blocked", serde_json::json!({"id": draft_key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(target["blocked"], serde_json::json!([expected_entry]));
    let active = fixture
        .call_tool_json("forgeplan_blocked", serde_json::json!({"id": active_key}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(active["blocked_count"], 0);

    let mut before: Vec<_> = std::fs::read_dir(fixture.workspace_path.join("prds"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap())
        })
        .collect();
    before.sort_by(|a, b| a.0.cmp(&b.0));
    let ambiguous = fixture
        .call_tool_json("forgeplan_blocked", serde_json::json!({"id": "PRD-001"}))
        .await;
    assert!(ambiguous.is_error);
    assert!(ambiguous.raw_text.contains("ambiguous"));
    assert!(ambiguous.raw_text.contains(&draft_prd_key));
    assert!(ambiguous.raw_text.contains(&active_prd_key));
    for (path, contents) in before {
        assert_eq!(std::fs::read(path).unwrap(), contents);
    }
    let after = fixture
        .call_tool_json("forgeplan_blocked", serde_json::json!({}))
        .await
        .assert_ok()
        .clone();
    assert_eq!(after["blocked"], all["blocked"]);
}

fn entry_for_draft(draft_key: &str, draft_prd_key: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "RFC-001",
        "canonical_key": draft_key,
        "blocked_by": ["PRD-001"],
        "blocked_by_canonical_keys": [draft_prd_key]
    })
}

#[tokio::test]
async fn dispatch_defers_shared_files_but_parallelizes_unrelated_work() {
    let temp = tempfile::TempDir::new().unwrap();
    let ws = workspace::init_workspace(temp.path(), "dispatch-overlap").unwrap();
    let specs = [
        ("RFC-101", "Shared alpha", "src/shared.rs"),
        ("RFC-102", "Shared beta", "src/shared.rs"),
        ("RFC-103", "Unrelated", "src/unrelated.rs"),
    ];
    let mut keys = Vec::new();
    for (id, title, path) in specs {
        let key = mint_fixture_key("rfc", title);
        let body = format!(
            "---\nid: {id}\nkind: rfc\nstatus: draft\ntitle: {title}\n\
             slug: {key}\ndepth: tactical\naffected_files: [{path}]\n---\n\nDispatch regression.\n"
        );
        std::fs::create_dir_all(ws.join("rfcs")).unwrap();
        std::fs::write(ws.join("rfcs").join(format!("{key}.md")), body).unwrap();
        keys.push(key);
    }

    let canonical = ws
        .canonicalize()
        .expect("workspace directory canonicalizes");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut budget = forgeplan_core::constellation::capture::CaptureBudget::until(deadline);
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &canonical,
        &mut budget,
    )
    .expect("open fixture source root");
    let capability =
        MaintainCapability::from_opened_root(canonical, root).expect("bind fixture source root");
    facade::maintain_index(&capability, CaptureLimits::default(), deadline)
        .await
        .expect("bootstrap the Constellation index");

    let fixture = McpFixture::new_rooted(temp.path().to_path_buf()).await;
    let result = fixture
        .call_tool_json(
            "forgeplan_dispatch",
            serde_json::json!({"agents": 2, "kind": "rfc"}),
        )
        .await
        .assert_ok()
        .clone();
    let buckets = result["buckets"].as_array().expect("agent buckets");
    assert_eq!(buckets.len(), 2);
    let first = buckets[0].as_array().unwrap();
    let second = buckets[1].as_array().unwrap();
    let assigned_shared = keys[..2]
        .iter()
        .find(|key| {
            first.contains(&serde_json::json!(key)) || second.contains(&serde_json::json!(key))
        })
        .expect("one shared-file artifact assigned");
    let deferred_shared = keys[..2]
        .iter()
        .find(|key| *key != assigned_shared)
        .expect("other shared-file artifact deferred");
    let assigned_bucket = if first.contains(&serde_json::json!(assigned_shared)) {
        first
    } else {
        second
    };
    let other_bucket = if std::ptr::eq(assigned_bucket, first) {
        second
    } else {
        first
    };
    assert!(other_bucket.contains(&serde_json::json!(&keys[2])));
    assert!(!first.contains(&serde_json::json!(deferred_shared)));
    assert!(!second.contains(&serde_json::json!(deferred_shared)));
    assert!(
        result["serial_queue"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["id"] == *deferred_shared
                && entry["reason"] == "file overlap >=0.30 with bucket 0")
    );
}

#[tokio::test]
async fn dispatch_blocks_cycles_and_reports_only_unresolved_capture_parents() {
    let temp = tempfile::TempDir::new().unwrap();
    let ws = workspace::init_workspace(temp.path(), "dispatch-prerequisites").unwrap();
    let specs = [
        ("RFC-001", "Cycle alpha", "rfc", "draft"),
        ("RFC-002", "Cycle beta", "rfc", "draft"),
        ("RFC-003", "Mixed parents", "rfc", "draft"),
        ("RFC-004", "Runnable control", "rfc", "draft"),
        ("RFC-005", "Self loop", "rfc", "draft"),
        ("PRD-001", "Accepted parent", "prd", "active"),
        ("PRD-002", "Pending parent", "prd", "draft"),
        ("PRD-003", "Also pending", "prd", "draft"),
    ];
    let keys: Vec<_> = specs
        .iter()
        .map(|(_, title, kind, _)| mint_fixture_key(kind, title))
        .collect();
    for (index, (id, title, kind, status)) in specs.iter().enumerate() {
        let targets: Vec<_> = match index {
            0 => vec![(1, "based_on")],
            1 => vec![(0, "based_on")],
            2 => vec![(5, "based_on"), (6, "supersedes"), (7, "refines")],
            4 => vec![(4, "based_on")],
            _ => Vec::new(),
        };
        let mut links = String::new();
        if !targets.is_empty() {
            links.push_str("links:\n");
            for (target, relation) in targets {
                links.push_str(&format!(
                    "  - target: {}\n    relation: {relation}\n",
                    keys[target]
                ));
            }
        }
        let dir = if *kind == "rfc" { "rfcs" } else { "prds" };
        std::fs::create_dir_all(ws.join(dir)).unwrap();
        std::fs::write(
            ws.join(dir).join(format!("{}.md", keys[index])),
            format!(
                "---\nid: {id}\nkind: {kind}\nstatus: {status}\ntitle: {title}\n\
                 slug: {}\ndepth: tactical\naffected_files: [src/{id}.rs]\n{links}---\n\nDispatch regression.\n",
                keys[index]
            ),
        )
        .unwrap();
    }

    let canonical = ws
        .canonicalize()
        .expect("workspace directory canonicalizes");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let mut budget = forgeplan_core::constellation::capture::CaptureBudget::until(deadline);
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &canonical,
        &mut budget,
    )
    .expect("open fixture source root");
    let capability =
        MaintainCapability::from_opened_root(canonical, root).expect("bind fixture source root");
    facade::maintain_index(&capability, CaptureLimits::default(), deadline)
        .await
        .expect("bootstrap the Constellation index");
    assert!(facade::workspace_is_migrated(&ws));

    let fixture = McpFixture::new_rooted(temp.path().to_path_buf()).await;
    let result = fixture
        .call_tool_json(
            "forgeplan_dispatch",
            serde_json::json!({"agents": 1, "kind": "rfc"}),
        )
        .await
        .assert_ok()
        .clone();
    assert_eq!(result["candidate_count"], 1);
    assert_eq!(result["blocked_count"], 4);
    assert_eq!(result["buckets"], serde_json::json!([[keys[3]]]));
    let serial = result["serial_queue"].as_array().unwrap();
    assert_eq!(serial.len(), 4);
    let mut unresolved = [keys[6].as_str(), keys[7].as_str()];
    unresolved.sort_unstable();
    for (source, reason) in [
        (0, format!("blocked by dependencies: {}", keys[1])),
        (1, format!("blocked by dependencies: {}", keys[0])),
        (
            2,
            format!(
                "blocked by dependencies: {}, {}",
                unresolved[0], unresolved[1]
            ),
        ),
        (4, format!("blocked by dependencies: {}", keys[4])),
    ] {
        assert!(
            serial
                .iter()
                .any(|entry| { entry["id"] == keys[source] && entry["reason"] == reason })
        );
    }
}

/// The capture and the index name one document the same way.
///
/// They are different document sets — the capture knows each document's
/// workspace-relative path, the index records none — and they are read
/// through different routes. What they must agree on is the IDENTITY: the
/// same document gets the same canonical key from both, because both apply
/// the ADR-030 rule to the same frontmatter.
#[tokio::test]
async fn the_capture_and_the_index_name_one_document_the_same_way() {
    let temp = tempfile::TempDir::new().unwrap();
    let workspace_dir = workspace::init_workspace(temp.path(), "identity-routes").expect("init");
    let key = mint_fixture_key("prd", "Alpha");
    let body = format!(
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Alpha\nslug: {key}\n---\n\nAlpha body.\n"
    );
    let canonical_path = std::path::PathBuf::from(format!("prds/{key}.md"));
    std::fs::write(workspace_dir.join(&canonical_path), &body).unwrap();

    // The capture route: the pinned read view of the workspace's Markdown.
    // It is read BEFORE the index exists, so the capture sees the
    // documents as they are on disk.
    let read = facade::open_workspace_read(&workspace_dir, None, CaptureLimits::default())
        .await
        .expect("the workspace reads");
    let captured = forgeplan_core::artifact::documents::capture_candidates(&read);
    assert_eq!(captured.len(), 1, "the capture holds the document");
    assert_eq!(
        captured[0].relative_path, canonical_path,
        "the capture knows the workspace-relative path"
    );

    // The index route: seed the same minted canonical key. The row is
    // keyed by the same identity found in the real canonical Markdown file.
    let index_temp = tempfile::TempDir::new().unwrap();
    let index_ws = workspace::init_workspace(index_temp.path(), "identity-index")
        .expect("init index workspace");
    let guard = workspace::acquire_workspace_lock(&index_ws).await.unwrap();
    let store = LanceStore::init_new(&index_ws, &guard)
        .await
        .expect("init store");
    store
        .create_artifact_for_test(
            &guard,
            &NewArtifact {
                canonical_key: key.clone(),
                id: "PRD-001".to_string(),
                kind: "prd".to_string(),
                status: "draft".to_string(),
                title: "Alpha".to_string(),
                body: body.to_string(),
                depth: "standard".to_string(),
                author: None,
                parent_epic: None,
                valid_until: None,
                tags: Vec::new(),
            },
        )
        .await
        .expect("seed the row");
    let rows = store
        .list_records(&guard, None)
        .await
        .expect("list the rows");
    let indexed = forgeplan_core::artifact::documents::candidates_from_records(&rows);
    assert_eq!(indexed.len(), 1, "the index holds the row");

    assert_eq!(
        captured[0].canonical_key, indexed[0].canonical_key,
        "the capture and the index must name one document the same way"
    );
    assert_eq!(
        captured[0].canonical_key, key,
        "the capture and index retain the minted canonical key"
    );
    assert_eq!(captured[0].display_id, indexed[0].display_id);
    assert_eq!(captured[0].title, indexed[0].title);
}
