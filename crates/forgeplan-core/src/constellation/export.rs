//! Stage 9 — portable export: captured working data without local
//! absolute paths, with version and provenance contracts that round-trip.
//!
//! Two shapes of truth leave a workspace:
//!
//! * **`jsonl` — `constellation-export-v1`**: one JSON object per record —
//!   `header`, `source`, `document`, `edge`, `footer`. Identity is
//!   `source_id` + `version_key` + `canonical_key`; an absolute local path
//!   never appears (a `label` derived from the path tail is as close as a
//!   human hint gets).
//! * **`scip` — SCIP-shaped JSON lines**: documents and relation edges
//!   expressed as SCIP-style symbol / relationship records for consumers
//!   that speak the code-intelligence vocabulary. Symbols use the
//!   `forgeplan` scheme: `forgeplan {source_id} {kind}#{canonical_key}`.
//!
//! Round-trip contract: an exported stream parses back through
//! [`parse_export`] and yields the same source ids, version keys, git
//! OIDs and content digests it was written with — provenance is data,
//! not commentary. Automatic writes and remote execution are out of
//! scope by spec.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::capture::{
    CaptureBudget, CaptureLimits, CaptureRequest, capture_canonical_census_at_with_budget,
    parse_canonical_captured_artifact,
};
use super::federation::{
    QueryMode, SourceChannel, SourceFailure, SourceRef, SourceSpec, failure_is_fatal,
    source_id_for, source_unavailable,
};
use super::snapshot::ConstellationSnapshot;
use super::{ConstellationError, sha256_hex};

/// Format tag — checked on re-parse; a version bump is a new tag.
pub const EXPORT_FORMAT: &str = "constellation-export-v1";
/// Format tag for the SCIP-shaped stream.
pub const EXPORT_FORMAT_SCIP: &str = "constellation-scip-jsonl-v1";

/// One source line of the export — provenance, never an absolute path.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExportSource {
    pub source_id: String,
    /// Human hint: the last two path components, e.g. `projA/.forgeplan`.
    pub label: String,
    pub channel: String,
    /// The read contract: generation id, capture digest, or `oid:tree:digest`.
    pub version_key: String,
    /// Pinned-git sources carry their full OIDs for provenance.
    pub git_oid: Option<String>,
    pub tree_oid: Option<String>,
    pub bytes_digest: Option<String>,
    pub documents: usize,
}

/// A document record — the portable unit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExportDocument {
    pub source_id: String,
    pub canonical_key: String,
    pub display_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub title: String,
    /// Path *inside* the source — never absolute.
    pub relative_path: String,
    pub body_sha256: String,
    pub body: String,
}

/// An exact edge as the source wrote it, plus the resolution inside the
/// export's own document set when it exists.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExportEdge {
    pub source_id: String,
    pub from: String,
    pub relation: String,
    /// As written — `RFC-002`, `prd-001`, whatever the source spelled.
    pub target: String,
    /// Canonical key inside the same source when the target resolves.
    pub resolved: Option<String>,
}

/// The header record — the first line of a `jsonl` export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportHeader {
    pub format: String,
    pub exported_at: String,
    /// `live:<constellation>` or `snapshot:<snapshot_id>`.
    pub scope: String,
}

/// A parsed export — what [`parse_export`] hands back.
#[derive(Debug)]
pub struct ParsedExport {
    pub header: ExportHeader,
    pub sources: Vec<ExportSource>,
    pub documents: Vec<ExportDocument>,
    pub edges: Vec<ExportEdge>,
    /// Source ids that could not answer during export.
    pub failures: Vec<SourceFailure>,
}

