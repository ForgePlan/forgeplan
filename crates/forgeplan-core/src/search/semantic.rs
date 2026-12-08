//! Semantic scores for a query, from whatever the model cache actually holds.
//!
//! This is the **relocation** of `get_semantic_scores`, which was private to
//! `forgeplan-cli` and so reachable only from the CLI. `search::smart` owns the
//! scoring formula; this supplies the scores it consumes. Both surfaces call
//! it, so the CLI and MCP cannot drift apart.
//!
//! # A query never downloads
//!
//! The original body called `Embedder::new()`, which resolves to `with_model`
//! and then to `ensure_model(cache_dir, repo, show_progress)` — and that third
//! parameter is `show_progress`, **not permission**. On a cold cache the query
//! path could therefore begin a multi-gigabyte fetch. That is a write on a read
//! path, and it is forbidden.
//!
//! Legacy vector queries use the store's pinned model profile.
//! Unavailable or mismatched snapshots return errors; queries never download.

use std::collections::HashMap;

use crate::db::store::LanceStore;

#[cfg(feature = "semantic-search")]
struct QueryWorkerGuard(Vec<crate::embed::ModelWorkerControl>);

#[cfg(feature = "semantic-search")]
impl Drop for QueryWorkerGuard {
    fn drop(&mut self) {
        for control in &self.0 {
            if let Err(error) = control.cancel_and_reap() {
                tracing::error!("failed to stop semantic query worker: {error}");
            }
        }
    }
}

/// Compute semantic scores by canonical key under the supplied, workspace-bound
/// maintenance grant and absolute query deadline.
pub async fn semantic_scores(
    store: &LanceStore,
    authorized: &crate::constellation::authority::AuthorizedWorkspace,
    query: &str,
    deadline: std::time::Instant,
) -> anyhow::Result<(Option<HashMap<String, f64>>, bool)> {
    semantic_scores_with_limit(store, authorized, query, 50, deadline).await
}

/// Query the profile-bound vector index up to the caller's candidate count.
/// Callers that filter results must request the full candidate set first.
#[cfg(feature = "semantic-search")]
pub async fn semantic_scores_with_limit(
    store: &LanceStore,
    authorized: &crate::constellation::authority::AuthorizedWorkspace,
    query: &str,
    limit: usize,
    deadline: std::time::Instant,
) -> anyhow::Result<(Option<HashMap<String, f64>>, bool)> {
    let config = crate::workspace::load_config(store.workspace_path())?;
    let marker =
        crate::db::migrate::read_identity_v5_marker(&store.workspace_path().join("lance"))?;
    if config.embedding.is_none()
        && marker
            .as_ref()
            .and_then(|marker| marker.embeddings.as_ref())
            .is_none()
    {
        return Ok((None, false));
    }
    let hits = store
        .vector_search(authorized, query, limit.max(1), deadline)
        .await?;
    if hits.is_empty() {
        return Ok((None, false));
    }

    let map = hits
        .iter()
        .map(|hit| (hit.record.canonical_key.clone(), hit.similarity()))
        .collect();
    Ok((Some(map), true))
}

/// A build without `semantic-search` reports a configured backend as unavailable.
#[cfg(not(feature = "semantic-search"))]
pub async fn semantic_scores_with_limit(
    _store: &LanceStore,
    _authorized: &crate::constellation::authority::AuthorizedWorkspace,
    _query: &str,
    _limit: usize,
    _deadline: std::time::Instant,
) -> anyhow::Result<(Option<HashMap<String, f64>>, bool)> {
    let config = crate::workspace::load_config(_store.workspace_path())?;
    let marker =
        crate::db::migrate::read_identity_v5_marker(&_store.workspace_path().join("lance"))?;
    if config.embedding.is_some()
        || marker
            .as_ref()
            .and_then(|marker| marker.embeddings.as_ref())
            .is_some()
    {
        anyhow::bail!("configured semantic embedding backend is unavailable in this build");
    }
    Ok((None, false))
}

