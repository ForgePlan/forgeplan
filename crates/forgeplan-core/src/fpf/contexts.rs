//! Bounded Context detection — auto-detect artifact clusters from link graph.
//!
//! Uses connected-component analysis on the undirected link graph.
//! Artifacts that are densely connected form a "bounded context" (module).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::constellation::workspace_read::WorkspaceRead;
use crate::db::store::ArtifactRecord;

/// A detected bounded context (cluster of related artifacts).
#[derive(Debug, Clone)]
pub struct BoundedContext {
    /// Auto-generated name from the most common kind prefix.
    pub name: String,
    /// Artifact IDs in this context.
    pub members: Vec<String>,
    /// Internal link count (edges within the context).
    pub internal_links: usize,
    /// External link count (edges crossing context boundary).
    pub external_links: usize,
    /// Cohesion = internal / (internal + external). Higher = more cohesive.
    pub cohesion: f64,
}

/// Detect bounded contexts using connected components on the link graph.
///
/// Each connected component = one bounded context.
/// Singletons (no links) are grouped into an "Unlinked" context.
pub fn detect(records: &[ArtifactRecord], edges: &[(String, String)]) -> Vec<BoundedContext> {
    // The edge endpoints are canonical keys (ADR-030); `r.id` is the display
    // alias, which may repeat. Matching the two would silently empty the
    // adjacency list and collapse every cluster into "Unlinked".
    let all_ids: BTreeSet<String> = records.iter().map(|r| r.canonical_key.clone()).collect();

    // Build adjacency list (undirected)
    let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (src, tgt) in edges {
        if all_ids.contains(src) && all_ids.contains(tgt) {
            adj.entry(src.clone()).or_default().insert(tgt.clone());
            adj.entry(tgt.clone()).or_default().insert(src.clone());
        }
    }

    // BFS to find connected components
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut components: Vec<Vec<String>> = Vec::new();

    for id in &all_ids {
        if visited.contains(id) {
            continue;
        }
        // Check if this node has any edges
        if !adj.contains_key(id) {
            visited.insert(id.clone());
            continue; // Skip singletons for now
        }

        let mut component = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back(id.clone());
        visited.insert(id.clone());

        while let Some(current) = queue.pop_front() {
            component.push(current.clone());
            if let Some(neighbors) = adj.get(&current) {
                for neighbor in neighbors {
                    if !visited.contains(neighbor) {
                        visited.insert(neighbor.clone());
                        queue.push_back(neighbor.clone());
                    }
                }
            }
        }

        component.sort();
        components.push(component);
    }

    // Collect singletons (no adjacency = no links to other artifacts)
    let singletons: Vec<String> = all_ids
        .iter()
        .filter(|id| !adj.contains_key(*id))
        .cloned()
        .collect();

    // Build BoundedContext for each component
    let mut contexts: Vec<BoundedContext> = Vec::new();

    for (i, members) in components.iter().enumerate() {
        if members.len() < 2 {
            continue; // Skip trivial components
        }

        let member_set: BTreeSet<&String> = members.iter().collect();

        // Count internal vs external links
        let mut internal = 0;
        let mut external = 0;
        for (src, tgt) in edges {
            let src_in = member_set.contains(src);
            let tgt_in = member_set.contains(tgt);
            if src_in && tgt_in {
                internal += 1;
            } else if src_in || tgt_in {
                external += 1;
            }
        }

        let cohesion = if internal + external > 0 {
            internal as f64 / (internal + external) as f64
        } else {
            0.0
        };

        // Name from dominant kind
        let name = name_from_members(members, i);

        contexts.push(BoundedContext {
            name,
            members: members.clone(),
            internal_links: internal,
            external_links: external,
            cohesion,
        });
    }

    // Add unlinked context if there are orphans
    if !singletons.is_empty() {
        contexts.push(BoundedContext {
            name: "Unlinked".to_string(),
            members: singletons,
            internal_links: 0,
            external_links: 0,
            cohesion: 0.0,
        });
    }

    // Sort by size descending
    contexts.sort_by_key(|c| std::cmp::Reverse(c.members.len()));

    contexts
}