/// Last-two-components label — a hint, never an authority.
fn label_for(path: &str) -> String {
    let parts: Vec<&str> = path.rsplit('/').filter(|p| !p.is_empty()).take(2).collect();
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

/// The export-side shape of an artifact — every channel fills this;
/// the full `ParsedArtifact` carries fields export never emits.
#[derive(Clone)]
struct ExportRow {
    canonical_key: String,
    display_id: String,
    kind: String,
    status: String,
    title: String,
    relative_path: String,
    body: String,
    /// (target-as-written, relation)
    edges: Vec<(String, String)>,
}

impl From<&super::capture::CanonicalArtifact> for ExportRow {
    fn from(a: &super::capture::CanonicalArtifact) -> Self {
        Self {
            canonical_key: a.canonical_key.clone(),
            display_id: a.display_id.clone(),
            kind: a.kind.clone(),
            status: a.status.clone(),
            title: a.title.clone(),
            relative_path: a.relative_path.clone(),
            body: a.body.to_string(),
            edges: a
                .outgoing
                .iter()
                .map(|e| (e.target.clone(), e.relation.clone()))
                .collect(),
        }
    }
}

/// Collect a fresh source through its opened root and verified read basis.
async fn collect_live(
    spec: &SourceSpec,
    budget: &mut CaptureBudget,
) -> Result<(SourceRef, Vec<ExportRow>), SourceFailure> {
    let (canonical, root) = super::federation::open_ad_hoc_source_root(spec, budget)?;
    collect_live_at(&canonical, &root, budget).await
}

async fn collect_live_at(
    canonical: &Path,
    root: &super::source_root::OpenedSourceRoot,
    budget: &mut CaptureBudget,
) -> Result<(SourceRef, Vec<ExportRow>), SourceFailure> {
    if !root.matches_request(canonical) {
        return Err(SourceFailure {
            path: canonical.display().to_string(),
            reason: "registered source root does not match its saved path".into(),
        });
    }
    let failure = |error: ConstellationError| SourceFailure {
        path: canonical.display().to_string(),
        reason: error.to_string(),
    };
    let captured = Arc::new(
        capture_canonical_census_at_with_budget(
            &CaptureRequest::new(canonical),
            CaptureLimits::default(),
            budget,
            root,
        )
        .await
        .map_err(&failure)?,
    );
    if !captured.is_complete() {
        return Err(SourceFailure {
            path: canonical.display().to_string(),
            reason: format!("incomplete canonical capture: {:?}", captured.diagnostics()),
        });
    }
    let basis = super::read_selection::select_source_basis_at(root, captured, budget)
        .await
        .map_err(&failure)?;
    if let Some(error) = basis.config_error() {
        return Err(SourceFailure {
            path: canonical.display().to_string(),
            reason: error.to_string(),
        });
    }
    let captured = basis.census();
    let persisted = basis.is_persisted();
    let version_key = if persisted {
        basis
            .descriptor()
            .expect("persisted basis owns its descriptor")
            .generation_id
            .clone()
    } else {
        captured.source_set_digest().to_string()
    };
    let source = SourceRef {
        source_id: source_id_for(canonical),
        path: canonical.display().to_string(),
        channel: if persisted {
            SourceChannel::Pinned
        } else {
            SourceChannel::Markdown
        },
        version_key,
        source_set_digest: Some(captured.source_set_digest().to_string()),
    };
    let docs = captured
        .artifacts()
        .iter()
        .map(|artifact| ExportRow::from(artifact.as_ref()))
        .collect();
    Ok((source, docs))
}

/// Every document+edge of one snapshot source, from pinned git objects.
fn collect_snapshot(
    entry: &super::snapshot::SnapshotSourceEntry,
    operation: &mut CaptureBudget,
) -> Result<(SourceRef, Vec<ExportRow>), String> {
    let root =
        super::snapshot::open_snapshot_source(entry, operation).map_err(|e| e.to_string())?;
    let mut budget = operation.snapshot_source();
    let names = super::snapshot::list_files_at(&root, &mut budget, &entry.git_oid)
        .map_err(|e| e.to_string())?;
    let mut docs = Vec::new();
    let mut keys = std::collections::BTreeSet::new();
    let mut digest = super::snapshot::SnapshotDigest::new();
    for rel in &names {
        let bytes = super::snapshot::read_file_at(&root, &mut budget, &entry.git_oid, rel)
            .map_err(|e| e.to_string())?;
        digest.observe(rel, bytes.as_ref());
        let artifact = parse_canonical_captured_artifact(rel, bytes)
            .map_err(|error| format!("snapshot source is incomplete: {error}"))?;
        if !keys.insert(artifact.canonical_key.clone()) {
            return Err(format!(
                "snapshot source has duplicate canonical key `{}`",
                artifact.canonical_key
            ));
        }
        docs.push(ExportRow::from(&artifact));
    }
    digest.verify(entry).map_err(|e| e.to_string())?;
    budget.finish().map_err(|e| e.to_string())?;
    let source = SourceRef {
        source_id: format!(
            "src:{}",
            &sha256_hex(format!("{}@{}", entry.checkout_root, entry.git_oid).as_bytes())[..16]
        ),
        path: entry.source_path.clone(),
        channel: SourceChannel::PinnedGit,
        version_key: format!(
            "{}:{}:{}",
            entry.git_oid, entry.tree_oid, entry.bytes_digest
        ),
        source_set_digest: None,
    };
    Ok((source, docs))
}

fn to_records(
    sources: &[(SourceRef, Vec<ExportRow>, Option<SnapshotOids>)],
    failures: Vec<SourceFailure>,
) -> (Vec<ExportSource>, Vec<ExportDocument>, Vec<ExportEdge>) {
    let _ = &failures;
    let mut out_sources = Vec::new();
    let mut out_docs = Vec::new();
    let mut out_edges = Vec::new();
    for (source, artifacts, oids) in sources {
        let mut key_to_canonical: BTreeMap<String, String> = BTreeMap::new();
        for a in artifacts.iter() {
            key_to_canonical
                .entry(a.canonical_key.clone())
                .or_insert_with(|| a.canonical_key.clone());
            key_to_canonical
                .entry(a.display_id.to_lowercase())
                .or_insert_with(|| a.canonical_key.clone());
        }
        for a in artifacts {
            for (target, relation) in &a.edges {
                out_edges.push(ExportEdge {
                    source_id: source.source_id.clone(),
                    from: a.canonical_key.clone(),
                    relation: relation.clone(),
                    target: target.clone(),
                    resolved: key_to_canonical
                        .get(target)
                        .or_else(|| key_to_canonical.get(&target.to_lowercase()))
                        .cloned(),
                });
            }
            out_docs.push(ExportDocument {
                source_id: source.source_id.clone(),
                canonical_key: a.canonical_key.clone(),
                display_id: Some(a.display_id.clone()),
                kind: a.kind.clone(),
                status: a.status.clone(),
                title: a.title.clone(),
                relative_path: a.relative_path.clone(),
                body_sha256: sha256_hex(a.body.as_bytes()),
                body: a.body.clone(),
            });
        }
        out_sources.push(ExportSource {
            source_id: source.source_id.clone(),
            label: label_for(&source.path),
            channel: source.channel.channel_str().to_string(),
            version_key: source.version_key.clone(),
            git_oid: oids.as_ref().map(|o| o.git_oid.clone()),
            tree_oid: oids.as_ref().map(|o| o.tree_oid.clone()),
            bytes_digest: oids.as_ref().map(|o| o.bytes_digest.clone()),
            documents: artifacts.len(),
        });
    }
    (out_sources, out_docs, out_edges)
}

struct SnapshotOids {
    git_oid: String,
    tree_oid: String,
    bytes_digest: String,
}

/// Serialize an export to the `jsonl` stream.
pub fn render_jsonl(
    scope: &str,
    sources: &[ExportSource],
    documents: &[ExportDocument],
    edges: &[ExportEdge],
    failures: &[SourceFailure],
) -> String {
    let mut out = String::new();
    let header = ExportHeader {
        format: EXPORT_FORMAT.to_string(),
        exported_at: chrono::Utc::now().to_rfc3339(),
        scope: scope.to_string(),
    };
    out.push_str(&serde_json::to_string(&serde_json::json!({"header": header})).unwrap());
    out.push('\n');
    for s in sources {
        out.push_str(&serde_json::to_string(&serde_json::json!({"source": s})).unwrap());
        out.push('\n');
    }
    for d in documents {
        out.push_str(&serde_json::to_string(&serde_json::json!({"document": d})).unwrap());
        out.push('\n');
    }
    for e in edges {
        out.push_str(&serde_json::to_string(&serde_json::json!({"edge": e})).unwrap());
        out.push('\n');
    }
    if !failures.is_empty() {
        out.push_str(&serde_json::to_string(&serde_json::json!({"failures": failures})).unwrap());
        out.push('\n');
    }
    out.push_str(
        &serde_json::to_string(&serde_json::json!({
            "footer": {"documents": documents.len(), "edges": edges.len()}
        }))
        .unwrap(),
    );
    out.push('\n');
    out
}

/// Serialize to the SCIP-shaped stream: a `meta` header, then `document`,
/// `symbol` and `relationship` records.
pub fn render_scip(
    scope: &str,
    sources: &[ExportSource],
    documents: &[ExportDocument],
    edges: &[ExportEdge],
) -> String {
    let symbol_for =
        |source_id: &str, kind: &str, key: &str| format!("forgeplan {source_id} {kind}#{key}");
    let mut out = String::new();
    out.push_str(
        &serde_json::to_string(&serde_json::json!({
            "meta": {
                "format": EXPORT_FORMAT_SCIP,
                "exported_at": chrono::Utc::now().to_rfc3339(),
                "scope": scope,
                "tool": concat!("forgeplan-", env!("CARGO_PKG_VERSION")),
            }
        }))
        .unwrap(),
    );
    out.push('\n');
    for s in sources {
        out.push_str(
            &serde_json::to_string(&serde_json::json!({
                "package": {
                    "manager": "forgeplan",
                    "name": s.label,
                    "version": s.version_key,
                    "source_id": s.source_id,
                    "channel": s.channel,
                    "git_oid": s.git_oid,
                    "tree_oid": s.tree_oid,
                    "bytes_digest": s.bytes_digest,
                }
            }))
            .unwrap(),
        );
        out.push('\n');
    }
    for d in documents {
        out.push_str(
            &serde_json::to_string(&serde_json::json!({
                "document": {
                    "relative_path": d.relative_path,
                    "language": "markdown",
                    "symbol": symbol_for(&d.source_id, &d.kind, &d.canonical_key),
                    "display_id": d.display_id,
                    "title": d.title,
                    "status": d.status,
                    "body_sha256": d.body_sha256,
                }
            }))
            .unwrap(),
        );
        out.push('\n');
    }
    for e in edges {
        out.push_str(
            &serde_json::to_string(&serde_json::json!({
                "relationship": {
                    "symbol": symbol_for(&e.source_id, "artifact", &e.from),
                    "relation": e.relation,
                    "target": e.target,
                    "resolved_symbol": e.resolved.as_ref().map(|k| symbol_for(&e.source_id, "artifact", k)),
                }
            }))
            .unwrap(),
        );
        out.push('\n');
    }
    out
}

/// Parse a `jsonl` export back — the round-trip contract's reader half.
pub fn parse_export(text: &str) -> Result<ParsedExport, ConstellationError> {
    let mut header = None;
    let mut sources = Vec::new();
    let mut documents = Vec::new();
    let mut edges = Vec::new();
    let mut failures = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|e| ConstellationError::Io {
                detail: format!("export line {} does not parse: {e}", line_no + 1),
            })?;
        if let Some(h) = value.get("header") {
            let h: ExportHeader =
                serde_json::from_value(h.clone()).map_err(|e| ConstellationError::Io {
                    detail: format!("export header does not parse: {e}"),
                })?;
            if h.format != EXPORT_FORMAT {
                return Err(ConstellationError::IndexProtocolMismatch {
                    detail: format!("export format {:?} is not {EXPORT_FORMAT}", h.format),
                });
            }
            header = Some(h);
        } else if let Some(s) = value.get("source") {
            sources.push(
                serde_json::from_value::<ExportSource>(s.clone()).map_err(|e| {
                    ConstellationError::Io {
                        detail: format!("export source line {} does not parse: {e}", line_no + 1),
                    }
                })?,
            );
        } else if let Some(d) = value.get("document") {
            documents.push(
                serde_json::from_value::<ExportDocument>(d.clone()).map_err(|e| {
                    ConstellationError::Io {
                        detail: format!("export document line {} does not parse: {e}", line_no + 1),
                    }
                })?,
            );
        } else if let Some(e) = value.get("edge") {
            edges.push(
                serde_json::from_value::<ExportEdge>(e.clone()).map_err(|e| {
                    ConstellationError::Io {
                        detail: format!("export edge line {} does not parse: {e}", line_no + 1),
                    }
                })?,
            );
        } else if let Some(f) = value.get("failures") {
            failures = serde_json::from_value::<Vec<SourceFailure>>(f.clone()).map_err(|e| {
                ConstellationError::Io {
                    detail: format!("export failures line does not parse: {e}"),
                }
            })?;
        }
    }
    let header = header.ok_or_else(|| ConstellationError::Io {
        detail: "export has no header record".to_string(),
    })?;
    Ok(ParsedExport {
        header,
        sources,
        documents,
        edges,
        failures,
    })
}

