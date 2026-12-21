//! Constellation read-profile server (stage 5).
//!
//! `forgeplan serve --profile constellation-read` exposes a read-only MCP
//! surface: nothing here can mutate a source, and nothing accepts a raw
//! filesystem path. The allowlist is the registry — a scope handle is just
//! "the sources of constellation X resolved once", a snapshot handle is a
//! recorded pin; both live server-side for the life of the process, and an
//! agent refers to them by the opaque id it was handed. `use` in another
//! terminal cannot widen a running process's scope — the set is bound at
//! `open` time, per spec.
//!
//! Handles expire when closed or when the process exits: after that the
//! tool answers `snapshot_expired` / `unknown_handle`, and there is no way
//! to re-read fresh bytes under a dead handle.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use forgeplan_core::constellation::context_pack;
use forgeplan_core::constellation::federation::{self, QueryMode};
use forgeplan_core::constellation::graph::{self, GraphBounds};
use forgeplan_core::constellation::impact::{self, ImpactBounds};
use forgeplan_core::constellation::registry;
use forgeplan_core::constellation::snapshot::{self, ConstellationSnapshot};
use forgeplan_core::constellation::{ConstellationError, DiagnosticCode};
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, ProtocolVersion};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, tool, tool_router};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

// The request-local dispatch audit state for ONE call: the federation the
// handler actually selected (bound registry identity plus name — set only
// from a validated handle lookup/removal or a successful open) and the
// semantic-refusal mark `fail()` raises for its typed refusals. An empty
// federation means no selection was made and the entry lands in the Server
// bucket — raw argument keys are never consulted for attribution.
#[derive(Clone, Default)]
struct AuditDispatch {
    federation: Option<(PathBuf, String)>,
    semantic_refusal: bool,
}

tokio::task_local! {
    static AUDIT_DISPATCH: std::cell::RefCell<AuditDispatch>;
}

/// Record the federation a handler selected for this call's audit entry.
/// Only the arm that performed the validated handle lookup (or the
/// removal in `close`) calls this; wrong-kind, unknown-handle and
/// pre-dispatch refusals leave the cell empty.
fn note_selected_federation(registry: &Path, name: &str) {
    let _ = AUDIT_DISPATCH.try_with(|state| {
        state.borrow_mut().federation = Some((registry.to_path_buf(), name.to_string()));
    });
}

/// A scope the client opened: the frozen source list of one constellation.
#[derive(Clone)]
struct ScopeHandle {
    name: String,
    /// The bound (normalized) registry identity captured at the successful
    /// open. Inherited by snapshots and used by `close`, so a registry
    /// that later resolves differently cannot move the audit entry.
    registry: PathBuf,
    specs: Vec<federation::SourceSpec>,
    registered: federation::RegisteredSources,
    /// The byte identity each source answered at when the scope was opened.
    /// `None` means the source could not be read at open; that failure is
    /// reported by the first read rather than by `open`.
    versions: Vec<Option<String>>,
    source_ids: Vec<Option<String>>,
}
#[cfg(test)]
struct ReadPause {
    reached: tokio::sync::oneshot::Sender<()>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

impl ScopeHandle {
    fn verify_read(
        &self,
        registered: &federation::RegisteredSources,
        sources: &[federation::SourceRef],
        failures: &[federation::SourceFailure],
        budget: &forgeplan_core::constellation::capture::CaptureBudget,
    ) -> Result<(), String> {
        if !budget.source_witnesses_enabled() {
            return Err("read has no operation witness; reopen the scope".into());
        }
        if !registered.has_unique_bound_sources() {
            return Err("scope has duplicate bound sources; reopen it".into());
        }
        for source in sources {
            if registered
                .binding_specs()
                .filter(|(_, spec)| spec.path.display().to_string() == source.path)
                .count()
                != 1
                || sources
                    .iter()
                    .filter(|candidate| candidate.path == source.path)
                    .count()
                    != 1
            {
                return Err("read returned an unbound or contradictory source".into());
            }
        }
        for failure in failures {
            if registered
                .binding_specs()
                .all(|(_, spec)| spec.path.display().to_string() != failure.path)
            {
                return Err("read returned an unbound failure".into());
            }
        }

        for (binding_id, spec) in registered.binding_specs() {
            let Some(opened) = self.versions.get(binding_id).and_then(Option::as_deref) else {
                if self.versions.get(binding_id).is_none() {
                    return Err("source is not bound to this scope".into());
                }
                let path = spec.path.display().to_string();
                let served = sources.iter().any(|source| source.path == path);
                let failed = failures.iter().any(|failure| failure.path == path);
                if budget.source_witness_state(binding_id)
                    == forgeplan_core::constellation::capture::SourceWitnessState::AttemptedNoWitness
                    && !served
                    && failed
                {
                    continue;
                }
                return Err("source was not readable when this scope opened; reopen it".into());
            };
            let witness = match budget.source_witness_state(binding_id) {
                forgeplan_core::constellation::capture::SourceWitnessState::Captured(digest)
                    if digest == opened =>
                {
                    digest
                }
                _ => {
                    return Err(
                        "source changed or could not be verified; reopen the scope or take a snapshot"
                            .into(),
                    );
                }
            };
            let path = spec.path.display().to_string();
            let served = sources.iter().find(|source| source.path == path);
            let failed = failures.iter().any(|failure| failure.path == path);
            if let Some(source) = served {
                if self.source_ids.get(binding_id).and_then(Option::as_deref)
                    != Some(source.source_id.as_str())
                    || source.source_set_digest.as_deref() != Some(witness)
                {
                    return Err("read returned a contradictory source witness".into());
                }
            } else if !failed {
                return Err("source has no read witness for this scope; reopen it".into());
            }
        }
        Ok(())
    }