/// Semantic evidence from the same captured view used for text and graph reads.
/// A generation without a profile cannot contain eligible vectors.
pub async fn workspace_semantic_scores(
    read: &crate::constellation::workspace_read::WorkspaceRead,
    admission: &crate::workspace::lock::WorkspaceReadAdmission,
    query: &str,
) -> anyhow::Result<(Option<HashMap<String, f64>>, bool)> {
    match (read.rooted_basis(), admission) {
        (Some(basis), crate::workspace::lock::WorkspaceReadAdmission::Rooted(held))
            if std::ptr::eq(basis, held.as_ref()) => {}
        (None, crate::workspace::lock::WorkspaceReadAdmission::Legacy(permit)) => {
            crate::workspace::lock::WorkspaceReadPermit::matches_workspace(
                permit,
                read.workspace(),
            )?;
        }
        _ => anyhow::bail!("semantic read admission does not match the selected source"),
    }
    #[cfg(not(feature = "semantic-search"))]
    {
        let _ = query;
        if read
            .rooted_basis()
            .and_then(crate::constellation::facade::rooted_semantic_profile)
            .is_some()
        {
            anyhow::bail!("configured semantic embedding backend is unavailable in this build");
        }
        Ok((None, false))
    }
    #[cfg(feature = "semantic-search")]
    {
        use crate::constellation::{facade, jobs, runtime};
        if let Some(basis) = read.rooted_basis() {
            if read.records().is_empty() {
                return Ok((None, false));
            }
            let Some(profile) = facade::rooted_semantic_profile(basis) else {
                return Ok((None, false));
            };
            if facade::count_rooted_semantic(basis, profile).await? == 0 {
                return Ok((None, false));
            }
            let (profile_id, vector) = runtime::cached_query_embedding(
                &facade::rooted_semantic_model(basis)?,
                Some(profile),
                facade::rooted_semantic_prefix(basis)?,
                query,
            )
            .await?;
            let limit = read
                .records()
                .len()
                .saturating_add(
                    basis
                        .manifest()
                        .map_or(0, |manifest| manifest.section_bindings.len()),
                )
                .max(1);
            let outcome = facade::search_rooted_semantic(
                basis,
                &vector,
                &profile_id,
                limit,
                &facade::PinnedFilter::default(),
            )
            .await?;
            let scores = scores_for_captured_hits(read, outcome.hits);
            return if scores.is_empty() {
                Ok((None, false))
            } else {
                Ok((Some(scores), true))
            };
        }
        if read.records().is_empty() {
            return Ok((None, false));
        }
        let view = read.view().ok_or_else(|| {
            anyhow::anyhow!("rooted semantic search requires a confined vector query")
        })?;
        let captured = read.captured().ok_or_else(|| {
            anyhow::anyhow!("rooted semantic search requires captured vector bindings")
        })?;
        let Some(profile) = view.semantic_profile_id() else {
            return Ok((None, false));
        };
        // No eligible vector means inference cannot change the answer. Skip
        // the model load (seconds) instead of paying it to rank nothing.
        if facade::count_eligible_semantic(read.index_root(), view, profile).await? == 0 {
            return Ok((None, false));
        }
        let (profile_id, vector) = runtime::cached_query_embedding(
            jobs::DEFAULT_MODEL_NAME,
            Some(profile),
            captured.body_prefix_chars,
            query,
        )
        .await?;
        let outcome = facade::search_semantic_in_view(
            read.index_root(),
            view,
            &vector,
            &profile_id,
            read.records()
                .len()
                .saturating_add(captured.sections.len())
                .max(1),
            &facade::PinnedFilter::default(),
        )
        .await?;
        let scores = scores_for_captured_hits(read, outcome.hits);
        if scores.is_empty() {
            Ok((None, false))
        } else {
            Ok((Some(scores), true))
        }
    }
}

/// Raw results preserve each layout's real provenance and coverage.
#[cfg(feature = "semantic-search")]
#[derive(Debug)]
pub enum SettledSemanticOutcome {
    Managed(crate::constellation::facade::SemanticSearchOutcome),
    LegacyV5 {
        hits: Vec<crate::db::store::VectorSearchHit>,
        eligible_rows: usize,
        artifacts_version: u64,
        relations_version: u64,
        evidence_version: u64,
    },
}

