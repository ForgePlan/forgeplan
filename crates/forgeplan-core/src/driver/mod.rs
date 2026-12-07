//! Storage driver traits for pluggable backends (LanceDB, SQLite, InMemory).
//!
//! Traits follow ISP (Interface Segregation Principle) — each trait has a single
//! bounded context. Backends implement only the traits they support.
//!
//! ## Trait hierarchy
//!
//! - `ArtifactStorage` — CRUD operations on artifacts (REQUIRED)
//! - `RelationStorage` — typed relations between artifacts (REQUIRED)
//! - `SearchStorage`   — keyword search, stale detection, ID generation (REQUIRED)
//! - `VectorStorage`   — embedding storage and vector similarity (OPTIONAL, has defaults)
//! - `FpfStorage`      — FPF knowledge base chunks (OPTIONAL, has defaults)
//!
//! `StorageDriver` = supertrait combining all 5. Blanket-implemented for any type
//! that implements all 5 traits. Existing `dyn StorageDriver` usage is unchanged.

pub mod factory;
pub mod in_memory;
pub mod lance;
pub mod types;

// Re-export key types for convenience
pub use types::*;

use crate::artifact::store::ArtifactSummary;
use crate::db::store::{
    ArtifactFilter, ArtifactRecord, FpfChunk, FpfChunkSummary, NewArtifact, VectorSearchHit,
};
use crate::workspace::lock::{WorkspaceLock, WorkspaceReadPermit};
use std::path::Path;

// ── Core traits (REQUIRED for any backend) ──────────────────────────────────

/// Artifact CRUD — create, read, update, delete artifacts and their records.
#[async_trait::async_trait]
pub trait ArtifactStorage: Send + Sync {
    /// Insert a new artifact, returning its ID.
    async fn create_artifact(
        &self,
        guard: &WorkspaceLock,
        artifact: &NewArtifact,
    ) -> anyhow::Result<String>;