/// Export the live scope — every source on its honest channel.
///
/// `mode` applies the required/optional contract: a `required` source
/// that cannot answer aborts the strict export with `source_unavailable`
/// — a stream missing a required corpus would ship as if complete. An
/// `optional` source, or any source under [`QueryMode::AllowPartial`],
/// lands in `failures` and is recorded in the stream's failure line.
pub async fn export_live(
    specs: &[SourceSpec],
    scope_name: &str,
    mode: QueryMode,
) -> Result<(String, String, ParsedExport), ConstellationError> {
    let mut collected: Vec<(SourceRef, Vec<ExportRow>, Option<SnapshotOids>)> = Vec::new();
    let mut failures = Vec::new();
    let mut budget = CaptureBudget::default();
    for spec in specs {
        match collect_live(spec, &mut budget).await {
            Ok((source, docs)) => collected.push((source, docs, None)),
            Err(f) => {
                if failure_is_fatal(spec, mode) {
                    return Err(source_unavailable(&f));
                }
                failures.push(f);
            }
        }
    }
    Ok(finish_live(scope_name, collected, failures))
}

/// Export registered sources through the capabilities bound by registry selection.
pub async fn export_registered(
    sources: &super::federation::RegisteredSources,
    scope_name: &str,
    mode: QueryMode,
    budget: &mut CaptureBudget,
) -> Result<(String, String, ParsedExport), ConstellationError> {
    let mut collected = Vec::new();
    let mut failures = Vec::new();
    for binding in &sources.bindings {
        let result = match &binding.root {
            Ok(root) => collect_live_at(&binding.spec.path, root, budget).await,
            Err(failure) => Err(failure.clone()),
        };
        match result {
            Ok((source, docs)) => collected.push((source, docs, None)),
            Err(failure) if failure_is_fatal(&binding.spec, mode) => {
                return Err(source_unavailable(&failure));
            }
            Err(failure) => failures.push(failure),
        }
    }
    Ok(finish_live(scope_name, collected, failures))
}