/// Collapse exact settled hits to the canonical score map used by smart search.
#[cfg(feature = "semantic-search")]
pub async fn workspace_semantic_scores_settled(
    read: &crate::constellation::workspace_read::WorkspaceRead,
    admission: &crate::workspace::lock::WorkspaceReadAdmission,
    authorized: &crate::constellation::authority::AuthorizedWorkspace,
    settled: &crate::constellation::runtime::SemanticSettle,
    query: &str,
    limit: usize,
    deadline: std::time::Instant,
) -> anyhow::Result<(Option<HashMap<String, f64>>, bool)> {
    let result =
        query_settled_semantic(read, admission, authorized, settled, query, limit, deadline)
            .await?;
    let scores = match result {
        SettledSemanticOutcome::Managed(result) => scores_for_captured_hits(read, result.hits),
        SettledSemanticOutcome::LegacyV5 { hits, .. } => hits
            .into_iter()
            .map(|hit| {
                let similarity = hit.similarity();
                (hit.record.canonical_key, similarity)
            })
            .collect(),
    };
    if scores.is_empty() {
        Ok((None, false))
    } else {
        Ok((Some(scores), true))
    }
}

/// Query only the exact basis certified by the completed semantic settler.
/// The caller retains `settled` to report its managed or v5 provenance.
#[cfg(feature = "semantic-search")]
pub async fn query_settled_semantic(
    read: &crate::constellation::workspace_read::WorkspaceRead,
    admission: &crate::workspace::lock::WorkspaceReadAdmission,
    authorized: &crate::constellation::authority::AuthorizedWorkspace,
    settled: &crate::constellation::runtime::SemanticSettle,
    query: &str,
    limit: usize,
    deadline: std::time::Instant,
) -> anyhow::Result<SettledSemanticOutcome> {
    use crate::constellation::{
        authority::{ModelPolicy, Operation},
        capture::{
            CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
        },
        facade,
        read_selection::select_source_basis_at,
        runtime::SemanticSettle,
    };
    authorized.authorize(Operation::CachedMaintenance)?;
    let basis = match (read.rooted_basis(), admission) {
        (Some(basis), crate::workspace::lock::WorkspaceReadAdmission::Rooted(held))
            if std::ptr::eq(basis, held.as_ref()) =>
        {
            basis
        }
        _ => anyhow::bail!("semantic read admission does not match its rooted basis"),
    };
    let capability = authorized.maintenance_capability();
    let root = capability.opened_root()?;
    if !basis.root().same_binding(root)
        || ModelPolicy::from_capture(basis.census())? != *authorized.model_policy()
    {
        anyhow::bail!("semantic basis does not match the authorized root and policy");
    }
    match settled {
        SemanticSettle::LegacyV5(proof) => {
            if !proof.matches_capture(basis.census())? {
                anyhow::bail!("v5 semantic readiness does not match the selected source");
            }
            let hits = LanceStore::query_identity_semantic(
                authorized,
                proof,
                basis.census(),
                query,
                limit,
                deadline,
            )
            .await?;
            if hits
                .iter()
                .any(|hit| read.get_record_by_key(&hit.record.canonical_key).is_none())
            {
                anyhow::bail!("v5 semantic hit is not in the selected source");
            }
            Ok(SettledSemanticOutcome::LegacyV5 {
                hits,
                eligible_rows: basis.census().artifacts().len(),
                artifacts_version: proof.table_version(),
                relations_version: proof.relations_version(),
                evidence_version: proof.evidence_version(),
            })
        }
        SemanticSettle::Managed(proof) => {
            if !managed_settle_matches(basis, proof, authorized.workspace_identity())? {
                anyhow::bail!("managed semantic readiness does not match the selected generation");
            }
            let model = facade::rooted_semantic_model(basis)?.to_owned();
            let prefix = facade::rooted_semantic_prefix(basis)?;
            if model != authorized.model_policy().model()
                || prefix != authorized.model_policy().chunk_size()
            {
                anyhow::bail!("managed query model differs from the authorized capture");
            }
            let repository = authorized.model_policy().repository().to_owned();
            let expected_profile = proof.profile_id.clone();
            let input = query.to_owned();
            let profile_control = crate::embed::ModelWorkerControl::new();
            let inference_control = crate::embed::ModelWorkerControl::new();
            let post_profile_control = crate::embed::ModelWorkerControl::new();
            let worker_profile_control = profile_control.clone();
            let worker_inference_control = inference_control.clone();
            let worker_post_profile_control = post_profile_control.clone();
            let _guard = QueryWorkerGuard(vec![
                profile_control,
                inference_control,
                post_profile_control,
            ]);
            let mut task = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!("semantic query deadline exceeded");
                }
                let cache = crate::embed::resolve_cache_dir();
                let resolved = crate::embed::resolve_profile_controlled(
                    &cache,
                    &repository,
                    facade::ENGINE_VERSION,
                    prefix,
                    deadline,
                    &worker_profile_control,
                )?;
                if !profile_matches_settled_capture(&resolved.profile, &expected_profile, prefix) {
                    anyhow::bail!("cached query profile differs from the settled generation");
                }
                let mut worker = crate::embed::Embedder::isolated_from_snapshot_controlled(
                    &resolved.snapshot_root,
                    &model,
                    deadline,
                    &worker_inference_control,
                )?;
                let mut vectors = worker.embed_batch(&[input.as_str()])?;
                let vector = vectors
                    .pop()
                    .ok_or_else(|| anyhow::anyhow!("query embedding is missing"))?;
                let current = crate::embed::resolve_profile_controlled(
                    &cache,
                    &repository,
                    facade::ENGINE_VERSION,
                    prefix,
                    deadline,
                    &worker_post_profile_control,
                )?;
                if current.profile != resolved.profile
                    || current.snapshot_root != resolved.snapshot_root
                    || current.snapshot_id != resolved.snapshot_id
                    || std::time::Instant::now() >= deadline
                {
                    anyhow::bail!("cached query profile or deadline changed during inference");
                }
                Ok((expected_profile, vector))
            });
            let (profile, vector) = match tokio::time::timeout_at(deadline.into(), &mut task).await
            {
                Ok(result) => result??,
                Err(_) => {
                    _guard
                        .0
                        .iter()
                        .try_for_each(|control| control.cancel_and_reap())?;
                    let _ = task.await;
                    anyhow::bail!("semantic query deadline exceeded");
                }
            };
            let result = tokio::time::timeout_at(
                deadline.into(),
                facade::search_rooted_semantic(
                    basis,
                    &vector,
                    &profile,
                    limit.max(1),
                    &facade::PinnedFilter::default(),
                ),
            )
            .await
            .map_err(|_| anyhow::anyhow!("semantic query deadline exceeded"))??;
            let mut budget = CaptureBudget::until(deadline);
            let fresh = std::sync::Arc::new(
                capture_canonical_census_at_with_budget(
                    &CaptureRequest::new(capability.workspace()),
                    CaptureLimits::default(),
                    &mut budget,
                    root,
                )
                .await?,
            );
            let selected = select_source_basis_at(root, fresh, &mut budget).await?;
            if !managed_settle_matches(&selected, proof, authorized.workspace_identity())?
                || ModelPolicy::from_capture(selected.census())? != *authorized.model_policy()
            {
                anyhow::bail!("managed semantic basis changed during query");
            }
            Ok(SettledSemanticOutcome::Managed(result))
        }
    }
}