    /// Get a single artifact by ID as a summary. Returns `None` if not found.
    async fn get_artifact(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Option<ArtifactSummary>>;

    /// List artifacts with optional kind/status filter.
    async fn list_artifacts(
        &self,
        permit: &dyn WorkspaceReadPermit,
        filter: Option<&ArtifactFilter>,
    ) -> anyhow::Result<Vec<ArtifactSummary>>;

    /// Update artifact metadata (status, title). Always bumps `updated_at`.
    async fn update_artifact(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        status: Option<&str>,
        title: Option<&str>,
    ) -> anyhow::Result<()>;

    /// Update `r_eff_score` for an artifact.
    async fn update_r_eff_score(
        &self,
        guard: &WorkspaceLock,
        id: &str,
        score: f64,
    ) -> anyhow::Result<()>;

    /// Delete an artifact by ID.
    async fn delete_artifact(&self, guard: &WorkspaceLock, id: &str) -> anyhow::Result<()>;

    /// Get a single artifact by ID as a full record. Returns `None` if not found.
    async fn get_record(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Option<ArtifactRecord>>;

    /// List artifacts as full records with optional kind/status filter.
    async fn list_records(
        &self,
        permit: &dyn WorkspaceReadPermit,
        filter: Option<&ArtifactFilter>,
    ) -> anyhow::Result<Vec<ArtifactRecord>>;

    /// Update the body column of an artifact.
    async fn update_body(&self, guard: &WorkspaceLock, id: &str, body: &str) -> anyhow::Result<()>;
}

/// Typed relations between artifacts — dependency graph.
#[async_trait::async_trait]
pub trait RelationStorage: Send + Sync {
    /// Add a typed relation between two artifacts. Rejects duplicates.
    async fn add_relation(
        &self,
        guard: &WorkspaceLock,
        source: &str,
        target: &str,
        relation: &str,
    ) -> anyhow::Result<()>;

    /// Remove a specific relation between two artifacts.
    async fn delete_relation(
        &self,
        guard: &WorkspaceLock,
        source: &str,
        target: &str,
        relation: &str,
    ) -> anyhow::Result<()>;

    /// Get outgoing relations for an artifact (source -> targets).
    /// Returns `Vec<(target_id, relation_type)>`.
    async fn get_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Vec<(String, String)>>;

    /// Get incoming relations where this artifact is the target.
    /// Returns `Vec<(source_id, relation_type)>`.
    async fn get_incoming_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
        id: &str,
    ) -> anyhow::Result<Vec<(String, String)>>;

    /// Get all relations across all artifacts.
    /// Returns `Vec<(source_id, target_id, relation_type)>`.
    async fn get_all_relations(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<(String, String, String)>>;

    /// Remove ALL relations where artifact is source or target (cascade on delete).
    async fn delete_relations_for_artifact(
        &self,
        guard: &WorkspaceLock,
        id: &str,
    ) -> anyhow::Result<()>;
}

/// Keyword search, stale detection, and sequential ID generation.
#[async_trait::async_trait]
pub trait SearchStorage: Send + Sync {
    /// Search artifacts by body/title content (case-insensitive substring).
    async fn search_body(
        &self,
        permit: &dyn WorkspaceReadPermit,
        query: &str,
        kind_filter: Option<&str>,
    ) -> anyhow::Result<Vec<ArtifactRecord>>;

    /// Find artifacts whose `valid_until` has expired.
    async fn find_stale(
        &self,
        permit: &dyn WorkspaceReadPermit,
    ) -> anyhow::Result<Vec<ArtifactRecord>>;

    /// Compute the next sequential ID for a given kind prefix (e.g. "PRD" -> "PRD-003").
    async fn next_id(
        &self,
        permit: &dyn WorkspaceReadPermit,
        kind_prefix: &str,
    ) -> anyhow::Result<String>;
}

// ── Optional traits (have default implementations) ──────────────────────────

/// Vector embedding storage and similarity search.
///
/// Unsupported backends report an error rather than an empty semantic result.
#[async_trait::async_trait]
pub trait VectorStorage: Send + Sync {
    /// Whether this backend supports vector similarity search.
    fn supports_vectors(&self) -> bool {
        false
    }

    /// Search under both the ordinary read permit and the workspace's real
    /// cached-maintenance grant. The caller's absolute deadline bounds the
    /// profile verification and vector query; backends must not replace it.
    async fn vector_search(
        &self,
        _permit: &dyn WorkspaceReadPermit,
        _authorized: &crate::constellation::authority::AuthorizedWorkspace,
        _query: &str,
        _limit: usize,
        _deadline: std::time::Instant,
    ) -> anyhow::Result<Vec<VectorSearchHit>> {
        anyhow::bail!("this backend does not support profile-bound vector search")
    }

    // `update_embedding` was removed from this trait. It was an unguarded
    // vector write: a caller could stamp a vector onto a row without the
    // binding, incarnation or profile identity the protocol requires, and the
    // sweep found **zero** production callers of it — CLI and MCP reach the
    // store directly, never through `VectorStorage`. It was an exported
    // back door with no user. Vectors are published conditionally, through
    // the constellation facade; if a storage back end ever needs a vector
    // write it must arrive with the binding that authorises it, not as a
    // trait method whose default silently succeeds.
}

/// FPF (First Principles Framework) knowledge base storage.
///
/// Backends that don't support FPF get no-op defaults automatically.
#[async_trait::async_trait]
pub trait FpfStorage: Send + Sync {
    /// Whether FPF knowledge base is available.
    fn has_fpf(&self) -> bool {
        false
    }

    /// Insert FPF chunks in batch, optionally with pre-computed embeddings
    /// (PRD-042). When `embeddings` is `Some`, its length MUST match `chunks`
    /// and every vector MUST have dimension 1024. When `None`, the embedding
    /// column is filled with typed nulls (pre-semantic workspaces). Returns
    /// number inserted.
    async fn insert_fpf_chunks(
        &self,
        _workspace: &Path,
        _lock: &WorkspaceLock,
        _chunks: &[FpfChunk],
        _embeddings: Option<&[Vec<f32>]>,
    ) -> anyhow::Result<usize>;

    /// Search FPF spec by keyword.
    async fn search_fpf(&self, _query: &str, _limit: usize) -> anyhow::Result<Vec<FpfChunk>> {
        Ok(Vec::new())
    }

    /// Semantic search over FPF knowledge base using pre-computed vector.
    ///
    /// # Contract
    /// - Backends WITH vector support (e.g. `LanceDriver`) MUST override this
    ///   method. They return `Ok(empty)` only for legitimately empty results
    ///   (pre-ingest workspace, all-null embedding column, no matches).
    /// - Backends WITHOUT vector support (e.g. `InMemoryStore`) MUST override
    ///   this method to return an explicit `Err` rather than silently returning
    ///   empty. Silently returning `Ok(empty)` from an unsupported backend is a
    ///   landmine: tests and callers cannot distinguish "unsupported" from
    ///   "no matches" and will silently pass while exercising nothing.
    ///
    /// The trait provides NO default implementation on purpose — every
    /// concrete backend must make an explicit choice about its semantic
    /// support. Sprint 13.7 post-closeout re-audit (see NOTE-045 H1).
    async fn search_fpf_by_vector(
        &self,
        query_vec: &[f32],
        limit: usize,
    ) -> anyhow::Result<Vec<FpfChunk>>;

    /// Get a specific FPF section by section_id.
    async fn get_fpf_section(&self, _section_id: &str) -> anyhow::Result<Option<FpfChunk>> {
        Ok(None)
    }

    /// List all FPF sections (without body content).
    async fn list_fpf_sections(&self) -> anyhow::Result<Vec<FpfChunkSummary>> {
        Ok(Vec::new())
    }

    /// Delete all FPF chunks (for re-ingestion).
    async fn clear_fpf(&self, _workspace: &Path, _lock: &WorkspaceLock) -> anyhow::Result<()>;
}

// ── Supertrait — backward compatible ────────────────────────────────────────

/// Combined storage driver — any type implementing all 5 traits is a StorageDriver.
///
/// This supertrait exists for backward compatibility with existing code that uses
/// `dyn StorageDriver`. New code should prefer specific trait bounds
/// (e.g., `impl ArtifactStorage`) when only a subset of operations is needed.
pub trait StorageDriver:
    ArtifactStorage + RelationStorage + SearchStorage + VectorStorage + FpfStorage
{
}

/// Blanket implementation — any type that implements all 5 sub-traits IS a StorageDriver.
impl<T> StorageDriver for T where
    T: ArtifactStorage + RelationStorage + SearchStorage + VectorStorage + FpfStorage
{
}

// ── Embedding driver ────────────────────────────────────────────────────────

/// Embedding driver — wraps a text embedding model.
pub trait EmbedDriver: Send {
    /// Embed a single text string into a vector.
    fn embed(&mut self, text: &str) -> anyhow::Result<Vec<f32>>;

    /// Embed multiple texts in a single batch.
    fn embed_batch(&mut self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>>;

    /// Dimensionality of the output vectors.
    fn dim(&self) -> usize;

    /// Name of the underlying model.
    fn model_name(&self) -> &str;
}

/// No-op embedding driver — returns empty vectors. Used as fallback when
/// semantic-search feature is disabled or no model is configured.
pub struct NoOpEmbedDriver;

impl EmbedDriver for NoOpEmbedDriver {
    fn embed(&mut self, _text: &str) -> anyhow::Result<Vec<f32>> {
        Ok(Vec::new())
    }

    fn embed_batch(&mut self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(vec![Vec::new(); texts.len()])
    }

    fn dim(&self) -> usize {
        0
    }

    fn model_name(&self) -> &str {
        "noop"
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify that StorageDriver is object-safe (can be used as `dyn`).
    #[allow(dead_code)]
    fn assert_storage_driver_object_safe(_: &dyn StorageDriver) {}

    /// Verify that each sub-trait is object-safe.
    #[allow(dead_code)]
    fn assert_artifact_storage_object_safe(_: &dyn ArtifactStorage) {}

    #[allow(dead_code)]
    fn assert_relation_storage_object_safe(_: &dyn RelationStorage) {}

    #[allow(dead_code)]
    fn assert_search_storage_object_safe(_: &dyn SearchStorage) {}

    #[allow(dead_code)]
    fn assert_vector_storage_object_safe(_: &dyn VectorStorage) {}

    #[allow(dead_code)]
    fn assert_fpf_storage_object_safe(_: &dyn FpfStorage) {}

    /// Verify that EmbedDriver is object-safe.
    #[allow(dead_code)]
    fn assert_embed_driver_object_safe(_: &dyn EmbedDriver) {}

    #[test]
    fn noop_embed_driver_works() {
        let mut driver = NoOpEmbedDriver;
        let vec = driver.embed("test").unwrap();
        assert!(vec.is_empty());
        assert_eq!(driver.dim(), 0);
        assert_eq!(driver.model_name(), "noop");

        let batch = driver.embed_batch(&["a", "b"]).unwrap();
        assert_eq!(batch.len(), 2);
    }

    /// Sprint 13.7 hotfix FIX-D + re-audit H1 fix: FpfStorage trait exposes
    /// both keyword and vector search paths, and both remain callable through
    /// `&dyn FpfStorage` (dyn-compatibility preserved).
    ///
    /// InMemoryStore explicitly returns `Err` from `search_fpf_by_vector`
    /// rather than silently `Ok(empty)` — so a test accidentally routing
    /// semantic search through the in-memory backend fails loudly instead of
    /// silently passing with zero results. See NOTE-045 H1.
    #[tokio::test]
    async fn fpf_storage_trait_has_both_search_methods() {
        use crate::driver::in_memory::InMemoryStore;

        let store = InMemoryStore::new();
        let dyn_ref: &dyn FpfStorage = &store;

        // Keyword path: callable via dyn, returns Ok(empty) for empty store.
        let kw = dyn_ref.search_fpf("anything", 5).await.unwrap();
        assert!(kw.is_empty());

        // Vector path: callable via dyn, but InMemoryStore MUST return Err
        // — it has no vector support and silent empty is a landmine.
        let q = vec![0.0_f32; 1024];
        let err = dyn_ref
            .search_fpf_by_vector(&q, 5)
            .await
            .expect_err("InMemoryStore must error (not silently Ok-empty) for vector search");
        let msg = format!("{err}");
        assert!(
            msg.contains("not supported") || msg.contains("InMemoryStore"),
            "error should explain the reason, got: {msg}"
        );
    }

    #[test]
    fn memory_kind_equality() {
        assert_eq!(MemoryKind::Decision, MemoryKind::Decision);
        assert_ne!(MemoryKind::Decision, MemoryKind::Context);
    }

    #[test]
    fn memory_entry_debug() {
        let entry = MemoryEntry {
            timestamp: chrono::Utc::now(),
            kind: MemoryKind::Insight,
            content: "test".to_string(),
            source: "cli".to_string(),
            artifact_id: None,
            metadata: std::collections::HashMap::new(),
        };
        let debug = format!("{:?}", entry);
        assert!(debug.contains("Insight"));
    }
}