    async fn verify_failed_read(
        &self,
        registered: &federation::RegisteredSources,
        error: &ConstellationError,
        budget: &mut forgeplan_core::constellation::capture::CaptureBudget,
    ) -> Result<(), String> {
        if !budget.source_witnesses_enabled() {
            return Err("read has no operation witness; reopen the scope".into());
        }
        if let ConstellationError::ResolveRead {
            sources, failures, ..
        } = error
        {
            return self.verify_read(registered, sources, failures, budget);
        }
        if !registered.has_unique_bound_sources() {
            return Err("scope has duplicate bound sources; reopen it".into());
        }

        registered.witness_unvisited(budget).await;
        for (binding_id, _) in registered.binding_specs() {
            let opened = self
                .versions
                .get(binding_id)
                .ok_or_else(|| "source is not bound to this scope".to_string())?
                .as_deref();
            match (opened, budget.source_witness_state(binding_id)) {
                (
                    Some(expected),
                    forgeplan_core::constellation::capture::SourceWitnessState::Captured(current),
                ) if expected == current => {}
                (
                    None,
                    forgeplan_core::constellation::capture::SourceWitnessState::AttemptedNoWitness,
                ) => {}
                _ => {
                    return Err(
                        "source changed or could not be verified; reopen the scope or take a snapshot"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }
}

/// A snapshot handle: the pinned revision plus the federation identity it
/// was captured under, inherited from the scope it was taken from.
#[derive(Clone)]
struct SnapshotHandle {
    snapshot: ConstellationSnapshot,
    registry: PathBuf,
    name: String,
}

#[derive(Clone)]
enum Handle {
    Scope(ScopeHandle),
    Snapshot(Box<SnapshotHandle>),
}

/// The read-profile server. All state it keeps is the handle table —
/// handles live exactly as long as this process, per spec.
pub struct ConstellationReadServer {
    handles: Arc<Mutex<HashMap<String, Handle>>>,
    next_handle: Arc<AtomicU64>,
    audit_home: Option<forgeplan_core::activity::LogHome>,
    tool_router: ToolRouter<Self>,
    #[cfg(test)]
    before_live_query: Arc<Mutex<Option<ReadPause>>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenParams {
    /// Constellation name. Omit for the active one.
    pub constellation: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HandleParams {
    /// A `scope-…` or `snap-…` handle returned by `open`/`snapshot`.
    pub handle: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadParams {
    /// Scope handle to read the live sources through, or snapshot handle
    /// to read the pinned revision. Exactly one is required.
    pub scope_handle: Option<String>,
    /// Snapshot handle — wins over `scope_handle` when both are given.
    pub snapshot_handle: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchParams {
    pub query: String,
    /// Maximum hits (default 10).
    pub limit: Option<usize>,
    /// Strict reads (default) fail with `source_unavailable` when a
    /// required source cannot answer; `false` accepts a partial answer.
    /// Ignored for snapshot reads — the lockfile's source set is frozen.
    pub strict: Option<bool>,
    pub scope_handle: Option<String>,
    pub snapshot_handle: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PackParams {
    /// What the agent must do — ranking terms come from this text.
    pub task: String,
    /// Estimated full-result allowance (UTF-8 bytes divided by four, rounded up).
    pub budget: Option<usize>,
    /// Exact cap on serialized MCP tool result bytes.
    pub byte_cap: Option<usize>,
    /// Explicit source-qualified artifact selectors.
    pub seeds: Option<Vec<String>>,
    /// Maximum relation depth (default 4, maximum 64).
    pub max_depth: Option<usize>,
    /// Maximum visited artifacts (default 256, maximum 4096).
    pub max_nodes: Option<usize>,
    /// Maximum declared edges (default 1024, maximum 16384).
    pub max_edges: Option<usize>,
    /// Maximum traversal milliseconds (default 5000, maximum 60000).
    pub max_millis: Option<u64>,
    /// Require complete sources, traversal and delivery in one result.
    pub require_complete: Option<bool>,
    /// Continuation from the previous response with unchanged inputs.
    pub cursor: Option<String>,
    /// Retrieval mode; only `lexical` is supported.
    pub retrieval_mode: Option<String>,
    /// Include Mermaid navigation for the declared graph.
    pub mermaid: Option<bool>,
    /// Strict reads (default) fail with `source_unavailable` when a
    /// required source cannot answer; `false` accepts a partial answer.
    pub strict: Option<bool>,
    pub scope_handle: Option<String>,
    pub snapshot_handle: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImpactParams {
    /// The changed artifact's canonical key or display id.
    pub id: String,
    /// Maximum structural hops (default 4).
    pub depth: Option<usize>,
    /// Maximum impacted nodes (default 256).
    pub max_nodes: Option<usize>,
    /// Strict reads (default) fail with `source_unavailable` when a
    /// required source cannot answer; `false` accepts a partial answer.
    pub strict: Option<bool>,
    pub scope_handle: Option<String>,
    pub snapshot_handle: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GraphParams {
    /// Maximum nodes and edges each (default 500).
    pub limit: Option<usize>,
    /// Strict reads (default) fail with `source_unavailable` when a
    /// required source cannot answer; `false` accepts a partial answer.
    pub strict: Option<bool>,
    pub scope_handle: Option<String>,
    pub snapshot_handle: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetParams {
    /// Canonical key or display id; a `key@source-fragment` qualifier
    /// narrows the scope before reading.
    pub id: String,
    /// Strict reads (default) fail with `source_unavailable` when a
    /// required source cannot answer; `false` accepts a partial answer.
    pub strict: Option<bool>,
    pub scope_handle: Option<String>,
    pub snapshot_handle: Option<String>,
}

fn ok_json(v: serde_json::Value) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string()),
    )]))
}

fn pack_result(pack: &context_pack::ContextPack) -> Result<CallToolResult, String> {
    let text =
        serde_json::to_string(&context_pack::public_pack(pack)).map_err(|e| e.to_string())?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

fn pack_measure(pack: &context_pack::ContextPack, modern: bool) -> Result<usize, String> {
    let mut result = pack_result(pack)?;
    // ServerHandler strips complete resultType for protocol versions before
    // 2026-07-28; measure that same public result, not the pre-dispatch value.
    if !modern {
        result.result_type = None;
    }
    serde_json::to_vec(&result)
        .map(|bytes| bytes.len())
        .map_err(|e| e.to_string())
}

fn fail(reason: &str, detail: impl std::fmt::Display) -> Result<CallToolResult, McpError> {
    // Audit-only signal: this typed refusal is a tool-level failure for
    // the observer even though the public wire shape stays a
    // transport-success envelope with `is_error` unset — external readers
    // parse the `{error, detail}` body, and that shape is preserved. The
    // observer marks TOOL_ERR from this request-local state, never by
    // parsing the response body.
    let _ = AUDIT_DISPATCH.try_with(|state| state.borrow_mut().semantic_refusal = true);
    Ok(CallToolResult::success(vec![ContentBlock::text(
        serde_json::to_string_pretty(&json!({"error": reason, "detail": detail.to_string()}))
            .unwrap(),
    )]))
}

/// The `strict` param translated: absent or `true` is a strict read, an
/// explicit `false` accepts a partial answer over dead sources.
fn mode_of(strict: Option<bool>) -> QueryMode {
    match strict {
        Some(false) => QueryMode::AllowPartial,
        _ => QueryMode::Strict,
    }
}

/// A failed live read: `source_unavailable` gets its own envelope reason
/// so a caller can tell "a required source is down" apart from ordinary
/// I/O trouble — the distinction the strict/partial contract exists for.
fn fail_read(e: ConstellationError) -> Result<CallToolResult, McpError> {
    fail_read_with_input(e, None)
}

fn fail_read_with_input(
    e: ConstellationError,
    requested_input: Option<&str>,
) -> Result<CallToolResult, McpError> {
    if let ConstellationError::Resolve(error) | ConstellationError::ResolveRead { error, .. } = &e {
        use forgeplan_core::artifact::canonical_key::ResolveError;
        let (input, candidates) = match error {
            ResolveError::Ambiguous { input, candidates } => {
                (Some(input.as_str()), Some(candidates))
            }
            ResolveError::ConflictingCanonicalKey { key, candidates } => {
                (Some(key.as_str()), Some(candidates))
            }
            ResolveError::InvalidSelector { input } => (Some(input.as_str()), None),
            ResolveError::IncompleteCapture { .. } => (None, None),
        };
        let candidates: Vec<_> = candidates
            .into_iter()
            .flatten()
            .map(|candidate| {
                json!({
                    "canonical_key": candidate.canonical_key,
                    "display_id": candidate.display_id,
                    "title": candidate.title,
                    "relative_path": candidate.relative_path,
                })
            })
            .collect();
        return Ok(CallToolResult::error(vec![ContentBlock::text(
            json!({"error": e.code().as_str(), "input": requested_input.or(input), "candidates": candidates, "detail": e.code().as_str()}).to_string(),
        )]));
    }
    // Every error already carries its SPEC-008 code; collapsing the typed
    // ones into "io" hides the only fact a caller can act on.
    fail(e.code().as_str(), e.code().as_str())
}

/// A live get refusal with no payload needs no second source read to prove
/// that the scope's witness still matches. Every other failure keeps the
/// existing witness verification before it is exposed to the client.
async fn fail_live_get(
    scope: &ScopeHandle,
    registered: &federation::RegisteredSources,
    error: ConstellationError,
    budget: &mut forgeplan_core::constellation::capture::CaptureBudget,
    requested_input: &str,
) -> Result<CallToolResult, McpError> {
    if error.code() == DiagnosticCode::SourceBusy {
        return fail_read_with_input(error, Some(requested_input));
    }
    match scope.verify_failed_read(registered, &error, budget).await {
        Err(detail) => fail("snapshot_expired", detail),
        Ok(()) => fail_read_with_input(error, Some(requested_input)),
    }
}

impl Default for ConstellationReadServer {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstellationReadServer {
    pub fn new() -> Self {
        Self {
            handles: Arc::new(Mutex::new(HashMap::new())),
            next_handle: Arc::new(AtomicU64::new(1)),
            audit_home: match forgeplan_core::activity::LogHome::for_current_user() {
                Ok(home) => Some(home),
                Err(error) => {
                    tracing::warn!("activity logging unavailable: {error}");
                    None
                }
            },
            tool_router: Self::tool_router(),
            #[cfg(test)]
            before_live_query: Arc::new(Mutex::new(None)),
        }
    }

    /// Set the trusted host's activity authority before serving requests.
    pub fn with_audit_home(mut self, home: forgeplan_core::activity::LogHome) -> Self {
        self.audit_home = Some(home);
        self
    }

    fn issue(&self, prefix: &str) -> String {
        format!(
            "{prefix}-{}",
            self.next_handle.fetch_add(1, Ordering::SeqCst)
        )
    }
    #[cfg(test)]
    async fn pause_before_live_query(&self) {
        let pause = self.before_live_query.lock().await.take();
        if let Some(pause) = pause {
            let _ = pause.reached.send(());
            let _ = pause.resume.await;
        }
    }
    #[cfg(test)]
    async fn precheck_scope_for_test(
        &self,
        scope: &ScopeHandle,
        specs: &[federation::SourceSpec],
    ) -> Result<(), String> {
        // Sized like the open it mirrors, so a five-source scope is never
        // prechecked under a smaller cap than the open that created it.
        let mut budget = forgeplan_core::constellation::capture::CaptureBudget::for_live_federation(
            scope.specs.len(),
        );
        let current = scope.registered.version_tokens(&mut budget).await;
        for spec in specs {
            let Some(index) = scope
                .specs
                .iter()
                .position(|opened| opened.path == spec.path && opened.role == spec.role)
            else {
                return Err("source is not in opened scope".to_string());
            };
            let observed = match &current[index] {
                Ok((version, _)) => Some(version.as_str()),
                Err(_) => None,
            };
            if observed != scope.versions[index].as_deref() {
                return Err(format!("{} changed before the query", spec.path.display()));
            }
        }
        Ok(())
    }
}

#[tool_router]
impl ConstellationReadServer {
    #[tool(
        description = "Open a read scope: resolve a named (or the active) constellation's                        source list once and return an opaque `scope-…` handle. Later reads                        use the handle — the source set cannot widen mid-session even if                        `constellation use` moves elsewhere.",
        annotations(
            title = "Constellation Open",
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false,
        )
    )]
    async fn constellation_open(
        &self,
        Parameters(p): Parameters<OpenParams>,
    ) -> Result<CallToolResult, McpError> {
        let path = match registry::default_registry_path() {
            Ok(p) => p,
            Err(e) => return fail_read(e),
        };
        // The bucket identity is bound ONCE, here, from the registry this
        // open actually resolved — later reads and `close` inherit it from
        // the handle instead of re-resolving the default registry.
        let identity = match forgeplan_core::activity::FederationIdentity::new(&path) {
            Ok(identity) => identity,
            Err(error) => return fail("io", error.to_string()),
        };
        let registry = match registry::load(&path) {
            Ok(r) => r,
            Err(_) => return fail("io", "registry unavailable"),
        };
        let name = match p.constellation.clone().or_else(|| registry.current.clone()) {
            Some(n) => n,
            None => return fail("no_scope", "no constellation selected and none is active"),
        };
        // `named_sources` carries the registered required/optional role
        // into the specs — the scope must know it because a dead required
        // source fails a strict read while an optional one degrades.
        let specs = match registry::named_sources(&registry, &name) {
            Some(specs) => specs,
            None => return fail("no_scope", format!("no constellation named {name:?}")),
        };
        // One aggregate budget for this open, sized by the scope's own
        // source count — no margin beyond it.
        let mut budget =
            forgeplan_core::constellation::capture::CaptureBudget::for_live_federation(specs.len());
        let registered = match registry::bind_named_sources(&registry, &name, &mut budget) {
            Some(sources) => sources,
            None => return fail("no_scope", format!("no constellation named {name:?}")),
        };
        if !registered.has_unique_bound_sources() {
            return fail("no_scope", "scope has duplicate bound sources");
        }
        let tokens = registered.version_tokens(&mut budget).await;
        let handle = self.issue("scope");
        let mut versions = Vec::with_capacity(specs.len());
        let mut source_ids = Vec::with_capacity(specs.len());
        let mut sources: Vec<serde_json::Value> = Vec::with_capacity(specs.len());
        for (spec, token) in specs.iter().zip(tokens) {
            let (version, source_id, busy) = match token {
                Ok((version, source_id)) => (Some(version), Some(source_id), false),
                Err(DiagnosticCode::SourceBusy) => (None, None, true),
                Err(_) => (None, None, false),
            };
            let mut source = json!({
                "path": ".",
                "source_id": source_id,
                "role": spec.role.as_str(),
                "version": version,
            });
            // Additive and typed: only a busy capture says so, and the
            // marker carries no path or raw error. An unavailable root
            // keeps the old wire exactly — version null, no error field.
            if busy {
                source["error"] = json!("source_busy");
            }
            sources.push(source);
            versions.push(version);
            source_ids.push(source_id);
        }
        self.handles.lock().await.insert(
            handle.clone(),
            Handle::Scope(ScopeHandle {
                name: name.clone(),
                registry: identity.as_path().to_path_buf(),
                specs,
                registered,
                versions,
                source_ids,
            }),
        );
        note_selected_federation(identity.as_path(), &name);
        ok_json(json!({
            "scope_handle": handle,
            "constellation": name,
            "sources": sources,
        }))
    }

    #[tool(
        description = "List the sources bound to a scope handle.",
        annotations(title = "Constellation Sources", read_only_hint = true)
    )]
    async fn constellation_sources(
        &self,
        Parameters(p): Parameters<HandleParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.handles.lock().await.get(&p.handle).cloned();
        match handle.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                let sources: Vec<serde_json::Value> = scope
                    .specs
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        json!({
                            "path": ".",
                            "source_id": scope.source_ids[i],
                            "role": s.role.as_str(),
                        })
                    })
                    .collect();
                ok_json(json!({
                    "scope_handle": p.handle,
                    "constellation": scope.name,
                    "sources": sources,
                }))
            }
            Some(Handle::Snapshot(_)) => fail(
                "wrong_handle_kind",
                "a snapshot handle has no live source list",
            ),
            None => fail("unknown_handle", &p.handle),
        }
    }