#[cfg(feature = "semantic-search")]
fn profile_matches_settled_capture(
    profile: &crate::constellation::jobs::EmbeddingProfile,
    profile_id: &str,
    body_prefix_chars: usize,
) -> bool {
    profile.profile_id() == profile_id && profile.body_prefix_chars == body_prefix_chars
}

#[cfg(feature = "semantic-search")]
fn managed_settle_matches(
    basis: &crate::constellation::read_selection::SelectedSourceBasis,
    proof: &crate::constellation::runtime::SemanticReadiness,
    workspace_identity: &str,
) -> anyhow::Result<bool> {
    let (Some(descriptor), Some(manifest)) = (basis.descriptor(), basis.manifest()) else {
        return Ok(false);
    };
    Ok(basis.is_persisted()
        && proof.workspace_identity == workspace_identity
        && descriptor.generation_id == proof.generation_id
        && descriptor.config_digest == proof.config_digest
        && descriptor.manifest_sha256 == proof.manifest_sha256
        && manifest.source_set_digest == proof.source_set_digest
        && descriptor.effective_artifacts_version(manifest)? == proof.artifacts_version
        && descriptor.effective_relations_version(manifest)? == proof.relations_version
        && descriptor.effective_sections_version(manifest)? == proof.sections_version
        && crate::constellation::facade::rooted_semantic_profile(basis)
            == Some(proof.profile_id.as_str()))
}