fn finish_live(
    scope_name: &str,
    collected: Vec<(SourceRef, Vec<ExportRow>, Option<SnapshotOids>)>,
    failures: Vec<SourceFailure>,
) -> (String, String, ParsedExport) {
    let (sources, documents, edges) = to_records(&collected, failures.clone());
    let scope = format!("live:{scope_name}");
    let jsonl = render_jsonl(&scope, &sources, &documents, &edges, &failures);
    let parsed = ParsedExport {
        header: ExportHeader {
            format: EXPORT_FORMAT.to_string(),
            exported_at: String::new(),
            scope: scope.clone(),
        },
        sources,
        documents,
        edges,
        failures,
    };
    (scope, jsonl, parsed)
}

/// Export a recorded snapshot — pinned revisions, same records.
pub fn export_snapshot(
    snapshot: &ConstellationSnapshot,
) -> Result<(String, String, ParsedExport), ConstellationError> {
    let mut collected: Vec<(SourceRef, Vec<ExportRow>, Option<SnapshotOids>)> = Vec::new();
    let mut failures: Vec<SourceFailure> = snapshot
        .skipped
        .iter()
        .map(|s| SourceFailure {
            path: s.path.clone(),
            reason: format!("source was not pinned: {}", s.reason),
        })
        .collect();
    let mut budget = CaptureBudget::default();
    for entry in &snapshot.sources {
        match collect_snapshot(entry, &mut budget) {
            Ok((source, docs)) => collected.push((
                source,
                docs,
                Some(SnapshotOids {
                    git_oid: entry.git_oid.clone(),
                    tree_oid: entry.tree_oid.clone(),
                    bytes_digest: entry.bytes_digest.clone(),
                }),
            )),
            Err(reason) => failures.push(SourceFailure {
                path: entry.source_path.clone(),
                reason,
            }),
        }
    }
    let (sources, documents, edges) = to_records(&collected, failures.clone());
    let scope = format!("snapshot:{}", snapshot.snapshot_id);
    let jsonl = render_jsonl(&scope, &sources, &documents, &edges, &failures);
    let parsed = ParsedExport {
        header: ExportHeader {
            format: EXPORT_FORMAT.to_string(),
            exported_at: String::new(),
            scope: scope.clone(),
        },
        sources,
        documents,
        edges,
        failures,
    };
    Ok((scope, jsonl, parsed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const DOC: &str = "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Auth storage\nlinks:\n  - target: PRD-001\n    relation: refines\n---\n\nBody about auth.\n";
    const DOC2: &str =
        "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth prd\n---\n\nPrd body.\n";

    fn ws() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".forgeplan");
        std::fs::create_dir_all(root.join("adrs")).unwrap();
        std::fs::create_dir_all(root.join("prds")).unwrap();
        std::fs::write(root.join("adrs/ADR-001.md"), DOC).unwrap();
        std::fs::write(root.join("prds/PRD-001.md"), DOC2).unwrap();
        tmp
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn registered_export_uses_bound_root_after_checkout_replacement() {
        use super::super::registry::{self, ConstellationRegistry, SourceRole};
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        let source = project.join(".forgeplan");
        std::fs::create_dir_all(source.join("adrs")).unwrap();
        std::fs::write(source.join("adrs/ADR-001.md"), DOC).unwrap();
        let mut registry = ConstellationRegistry::default();
        registry::create(&mut registry, "scope").unwrap();
        registry::add_source(&mut registry, "scope", &source, SourceRole::Required).unwrap();
        let mut budget = CaptureBudget::default();
        let selected = registry::bind_named_sources(&registry, "scope", &mut budget).unwrap();
        std::fs::rename(&project, tmp.path().join("original")).unwrap();
        std::fs::create_dir_all(source.join("adrs")).unwrap();
        std::fs::write(
            source.join("adrs/ADR-001.md"),
            DOC.replace("Auth storage", "Replacement"),
        )
        .unwrap();
        let (_, _, parsed) = export_registered(&selected, "scope", QueryMode::Strict, &mut budget)
            .await
            .unwrap();
        assert_eq!(parsed.documents.len(), 1);
        assert_eq!(parsed.documents[0].title, "Auth storage");
        assert!(parsed.failures.is_empty());
        assert!(!source.join("lance").exists());
        assert!(!source.join(".lock").exists());
    }

    async fn assert_incomplete_source_refused(bad: &TempDir) {
        let good = ws();
        let good_path = good.path().join(".forgeplan");
        let bad_path = bad.path().join(".forgeplan");
        let specs = vec![SourceSpec::new(&good_path), SourceSpec::new(&bad_path)];
        let error = export_live(&specs, "demo", QueryMode::Strict)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ConstellationError::SourceUnavailable { .. }
        ));

        let (_, jsonl, partial) = export_live(&specs, "demo", QueryMode::AllowPartial)
            .await
            .unwrap();
        assert_eq!(partial.failures.len(), 1);
        assert_eq!(
            partial.failures[0].path,
            bad_path.canonicalize().unwrap().display().to_string()
        );
        assert_eq!(partial.sources.len(), 1);
        assert_eq!(
            partial.sources[0].label,
            format!(
                "{}/.forgeplan",
                good.path().file_name().unwrap().to_str().unwrap()
            )
        );
        assert_eq!(partial.documents.len(), 2);
        assert_eq!(partial.edges.len(), 1);
        let parsed = parse_export(&jsonl).unwrap();
        assert_eq!(parsed.failures, partial.failures);
        assert_eq!(parsed.sources, partial.sources);
        assert_eq!(parsed.documents, partial.documents);
        assert_eq!(parsed.edges, partial.edges);

        let optional = vec![
            SourceSpec::new(&good_path),
            SourceSpec::new_optional(&bad_path),
        ];
        let (_, _, strict_optional) = export_live(&optional, "demo", QueryMode::Strict)
            .await
            .unwrap();
        assert_eq!(strict_optional.failures.len(), 1);
        assert_eq!(strict_optional.sources.len(), 1);
        assert_eq!(strict_optional.documents.len(), 2);
        assert_eq!(strict_optional.edges.len(), 1);
    }

    #[tokio::test]
    async fn duplicate_canonical_keys_never_produce_partial_source_export() {
        let bad = ws();
        let prds = bad.path().join(".forgeplan/prds");
        std::fs::write(prds.join("PRD-001-copy.md"), DOC2).unwrap();
        assert_incomplete_source_refused(&bad).await;
    }

    #[tokio::test]
    async fn unreadable_document_never_produces_partial_source_export() {
        let bad = ws();
        std::fs::write(
            bad.path().join(".forgeplan/prds/PRD-002-broken.md"),
            b"\xff\xfe",
        )
        .unwrap();
        assert_incomplete_source_refused(&bad).await;
    }

    #[tokio::test]
    async fn export_round_trips_provenance_and_hides_absolute_paths() {
        let ws = ws();
        let specs = vec![SourceSpec::new(ws.path().join(".forgeplan"))];
        let (scope, jsonl, _) = export_live(&specs, "demo", QueryMode::Strict)
            .await
            .unwrap();

        // Round trip: parse back, compare contract fields.
        let parsed = parse_export(&jsonl).unwrap();
        assert_eq!(parsed.header.format, EXPORT_FORMAT);
        assert!(parsed.header.scope.starts_with("live:"));
        assert_eq!(parsed.sources.len(), 1);
        assert_eq!(parsed.documents.len(), 2);
        // Edge resolved inside the export's own document set.
        assert!(
            parsed
                .edges
                .iter()
                .any(|e| e.relation == "refines" && e.resolved.as_deref() == Some("PRD-001"))
        );

        // No absolute local path anywhere in the stream.
        assert!(
            !jsonl.contains(ws.path().to_str().unwrap()),
            "export leaks the absolute workspace path"
        );
        for line in jsonl.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let text = serde_json::to_string(&v).unwrap();
            assert!(
                !text.contains("/tmp/") && !text.contains("/private/") && !text.contains("/Users/"),
                "line leaks an absolute path: {text}"
            );
        }
        let _ = scope;
    }

    #[tokio::test]
    async fn scip_records_carry_symbols_and_provenance() {
        let ws = ws();
        let specs = vec![SourceSpec::new(ws.path().join(".forgeplan"))];
        let (_, _, parsed) = export_live(&specs, "demo", QueryMode::Strict)
            .await
            .unwrap();
        let scip = render_scip(
            "live:demo",
            &parsed.sources,
            &parsed.documents,
            &parsed.edges,
        );
        assert!(scip.contains(EXPORT_FORMAT_SCIP));
        assert!(scip.contains("forgeplan src:"));
        assert!(scip.contains("\"relationship\""));
        assert!(scip.contains("refines"));
        // And it too hides absolute paths.
        assert!(!scip.contains(ws.path().to_str().unwrap()));
    }

    #[test]
    fn wrong_format_tag_is_a_protocol_error_not_empty() {
        let err = parse_export(
            "{\"header\":{\"format\":\"other-v9\",\"exported_at\":\"x\",\"scope\":\"s\"}}\n",
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ConstellationError::IndexProtocolMismatch { .. }
        ));
    }

    #[tokio::test]
    async fn a_dead_required_source_refuses_the_export_stream() {
        // Exporting without a required source would ship a stream that
        // reads complete; strict mode refuses instead. An optional source
        // — or an AllowPartial call — lands in the failures line, which
        // `parse_export` reads back.
        let ws = ws();
        let specs = vec![
            SourceSpec::new(ws.path().join(".forgeplan")),
            SourceSpec::new("/definitely/not/a/workspace"),
        ];
        let err = export_live(&specs, "demo", QueryMode::Strict)
            .await
            .unwrap_err();
        assert!(matches!(err, ConstellationError::SourceUnavailable { .. }));

        let (_, jsonl, parsed) = export_live(&specs, "demo", QueryMode::AllowPartial)
            .await
            .unwrap();
        assert_eq!(parsed.failures.len(), 1);
        assert_eq!(parsed.documents.len(), 2);
        assert!(jsonl.contains("\"failures\""), "{jsonl}");

        let specs = vec![
            SourceSpec::new(ws.path().join(".forgeplan")),
            SourceSpec::new_optional("/definitely/not/a/workspace"),
        ];
        let (_, _, parsed) = export_live(&specs, "demo", QueryMode::Strict)
            .await
            .unwrap();
        assert_eq!(parsed.failures.len(), 1);
        assert_eq!(parsed.documents.len(), 2);
    }
}