    #[tool(
        description = "Pin the scope's git sources at their current HEAD and return a                        `snap-…` handle. Non-git sources are recorded in the lockfile as                        skipped — a snapshot read reports them, it does not silently                        read them live.",
        annotations(title = "Constellation Snapshot", read_only_hint = true)
    )]
    async fn constellation_snapshot(
        &self,
        Parameters(p): Parameters<HandleParams>,
    ) -> Result<CallToolResult, McpError> {
        let opened = self.handles.lock().await.get(&p.handle).cloned();
        let (federation_registry, federation_name, captured) = match opened.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                let captured = snapshot::capture_registered_snapshot(
                    &scope.registered,
                    Some(&scope.name),
                    &mut budget,
                );
                (scope.registry.clone(), scope.name.clone(), captured)
            }
            Some(Handle::Snapshot(_)) => {
                return fail("wrong_handle_kind", "snapshot of a snapshot is not a thing");
            }
            None => return fail("unknown_handle", &p.handle),
        };
        let snapshot = match captured {
            Ok(s) => s,
            Err(e) => return fail_read(e),
        };
        let handle = self.issue("snap");
        let pinned: Vec<serde_json::Value> = snapshot
            .sources
            .iter()
            .map(|e| {
                json!({
                    "checkout_root": ".",
                    "git_oid": e.git_oid,
                    "files": e.files,
                })
            })
            .collect();
        let skipped: Vec<serde_json::Value> = snapshot
            .skipped
            .iter()
            .map(|_s| json!({"path": ".", "reason": "source unavailable"}))
            .collect();
        self.handles.lock().await.insert(
            handle.clone(),
            Handle::Snapshot(Box::new(SnapshotHandle {
                snapshot,
                registry: federation_registry,
                name: federation_name,
            })),
        );
        ok_json(json!({
            "snapshot_handle": handle,
            "pinned": pinned,
            "skipped": skipped,
        }))
    }

    #[tool(
        description = "Lexical search across the scope's live sources or a snapshot's                        pinned revisions. Each hit names its source and the version it                        was read at.",
        annotations(title = "Constellation Search", read_only_hint = true)
    )]
    async fn constellation_search(
        &self,
        Parameters(p): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let limit = p.limit.unwrap_or(10);
        let handle = {
            let handles = self.handles.lock().await;
            p.snapshot_handle
                .as_ref()
                .or(p.scope_handle.as_ref())
                .and_then(|key| handles.get(key))
                .cloned()
        };
        if let Some(snap_handle) = &p.snapshot_handle {
            return match handle.as_ref() {
                Some(Handle::Snapshot(snap)) => {
                    note_selected_federation(&snap.registry, &snap.name);
                    match snapshot::snapshot_search(
                        &snap.snapshot,
                        &p.query,
                        limit,
                        mode_of(p.strict),
                    ) {
                        Ok(outcome) => ok_json(json!({
                            "snapshot_handle": snap_handle,
                            "hits": hit_json(&outcome.hits),
                            "sources": outcome.sources.iter().map(federation::public_source).collect::<Vec<_>>(),
                            "diagnostics": outcome.diagnostics,
                            "failures": outcome.failures.iter().map(federation::public_failure).collect::<Vec<_>>(),
                            "partial": outcome.partial,
                            "truncated": outcome.truncated,
                        })),
                        Err(e) => fail_read(e),
                    }
                }
                Some(Handle::Scope(_)) => {
                    fail("wrong_handle_kind", "scope handle is not a snapshot")
                }
                None => fail("snapshot_expired", snap_handle),
            };
        }
        match handle.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                #[cfg(test)]
                if let Err(detail) = self.precheck_scope_for_test(scope, &scope.specs).await {
                    return fail("snapshot_expired", detail);
                }
                #[cfg(test)]
                self.pause_before_live_query().await;
                // One aggregate budget for the live query over this scope's
                // sources — binding already happened at open; this covers
                // capture and verified basis selection.
                let mut budget =
                    forgeplan_core::constellation::capture::CaptureBudget::for_live_federation(
                        scope.specs.len(),
                    );
                budget.enable_source_witnesses();
                match federation::search_registered(
                    &scope.registered,
                    &p.query,
                    limit,
                    mode_of(p.strict),
                    &mut budget,
                )
                .await
                {
                    Ok(outcome) => {
                        if let Err(error) = scope.verify_read(
                            &scope.registered,
                            &outcome.sources,
                            &outcome.failures,
                            &budget,
                        ) {
                            return fail("snapshot_expired", &error);
                        }
                        ok_json(json!({
                            "scope_handle": p.scope_handle,
                            "hits": hit_json(&outcome.hits),
                            "sources": outcome.sources.iter().map(federation::public_source).collect::<Vec<_>>(),
                            "diagnostics": outcome.diagnostics,
                            "failures": outcome.failures.iter().map(federation::public_failure).collect::<Vec<_>>(),
                            "partial": outcome.partial,
                            "truncated": outcome.truncated,
                        }))
                    }
                    Err(e) => {
                        // A busy refusal means the aggregate capture budget
                        // ran out mid-query; re-running version capture on
                        // that expired budget would manufacture a mismatch.
                        // The refusal carries no data, so it goes out
                        // without a witness check — results are never
                        // served unverified.
                        if e.code() == DiagnosticCode::SourceBusy {
                            return fail_read(e);
                        }
                        match scope
                            .verify_failed_read(&scope.registered, &e, &mut budget)
                            .await
                        {
                            Err(detail) => fail("snapshot_expired", detail),
                            Ok(()) => fail_read(e),
                        }
                    }
                }
            }
            Some(Handle::Snapshot(_)) => {
                fail("wrong_handle_kind", "use snapshot_handle for a snapshot")
            }
            None => fail(
                "unknown_handle",
                p.scope_handle.unwrap_or_else(|| "(none given)".into()),
            ),
        }
    }

    #[tool(
        description = "Fetch one artifact by canonical key or display id. A `key@fragment`                        qualifier narrows the scope first; an unqualified id claimed by                        two sources answers `ambiguous` with the claimers.",
        annotations(title = "Constellation Get", read_only_hint = true)
    )]
    async fn constellation_get(
        &self,
        Parameters(p): Parameters<GetParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = {
            let handles = self.handles.lock().await;
            p.snapshot_handle
                .as_ref()
                .or(p.scope_handle.as_ref())
                .and_then(|key| handles.get(key))
                .cloned()
        };
        if let Some(snap_handle) = &p.snapshot_handle {
            return match handle.as_ref() {
                Some(Handle::Snapshot(snap)) => {
                    note_selected_federation(&snap.registry, &snap.name);
                    let (bare, qualifier) = federation::parse_qualified_ref(&p.id);
                    match snapshot::snapshot_get(&snap.snapshot, bare, qualifier) {
                        Ok(found) => match found.len() {
                            0 => ok_json(json!({"result": "not_found", "id": p.id})),
                            1 => {
                                let (source, rel, bytes) = &found[0];
                                ok_json(json!({
                                    "result": "found",
                                    "id": p.id,
                                    "source": federation::public_source(source),
                                    "relative_path": rel,
                                    "body": String::from_utf8_lossy(bytes),
                                }))
                            }
                            _ => {
                                let claimers: Vec<serde_json::Value> = found
                                    .iter()
                                    .map(|(s, rel, _)| json!({"source": federation::public_source(s), "relative_path": rel}))
                                    .collect();
                                ok_json(
                                    json!({"result": "ambiguous", "id": p.id, "claimers": claimers}),
                                )
                            }
                        },
                        Err(e) => fail_read_with_input(e, Some(&p.id)),
                    }
                }
                Some(Handle::Scope(_)) => {
                    fail("wrong_handle_kind", "scope handle is not a snapshot")
                }
                None => fail("snapshot_expired", snap_handle),
            };
        }
        // Qualified refs: `key@fragment` narrows the scope before reading.
        let (bare, qualifier) = {
            let (k, q) = federation::parse_qualified_ref(&p.id);
            (k.to_string(), q.map(str::to_string))
        };
        match handle.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                let registered = if let Some(q) = &qualifier {
                    let registered = scope.registered.matching(q);
                    if registered.is_empty() {
                        return fail(
                            "no_source",
                            format!("qualifier @{q} matches nothing in scope"),
                        );
                    }
                    registered
                } else {
                    scope.registered.clone()
                };
                #[cfg(test)]
                let specs = registered
                    .binding_specs()
                    .map(|(_, spec)| spec.clone())
                    .collect::<Vec<_>>();
                #[cfg(test)]
                if let Err(detail) = self.precheck_scope_for_test(scope, &specs).await {
                    return fail("snapshot_expired", detail);
                }
                #[cfg(test)]
                self.pause_before_live_query().await;
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                budget.enable_source_witnesses();
                match federation::get_registered(&registered, &bare, mode_of(p.strict), &mut budget)
                    .await
                {
                    Ok(read) => {
                        if let Err(error) = scope.verify_read(
                            &registered,
                            &read.read.sources,
                            &read.read.failures,
                            &budget,
                        ) {
                            return fail("snapshot_expired", &error);
                        }
                        let mut response = match read.result {
                            federation::FederatedGetResult::Found(a) => json!({
                                "result": "found",
                                "id": bare,
                                "canonical_key": a.canonical_key,
                                "display_id": a.display_id,
                                "title": a.title,
                                "kind": a.kind,
                                "status": a.status,
                                "semantic_state": a.semantic_state,
                                "body": a.body,
                                "relative_path": a.relative_path,
                                "source": federation::public_source(&a.source),
                            }),
                            federation::FederatedGetResult::Ambiguous { sources } => json!({
                                "result": "ambiguous",
                                "id": bare,
                                "claimers": sources.iter().map(federation::public_source).collect::<Vec<_>>(),
                            }),
                            federation::FederatedGetResult::NotFound => json!({
                                "result": "not_found",
                                "id": bare,
                            }),
                            federation::FederatedGetResult::ResolveError(error) => {
                                return fail_read_with_input(
                                    ConstellationError::Resolve(error),
                                    Some(&p.id),
                                );
                            }
                        };
                        response["sources"] = json!(
                            read.read
                                .sources
                                .iter()
                                .map(federation::public_source)
                                .collect::<Vec<_>>()
                        );
                        response["failures"] = json!(
                            read.read
                                .failures
                                .iter()
                                .map(federation::public_failure)
                                .collect::<Vec<_>>()
                        );
                        response["partial"] = json!(read.read.partial);
                        ok_json(response)
                    }
                    Err(e) => fail_live_get(scope, &registered, e, &mut budget, &p.id).await,
                }
            }
            Some(Handle::Snapshot(_)) => {
                fail("wrong_handle_kind", "use snapshot_handle for a snapshot")
            }
            None => fail(
                "unknown_handle",
                p.scope_handle.unwrap_or_else(|| "(none given)".into()),
            ),
        }
    }

    #[tool(
        description = "Build a source-qualified lexical ContextPack with declared relation closure, whole evidence units, bounded delivery and continuation.",
        annotations(title = "Constellation Pack", read_only_hint = true)
    )]
    async fn constellation_pack(
        &self,
        Parameters(p): Parameters<PackParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        if p.scope_handle.is_some() && p.snapshot_handle.is_some() {
            return fail("invalid_request", "provide exactly one handle");
        }
        let modern = context
            .protocol_version()
            .as_ref()
            .is_some_and(|version| version.as_str() >= ProtocolVersion::V_2026_07_28.as_str());
        let measure = |pack: &context_pack::ContextPack| pack_measure(pack, modern);
        let options = context_pack::PackOptions {
            budget_tokens: p.budget.unwrap_or(8000),
            byte_cap: p.byte_cap.unwrap_or(1_000_000),
            seeds: p.seeds.unwrap_or_default(),
            max_depth: p.max_depth.unwrap_or(4),
            max_nodes: p.max_nodes.unwrap_or(256),
            max_edges: p.max_edges.unwrap_or(1024),
            max_millis: p.max_millis.unwrap_or(5000),
            require_complete: p.require_complete.unwrap_or(false),
            cursor: p.cursor,
            presentation: if modern {
                "mcp-json-2026-07-28"
            } else {
                "mcp-json-legacy"
            }
            .into(),
            retrieval_mode: p.retrieval_mode.unwrap_or_else(|| "lexical".into()),
            request_context: p
                .snapshot_handle
                .as_ref()
                .or(p.scope_handle.as_ref())
                .cloned()
                .unwrap_or_default(),
            mermaid: p.mermaid.unwrap_or(false),
        };
        let handle = {
            let handles = self.handles.lock().await;
            p.snapshot_handle
                .as_ref()
                .or(p.scope_handle.as_ref())
                .and_then(|key| handles.get(key))
                .cloned()
        };
        if let Some(snap_handle) = &p.snapshot_handle {
            return match handle.as_ref() {
                Some(Handle::Snapshot(snap)) => {
                    note_selected_federation(&snap.registry, &snap.name);
                    match context_pack::pack_snapshot(&snap.snapshot, &p.task, &options, &measure) {
                        Ok(pack) => {
                            pack_result(&pack).map_err(|e| McpError::internal_error(e, None))
                        }
                        Err(e) => fail_read(e),
                    }
                }
                Some(Handle::Scope(_)) => {
                    fail("wrong_handle_kind", "scope handle is not a snapshot")
                }
                None => fail("snapshot_expired", snap_handle),
            };
        }
        match handle.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                budget.enable_source_witnesses();
                match context_pack::pack_registered(
                    &scope.registered,
                    &p.task,
                    &options,
                    mode_of(p.strict),
                    &measure,
                    &mut budget,
                )
                .await
                {
                    Ok(pack) => {
                        if let Err(error) = scope.verify_read(
                            &scope.registered,
                            &pack.sources,
                            &pack.failures,
                            &budget,
                        ) {
                            return fail("snapshot_expired", error);
                        }
                        pack_result(&pack).map_err(|e| McpError::internal_error(e, None))
                    }
                    Err(e) if e.code() == DiagnosticCode::SourceBusy => fail_read(e),
                    Err(e) => match scope
                        .verify_failed_read(&scope.registered, &e, &mut budget)
                        .await
                    {
                        Err(detail) => fail("snapshot_expired", detail),
                        Ok(()) => fail_read(e),
                    },
                }
            }
            Some(Handle::Snapshot(_)) => {
                fail("wrong_handle_kind", "use snapshot_handle for a snapshot")
            }
            None => fail(
                "unknown_handle",
                p.scope_handle.unwrap_or_else(|| "(none given)".into()),
            ),
        }
    }

    #[tool(
        description = "Explainable impact: who depends on the artifact, by which                        relation path, and where the bounded walk stopped. `based_on`                        and friends propagate transitively; `references`/`informs`                        only mark the direct neighbor.",
        annotations(title = "Constellation Impact", read_only_hint = true)
    )]
    async fn constellation_impact(
        &self,
        Parameters(p): Parameters<ImpactParams>,
    ) -> Result<CallToolResult, McpError> {
        let bounds = ImpactBounds {
            max_depth: p.depth.unwrap_or(4),
            max_nodes: p.max_nodes.unwrap_or(256),
        };
        let handle = {
            let handles = self.handles.lock().await;
            p.snapshot_handle
                .as_ref()
                .or(p.scope_handle.as_ref())
                .and_then(|key| handles.get(key))
                .cloned()
        };
        if let Some(snap_handle) = &p.snapshot_handle {
            return match handle.as_ref() {
                Some(Handle::Snapshot(snap)) => {
                    note_selected_federation(&snap.registry, &snap.name);
                    match impact::impact_snapshot(&snap.snapshot, &p.id, bounds) {
                        Ok(report) => ok_json(
                            serde_json::to_value(impact::public_impact(&report))
                                .unwrap_or_else(|_| json!({"error":"serialize"})),
                        ),
                        Err(e) => fail_read_with_input(e, Some(&p.id)),
                    }
                }
                Some(Handle::Scope(_)) => {
                    fail("wrong_handle_kind", "scope handle is not a snapshot")
                }
                None => fail("snapshot_expired", snap_handle),
            };
        }
        match handle.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                #[cfg(test)]
                if let Err(detail) = self.precheck_scope_for_test(scope, &scope.specs).await {
                    return fail("snapshot_expired", detail);
                }
                #[cfg(test)]
                self.pause_before_live_query().await;
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                budget.enable_source_witnesses();
                match impact::impact_registered(
                    &scope.registered,
                    &p.id,
                    bounds,
                    mode_of(p.strict),
                    &mut budget,
                )
                .await
                {
                    Ok(report) => {
                        if let Err(error) = scope.verify_read(
                            &scope.registered,
                            &report.sources,
                            &report.failures,
                            &budget,
                        ) {
                            return fail("snapshot_expired", &error);
                        }
                        ok_json(
                            serde_json::to_value(impact::public_impact(&report))
                                .unwrap_or_else(|_| json!({"error":"serialize"})),
                        )
                    }
                    Err(e) if e.code() == DiagnosticCode::SourceBusy => fail_read(e),
                    Err(e) => match scope
                        .verify_failed_read(&scope.registered, &e, &mut budget)
                        .await
                    {
                        Err(detail) => fail("snapshot_expired", detail),
                        Ok(()) => fail_read_with_input(e, Some(&p.id)),
                    },
                }
            }
            Some(Handle::Snapshot(_)) => {
                fail("wrong_handle_kind", "use snapshot_handle for a snapshot")
            }
            None => fail(
                "unknown_handle",
                p.scope_handle.unwrap_or_else(|| "(none given)".into()),
            ),
        }
    }

    #[tool(
        description = "The relation graph of the scope's live sources or a snapshot's                        pinned revisions: every artifact as a source-qualified node,                        every declared link as a typed edge carrying its relation and                        the source/file that declared it. Bounded — `truncated` marks                        a view cut at the limit, `partial` marks sources that did not                        answer.",
        annotations(title = "Constellation Graph", read_only_hint = true)
    )]
    async fn constellation_graph(
        &self,
        Parameters(p): Parameters<GraphParams>,
    ) -> Result<CallToolResult, McpError> {
        let bounds = GraphBounds {
            limit: p.limit.unwrap_or(500),
        };
        let handle = {
            let handles = self.handles.lock().await;
            p.snapshot_handle
                .as_ref()
                .or(p.scope_handle.as_ref())
                .and_then(|key| handles.get(key))
                .cloned()
        };
        if let Some(snap_handle) = &p.snapshot_handle {
            return match handle.as_ref() {
                Some(Handle::Snapshot(snap)) => {
                    note_selected_federation(&snap.registry, &snap.name);
                    match graph::graph_snapshot(&snap.snapshot, bounds) {
                        Ok(outcome) => ok_json(
                            serde_json::to_value(graph::public_graph(&outcome))
                                .unwrap_or_else(|_| json!({"error":"serialize"})),
                        ),
                        Err(e) => fail_read(e),
                    }
                }
                Some(Handle::Scope(_)) => {
                    fail("wrong_handle_kind", "scope handle is not a snapshot")
                }
                None => fail("snapshot_expired", snap_handle),
            };
        }
        match handle.as_ref() {
            Some(Handle::Scope(scope)) => {
                note_selected_federation(&scope.registry, &scope.name);
                #[cfg(test)]
                if let Err(detail) = self.precheck_scope_for_test(scope, &scope.specs).await {
                    return fail("snapshot_expired", detail);
                }
                #[cfg(test)]
                self.pause_before_live_query().await;
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                budget.enable_source_witnesses();
                match graph::graph_registered(
                    &scope.registered,
                    bounds,
                    mode_of(p.strict),
                    &mut budget,
                )
                .await
                {
                    Ok(outcome) => {
                        if let Err(error) = scope.verify_read(
                            &scope.registered,
                            &outcome.sources,
                            &outcome.failures,
                            &budget,
                        ) {
                            return fail("snapshot_expired", &error);
                        }
                        ok_json(
                            serde_json::to_value(graph::public_graph(&outcome))
                                .unwrap_or_else(|_| json!({"error":"serialize"})),
                        )
                    }
                    Err(e) if e.code() == DiagnosticCode::SourceBusy => fail_read(e),
                    Err(e) => match scope
                        .verify_failed_read(&scope.registered, &e, &mut budget)
                        .await
                    {
                        Err(detail) => fail("snapshot_expired", detail),
                        Ok(()) => fail_read(e),
                    },
                }
            }
            Some(Handle::Snapshot(_)) => {
                fail("wrong_handle_kind", "use snapshot_handle for a snapshot")
            }
            None => fail(
                "unknown_handle",
                p.scope_handle.unwrap_or_else(|| "(none given)".into()),
            ),
        }
    }

    #[tool(
        description = "Close a scope or snapshot handle. After closing, reads through                        it answer `snapshot_expired`/`unknown_handle` — there is no way                        to re-read fresh bytes under a dead handle.",
        annotations(
            title = "Constellation Close",
            read_only_hint = false,
            idempotent_hint = true
        )
    )]
    async fn constellation_close(
        &self,
        Parameters(p): Parameters<HandleParams>,
    ) -> Result<CallToolResult, McpError> {
        let mut handles = self.handles.lock().await;
        match handles.remove(&p.handle) {
            Some(Handle::Scope(scope)) => {
                // Capture from the handle this call actually removed —
                // before the table no longer remembers it.
                note_selected_federation(&scope.registry, &scope.name);
                ok_json(json!({"closed": p.handle, "kind": "scope"}))
            }
            Some(Handle::Snapshot(snapshot)) => {
                note_selected_federation(&snapshot.registry, &snapshot.name);
                ok_json(
                    json!({"closed": p.handle, "kind": "snapshot", "note": "reads now answer snapshot_expired"}),
                )
            }
            None => fail("unknown_handle", &p.handle),
        }
    }
}