/// Generate a name from the most common kind in the cluster.
fn name_from_members(members: &[String], index: usize) -> String {
    let mut kind_count: BTreeMap<&str, usize> = BTreeMap::new();
    for id in members {
        let kind = if id.to_uppercase().starts_with("PRD") {
            "PRD"
        } else if id.to_uppercase().starts_with("RFC") {
            "RFC"
        } else if id.to_uppercase().starts_with("EPIC") {
            "Epic"
        } else if id.to_uppercase().starts_with("ADR") {
            "ADR"
        } else if id.to_uppercase().starts_with("PROB") {
            "Problem"
        } else {
            "Mixed"
        };
        *kind_count.entry(kind).or_default() += 1;
    }

    let dominant = kind_count
        .into_iter()
        .max_by_key(|(_, c)| *c)
        .map(|(k, _)| k)
        .unwrap_or("Mixed");

    format!("Context-{} ({})", index + 1, dominant)
}

/// Detect which bounded context a specific artifact belongs to.
///
/// Returns (cluster_name, member_count, cohesion), including the `Unlinked`
/// group for singletons, or None if the artifact is absent from the graph.
pub async fn detect_for_artifact(
    store: &crate::db::store::LanceStore,
    permit: &dyn crate::workspace::lock::WorkspaceReadPermit,
    artifact_id: &str,
) -> anyhow::Result<Option<(String, usize, f64)>> {
    let all_records = store.list_records(permit, None).await?;
    let all_relations = store.get_all_relations(permit).await?;
    let candidates = crate::artifact::documents::candidates_from_records(&all_records);
    let canonical = crate::artifact::canonical_key::resolve_artifact(artifact_id, &candidates)?
        .map(|resolved| resolved.identity.canonical_key);
    Ok(canonical
        .and_then(|key| detect_for_artifact_from_records(&all_records, &all_relations, &key)))
}

/// Detect an artifact's bounded context from one captured record and relation set.
///
/// Shares the legacy detector, including the `Unlinked` group for singletons.
pub async fn detect_for_artifact_captured(
    read: &WorkspaceRead,
    artifact_id: &str,
) -> anyhow::Result<Option<(String, usize, f64)>> {
    let resolved = read.resolve_artifact(artifact_id)?;
    Ok(resolved.and_then(|artifact| {
        detect_for_artifact_from_records(
            read.records(),
            &read.get_all_relations(),
            &artifact.identity.canonical_key,
        )
    }))
}