#[cfg(feature = "semantic-search")]
fn scores_for_captured_hits(
    read: &crate::constellation::workspace_read::WorkspaceRead,
    hits: Vec<crate::constellation::facade::SemanticHit>,
) -> HashMap<String, f64> {
    let mut scores: HashMap<String, f64> = HashMap::with_capacity(read.records().len());
    for hit in hits {
        let key = hit.parent_key.as_deref().unwrap_or(&hit.canonical_key);
        let Some(record) = read.get_record_by_key(key) else {
            continue;
        };
        let canonical_key = &record.canonical_key;
        if let Some(score) = scores.get_mut(canonical_key) {
            *score = score.max(hit.similarity);
        } else {
            scores.insert(canonical_key.clone(), hit.similarity);
        }
    }
    scores
}

#[cfg(test)]
mod workspace_semantic_tests {
    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn settled_adapter_rejects_managed_proof_for_unpublished_root() {
        use crate::constellation::{
            capture::{
                CaptureBudget, CaptureLimits, CaptureRequest,
                capture_canonical_census_at_with_budget,
            },
            read_selection::select_source_basis_at,
            runtime::{SemanticReadiness, SemanticSettle},
            workspace_read::WorkspaceRead,
        };
        use crate::workspace::lock::WorkspaceReadAdmission;
        use std::sync::Arc;
        let tmp = tempfile::tempdir().unwrap();
        let workspace = crate::workspace::init_workspace(tmp.path(), "settled-mismatch")
            .unwrap()
            .canonicalize()
            .unwrap();
        let grant = crate::db::store::semantic_test_grant(&workspace)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let root = grant
            .authorized
            .maintenance_capability()
            .opened_root()
            .unwrap();
        let mut budget = CaptureBudget::until(deadline);
        let capture = Arc::new(
            capture_canonical_census_at_with_budget(
                &CaptureRequest::new(&workspace),
                CaptureLimits::default(),
                &mut budget,
                root,
            )
            .await
            .unwrap(),
        );
        let basis = Arc::new(
            select_source_basis_at(root, capture, &mut budget)
                .await
                .unwrap(),
        );
        let read = WorkspaceRead::from_rooted_basis(basis.clone()).unwrap();
        let admission = WorkspaceReadAdmission::Rooted(basis);
        let settled = SemanticSettle::Managed(SemanticReadiness {
            generation_id: "not-published".into(),
            profile_id: "not-bound".into(),
            section_layout_fingerprint: "not-bound".into(),
            source_set_digest: "not-current".into(),
            workspace_identity: grant.authorized.workspace_identity().to_owned(),
            config_digest: "not-current".into(),
            manifest_sha256: "not-current".into(),
            artifacts_version: 1,
            relations_version: 1,
            sections_version: 1,
        });
        assert!(
            super::workspace_semantic_scores_settled(
                &read,
                &admission,
                &grant.authorized,
                &settled,
                "query",
                10,
                deadline,
            )
            .await
            .is_err()
        );
        assert!(
            super::query_settled_semantic(
                &read,
                &admission,
                &grant.authorized,
                &settled,
                "query",
                10,
                deadline,
            )
            .await
            .is_err()
        );
    }