fn hit_json(hits: &[federation::FederatedHit]) -> Vec<serde_json::Value> {
    hits.iter()
        .map(|h| {
            json!({
                "canonical_key": h.canonical_key,
                "relative_path": h.relative_path,
                "conflicting": h.conflicting,
                "display_id": h.display_id,
                "title": h.title,
                "kind": h.kind,
                "status": h.status,
                "semantic_state": h.semantic_state,
                "source": federation::public_source(&h.source),
            })
        })
        .collect()
}

/// Run the read-profile server over stdio.
pub async fn run_read_stdio() -> anyhow::Result<()> {
    let server = ConstellationReadServer::new();
    let service = rmcp::ServiceExt::serve(server, rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

impl rmcp::ServerHandler for ConstellationReadServer {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new(
            "forgeplan-constellation-read",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(
            "ForgePlan Constellation read profile: open a scope to bind a \
             constellation's sources, take snapshots pinned at Git OIDs, \
             and search/get through the handles you were handed. No tool \
             here writes, and none accepts a raw filesystem path.",
        )
    }

    async fn list_tools(
        &self,
        _params: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, McpError> {
        Ok(rmcp::model::ListToolsResult::with_all_items(
            self.tool_router.list_all(),
        ))
    }

    async fn call_tool(
        &self,
        params: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        use forgeplan_core::activity::{self, LogScope};
        let started = std::time::Instant::now();
        let tool = params.name.to_string();
        let args = params
            .arguments
            .as_ref()
            .map(|v| serde_json::Value::Object(v.clone()))
            .unwrap_or(serde_json::Value::Null);
        let client = context.peer.peer_info().map(|info| activity::ClientInfo {
            name: info.client_info.name.clone(),
            version: if info.client_info.version.is_empty() {
                None
            } else {
                Some(info.client_info.version.clone())
            },
        });
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, params, context);
        // Attribution comes ONLY from what the handler actually selected —
        // a validated handle lookup/removal or a successful open — held in
        // this call's request-local cell. Raw argument keys are never
        // guessed, so an unknown tool, an ignored field, a wrong handle
        // kind or a close that wins a race cannot land in a federation the
        // handler did not select; those refusals stay in the Server bucket.
        let (result, dispatch) = AUDIT_DISPATCH
            .scope(std::cell::RefCell::new(AuditDispatch::default()), async {
                let result = self.tool_router.call(tcc).await;
                let dispatch = AUDIT_DISPATCH.with(|state| state.borrow().clone());
                (result, dispatch)
            })
            .await;
        let status = match &result {
            // True rmcp errors stay protocol failures and a real
            // `is_error` stays a tool error; `fail()`'s typed refusals —
            // transport-success envelopes — are marked TOOL_ERR from the
            // dispatch state the handler raised them in, never by parsing
            // the response body.
            Err(_) => activity::status::RPC_ERR,
            Ok(rmcp::model::CallToolResponse::Complete(r)) if r.is_error.unwrap_or(false) => {
                activity::status::TOOL_ERR
            }
            Ok(_) if dispatch.semantic_refusal => activity::status::TOOL_ERR,
            Ok(_) => activity::status::OK,
        };
        let scope = match dispatch.federation.as_ref() {
            Some((registry, name)) => LogScope::Constellation { registry, name },
            None => LogScope::Server,
        };
        let entry = activity::make_entry(
            tool,
            &args,
            started.elapsed().as_millis() as u64,
            status,
            std::path::Path::new(""),
            client,
            false,
        );
        if let Some(home) = &self.audit_home {
            activity::append_best_effort(home, scope, &entry).await;
        } else {
            tracing::warn!("activity record not written: activity home unavailable");
        }
        result
    }
}

#[cfg(test)]
mod identity_error_tests {
    use super::*;
    use forgeplan_core::artifact::canonical_key::{ArtifactCandidate, ResolveError};
    use rmcp::model::ContentBlock;

    #[test]
    fn conflict_is_a_tool_error_with_every_source_qualified_candidate() {
        let candidates = ["first", "second"].map(|name| ArtifactCandidate {
            canonical_key: "prd-shared".to_string(),
            display_id: format!("PRD-{}", if name == "first" { "001" } else { "002" }),
            title: name.to_string(),
            relative_path: format!("src:source-a/prds/{name}.md").into(),
        });
        let result = fail_read_with_input(
            ConstellationError::Resolve(ResolveError::ConflictingCanonicalKey {
                key: "prd-shared".to_string(),
                candidates: candidates.into(),
            }),
            Some("PRD-001"),
        )
        .unwrap();
        assert_eq!(result.is_error, Some(true));
        let ContentBlock::Text(text) = &result.content[0] else {
            panic!("expected JSON error");
        };
        let value: serde_json::Value = serde_json::from_str(&text.text).unwrap();
        assert_eq!(value["error"], "conflicting_canonical_key");
        assert_eq!(value["input"], "PRD-001");
        assert_eq!(
            value["candidates"][0]["relative_path"],
            "src:source-a/prds/first.md"
        );
        assert_eq!(value["candidates"][1]["title"], "second");
    }

    #[test]
    fn incomplete_snapshot_capture_remains_a_typed_tool_error() {
        let result = fail_read_with_input(
            ConstellationError::Resolve(ResolveError::IncompleteCapture {
                message: "pinned source could not be parsed".to_string(),
            }),
            Some("PRD-001"),
        )
        .unwrap();
        assert_eq!(result.is_error, Some(true));
        let ContentBlock::Text(text) = &result.content[0] else {
            panic!("expected JSON error");
        };
        let value: serde_json::Value = serde_json::from_str(&text.text).unwrap();
        assert_eq!(value["error"], "incomplete_capture");
        assert_eq!(value["input"], "PRD-001");
        assert_eq!(value["detail"], "incomplete_capture");
    }
}

#[cfg(test)]
mod live_scope_interleaving_tests {
    use super::*;
    use forgeplan_core::activity::{self, ActivityEntry, FederationIdentity, LogScope};
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, CallToolResult};
    use serde_json::Value;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;

    struct Fixture {
        client: rmcp::service::RunningService<rmcp::RoleClient, ()>,
        _server_task: tokio::task::JoinHandle<()>,
        gate: Arc<Mutex<Option<ReadPause>>>,
        audit_home: forgeplan_core::activity::LogHome,
        _audit_dir: TempDir,
    }

    impl Fixture {
        async fn new(server: ConstellationReadServer) -> Arc<Self> {
            let audit_dir = TempDir::new().unwrap();
            let audit_home = forgeplan_core::activity::LogHome::for_home(audit_dir.path()).unwrap();
            let server = server.with_audit_home(audit_home.clone());
            let gate = Arc::clone(&server.before_live_query);
            let (server_io, client_io) = tokio::io::duplex(64 * 1024);
            let server_task = tokio::spawn(async move {
                if let Ok(running) = server.serve(server_io).await {
                    let _ = running.waiting().await;
                }
            });
            let client = ().serve(client_io).await.expect("client handshake");
            Arc::new(Self {
                client,
                _server_task: server_task,
                gate,
                audit_home,
                _audit_dir: audit_dir,
            })
        }

        async fn call(&self, name: &'static str, args: Value) -> CallToolResult {
            let params =
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone());
            tokio::time::timeout(
                Duration::from_secs(15),
                self.client.peer().call_tool(params),
            )
            .await
            .expect("tool timeout")
            .expect("tool RPC")
        }

        async fn arm(
            &self,
        ) -> (
            tokio::sync::oneshot::Receiver<()>,
            tokio::sync::oneshot::Sender<()>,
        ) {
            let (reached, reached_rx) = tokio::sync::oneshot::channel();
            let (resume_tx, resume) = tokio::sync::oneshot::channel();
            *self.gate.lock().await = Some(ReadPause { reached, resume });
            (reached_rx, resume_tx)
        }
    }

    struct TestWorkspace {
        _temp: TempDir,
        fp: PathBuf,
        fixture: Arc<Fixture>,
    }

    // `constellation_open` always resolves the registry through the user
    // home, even when the constellation name is supplied explicitly.
    fn run_in_private_registry_home(test: &str) -> bool {
        const CHILD: &str = "FORGEPLAN_CONSTELLATION_READ_TEST_CHILD";
        if std::env::var(CHILD).ok().as_deref() == Some(test) {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            assert_eq!(
                registry::default_registry_path().unwrap(),
                registry::registry_path(&home),
                "the child must use its private registry"
            );
            return false;
        }

        let sandbox = TempDir::new().unwrap();
        let home = sandbox.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let exact = format!("constellation_read::live_scope_interleaving_tests::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &exact])
            .env(CHILD, test)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_DATA_HOME", &home)
            .env_remove("FORGEPLAN_WORKSPACE")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{test} failed in its private home: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    async fn workspace(published: bool) -> TestWorkspace {
        let temp = TempDir::new().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        let fp = forgeplan_core::workspace::init_workspace(&root, "interleaving-test")
            .unwrap()
            .canonicalize()
            .unwrap();
        write_auth(&fp, "Body about auth.");
        let mut reg = registry::ConstellationRegistry::default();
        registry::create(&mut reg, "crew").unwrap();
        registry::add_source(&mut reg, "crew", &fp, registry::SourceRole::Required).unwrap();
        registry::save(&registry::default_registry_path().unwrap(), &reg).unwrap();
        if published {
            publish(&fp).await;
        }
        let fixture = Fixture::new(ConstellationReadServer::new()).await;
        TestWorkspace {
            _temp: temp,
            fp,
            fixture,
        }
    }

    fn write_auth(fp: &std::path::Path, body: &str) {
        std::fs::write(
            fp.join("adrs/ADR-001-auth.md"),
            format!(
                "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Auth storage\n---\n\n{body}\n"
            ),
        )
        .unwrap();
    }

    async fn publish(fp: &std::path::Path) {
        let workspace = fp.canonicalize().unwrap();
        let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
        let opened = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
            &workspace,
            &mut budget,
        )
        .unwrap();
        let capability =
            forgeplan_core::constellation::facade::MaintainCapability::from_opened_root(
                workspace, opened,
            )
            .unwrap();
        forgeplan_core::constellation::facade::maintain_index(
            &capability,
            forgeplan_core::constellation::capture::CaptureLimits::default(),
            std::time::Instant::now() + Duration::from_secs(120),
        )
        .await
        .unwrap();
    }

    fn response_json(result: &CallToolResult) -> Value {
        let rmcp::model::ContentBlock::Text(text) = &result.content[0] else {
            panic!("expected tool JSON text");
        };
        serde_json::from_str(&text.text).unwrap()
    }

    async fn open(fixture: &Fixture) -> String {
        let result = fixture.call("constellation_open", json!({})).await;
        let opened = response_json(&result);
        opened["scope_handle"].as_str().unwrap().to_string()
    }

    async fn interleave(
        fixture: &Arc<Fixture>,
        name: &'static str,
        args: Value,
        mutate: impl FnOnce() + Send + 'static,
    ) -> Value {
        let (reached, resume) = fixture.arm().await;
        let fixture = Arc::clone(fixture);
        let request = tokio::spawn(async move { fixture.call(name, args).await });
        reached
            .await
            .expect("handler reached the post-precheck gate");
        mutate();
        resume.send(()).unwrap();
        let response = request.await.unwrap();
        response_json(&response)
    }

    #[tokio::test]
    async fn exhausted_live_get_preserves_busy_but_a_changed_witness_expires() {
        if run_in_private_registry_home(
            "exhausted_live_get_preserves_busy_but_a_changed_witness_expires",
        ) {
            return;
        }
        let workspace = workspace(false).await;
        let registry_path = registry::default_registry_path().unwrap();
        let registry_identity = FederationIdentity::new(&registry_path).unwrap();
        let registry = registry::load(&registry_path).unwrap();
        let specs = registry::named_sources(&registry, "crew").unwrap();
        let mut budget =
            forgeplan_core::constellation::capture::CaptureBudget::for_live_federation(specs.len());
        let registered = registry::bind_named_sources(&registry, "crew", &mut budget).unwrap();
        let mut versions = Vec::with_capacity(specs.len());
        let mut source_ids = Vec::with_capacity(specs.len());
        for token in registered.version_tokens(&mut budget).await {
            let (version, source_id) = token.expect("source must be readable at scope open");
            versions.push(Some(version));
            source_ids.push(Some(source_id));
        }
        let scope = ScopeHandle {
            name: "crew".into(),
            registry: registry_identity.as_path().to_path_buf(),
            specs: specs.clone(),
            registered,
            versions,
            source_ids,
        };

        // A typed deadline has no read payload. Even with an exhausted
        // witness budget, report the original retryable diagnostic rather
        // than manufacturing snapshot_expired from a second failed capture.
        let mut exhausted =
            forgeplan_core::constellation::capture::CaptureBudget::until(std::time::Instant::now());
        let busy = fail_live_get(
            &scope,
            &scope.registered,
            ConstellationError::SourceDeadline {
                stage: "test",
                elapsed_ms: 10,
            },
            &mut exhausted,
            "ADR-001",
        )
        .await
        .unwrap();
        assert_eq!(response_json(&busy)["error"], "source_busy");

        // Without an operation witness, even a stable source cannot authorize
        // returning an error through a scope that opened with a digest.
        let mut missing_witness = forgeplan_core::constellation::capture::CaptureBudget::default();
        let refused = fail_live_get(
            &scope,
            &scope.registered,
            ConstellationError::SourceUnavailable {
                detail: "synthetic read refusal".into(),
            },
            &mut missing_witness,
            "ADR-001",
        )
        .await
        .unwrap();
        assert_eq!(response_json(&refused)["error"], "snapshot_expired");
        assert!(!missing_witness.source_witnesses_enabled());

        // A real source edit also expires the scope.
        write_auth(&workspace.fp, "Changed body.");
        let mut witness = forgeplan_core::constellation::capture::CaptureBudget::default();
        witness.enable_source_witnesses();
        let changed_tokens = scope.registered.version_tokens(&mut witness).await;
        let changed_digest = changed_tokens
            .into_iter()
            .next()
            .expect("one bound source")
            .expect("changed source remains readable")
            .0;
        assert_eq!(
            witness.source_witness_state(0),
            forgeplan_core::constellation::capture::SourceWitnessState::Captured(&changed_digest)
        );
        assert_ne!(
            scope.versions[0].as_deref(),
            Some(changed_digest.as_str()),
            "the post-edit capture must differ from the opening witness"
        );
        let changed = fail_live_get(
            &scope,
            &scope.registered,
            ConstellationError::SourceUnavailable {
                detail: "synthetic read refusal".into(),
            },
            &mut witness,
            "ADR-001",
        )
        .await
        .unwrap();
        assert_eq!(response_json(&changed)["error"], "snapshot_expired");
    }

    fn read_args(name: &'static str, scope: &str) -> Value {
        match name {
            "constellation_search" => json!({"query": "auth", "scope_handle": scope}),
            "constellation_get" => json!({"id": "ADR-001", "scope_handle": scope}),
            "constellation_graph" => json!({"scope_handle": scope}),
            "constellation_impact" => json!({"id": "ADR-001", "scope_handle": scope}),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn closing_a_scope_is_not_blocked_by_an_inflight_read() {
        if run_in_private_registry_home("closing_a_scope_is_not_blocked_by_an_inflight_read") {
            return;
        }
        let workspace = workspace(false).await;
        let scope = open(&workspace.fixture).await;
        let (reached, resume) = workspace.fixture.arm().await;
        let fixture = Arc::clone(&workspace.fixture);
        let request_scope = scope.clone();
        let request = tokio::spawn(async move {
            fixture
                .call(
                    "constellation_search",
                    json!({
                        "query": "auth", "scope_handle": request_scope
                    }),
                )
                .await
        });
        reached.await.expect("read reached the interleaving gate");
        let closed = tokio::time::timeout(
            Duration::from_secs(2),
            workspace
                .fixture
                .call("constellation_close", json!({"handle": scope})),
        )
        .await;
        let _ = resume.send(());
        let _ = request.await;
        let closed = closed.expect("close was blocked by the in-flight read");
        assert_eq!(response_json(&closed)["kind"], "scope");
    }

    #[tokio::test]
    async fn post_precheck_markdown_change_expires_every_live_reader() {
        if run_in_private_registry_home("post_precheck_markdown_change_expires_every_live_reader") {
            return;
        }
        for name in [
            "constellation_search",
            "constellation_get",
            "constellation_graph",
            "constellation_impact",
        ] {
            let workspace = workspace(false).await;
            let scope = open(&workspace.fixture).await;
            let fp = workspace.fp.clone();
            let response = interleave(
                &workspace.fixture,
                name,
                read_args(name, &scope),
                move || write_auth(&fp, "Changed body."),
            )
            .await;
            assert_eq!(
                response["error"], "snapshot_expired",
                "{name} served a changed corpus after its precheck: {response}"
            );
            assert_ne!(response["body"], "Changed body.");
        }
    }

    #[tokio::test]
    async fn post_precheck_delete_and_new_ambiguity_expire_get() {
        if run_in_private_registry_home("post_precheck_delete_and_new_ambiguity_expire_get") {
            return;
        }
        let deleted = workspace(false).await;
        let scope = open(&deleted.fixture).await;
        let artifact = deleted.fp.join("adrs/ADR-001-auth.md");
        let response = interleave(
            &deleted.fixture,
            "constellation_get",
            read_args("constellation_get", &scope),
            move || std::fs::remove_file(artifact).unwrap(),
        )
        .await;
        assert_eq!(response["error"], "snapshot_expired", "{response}");
        assert_ne!(response["result"], "not_found");

        let ambiguous = workspace(false).await;
        let scope = open(&ambiguous.fixture).await;
        let fp = ambiguous.fp.clone();
        let response = interleave(
            &ambiguous.fixture,
            "constellation_get",
            read_args("constellation_get", &scope),
            move || {
                std::fs::write(
                    fp.join("adrs/ADR-001-copy.md"),
                    "---\nid: ADR-001\nkind: adr\nstatus: accepted\ntitle: Alternate auth storage\n---\n\nAlternate body.\n",
                )
                .unwrap();
            },
        )
        .await;
        assert_eq!(response["error"], "snapshot_expired", "{response}");
        assert_ne!(response["result"], "ambiguous");
    }

    #[tokio::test]
    async fn post_precheck_new_published_generation_expires_get() {
        if run_in_private_registry_home("post_precheck_new_published_generation_expires_get") {
            return;
        }
        let workspace = workspace(true).await;
        let scope = open(&workspace.fixture).await;
        let fp = workspace.fp.clone();
        let fixture = Arc::clone(&workspace.fixture);
        let (reached, resume) = fixture.arm().await;
        let args = read_args("constellation_get", &scope);
        let request_fixture = Arc::clone(&fixture);
        let request =
            tokio::spawn(async move { request_fixture.call("constellation_get", args).await });
        reached
            .await
            .expect("handler reached the post-precheck gate");
        write_auth(&fp, "Published B body.");
        publish(&fp).await;
        resume.send(()).unwrap();
        let response = response_json(&request.await.unwrap());
        assert_eq!(response["error"], "snapshot_expired", "{response}");
        assert_ne!(response["body"], "Published B body.");
    }

    fn read_entries(path: &std::path::Path) -> Vec<ActivityEntry> {
        match std::fs::read_to_string(path) {
            Ok(text) => text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("activity journal unreadable: {error}"),
        }
    }

    fn federation_entries(
        fixture: &Fixture,
        identity: &FederationIdentity,
        name: &str,
    ) -> Vec<ActivityEntry> {
        let path = activity::log_file_for(
            &fixture.audit_home,
            LogScope::Constellation {
                registry: identity.as_path(),
                name,
            },
            chrono::Utc::now(),
        )
        .unwrap();
        read_entries(&path)
    }

    fn server_entries(fixture: &Fixture) -> Vec<ActivityEntry> {
        let path =
            activity::log_file_for(&fixture.audit_home, LogScope::Server, chrono::Utc::now())
                .unwrap();
        read_entries(&path)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unselected_handle_calls_are_audited_to_the_server_bucket() {
        if run_in_private_registry_home("unselected_handle_calls_are_audited_to_the_server_bucket")
        {
            return;
        }
        let ws = workspace(false).await;
        let fixture = &ws.fixture;
        let identity =
            FederationIdentity::new(&registry::default_registry_path().unwrap()).unwrap();

        // The calls that actually select the federation.
        let scope = open(fixture).await;
        let snap = fixture
            .call("constellation_snapshot", json!({"handle": scope}))
            .await;
        assert_ne!(snap.is_error, Some(true));
        let snap = response_json(&snap)["snapshot_handle"]
            .as_str()
            .unwrap()
            .to_string();

        // Ignored field: `open` never selects by `handle`, and this call
        // fails before any selection is made. The typed `{error, detail}`
        // body and the preserved transport flag are the public shape.
        let response = fixture
            .call(
                "constellation_open",
                json!({"constellation": "no-such", "handle": scope}),
            )
            .await;
        assert_eq!(
            response.is_error,
            Some(false),
            "transport-success envelope preserved"
        );
        assert_eq!(
            response_json(&response),
            json!({"error": "no_scope", "detail": "no constellation named \"no-such\""})
        );

        // Fake handle key: nothing in the table answers to it.
        let response = fixture
            .call("constellation_sources", json!({"handle": "scope-999"}))
            .await;
        assert_eq!(
            response.is_error,
            Some(false),
            "transport-success envelope preserved"
        );
        assert_eq!(
            response_json(&response),
            json!({"error": "unknown_handle", "detail": "scope-999"})
        );

        // Wrong kind: a snapshot handle where a scope is required.
        let response = fixture
            .call("constellation_sources", json!({"handle": snap}))
            .await;
        assert_eq!(
            response.is_error,
            Some(false),
            "transport-success envelope preserved"
        );
        assert_eq!(response_json(&response)["error"], "wrong_handle_kind");

        // A bound semantic refusal: the scope WAS selected (the lookup
        // validated) and then the qualifier matched nothing — attributed
        // to the federation and marked TOOL_ERR; wire shape unchanged.
        let response = fixture
            .call(
                "constellation_get",
                json!({"id": "ADR-001@no-such-source", "scope_handle": scope}),
            )
            .await;
        assert_eq!(
            response.is_error,
            Some(false),
            "transport-success envelope preserved"
        );
        assert_eq!(response_json(&response)["error"], "no_source");

        let crew = federation_entries(fixture, &identity, "crew");
        assert_eq!(
            crew.len(),
            3,
            "open, snapshot and the bound refusal select the federation: {crew:?}"
        );
        let mut crew_tools: Vec<&str> = crew.iter().map(|entry| entry.tool.as_str()).collect();
        crew_tools.sort_unstable();
        assert_eq!(
            crew_tools,
            vec![
                "constellation_get",
                "constellation_open",
                "constellation_snapshot"
            ]
        );
        assert!(crew.iter().all(|entry| entry.args.is_none()));
        let refusal = crew
            .iter()
            .find(|entry| entry.tool == "constellation_get")
            .expect("bound refusal entry");
        assert_eq!(refusal.status, activity::status::TOOL_ERR);
        assert!(
            crew.iter()
                .filter(|entry| entry.tool != "constellation_get")
                .all(|entry| entry.status == activity::status::OK)
        );

        let server = server_entries(fixture);
        assert_eq!(
            server.len(),
            3,
            "refusals never select a federation: {server:?}"
        );
        assert!(
            server
                .iter()
                .all(|entry| entry.status == activity::status::TOOL_ERR && entry.args.is_none()),
            "typed refusals are audited as tool errors: {server:?}"
        );
        let mut server_tools: Vec<&str> = server.iter().map(|entry| entry.tool.as_str()).collect();
        server_tools.sort_unstable();
        assert_eq!(
            server_tools,
            vec![
                "constellation_open",
                "constellation_sources",
                "constellation_sources"
            ]
        );
    }

    /// Unix-scoped: rebind the directory behind the child's `$HOME`
    /// using a symlink, without mutating its process environment.
    #[cfg(unix)]
    #[tokio::test]
    async fn bound_registry_identity_survives_registry_rename_and_home_rebind() {
        if run_in_private_registry_home(
            "bound_registry_identity_survives_registry_rename_and_home_rebind",
        ) {
            return;
        }
        let ws = workspace(false).await;
        let fixture = &ws.fixture;
        let registry_path = registry::default_registry_path().unwrap();
        let identity = FederationIdentity::new(&registry_path).unwrap();
        let scope = open(fixture).await;

        // Rename the registry away and rebind the ambient home: an audit
        // path that re-resolved the default registry now would attribute
        // these calls to a different bucket.
        std::fs::rename(&registry_path, registry_path.with_extension("yaml.bak")).unwrap();
        let home = registry_path.parent().unwrap().parent().unwrap();
        let other_home = home.with_file_name("rebound-home");
        std::fs::create_dir(&other_home).unwrap();
        std::fs::rename(home, home.with_file_name("original-home")).unwrap();
        std::os::unix::fs::symlink(&other_home, home).unwrap();
        let rebound_identity =
            FederationIdentity::new(&registry::default_registry_path().unwrap()).unwrap();
        assert_ne!(identity, rebound_identity);

        let snap = fixture
            .call("constellation_snapshot", json!({"handle": scope}))
            .await;
        assert_ne!(snap.is_error, Some(true));
        let snap = response_json(&snap)["snapshot_handle"]
            .as_str()
            .unwrap()
            .to_string();
        let response = fixture
            .call("constellation_close", json!({"handle": snap}))
            .await;
        assert_ne!(response.is_error, Some(true));
        let response = fixture
            .call("constellation_close", json!({"handle": scope}))
            .await;
        assert_ne!(response.is_error, Some(true));

        let crew = federation_entries(fixture, &identity, "crew");
        assert_eq!(
            crew.len(),
            4,
            "open, snapshot and both closes stay on the bound identity: {crew:?}"
        );
        assert!(
            crew.iter()
                .all(|entry| entry.status == activity::status::OK && entry.args.is_none())
        );
        assert!(
            server_entries(fixture).is_empty(),
            "nothing fell back to the Server bucket"
        );
    }

    /// Unix-scoped: the child isolates via `HOME`/`USERPROFILE`, which
    /// `dirs::home_dir` honours only on Unix — on Windows it resolves the
    /// OS Known Folder Profile and the child would touch the real host
    /// registry. No genuine profile-based isolation exists to offer there.
    #[cfg(unix)]
    #[test]
    fn dispatcher_audits_bound_handle_lineage_and_unknown_handle() {
        if run_in_private_registry_home("dispatcher_audits_bound_handle_lineage_and_unknown_handle")
        {
            return;
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use forgeplan_core::activity::{self, LogScope};
                let root = TempDir::new().unwrap();
                let ws = forgeplan_core::workspace::init_workspace(root.path(), "audit").unwrap();
                fn image(
                    path: &std::path::Path,
                    out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
                ) {
                    for entry in std::fs::read_dir(path).unwrap() {
                        let entry = entry.unwrap();
                        if entry.file_type().unwrap().is_dir() {
                            image(&entry.path(), out);
                        } else {
                            out.insert(entry.path(), std::fs::read(entry.path()).unwrap());
                        }
                    }
                }
                let mut before = std::collections::BTreeMap::new();
                image(&ws, &mut before);
                let registry_path = registry::default_registry_path().unwrap();
                let mut reg = registry::ConstellationRegistry::default();
                registry::create(&mut reg, "first").unwrap();
                registry::add_source(&mut reg, "first", &ws, registry::SourceRole::Required)
                    .unwrap();
                registry::create(&mut reg, "second").unwrap();
                registry::use_constellation(&mut reg, "first").unwrap();
                registry::save(&registry_path, &reg).unwrap();
                let fixture = Fixture::new(ConstellationReadServer::new()).await;
                let scope = open(&fixture).await;
                registry::use_constellation(&mut reg, "second").unwrap();
                registry::save(&registry_path, &reg).unwrap();
                let snap = fixture
                    .call("constellation_snapshot", json!({"handle": scope}))
                    .await;
                assert_ne!(snap.is_error, Some(true));
                let snap = response_json(&snap)["snapshot_handle"]
                    .as_str()
                    .unwrap()
                    .to_string();
                let response = fixture
                    .call("constellation_close", json!({"handle": snap}))
                    .await;
                assert_ne!(response.is_error, Some(true));
                let response = fixture
                    .call("constellation_close", json!({"handle": scope}))
                    .await;
                assert_ne!(response.is_error, Some(true));
                let response = fixture
                    .call("constellation_close", json!({"handle": "missing"}))
                    .await;
                // The typed refusal keeps its transport-success envelope; the
                // audit marks the entry TOOL_ERR from the dispatch state.
                assert_eq!(response.is_error, Some(false));
                let identity = activity::FederationIdentity::new(&registry_path).unwrap();
                let first_path = activity::log_file_for(
                    &fixture.audit_home,
                    LogScope::Constellation {
                        registry: identity.as_path(),
                        name: "first",
                    },
                    chrono::Utc::now(),
                )
                .unwrap();
                let first: Vec<activity::ActivityEntry> = std::fs::read_to_string(first_path)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(first.len(), 4);
                assert!(
                    first
                        .iter()
                        .all(|entry| entry.status == activity::status::OK && entry.args.is_none())
                );
                let second_path = activity::log_file_for(
                    &fixture.audit_home,
                    LogScope::Constellation {
                        registry: identity.as_path(),
                        name: "second",
                    },
                    chrono::Utc::now(),
                )
                .unwrap();
                assert!(!second_path.exists());
                let server_path = activity::log_file_for(
                    &fixture.audit_home,
                    LogScope::Server,
                    chrono::Utc::now(),
                )
                .unwrap();
                let server: Vec<activity::ActivityEntry> = std::fs::read_to_string(server_path)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(server.len(), 1);
                assert_eq!(server[0].status, activity::status::TOOL_ERR);
                let mut after = std::collections::BTreeMap::new();
                image(&ws, &mut after);
                assert_eq!(before, after);
            });
    }
}
