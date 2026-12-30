use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

// ── Shared DTOs ──────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactSummaryDto {
    /// The display alias (`PRD-074`) — the id a caller already used.
    pub id: String,
    /// The document's canonical key, beside the id (ADR-030).
    pub canonical_key: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    // PROB-060 / SPEC-005 / ADR-012 — Phase 2.4 (CD-2 binding):
    // Slug-canonical identity surfaced alongside the existing display id.
    // All four fields are additive — legacy callers that ignore unknown
    // keys continue to work, agents and clients that read them get the
    // full slug + predicted + assigned + display triple.
    /// Canonical slug from frontmatter (`prd-auth-system`). `None` for legacy
    /// artifacts that pre-date Phase 1 or whose frontmatter could not be parsed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Local prediction at create time (used for the `?` display marker).
    /// `None` for legacy artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_number: Option<u32>,
    /// CI-assigned authoritative number; `None` until the bot stamps it on
    /// merge to dev (Phase 2.1+) or for legacy artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_number: Option<u32>,
    /// Canonical reference to use in commit `Refs:` lines and cross-artifact
    /// links: the slug when present, otherwise the lowercased display id
    /// (legacy fallback). Always populated.
    #[serde(default)]
    pub id_canonical: String,
    /// Pretty-printed display id: `PRD-074` once assigned, `PRD-74?` while
    /// the number is only predicted. Falls back to the existing id field
    /// for legacy artifacts. Always populated.
    #[serde(default)]
    pub id_display: String,
}