    #[cfg(feature = "semantic-search")]
    #[tokio::test]
    async fn cached_display_ids_cannot_transfer_scores_to_a_reused_current_id() {
        use crate::constellation::{
            capture::CaptureLimits,
            facade::{SemanticHit, open_workspace_read},
        };
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = crate::workspace::init_workspace(tmp.path(), "semantic-identity").unwrap();
        for (path, id, slug) in [
            ("original", "PRD-002", "prd-stable-identity"),
            ("reused", "PRD-001", "prd-reused-display"),
        ] {
            std::fs::write(workspace.join(format!("prds/{path}.md")),
                format!("---\nid: {id}\nslug: {slug}\nkind: prd\nstatus: draft\ntitle: Stable input\n---\n\nBody.\n")).unwrap();
        }
        let read = open_workspace_read(&workspace, None, CaptureLimits::default())
            .await
            .unwrap();
        let hit = |key: &str, parent: Option<&str>, similarity| SemanticHit {
            canonical_key: key.to_string(),
            parent_key: parent.map(str::to_string),
            display_id: Some("PRD-001".to_string()),
            title: "Stable input".to_string(),
            section_ordinal: None,
            section_heading: None,
            similarity,
        };
        let scores = super::scores_for_captured_hits(
            &read,
            vec![
                hit("prd-stable-identity", None, 0.4),
                hit("prd-stable-identity#s0", Some("prd-stable-identity"), 0.9),
            ],
        );
        assert_eq!(scores.get("prd-stable-identity"), Some(&0.9));
        assert!(
            !scores.contains_key("prd-reused-display"),
            "the old display ID now belongs to an unrelated artifact"
        );
    }

    #[tokio::test]
    async fn a_view_without_a_published_profile_has_no_semantic_evidence() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = crate::workspace::init_workspace(tmp.path(), "query-profile").unwrap();
        std::fs::write(workspace.join(".lock"), b"").unwrap();
        let permit = crate::workspace::lock::WorkspaceReadAdmission::Legacy(
            crate::workspace::lock::acquire_workspace_read_lock(&workspace)
                .await
                .unwrap(),
        );
        let read = crate::constellation::facade::open_workspace_read(
            &workspace,
            None,
            crate::constellation::capture::CaptureLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            super::workspace_semantic_scores(&read, &permit, "query")
                .await
                .unwrap(),
            (None, false)
        );
    }
    #[cfg(feature = "semantic-search")]
    #[test]
    fn settled_query_profile_requires_the_admitted_id_and_prefix() {
        let profile = crate::constellation::jobs::EmbeddingProfile {
            model_repo: "BAAI/bge-m3".into(),
            weights_revision: "snapshot-a".into(),
            weights_checksums: vec!["weights".into()],
            tokenizer_checksum: "tokenizer".into(),
            tokenizer_config_checksum: "tokenizer-config".into(),
            dimensions: 1024,
            engine_version: "engine".into(),
            pooling: "mean".into(),
            normalization: "l2".into(),
            query_prefix: String::new(),
            document_prefix: String::new(),
            body_prefix_chars: 2400,
            max_tokens: 8192,
            padding: "longest".into(),
            truncation: "longest_first".into(),
            section_layout_fingerprint: "layout-a".into(),
        };
        let id = profile.profile_id();
        assert!(super::profile_matches_settled_capture(&profile, &id, 2400));
        assert!(!super::profile_matches_settled_capture(
            &profile,
            "other-profile",
            2400
        ));
        assert!(!super::profile_matches_settled_capture(&profile, &id, 2401));
        let mut other_layout = profile.clone();
        other_layout.section_layout_fingerprint = "layout-b".into();
        assert!(!super::profile_matches_settled_capture(
            &other_layout,
            &id,
            2400
        ));
    }
}