fn detect_for_artifact_from_records(
    records: &[ArtifactRecord],
    relations: &[(String, String, String)],
    canonical_key: &str,
) -> Option<(String, usize, f64)> {
    let edges: Vec<(String, String)> = relations
        .iter()
        .map(|(s, t, _)| (s.clone(), t.clone()))
        .collect();
    detect(records, &edges)
        .into_iter()
        .find(|c| c.members.iter().any(|member| member == canonical_key))
        .map(|c| (c.name, c.members.len(), c.cohesion))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rooted_context_refuses_ambiguous_display_alias() {
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        for directory in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(ws.join(directory)).unwrap();
        }
        for (file, slug) in [("first.md", "prd-first"), ("second.md", "prd-second")] {
            std::fs::write(ws.join("prds").join(file), format!(
                "---\nid: PRD-001\nslug: {slug}\nkind: prd\ntitle: {slug}\nstatus: draft\n---\n\nbody\n"
            )).unwrap();
        }
        let basis = crate::constellation::facade::open_rooted_canonical_read(
            &ws,
            crate::constellation::capture::CaptureLimits::default(),
        )
        .await
        .unwrap();
        let read = WorkspaceRead::from_rooted_basis(std::sync::Arc::new(basis)).unwrap();
        let resolution = read.resolve_artifact("PRD-001").unwrap_err();
        let crate::artifact::canonical_key::ResolveError::Ambiguous { input, candidates } =
            resolution
        else {
            panic!("the shared display alias must remain ambiguous");
        };
        assert_eq!(input, "PRD-001");
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| (
                    candidate.canonical_key.as_str(),
                    candidate.relative_path.as_path()
                ))
                .collect::<Vec<_>>(),
            [
                ("prd-first", std::path::Path::new("prds/first.md")),
                ("prd-second", std::path::Path::new("prds/second.md")),
            ]
        );
        let error = detect_for_artifact_captured(&read, "PRD-001")
            .await
            .unwrap_err();
        let propagated = error
            .downcast_ref::<crate::artifact::canonical_key::ResolveError>()
            .unwrap();
        assert_eq!(
            propagated,
            &crate::artifact::canonical_key::ResolveError::Ambiguous {
                input: "PRD-001".into(),
                candidates,
            }
        );
    }

    #[tokio::test]
    async fn rooted_context_uses_one_capture_after_source_changes() {
        use std::sync::Arc;
        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        for directory in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(ws.join(directory)).unwrap();
        }
        let first = ws.join("prds/first.md");
        std::fs::write(&first, "---\nid: PRD-001\nkind: prd\ntitle: First\nstatus: draft\ncustom_check: retained\nlinks:\n  - target: PRD-002\n    relation: based_on\n---\n\nFirst body\n").unwrap();
        std::fs::write(
            ws.join("prds/second.md"),
            "---\nid: PRD-002\nkind: prd\ntitle: Second\nstatus: draft\n---\n\nSecond body\n",
        )
        .unwrap();
        let basis = crate::constellation::facade::open_rooted_canonical_read(
            &ws,
            crate::constellation::capture::CaptureLimits::default(),
        )
        .await
        .unwrap();
        let basis = Arc::new(basis);
        let guard = crate::workspace::lock::WorkspaceReadAdmission::Rooted(basis.clone());
        assert!(
            crate::workspace::lock::WorkspaceReadPermit::matches_workspace(&guard, &ws).is_err()
        );
        let read = WorkspaceRead::from_rooted_basis(basis).unwrap();
        assert_eq!(
            read.captured_frontmatter("PRD-001")
                .unwrap()
                .get("custom_check")
                .and_then(serde_yaml::Value::as_str),
            Some("retained")
        );
        assert_eq!(
            read.frontmatter_map_with_links(read.get_record("PRD-001").unwrap())
                .get("custom_check")
                .and_then(serde_yaml::Value::as_str),
            Some("retained")
        );
        std::fs::write(
            &first,
            "---\nid: PRD-001\nkind: prd\ntitle: Changed\nstatus: draft\n---\n\nChanged body\n",
        )
        .unwrap();
        let old = detect_for_artifact_captured(&read, "PRD-001")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(old.1, 2);
        assert_eq!(read.get_record("PRD-001").unwrap().title, "First");
        let basis = crate::constellation::facade::open_rooted_canonical_read(
            &ws,
            crate::constellation::capture::CaptureLimits::default(),
        )
        .await
        .unwrap();
        let fresh = WorkspaceRead::from_rooted_basis(Arc::new(basis)).unwrap();
        assert_eq!(
            detect_for_artifact_captured(&fresh, "PRD-001")
                .await
                .unwrap()
                .unwrap()
                .0,
            "Unlinked"
        );
        assert_eq!(fresh.get_record("PRD-001").unwrap().title, "Changed");
        assert!(!ws.join("lance").exists());
        assert!(!ws.join(".lock").exists());
    }

    #[tokio::test]
    async fn captured_artifact_context_matches_legacy_graph_and_unlinked_members() {
        use crate::db::store::{LanceStore, NewArtifact};

        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let ws = base.join(".forgeplan");
        for directory in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(ws.join(directory)).unwrap();
        }
        for (directory, id, kind, links) in [
            (
                "prds",
                "PRD-001",
                "prd",
                "links:\n  - target: PRD-002\n    relation: based_on\n  - target: PRD-404\n    relation: refines\n",
            ),
            ("prds", "PRD-002", "prd", ""),
            ("notes", "NOTE-001", "note", ""),
        ] {
            std::fs::write(
                ws.join(directory).join(format!("{id}.md")),
                format!(
                    "---\nid: {id}\nkind: {kind}\ntitle: Context {id}\nstatus: draft\n\
                     depth: standard\n{links}---\n\n## Summary\n\nContext fixture.\n"
                ),
            )
            .unwrap();
        }
        let read = crate::constellation::facade::open_workspace_read(
            &ws,
            None,
            crate::constellation::capture::CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert!(!ws.join("lance").exists());

        let legacy_ws = base.join("legacy/.forgeplan");
        let guard = crate::workspace::lock::acquire_workspace_lock(&legacy_ws)
            .await
            .unwrap();
        let store = LanceStore::init_new(&legacy_ws, &guard).await.unwrap();
        for directory in crate::workspace::ARTIFACT_DIRS {
            let source = ws.join(directory);
            let dest = legacy_ws.join(directory);
            std::fs::create_dir_all(&dest).unwrap();
            for entry in std::fs::read_dir(source).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_file() {
                    std::fs::copy(entry.path(), dest.join(entry.file_name())).unwrap();
                }
            }
        }
        for record in read.records() {
            store
                .create_artifact(
                    &guard,
                    &NewArtifact {
                        canonical_key: record.canonical_key.clone(),
                        id: record.id.clone(),
                        kind: record.kind.clone(),
                        status: record.status.clone(),
                        title: record.title.clone(),
                        body: record.body.clone(),
                        depth: record.depth.clone(),
                        author: record.author.clone(),
                        parent_epic: record.parent_epic.clone(),
                        valid_until: record.valid_until.clone(),
                        tags: record.tags.clone(),
                    },
                )
                .await
                .unwrap();
        }
        for (source, target, relation) in read.get_all_relations() {
            store
                .add_relation(&guard, &source, &target, &relation)
                .await
                .unwrap();
        }

        for (id, expected) in [
            ("PRD-001", Some(("Context-1 (PRD)".to_string(), 2, 0.5))),
            ("prd-1", Some(("Context-1 (PRD)".to_string(), 2, 0.5))),
            ("PRD-002", Some(("Context-1 (PRD)".to_string(), 2, 0.5))),
            ("NOTE-001", Some(("Unlinked".to_string(), 1, 0.0))),
            ("PRD-404", None),
            ("prd-does-not-exist-k00000000000000000000000000000000", None),
        ] {
            let captured = detect_for_artifact_captured(&read, id).await.unwrap();
            let legacy = detect_for_artifact(&store, &guard, id).await.unwrap();
            assert_eq!(captured, expected, "{id}");
            assert_eq!(legacy, expected, "{id}");
        }
        assert!(
            !ws.join("lance").exists(),
            "context detection must remain read-only"
        );
    }

    #[tokio::test]
    async fn duplicate_display_alias_is_ambiguous_for_both_artifact_apis() {
        use crate::artifact::canonical_key::ResolveError;
        use crate::db::store::{LanceStore, NewArtifact};

        let tmp = tempfile::TempDir::new().unwrap();
        let ws = tmp.path().canonicalize().unwrap().join(".forgeplan");
        for directory in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(ws.join(directory)).unwrap();
        }
        for (path, id, slug) in [
            ("alpha.md", "PRD-001", "prd-alpha"),
            ("beta.md", "PRD-001", "prd-beta"),
        ] {
            std::fs::write(
                ws.join("prds").join(path),
                format!(
                    "---\nid: {id}\nkind: prd\ntitle: {slug}\nslug: {slug}\n\
                     status: draft\ndepth: standard\n---\n\n## Summary\n\nIdentity fixture.\n"
                ),
            )
            .unwrap();
        }

        let read = crate::constellation::facade::open_workspace_read(
            &ws,
            None,
            crate::constellation::capture::CaptureLimits {
                budget: std::time::Duration::from_secs(60),
                ..crate::constellation::capture::CaptureLimits::default()
            },
        )
        .await
        .unwrap();

        let legacy_ws = tmp.path().join("legacy/.forgeplan");
        let guard = crate::workspace::lock::acquire_workspace_lock(&legacy_ws)
            .await
            .unwrap();
        let store = LanceStore::init_new(&legacy_ws, &guard).await.unwrap();
        for record in read.records() {
            store
                .create_artifact(
                    &guard,
                    &NewArtifact {
                        canonical_key: record.canonical_key.clone(),
                        id: record.id.clone(),
                        kind: record.kind.clone(),
                        status: record.status.clone(),
                        title: record.title.clone(),
                        body: record.body.clone(),
                        depth: record.depth.clone(),
                        author: record.author.clone(),
                        parent_epic: record.parent_epic.clone(),
                        valid_until: record.valid_until.clone(),
                        tags: record.tags.clone(),
                    },
                )
                .await
                .unwrap();
        }

        for (selector, error) in [
            (
                "PRD-001",
                detect_for_artifact_captured(&read, "PRD-001")
                    .await
                    .unwrap_err(),
            ),
            (
                "PRD-001",
                detect_for_artifact(&store, &guard, "PRD-001")
                    .await
                    .unwrap_err(),
            ),
        ] {
            match error.downcast_ref::<ResolveError>() {
                Some(ResolveError::Ambiguous { input, candidates }) => {
                    assert_eq!(input, selector);
                    assert_eq!(
                        candidates
                            .iter()
                            .map(|candidate| candidate.canonical_key.as_str())
                            .collect::<Vec<_>>(),
                        ["prd-alpha", "prd-beta"]
                    );
                }
                other => panic!(
                    "expected ambiguity with complete candidates for {selector}, got {other:?}"
                ),
            }
        }

        // A canonical-key collision is not a listable read. Exercise the
        // selector-only census that reports both conflicting claimants.
        let collision_ws = tmp.path().join("collision/.forgeplan");
        std::fs::create_dir_all(collision_ws.join("prds")).unwrap();
        std::fs::write(collision_ws.join(".lock"), b"").unwrap();
        for (path, id) in [("conflict-a.md", "PRD-002"), ("conflict-b.md", "PRD-003")] {
            std::fs::write(
                collision_ws.join("prds").join(path),
                format!(
                    "---\nid: {id}\nkind: prd\ntitle: Conflict\nslug: prd-conflict\n\
                     status: draft\ndepth: standard\n---\n\nIdentity conflict.\n"
                ),
            )
            .unwrap();
        }
        let collision_guard = crate::workspace::lock::acquire_workspace_read_lock(&collision_ws)
            .await
            .unwrap();
        match crate::constellation::facade::open_workspace_selector_with_limits(
            &collision_ws,
            &collision_guard,
            "prd-conflict",
            crate::constellation::capture::CaptureLimits {
                budget: std::time::Duration::from_secs(60),
                ..crate::constellation::capture::CaptureLimits::default()
            },
        )
        .await
        {
            Err(crate::constellation::ConstellationError::Resolve(
                ResolveError::ConflictingCanonicalKey { key, candidates },
            )) => {
                assert_eq!(key, "prd-conflict");
                assert_eq!(
                    candidates
                        .iter()
                        .map(|candidate| candidate.display_id.as_str())
                        .collect::<Vec<_>>(),
                    ["PRD-002", "PRD-003"]
                );
            }
            Err(error) => panic!("expected selector collision inventory, got {error:?}"),
            Ok(_) => panic!("canonical collision unexpectedly resolved"),
        }
    }

    fn record(id: &str) -> ArtifactRecord {
        ArtifactRecord {
            canonical_key: id.into(),
            id: id.into(),
            kind: "prd".into(),
            status: "draft".into(),
            title: id.into(),
            body: String::new(),
            depth: "standard".into(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.0,
            valid_until: None,
            created_at: "2026-01-01T00:00:00".into(),
            updated_at: "2026-01-01T00:00:00".into(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        }
    }

    #[test]
    fn no_edges_no_contexts() {
        let records = vec![record("PRD-001"), record("PRD-002")];
        let contexts = detect(&records, &[]);
        // Singletons go to "Unlinked"
        assert!(contexts.iter().any(|c| c.name == "Unlinked"));
    }

    #[test]
    fn connected_artifacts_form_cluster() {
        let records = vec![
            record("PRD-001"),
            record("RFC-001"),
            record("ADR-001"),
            record("NOTE-001"),
        ];
        let edges = vec![
            ("PRD-001".into(), "RFC-001".into()),
            ("RFC-001".into(), "ADR-001".into()),
        ];
        let contexts = detect(&records, &edges);

        // PRD-001, RFC-001, ADR-001 should be in one context
        let main_ctx = contexts.iter().find(|c| c.members.len() == 3);
        assert!(main_ctx.is_some(), "Expected a 3-member cluster");
        let ctx = main_ctx.unwrap();
        assert!(ctx.members.contains(&"PRD-001".to_string()));
        assert!(ctx.members.contains(&"RFC-001".to_string()));
        assert!(ctx.members.contains(&"ADR-001".to_string()));

        // NOTE-001 should be in Unlinked
        let unlinked = contexts.iter().find(|c| c.name == "Unlinked");
        assert!(unlinked.is_some());
    }

    #[test]
    fn two_separate_clusters() {
        let records = vec![
            record("PRD-001"),
            record("RFC-001"),
            record("PRD-002"),
            record("RFC-002"),
        ];
        let edges = vec![
            ("PRD-001".into(), "RFC-001".into()),
            ("PRD-002".into(), "RFC-002".into()),
        ];
        let contexts = detect(&records, &edges);

        let real_contexts: Vec<_> = contexts.iter().filter(|c| c.name != "Unlinked").collect();
        assert_eq!(real_contexts.len(), 2);
    }

    #[test]
    fn cohesion_calculated() {
        let records = vec![record("PRD-001"), record("RFC-001"), record("ADR-001")];
        let edges = vec![
            ("PRD-001".into(), "RFC-001".into()),
            ("RFC-001".into(), "ADR-001".into()),
            ("PRD-001".into(), "ADR-001".into()),
        ];
        let contexts = detect(&records, &edges);

        let ctx = contexts.iter().find(|c| c.members.len() == 3).unwrap();
        assert_eq!(ctx.internal_links, 3);
        assert_eq!(ctx.external_links, 0);
        assert!((ctx.cohesion - 1.0).abs() < f64::EPSILON);
    }
}