// #447 — the graph edges of a single artifact. `forgeplan_get` returned ~20
// fields and none of them were links, so an artifact with five edges and one
// with none were indistinguishable in the response. Against a rich object, a
// missing field reads as "this artifact has none", not "this tool does not
// report them".
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OutboundLinkDto {
    pub target: String,
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InboundLinkDto {
    pub source: String,
    pub relation: String,
}

/// Inbound matters as much as outbound: "which evidence supports this" is the
/// question behind an `r_eff` of 0, and it is invisible from the outbound side.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactLinksDto {
    pub outbound: Vec<OutboundLinkDto>,
    pub inbound: Vec<InboundLinkDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ArtifactRecordDto {
    pub id: String,
    /// Stable identity key, separate from the display alias in `id`.
    pub canonical_key: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub body: String,
    pub depth: String,
    pub author: Option<String>,
    pub parent_epic: Option<String>,
    pub r_eff_score: f64,
    pub valid_until: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    // PROB-060 / SPEC-005 / ADR-012 — Phase 2.4 (CD-2 binding).
    // See `ArtifactSummaryDto` for field semantics; the same triple is
    // surfaced here so `forgeplan_get` callers see the canonical identity
    // without a second lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_number: Option<u32>,
    #[serde(default)]
    pub id_canonical: String,
    #[serde(default)]
    pub id_display: String,
    // #447 — deliberately NOT `skip_serializing_if`. An absent field and an
    // empty one say the same thing to a caller, which is the whole defect;
    // the empty arrays are the signal that the question was asked and the
    // answer is "none".
    #[serde(default)]
    pub links: ArtifactLinksDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ValidationFindingDto {
    pub rule_id: String,
    pub severity: String,
    pub message: String,
    pub section: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ValidationResultDto {
    pub artifact_id: String,
    pub kind: String,
    pub depth: String,
    pub passed: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub findings: Vec<ValidationFindingDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProgressDto {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub total: usize,
    pub completed: usize,
    pub percent: f64,
}

// ── Response types ───────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct InitResponse {
    pub workspace: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DuplicateWarning {
    pub id: String,
    pub title: String,
    pub similarity: f64,
    pub status: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct NewArtifactResponse {
    // EXISTING FIELDS — order preserved for JSON-schema/back-compat
    // (CD-2 binding: pre-Phase-2.4 callers must keep working).
    pub id: String,
    /// Stable identity key for the created document.
    pub canonical_key: String,
    pub kind: String,
    pub title: String,
    pub filepath: String,
    /// Methodology hint: what to do next after creating this artifact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _next_action: Option<String>,
    /// Duplicate warnings (FR-004 of PRD-043). Empty if no similar artifacts found.
    /// Artifact is still created — AI agent decides how to react.
    #[serde(default)]
    pub warnings: Vec<DuplicateWarning>,
    // NEW FIELDS — PROB-060 / SPEC-005 / ADR-012 Phase 2.4 additive shape.
    //
    // **MED-7 (Round-1 audit)**: aligned to sibling DTO shape. Previously
    // these were `String` / `u32` with `#[serde(default)]` — diverging
    // from `ArtifactSummaryDto` / `ArtifactRecordDto` / `SearchResultDto`
    // which all use `Option<>` + `skip_serializing_if = "Option::is_none"`.
    // The mismatch made the JSON schema inconsistent and forced clients
    // to handle two shapes for "missing slug" depending on which tool
    // they called. Now uniform: missing → omitted from the payload.
    //
    // For a freshly created artifact these will always be `Some(...)` in
    // practice (server.rs populates them from the augmented frontmatter),
    // but the optional shape leaves room for legacy import paths /
    // future tools that don't compute the identity triple up front.
    /// Canonical identity key stored in the document's `slug` frontmatter
    /// field. Matches `canonical_key` and `id_canonical`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Local prediction at create time — `max(assigned)+1`. Drives the `?`
    /// display marker and frontmatter persistence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_number: Option<u32>,
    /// CI-assigned authoritative number. Phase 1.x mirrors `predicted_number`
    /// (immediate assignment); Phase 2 CI bot will null this on create and
    /// stamp atomically on merge. `None` means "not yet final".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_number: Option<u32>,
    /// `id_canonical = slug` — explicit alias so agents can pick the
    /// stable reference without parsing semantics out of `slug`/`id`.
    /// Always populated for freshly created artifacts.
    #[serde(default)]
    pub id_canonical: String,
    /// `id_display = render_display_id(kind, predicted, assigned)` —
    /// `"PRD-074"` post-merge, `"PRD-74?"` pre-merge.
    /// Always populated for freshly created artifacts.
    #[serde(default)]
    pub id_display: String,
    /// Short methodology guidance about which form to put into commit
    /// `Refs:` and cross-artifact links (slug pre-merge, display post-merge).
    /// Distinct from `_next_action`, which is the workflow chaining hint.
    #[serde(default)]
    pub hint: String,
    /// Issue #295 (audit-dogfood CODE-4 / ARCH-2 fix): when
    /// `forgeplan_new(kind=evidence, parent_id=...)` succeeds, this
    /// field carries the canonical parent id that was auto-linked via
    /// `informs`. None when no parent_id was supplied OR auto-link
    /// failed (see `auto_link_warnings`).
    ///
    /// Previously surfaced as post-hoc `serde_json::Value` mutation,
    /// which broke JsonSchema codegen for typed clients (TypeScript /
    /// codegen-aware SDKs). Now a proper optional DTO field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_linked: Option<String>,
    /// Issue #295: warnings about the auto-link step (parent missing,
    /// resolve_id transient error, etc.). Empty when no parent_id
    /// supplied or auto-link succeeded. Error chains routed through
    /// `sanitize_error_chain` so HOME paths don't leak (audit-dogfood
    /// SEC-4 fix preserving Wave 9 SEC-H3 posture).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_link_warnings: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListResponse {
    pub artifacts: Vec<ArtifactSummaryDto>,
    pub total: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StatusResponse {
    pub project: String,
    pub workspace: String,
    pub total: usize,
    pub by_kind: Vec<KindCount>,
    pub by_status: Vec<StatusCount>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct KindCount {
    pub kind: String,
    pub count: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StatusCount {
    pub status: String,
    pub count: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ValidateResponse {
    pub results: Vec<ValidationResultDto>,
    pub total_artifacts: usize,
    pub total_passed: usize,
    pub total_errors: usize,
    pub total_warnings: usize,
    /// Methodology hint: what to do after validation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub _next_action: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ScoreResponse {
    pub id: String,
    pub title: String,
    pub r_eff: f64,
    pub evidence: Vec<EvidenceDto>,
    // F-G-R enrichment (Wave 2)
    pub self_score: f64,
    pub formality: f64,
    pub granularity: f64,
    pub reliability: f64,
    pub overall_grade: String,
    pub weakest_link: Option<String>,
    pub factors: Vec<String>,
    pub decay_penalty: f64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EvidenceDto {
    pub id: String,
    pub verdict: String,
    pub congruence_level: u8,
    /// The EFFECTIVE score the weakest-link min consumes (evidence-type
    /// modifier applied). Reconstruct the arithmetic with `score_raw` and
    /// `type_modifier`.
    pub score: f64,
    /// The pack's own-merit score before the evidence-type modifier.
    #[serde(default)]
    pub score_raw: f64,
    /// The deduction applied by the evidence-type modifier
    /// (`benchmark` −0.1, `audit` −0.2, else 0).
    #[serde(default)]
    pub type_modifier: f64,
    pub expired: bool,
    /// Lifecycle status of the evidence artifact (ADR-020).
    #[serde(default)]
    pub status: String,
    /// ADR-020: true when the pack's terminal status (superseded/deprecated)
    /// excludes it from the weakest-link min. `score` is then the pack's
    /// effective score, shown for transparency — it does NOT feed R_eff.
    #[serde(default)]
    pub excluded: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct LinkResponse {
    pub message: String,
    /// Issue #288: id of the source artifact when it was silently activated
    /// by the link call's `auto_activate_source_if_complete: true` flag.
    /// `None` when auto-activation was not requested OR not applicable
    /// (source wasn't a complete-evidence draft, R_eff stayed at 0, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_activated: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GraphResponse {
    pub mermaid: String,
}

// ── PRD-057 Inc 3: claim protocol DTOs ───────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClaimParams {
    /// Artifact ID to claim (e.g. `PRD-057`). Normalized to uppercase on disk.
    pub id: String,
    /// Agent identity ("name/version" or free-form). Optional — defaults to
    /// the MCP caller's clientInfo when omitted. Providing this explicitly
    /// lets an orchestrator claim on behalf of a sub-agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Time-to-live in minutes. Default 30, max 1440 (24h), min 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_minutes: Option<u32>,
    /// Optional free-form note surfaced by `forgeplan_claims --active`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseParams {
    pub id: String,
    /// Required unless `force=true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Force-release regardless of holder (orchestrator escape hatch).
    #[serde(default)]
    pub force: bool,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClaimsListParams {
    /// Reserved for future filters; currently always returns only live claims.
    #[serde(default)]
    pub active: bool,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReleaseNotesParams {
    /// Git ref to start from (e.g. `v0.30.0`). Default: latest tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Git ref to end at. Default: HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// Disable the quality gate (include active artifacts without
    /// evidence). Default: false.
    #[serde(default)]
    pub draft: bool,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClaimDto {
    /// The document's display alias — the name a person reads.
    pub id: String,
    /// The document's canonical key — the identity the claim belongs to.
    ///
    /// The alias may repeat inside a workspace; the key does not. A caller
    /// that holds the key addresses exactly one document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_key: Option<String>,
    pub agent_id: String,
    pub claimed_at: String,
    pub expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl From<forgeplan_core::claim::Claim> for ClaimDto {
    fn from(c: forgeplan_core::claim::Claim) -> Self {
        Self {
            id: c.id,
            canonical_key: c.canonical_key,
            agent_id: c.agent_id,
            claimed_at: c.claimed_at.to_rfc3339(),
            expires_at: c.expires_at.to_rfc3339(),
            note: c.note,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ClaimsListResponse {
    pub count: usize,
    /// R2 audit MED: number of claim files skipped because they failed to
    /// parse or exceeded the size cap. Orchestrators should investigate
    /// any non-zero value — silent dropping of these was an Inc 3 bug.
    #[serde(default)]
    pub skipped: usize,
    pub claims: Vec<ClaimDto>,
}

// ── PRD-057 Inc 4: dispatcher tool DTOs ──────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DispatchParams {
    /// Number of sub-agents the orchestrator can hand work to. Required;
    /// clamped to `>= 1` downstream.
    pub agents: usize,
    /// Optional filter: only consider artifacts of this kind
    /// (`prd`/`rfc`/`spec`/etc.). When omitted, all kinds are considered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Optional filter: only artifacts with this parent Epic ID. Matches
    /// the `parent_epic` frontmatter field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epic: Option<String>,
    /// Optional filter: consider only artifacts in this status (default
    /// `draft`). Set to `"any"` to include every lifecycle state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Per-agent skill lists in index order. Empty entries default to
    /// "any skill"; omit to disable skill matching entirely.
    #[serde(default)]
    pub agent_skills: Vec<Vec<String>>,
    /// Jaccard threshold above which two artifacts are considered
    /// file-conflicting. Default 0.3. Clamp 0.0..=1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_threshold: Option<f64>,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// PRD-077 FR-010 — each serial-queue entry now carries a structured
/// `reason` so agents can route to the correct remediation (add
/// `affected_files`, wait for blocker, lower threshold, …) without having
/// to scan the `reasoning[]` audit log.
///
/// CR-H3: marked `#[non_exhaustive]` so adding a third field in a future
/// release is a non-breaking change for downstream Rust callers (clients
/// linking against the MCP types crate can no longer struct-literal
/// construct or destructure-match without going through the constructor
/// below). The JSON wire format is unaffected — schemars + serde keep
/// the same shape.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub struct DispatchSerialEntry {
    pub id: String,
    pub reason: String,
}

impl DispatchSerialEntry {
    /// Public constructor — required since `#[non_exhaustive]` blocks
    /// struct-literal construction across crate boundaries (CR-H3).
    pub fn new(id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for DispatchSerialEntry {
    /// Human-friendly one-liner: `<id> (<reason>)` — matches
    /// `forgeplan_core::dispatch::SerialEntry::Display` so the two
    /// surfaces render identically (CR-H3).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.id, self.reason)
    }
}

impl From<forgeplan_core::dispatch::SerialEntry> for DispatchSerialEntry {
    /// Direct conversion from the core type to the MCP wire type. Used
    /// by server.rs to flatten the core dispatch plan into the
    /// MCP-shaped DTO. CR-H3 — explicit `From` impl lets callers
    /// `entry.into()` cleanly without per-call destructuring.
    fn from(entry: forgeplan_core::dispatch::SerialEntry) -> Self {
        Self::new(entry.id, entry.reason)
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DispatchResponse {
    pub buckets: Vec<Vec<String>>,
    pub serial_queue: Vec<DispatchSerialEntry>,
    pub reasoning: Vec<String>,
    pub generated_at: String,
    pub agent_count: usize,
    pub overlap_threshold: f64,
    pub candidate_count: usize,
    pub claimed_count: usize,
    /// R3 audit M-4: number of candidate artifact markdown files that
    /// couldn't be read/parsed and were dropped from the plan (not the
    /// same as "no affected_files declared"). Non-zero → check logs.
    #[serde(default)]
    pub skipped_parse_errors: usize,
    /// R3 audit task-completion MED (FR-003): number of candidates that
    /// were dropped because a structural dependency hasn't resolved yet.
    /// Orchestrator unblocks them by activating/superseding the deps.
    #[serde(default)]
    pub blocked_count: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BlockedParams {
    /// Optional artifact ID to check. If omitted, shows all blocked artifacts.
    pub id: Option<String>,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BlockedResponse {
    pub blocked: Vec<BlockedEntry>,
    pub ready_count: usize,
    pub blocked_count: usize,
    pub cycles: Vec<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct BlockedEntry {
    pub id: String,
    pub blocked_by: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct OrderResponse {
    pub order: Vec<String>,
    pub ready: Vec<String>,
    pub blocked: Vec<BlockedEntry>,
    pub cycles: Vec<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchResponse {
    pub results: Vec<SearchResultDto>,
    pub total: usize,
    /// Which channels actually contributed to this ranking.
    ///
    /// Without it a client cannot tell a complete answer from a lexical-only
    /// one: both arrive as a list of hits with scores, and a semantic channel
    /// that never ran is indistinguishable from one that ran and matched
    /// nothing. `semantic: false` means the ranking is **incomplete**, not that
    /// nothing was found.
    pub coverage: SearchCoverage,
}

/// What participated in a search's ranking.
///
/// Reported separately so "source freshness", "lexical coverage" and "semantic
/// coverage" are never conflated into a single completeness claim. Only the
/// channels this handler can know about are listed.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchCoverage {
    /// Real semantic scores were computed and fed into the ranking.
    ///
    /// `false` when the build has no `semantic-search` feature, when no model
    /// snapshot is cached (a query never downloads one), or when no row was
    /// eligible. Never substituted with zeros: a zero score reads as "matched,
    /// and scored nothing", which is a real-looking hit that is not one.
    pub semantic: bool,
    /// BM25 lexical matching contributed.
    pub lexical: bool,
    /// Knowledge-graph centrality and neighbour expansion contributed.
    pub graph: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchResultDto {
    /// The display alias (`PRD-074`) — the id a caller already used.
    pub id: String,
    /// The document's canonical key, beside the id (ADR-030).
    pub canonical_key: String,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub matched_lines: Vec<String>,
    /// Status of the artifact (draft, active, ...). Defaults empty for legacy clients.
    #[serde(default)]
    pub status: String,
    /// Combined smart-search score (BM25 + semantic + boosters).
    #[serde(default)]
    pub score: f64,
    /// BM25 normalized score in [0.0, 1.0].
    #[serde(default)]
    pub bm25_score: f64,
    /// Semantic (cosine) similarity, 0 if embeddings unavailable.
    #[serde(default)]
    pub semantic_score: f64,
    /// R_eff quality score of the artifact.
    #[serde(default)]
    pub r_eff: f64,
    /// If present, this result was added via graph expansion from the given parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expanded_from: Option<String>,
    // PROB-060 / SPEC-005 / ADR-012 — Phase 2.4 (CD-2 binding).
    // Search hits expose the canonical identity triple so agents that
    // pick a hit can immediately use the slug in commit refs without a
    // second `forgeplan_get` round-trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicted_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_number: Option<u32>,
    #[serde(default)]
    pub id_canonical: String,
    #[serde(default)]
    pub id_display: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StaleResponse {
    pub stale: Vec<StaleArtifactDto>,
    pub total: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StaleArtifactDto {
    pub id: String,
    pub title: String,
    pub valid_until: String,
    pub days_expired: i64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ProgressResponse {
    pub artifacts: Vec<ProgressDto>,
    pub total_checkboxes: usize,
    pub total_completed: usize,
}

// ── Reason types ─────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ReasonResponse {
    pub artifact_id: String,
    pub artifact_title: String,
    pub analysis: String,
    pub provider: String,
    pub model: String,
}

// ── Decompose types ──────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DecomposeResponse {
    pub prd_id: String,
    pub prd_title: String,
    pub tasks: String,
    pub provider: String,
    pub model: String,
}

// ── Generate types ───────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GenerateResponse {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub filepath: String,
    pub provider: String,
    pub model: String,
}

// ── Decay types ──────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DecayResponse {
    pub entries: Vec<DecayEntryDto>,
    pub total_affected: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DecayEntryDto {
    pub artifact_id: String,
    pub artifact_title: String,
    pub current_r_eff: f64,
    pub fresh_r_eff: f64,
    pub r_eff_drop: f64,
    pub expired_evidence: Vec<ExpiredEvidenceDto>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ExpiredEvidenceDto {
    pub id: String,
    pub valid_until: String,
    pub days_expired: i64,
    pub score: f64,
}

// ── Calibrate types ──────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CalibrateResponse {
    pub results: Vec<CalibrationDto>,
    pub total_escalations: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CalibrationDto {
    pub artifact_id: String,
    pub artifact_title: String,
    pub current_depth: String,
    pub suggested_depth: String,
    pub escalation_needed: bool,
    pub signals: Vec<SignalDto>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SignalDto {
    pub name: String,
    pub value: String,
    pub minimum_depth: String,
}

// ── FPF Knowledge Base types ────────────────────────────────

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FpfSearchResponse {
    pub query: String,
    /// Whether the query was executed via semantic (vector) search. When the
    /// `semantic-search` feature is not compiled in, or when the semantic path
    /// failed at runtime, the handler transparently falls back to keyword
    /// search and surfaces the reason via `warning`.
    pub semantic: bool,
    pub count: usize,
    pub results: Vec<FpfSearchHit>,
    /// Non-null when the semantic path was requested but could not complete
    /// (feature not compiled in, embedder init failure, encode failure, or
    /// vector search failure) and the handler fell back to keyword search.
    /// Serializes as `"warning": null` when absent, matching the pre-existing
    /// JSON contract emitted by the handler.
    pub warning: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FpfSearchHit {
    pub id: String,
    pub section_id: String,
    pub title: String,
    pub snippet: String,
    pub line_count: i32,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FpfSectionResponse {
    pub section_id: String,
    pub title: String,
    pub body: String,
    pub line_count: i32,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FpfListResponse {
    pub sections: Vec<FpfListItem>,
    pub total: usize,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FpfListItem {
    pub section_id: String,
    pub title: String,
    pub line_count: i32,
}

// ─── Phase 5 tools (PRD-065/066/067) — request DTOs ──────────────────

/// Params for `forgeplan_playbook_show` — accepts either a kebab-case
/// playbook name or a path to a `.yaml` file.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlaybookShowParams {
    /// Playbook name (matches discovery results) or path to a YAML file.
    pub target: String,
}

/// Params for `forgeplan_playbook_validate`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlaybookValidateParams {
    /// Path to the playbook YAML file to validate.
    pub file: std::path::PathBuf,
}

/// Params for `forgeplan_playbook_run`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlaybookRunParams {
    /// Playbook name or path to a YAML file.
    pub target: String,
    /// Plan-only — no dispatcher invocations, just enumerate steps.
    #[serde(default)]
    pub dry_run: bool,
    /// Optional 1-indexed start step (skip earlier steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    /// Required to consent to playbook execution (blanket "are you sure?",
    /// ADR-009 / SPEC-003). Without `yes: true` the tool refuses to run.
    #[serde(default)]
    pub yes: bool,
    /// Required ALONGSIDE `yes` when the playbook contains
    /// `Delegation::Command` (shell-exec) steps — PRD-074 §FR-1+§FR-6,
    /// PROB-053 closure. Workspaces can pre-approve via
    /// `[playbook] allow_shell = true` in `.forgeplan/config.yaml`.
    #[serde(default)]
    pub allow_shell: bool,
    /// Optional explicit workspace directory for this call. When set, the MCP
    /// server resolves the `.forgeplan/` projection from this path instead of
    /// the server's startup CWD. Use this when the calling agent is running
    /// in a git worktree separate from the MCP server's launch directory.
    /// PRD-078 / ADR-015. Accepts an absolute or tilde-expanded path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// Params for `forgeplan_ingest`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct IngestParams {
    /// Path to an existing regular mapping file under an allowed root.
    /// MCP validates its path and size but does not read or parse it.
    pub mapping: std::path::PathBuf,
    /// Path to an existing regular source file under an allowed root.
    /// Directories are not accepted; MCP validates the path and size only.
    pub source: std::path::PathBuf,
    /// Echoed in the planned response only; MCP does not run the ingest
    /// engine, even when this is true. Use the CLI to execute an ingest.
    #[serde(default = "default_true")]
    pub dry_run: bool,
    /// Echoed in the planned response only; MCP does not update artifacts.
    #[serde(default)]
    pub update: bool,
}

fn default_true() -> bool {
    true
}

/// Params for `forgeplan_plugins_info`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PluginsInfoParams {
    /// Plugin name (kebab-case) as registered in the extended registry.
    pub name: String,
}

/// Empty params for tools that take no arguments. We declare it explicitly
/// so the JSON-Schema export advertises a (correct) empty object instead of
/// rmcp falling back to `Parameters<()>` quirks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct EmptyParams {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fpf_search_response_none_warning_serializes_as_null() {
        let resp = FpfSearchResponse {
            query: "trust".to_string(),
            semantic: false,
            count: 0,
            results: vec![],
            warning: None,
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["query"], "trust");
        assert_eq!(v["semantic"], false);
        assert_eq!(v["count"], 0);
        assert!(v["results"].is_array());
        // Pre-existing json! macro contract: warning is emitted as null, not omitted.
        assert!(v.get("warning").is_some(), "warning key must be present");
        assert!(
            v["warning"].is_null(),
            "warning: None must serialize as null"
        );
    }

    #[test]
    fn fpf_search_response_some_warning_serializes_as_string() {
        let resp = FpfSearchResponse {
            query: "q".to_string(),
            semantic: true,
            count: 1,
            results: vec![FpfSearchHit {
                id: "fpf-b3".to_string(),
                section_id: "B.3".to_string(),
                title: "Trust Calculus".to_string(),
                snippet: "...".to_string(),
                line_count: 42,
            }],
            warning: Some("fell back".to_string()),
        };
        let v = serde_json::to_value(&resp).unwrap();
        assert_eq!(v["warning"], "fell back");
        assert_eq!(v["results"][0]["id"], "fpf-b3");
        assert_eq!(v["results"][0]["section_id"], "B.3");
        assert_eq!(v["results"][0]["line_count"], 42);
    }
}
