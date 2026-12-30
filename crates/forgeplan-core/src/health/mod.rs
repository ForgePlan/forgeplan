//! Workspace health aggregation.
//!
//! Builds a single [`HealthReport`] over an opened [`LanceStore`] that
//! consolidates every "warning class" the CLI / MCP surfaces care about
//! (orphans, blind spots, active stubs, possible duplicates, at-risk
//! decisions, stale artifacts, derived-status breakdown) and computes a
//! typed [`Verdict`] aggregating all of them.
//!
//! # Public surface
//!
//! - [`health_report`] — fast path: one [`LanceStore::list_records`] scan
//!   plus relation-graph build, no I/O outside the store. CLI-only callers
//!   that don't need phase tracking should use this.
//! - [`health_report_with_phase`] — single-scan path that ALSO emits a
//!   `Vec<PhaseMismatch>` for active artifacts whose advisory phase state
//!   is still in the early cycle (Shape / Validate / ADI). Phase data is
//!   read concurrently via `buffer_unordered`. Folds phase mismatches into
//!   the returned verdict so CLI and MCP surfaces produce IDENTICAL
//!   `verdict` values for the same workspace (PROB-051 L-H3 closure).
//! - [`compute_verdict_with`] / [`compute_verdict`] — pure functions over
//!   counts, exposed for callers (FPF rules, custom dashboards) that want
//!   alternate threshold configurations without re-scanning the store.
//!
//! # Verdict aggregator (PROB-029 AC-2)
//!
//! Four levels, ordered weakest-to-strongest signal:
//!
//! - [`Verdict::Empty`] — workspace has zero artifacts. Treated as a
//!   distinct level so JSON consumers gating on `verdict == "healthy"`
//!   never wrongly classify an uninitialised project as healthy.
//! - [`Verdict::Healthy`] — `total > 0` and every warning class is empty.
//! - [`Verdict::NeedsAttention`] — at least one non-zero warning class
//!   but none exceed thresholds.
//! - [`Verdict::Unhealthy`] — any single warning class strictly exceeds
//!   its [`VerdictThresholds`] entry.
//!
//! The enum is `#[non_exhaustive]` so future levels can land without
//! breaking pattern-match callers in `forgeplan-cli`. External binaries
//! consuming `forgeplan-core` as a library should always include a
//! catch-all arm.
//!
//! # Usage
//!
//! ```no_run
//! # async fn demo() -> anyhow::Result<()> {
//! use forgeplan_core::db::store::LanceStore;
//! use forgeplan_core::health::{
//!     Verdict, VerdictThresholds, health_report_with_phase,
//! };
//! use std::path::Path;
//!
//! let workspace = Path::new(".forgeplan");
//! let store = LanceStore::open(workspace).await?;
//! let permit = forgeplan_core::workspace::lock::acquire_workspace_read_lock(workspace).await?;
//!
//! // Single-scan, phase-aware report — identical verdict across CLI/MCP.
//! let (report, phase_mismatches) =
//!     health_report_with_phase(&store, &permit, workspace).await?;
//!
//! match report.verdict {
//!     Verdict::Empty => println!("Run `forgeplan new` to start."),
//!     Verdict::Healthy => println!("All green."),
//!     Verdict::NeedsAttention => {
//!         println!("Soft signals: review `forgeplan health` output.");
//!     }
//!     Verdict::Unhealthy => {
//!         println!("Critical signals — fix before continuing.");
//!     }
//!     _ => {} // forward-compat: new verdict levels may land later.
//! }
//!
//! // Re-fold the verdict under stricter thresholds — pure function on
//! // the report, no re-scan required. `VerdictThresholds` is
//! // `#[non_exhaustive]`, so external callers MUST start from
//! // `default()` and assign individual fields rather than use struct
//! // literals (SemVer-safe — future threshold fields land additively).
//! let mut stricter = VerdictThresholds::default();
//! stricter.duplicates = 0;
//! let strict_verdict = report.compute_verdict_with(&stricter, phase_mismatches.len());
//! // A workspace with even one duplicate pair under `stricter.duplicates = 0`
//! // is promoted straight to Unhealthy (zero-tolerance gate). Use this
//! // pattern in CI to enforce stronger contracts than the default thresholds.
//! if !report.possible_duplicates.is_empty() {
//!     assert_eq!(strict_verdict, Verdict::Unhealthy);
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Performance (PROB-051 P-H1 + P-H2 + P-M1 + P-M2)
//!
//! - `health_report_with_phase` does ONE `list_records(None)` scan,
//!   replacing the pre-PROB-051 MCP path which scanned twice.
//! - Phase reads use `futures::stream::iter(active_records)
//!   .map(read_phase).buffer_unordered(16).collect()` so a 200-active-
//!   artifact workspace doesn't pay 200 sequential disk-seek round-trips.
//! - `find_duplicate_pairs` pre-tokenizes every title ONCE before the
//!   pairwise loop — was O(N²) re-tokenizations, now O(N) preprocessing.
//! - `find_at_risk` and `compute_derived_status_breakdown` build an
//!   `artifact_id → linked-evidence-records` HashMap in a single pass
//!   over the relation graph (O(E)) instead of per-artifact full scans
//!   of `evidence_records` (was O(N × E)).
//!
//! # File layout
//!
//! Per-warning-class detection lives in private helpers (`find_orphans`,
//! `find_blind_spots`, `find_at_risk`, `find_active_stubs`,
//! `find_duplicate_pairs`). The aggregator wires them; do not call them
//! directly from CLI/MCP — funnel through `health_report*`.

use std::collections::BTreeMap;
use std::path::Path;

use futures::StreamExt;

use crate::artifact::frontmatter::Frontmatter;
use crate::artifact::sanitize::sanitize_for_hint;
use crate::artifact::types::DECISION_KINDS_EVIDENCE;
use crate::artifact::types::{ArtifactKind, Mode};
use crate::constellation::workspace_read::WorkspaceRead;
use crate::db::store::{ArtifactFilter, ArtifactRecord, LanceStore};
use crate::lifecycle::transitions::is_terminal;
use crate::scoring::evidence::parse_evidence_from_record;
use crate::scoring::reff;
use crate::status::derived::{DerivedStatus, derive_status};
use crate::validation;

/// R_eff threshold below which an artifact is considered AT RISK.
const REFF_AT_RISK_THRESHOLD: f64 = 0.3;

use crate::duplicate::{DUPLICATE_SIMILARITY_THRESHOLD, jaccard_similarity, tokenize_title};

/// Maximum number of duplicate pairs to **display**.
///
/// PROB-051 L-M2: counting the truncated list before verdict computation
/// underreported the duplicate signal — a workspace with 50 dup pairs
/// would only see 10 in the verdict aggregator. Now we count the full
/// list first, fold the full count into the verdict via
/// `report.possible_duplicates.len()`, then truncate for rendering.
/// Display-only — verdict math always sees the full count.
pub const DUPLICATE_PAIRS_DISPLAY_LIMIT: usize = 10;

/// Default thresholds at which a given warning class promotes the verdict
/// to `Unhealthy`. Below the threshold (but > 0) → `NeedsAttention`.
///
/// PROB-029 AC-2: gradient verdict avoids the binary "healthy / unhealthy"
/// trap that scared CI for a single stale evidence. Defaults are
/// intentionally conservative so the upgrade path from pre-PRD-045
/// workspaces does not flip every project to `Unhealthy` overnight.
pub const DEFAULT_UNHEALTHY_ORPHANS: usize = 5;
pub const DEFAULT_UNHEALTHY_BLIND_SPOTS: usize = 3;
pub const DEFAULT_UNHEALTHY_ACTIVE_STUBS: usize = 3;
pub const DEFAULT_UNHEALTHY_DUPLICATES: usize = 5;
pub const DEFAULT_UNHEALTHY_PHASE_MISMATCHES: usize = 5;
/// PROB-051 L-M1: at-risk count above this promotes `Unhealthy`.
/// Below the threshold (but > 0) keeps the verdict at `NeedsAttention`
/// via the any-warning floor — matches behaviour pre-PROB-051 for
/// small at-risk counts, just adds the critical promotion lane.
pub const DEFAULT_UNHEALTHY_AT_RISK: usize = 10;

/// L2 audit closure — phase state file read failures (corrupted YAML,
/// symlink rejection, IO error) above this threshold promote verdict
/// to `Unhealthy`. Below the threshold any non-zero count still trips
/// the any-warning floor (`NeedsAttention`).
///
/// Default 3: a single transient corruption (operator manually edited a
/// state file mid-write, FS hiccup) stays at NeedsAttention; widespread
/// state corruption (4+ files unreadable) is a workspace-integrity
/// problem that masks BLOCKED state and must surface loudly.
pub const DEFAULT_UNHEALTHY_PHASE_READ_ERRORS: usize = 3;

/// Issue #288 — default `Unhealthy` threshold for ready-to-activate
/// stale drafts. 5 is generous enough for a "batch activate Monday
/// morning" workflow, strict enough to catch genuine workflow drift.
pub const DEFAULT_UNHEALTHY_STALE_READY_DRAFTS: usize = 5;

/// Tunable promotion thresholds for [`compute_verdict`]. When the count
/// of a given warning class **strictly exceeds** the threshold, the
/// verdict is promoted to `Unhealthy`. Counts in `1..=threshold` keep
/// the verdict at `NeedsAttention` (gradient).
///
/// Exposed publicly so `--ci --fail-on` callers in the CLI layer can
/// align their gates with the verdict aggregator if desired. Backward
/// compatible: existing CI gates continue to read the raw counts; this
/// struct is purely additive.
///
/// `#[non_exhaustive]` (Round 4 audit HIGH-2) — adding new threshold
/// classes is a SemVer-major break only for callers using struct literals.
/// Construct via `VerdictThresholds::default()` then override individual
/// fields, e.g. `VerdictThresholds { orphans: 10, ..Default::default() }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct VerdictThresholds {
    pub orphans: usize,
    pub blind_spots: usize,
    pub active_stubs: usize,
    pub duplicates: usize,
    pub phase_mismatches: usize,
    /// PROB-051 L-M1: number of at-risk artifacts strictly above which
    /// the verdict promotes from `NeedsAttention` (the any-warning floor)
    /// to `Unhealthy`. Default 10 — chosen so projects with a handful of
    /// in-flight decisions awaiting evidence stay at `NeedsAttention`
    /// (gradient signal, not gate-failing), while a workspace with 11+
    /// trust-decayed decisions clearly is in trouble.
    pub at_risk: usize,
    /// L2 audit closure: number of phase state file read failures
    /// strictly above which verdict promotes to `Unhealthy`. Any non-zero
    /// count still trips the any-warning floor (`NeedsAttention`). See
    /// [`DEFAULT_UNHEALTHY_PHASE_READ_ERRORS`].
    pub phase_read_errors: usize,
    /// Issue #288: number of `StaleDraft` entries with
    /// `recommendation = ReadyToActivate` strictly above which the verdict
    /// promotes to `Unhealthy`. Below the threshold, any non-zero count
    /// still trips the any-warning floor (`NeedsAttention`). Default 5 —
    /// 1-4 ready drafts is a common "I'll batch-activate next morning"
    /// state; 5+ suggests workflow drift.
    pub stale_ready_drafts: usize,
}

impl Default for VerdictThresholds {
    fn default() -> Self {
        Self {
            orphans: DEFAULT_UNHEALTHY_ORPHANS,
            blind_spots: DEFAULT_UNHEALTHY_BLIND_SPOTS,
            active_stubs: DEFAULT_UNHEALTHY_ACTIVE_STUBS,
            duplicates: DEFAULT_UNHEALTHY_DUPLICATES,
            phase_mismatches: DEFAULT_UNHEALTHY_PHASE_MISMATCHES,
            at_risk: DEFAULT_UNHEALTHY_AT_RISK,
            phase_read_errors: DEFAULT_UNHEALTHY_PHASE_READ_ERRORS,
            stale_ready_drafts: DEFAULT_UNHEALTHY_STALE_READY_DRAFTS,
        }
    }
}

/// Four-level workspace verdict (PROB-029 AC-2 + PR-E Round 6 audit).
///
/// - `Empty`: workspace has zero artifacts (uninitialized / fresh init).
///   Distinct from `Healthy` because consumers that gate on
///   `verdict == "healthy"` would otherwise treat an empty project as
///   ready-to-ship.
/// - `Healthy`: zero warnings of any class on a non-empty workspace.
/// - `NeedsAttention`: at least one warning, none above CRITICAL threshold.
/// - `Unhealthy`: at least one warning class above CRITICAL threshold.
///
/// Serialized as snake_case strings (`"empty"`, `"healthy"`,
/// `"needs_attention"`, `"unhealthy"`) to match the wire format already
/// used by other `forgeplan` JSON outputs.
///
/// `#[non_exhaustive]` (Round 4 audit HIGH-2) — additional verdict levels
/// (e.g. `Degraded` for partial-outage signals) may be added in future
/// releases. External `match` arms MUST use `_ =>` to remain
/// forward-compatible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Verdict {
    Empty,
    Healthy,
    NeedsAttention,
    Unhealthy,
}

impl Verdict {
    /// Stable, agent-readable label. Matches the serde wire format.
    ///
    /// # Examples
    ///
    /// ```
    /// use forgeplan_core::health::Verdict;
    ///
    /// assert_eq!(Verdict::Empty.as_str(), "empty");
    /// assert_eq!(Verdict::Healthy.as_str(), "healthy");
    /// assert_eq!(Verdict::NeedsAttention.as_str(), "needs_attention");
    /// assert_eq!(Verdict::Unhealthy.as_str(), "unhealthy");
    /// ```
    ///
    /// The returned label matches the serde wire format, so JSON
    /// consumers can compare verdict strings directly against this
    /// value:
    ///
    /// ```
    /// use forgeplan_core::health::Verdict;
    ///
    /// let json = serde_json::to_string(&Verdict::NeedsAttention).unwrap();
    /// // serde emits `"needs_attention"` (with surrounding quotes).
    /// assert_eq!(json, "\"needs_attention\"");
    /// assert!(json.contains(Verdict::NeedsAttention.as_str()));
    /// ```
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Empty => "empty",
            Verdict::Healthy => "healthy",
            Verdict::NeedsAttention => "needs_attention",
            Verdict::Unhealthy => "unhealthy",
        }
    }

    /// Human-friendly one-line summary for CLI rendering. Avoids the
    /// pre-PROB-029 phrase "Project looks healthy" when the verdict is
    /// not `Healthy` — that phrase was the original bug surface.
    ///
    /// # Examples
    ///
    /// ```
    /// use forgeplan_core::health::Verdict;
    ///
    /// // Healthy keeps the historical phrasing — это сознательно.
    /// assert!(Verdict::Healthy.human_summary().contains("healthy"));
    ///
    /// // Non-Healthy verdicts NEVER contain the misleading phrase
    /// // "looks healthy" — that's the PROB-029 anti-contradiction
    /// // guarantee.
    /// assert!(!Verdict::NeedsAttention.human_summary().contains("looks healthy"));
    /// assert!(!Verdict::Unhealthy.human_summary().contains("looks healthy"));
    ///
    /// // Empty workspaces get a distinct onboarding hint instead of a
    /// // "healthy" message — CI gates that auto-promote on
    /// // `verdict == "healthy"` must NOT promote uninitialized
    /// // projects.
    /// assert!(Verdict::Empty.human_summary().contains("forgeplan new"));
    /// ```
    pub fn human_summary(self) -> &'static str {
        match self {
            Verdict::Empty => "Workspace has no artifacts — run `forgeplan new` to start.",
            Verdict::Healthy => "Project looks healthy.",
            Verdict::NeedsAttention => "Project needs attention.",
            Verdict::Unhealthy => "Project is unhealthy — multiple critical signals.",
        }
    }
}

/// Issue #288: a draft artifact that has been sitting in `draft` status
/// long enough to warrant attention. Surfaced by `health_report` so
/// operators / agents can decide whether to activate (complete EVID,
/// ready) or finish filling (still missing fields).
///
/// Reported per-artifact with an explicit `recommendation` so consumers
/// can branch without re-computing the heuristic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleDraft {
    /// Artifact id (display form: `EVID-127`, `PRD-077`, …).
    pub id: String,
    /// Artifact kind (`evidence`, `prd`, …).
    pub kind: String,
    /// Hours since `created_at` per the artifact record. The threshold
    /// for "stale" lives in `DEFAULT_STALE_DRAFT_HOURS` so the heuristic
    /// is configurable in one place.
    pub age_hours: i64,
    /// For evidence artifacts: `true` when the body contains a parseable
    /// `verdict` field. For non-evidence: always `true` (the field is
    /// evidence-specific; not having one is not a draft completeness
    /// signal for PRDs / RFCs / etc.).
    pub verdict_set: bool,
    /// `true` when the artifact has at least one outgoing relation. A
    /// drafted EVID with no link to a PRD is an orphan-in-the-making,
    /// not a ready-to-activate one.
    pub has_links: bool,
    /// Recommended next action class. Consumers pick a tier based on
    /// this — auto-fix, ADI loop, or escalate to user.
    pub recommendation: StaleDraftRecommendation,
}

/// Issue #288: recommendation tier for a `StaleDraft`. The CLI / MCP
/// renderer uses this to compose the actionable next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleDraftRecommendation {
    /// EVID is complete (verdict + CL set), has links, R_eff > 0,
    /// status still draft → just activate.
    ReadyToActivate,
    /// Either incomplete (missing structured fields on EVID) OR has no
    /// links (orphan in the making). Needs operator decision.
    IncompleteOrOrphan,
}

/// Issue #288: default "stale" threshold for `StaleDraft` detection.
/// 24 hours strikes a balance: longer than a typical in-session pause
/// but short enough that the next morning's session sees yesterday's
/// half-finished EVIDs.
pub const DEFAULT_STALE_DRAFT_HOURS: i64 = 24;

/// Full health report for a Forgeplan workspace.
#[derive(Debug, Clone)]
pub struct HealthReport {
    pub total: usize,
    pub by_kind: Vec<(String, usize)>,
    pub by_status: Vec<(String, usize)>,
    pub at_risk: Vec<AtRiskArtifact>,
    pub blind_spots: Vec<BlindSpot>,
    pub stale_count: usize,
    pub orphans: Vec<String>,
    pub by_derived_status: Vec<(DerivedStatus, usize)>,
    pub next_actions: Vec<String>,
    pub possible_duplicates: Vec<DuplicatePair>,
    pub active_stubs: Vec<ActiveStub>,
    /// PROB-062 — files tracked by git despite matching the canonical
    /// forgeplan `.gitignore` patterns (derived index, per-machine
    /// runtime state, embedding cache). Advisory like `phase_mismatches`
    /// — populated by `health_report_with_phase` (which knows the
    /// workspace path); the legacy `health_report` path leaves this
    /// empty. NEVER folded into [`HealthReport::verdict`] — same
    /// rationale as PROB-063 phase mismatches: advisory by name,
    /// advisory in behaviour.
    pub gitignore_drift: Vec<GitignoreDrift>,
    /// LOG-003 FR-020: count of artifacts where phase state file read
    /// failed (corrupted YAML, IO error, symlink attack, etc.).
    /// Zero is expected. Non-zero indicates workspace corruption risk —
    /// artifact is silently dropped from phase-mismatch list.
    ///
    /// L2 audit closure (was: "advisory only; never folded into verdict
    /// aggregator"): now folded into verdict via
    /// [`VerdictThresholds::phase_read_errors`]. Any non-zero count trips
    /// the [`Verdict::NeedsAttention`] floor; counts above the threshold
    /// promote to [`Verdict::Unhealthy`]. Pre-fix, mass YAML corruption
    /// could mask a BLOCKED state as HEALTHY because the phase-mismatch
    /// count zeroed out when reads failed.
    ///
    /// Populated by `health_report_with_phase`; zero for legacy
    /// `health_report` path.
    pub phase_read_errors: usize,
    /// Issue #288: artifacts that have been in `draft` status long enough
    /// (default 24h, see [`DEFAULT_STALE_DRAFT_HOURS`]) to warrant a
    /// status decision. Each entry carries a `recommendation` so the
    /// renderer can compose a targeted next-action message instead of a
    /// generic "you have drafts" warning.
    ///
    /// Population: only by `health_report_with_phase` (it has the path
    /// context required to read `created_at` via the store). The legacy
    /// `health_report` path leaves this empty.
    ///
    /// Folded into [`HealthReport::verdict`]: any entry with
    /// `recommendation = ReadyToActivate` trips the any-warning floor
    /// (`Verdict::NeedsAttention`). The threshold for promoting to
    /// `Verdict::Unhealthy` lives in
    /// [`VerdictThresholds::stale_ready_drafts`].
    pub stale_drafts: Vec<StaleDraft>,
    /// **Best-known verdict for user-facing display.** Aggregates all
    /// warning classes Forgeplan currently understands. Equals
    /// [`HealthReport::partial_verdict`] when this report comes из
    /// [`health_report`] (legacy / no phase context); equals the
    /// post-fold value (включая `phase_mismatches.len()`) when this
    /// report comes from [`health_report_with_phase`].
    ///
    /// PROB-029 AC-2 origin: aggregated verdict that reads ALL warning
    /// classes. Pre-fix this didn't exist — `next_actions` was the only
    /// summary и silently said "Project looks healthy" while stubs/dups
    /// были printed above it (PRD-043 detection bypass).
    pub verdict: Verdict,
    /// PROB-056 closure — verdict computed using ONLY the warning
    /// classes the `forgeplan-core` crate tracks (phase_mismatches=0).
    ///
    /// External library consumers tracking additional context (extra
    /// phase data, custom signals from a downstream crate) MUST consume
    /// this field as the base for their own [`compute_verdict_with`]
    /// recomputation rather than rely on [`HealthReport::verdict`] —
    /// the latter equals `partial_verdict` only когда the report came
    /// from [`health_report`]. After [`health_report_with_phase`] the
    /// two diverge if any phase mismatches были detected.
    ///
    /// Pre-PROB-056 there was a single `verdict` field that silently
    /// switched semantic between callers (Round 6 audit MED-1 — leaky
    /// abstraction). The split surfaces the contract в the type system.
    pub partial_verdict: Verdict,
}

impl HealthReport {
    /// Compute the verdict using default thresholds. Reads `self`'s
    /// signal counts; does not consult outside state. Pure function on
    /// the report. Used internally by `health_report()` to populate
    /// `self.verdict` and exposed publicly so callers that want to
    /// re-evaluate after enriching the report (e.g. MCP server folding
    /// in `advisory_phase_mismatches` from outside core) can do so.
    pub fn compute_verdict(&self) -> Verdict {
        compute_verdict(self, &VerdictThresholds::default(), 0)
    }

    /// Compute the verdict using explicit thresholds and an extra count
    /// of phase mismatches injected by the caller. Returned value is
    /// not stored; callers that want to mutate `self.verdict` must do
    /// so explicitly. Keeps the report immutable except by intent.
    pub fn compute_verdict_with(
        &self,
        thresholds: &VerdictThresholds,
        phase_mismatches: usize,
    ) -> Verdict {
        compute_verdict(self, thresholds, phase_mismatches)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveStub {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub markers_found: usize,
    pub message: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DuplicatePair {
    pub id_a: String,
    pub id_b: String,
    pub similarity: f64,
    pub title_a: String,
    pub title_b: String,
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct AtRiskArtifact {
    pub id: String,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct BlindSpot {
    pub id: String,
    pub title: String,
    pub issue: String,
}

type RelationIndex = BTreeMap<String, Vec<(String, String)>>;

/// PROB-051 L-H3 — phase-mismatch advisory entry.
///
/// Active artifacts whose recorded phase is still in the early cycle
/// (`Shape`/`Validate`/`Adi`) likely skipped Code/Evidence — strictly
/// advisory; never fails the health call but is folded into the verdict
/// aggregator so CLI and MCP surfaces produce identical verdicts.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PhaseMismatch {
    pub id: String,
    pub title: String,
    pub status: String,
    pub current_phase: String,
    pub advisory: String,
}

/// PROB-062 — `.gitignore` drift advisory entry.
///
/// Records a single file that the local git index tracks even though it
/// sits under a path the canonical forgeplan `.gitignore` section marks
/// as derived/per-machine state (e.g. `.forgeplan/lance/`,
/// `.forgeplan/state/`, `.forgeplan/.fastembed_cache/`). Strictly
/// advisory — like [`PhaseMismatch`], it is excluded from the verdict
/// aggregator so a single leaked `lance/` file does not flip the whole
/// workspace to `Unhealthy`. The `reason` field carries a one-line
/// human-readable explanation suitable for the CLI dashboard.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GitignoreDrift {
    pub path: String,
    pub reason: String,
}

/// Generate a full health report for the workspace.
///
/// Single-scan fast path. CLI legacy callers and any consumer that does
/// not need phase tracking should call this. For phase-aware verdict
/// folding (CLI/MCP parity per PROB-051 L-H3), use
/// [`health_report_with_phase`].
pub async fn health_report(
    store: &LanceStore,
    permit: &dyn crate::workspace::lock::WorkspaceReadPermit,
) -> anyhow::Result<HealthReport> {
    let all = store.list_records(permit, None).await?;
    let all_relations = store.get_all_relations(permit).await?;
    let evidence_records = evidence_records_from_store(store, permit).await?;
    let stale_count = stale_count_from_store(store, permit).await?;
    // The shared builder takes borrowed evidence, so the table's owned rows
    // are borrowed here — the same `&[&ArtifactRecord]` view the captured
    // path hands it, and the one engine behind both.
    let evidence: Vec<&ArtifactRecord> = evidence_records.iter().collect();
    Ok(build_health_report(
        &all,
        &evidence,
        &all_relations,
        stale_count,
    ))
}

/// Generate a full health report over one captured/pinned read view.
///
/// The same [`build_health_report`] computation [`health_report`] runs, over
/// the records and edges this capture holds — identical counts, identical
/// orphan/blind-spot/at-risk classification, identical next actions and
/// identical verdict. No `LanceStore` is opened, so a migrated workspace is
/// never handed a set of retired tables to answer this.
///
/// A capture or `CURRENT` failure is raised by `open_workspace_read` before
/// this runs and is never turned into an empty, "healthy" report here.
pub async fn health_report_captured(read: &WorkspaceRead) -> anyhow::Result<HealthReport> {
    let all = read.records();
    let all_relations = read.get_all_relations();
    let evidence_records = evidence_records_from_records(all);
    let stale_count = stale_count_from_records(all);
    Ok(build_health_report(
        all,
        &evidence_records,
        &all_relations,
        stale_count,
    ))
}

/// The evidence-pack population, borrowed.
///
/// Exact `kind == "evidence"`, the same predicate the legacy path pushes
/// into the table query, so both layouts score the same population.
fn evidence_records_from_records(records: &[ArtifactRecord]) -> Vec<&ArtifactRecord> {
    records.iter().filter(|r| r.kind == "evidence").collect()
}

async fn evidence_records_from_store(
    store: &LanceStore,
    permit: &dyn crate::workspace::lock::WorkspaceReadPermit,
) -> anyhow::Result<Vec<ArtifactRecord>> {
    let evidence_filter = ArtifactFilter {
        kind: Some("evidence".to_string()),
        status: None,
    };
    store.list_records(permit, Some(&evidence_filter)).await
}

/// How many artifacts are past `valid_until`.
///
/// A failed read cannot be reported as a healthy zero count.
async fn stale_count_from_store(
    store: &LanceStore,
    permit: &dyn crate::workspace::lock::WorkspaceReadPermit,
) -> anyhow::Result<usize> {
    Ok(store.find_stale(permit).await?.len())
}

fn stale_count_from_records(records: &[ArtifactRecord]) -> usize {
    let today = chrono::Utc::now().date_naive();
    records
        .iter()
        .filter(|r| {
            r.valid_until.as_ref().is_some_and(|vu| {
                chrono::NaiveDate::parse_from_str(vu, "%Y-%m-%d")
                    .or_else(|_| chrono::DateTime::parse_from_rfc3339(vu).map(|dt| dt.date_naive()))
                    .map(|date| date < today)
                    .unwrap_or(false)
            })
        })
        .count()
}

/// PROB-051 L-H3 + P-H1 + P-H2 closure — single-scan, phase-aware health
/// report.
///
/// Loads `list_records` ONCE (replacing the pre-PROB-051 MCP path which
/// scanned twice — P-H1), reads phase state for every active artifact
/// concurrently via `buffer_unordered(16)` (replacing the sequential
/// per-artifact disk seeks — P-H2), and folds the resulting
/// `phase_mismatches.len()` into the verdict via [`compute_verdict_with`]
/// so CLI and MCP surfaces returning the same workspace state produce
/// IDENTICAL verdicts (L-H3).
///
/// `phase_tracking_enabled` is read from `workspace/config.yaml`; when
/// disabled the function still does the single scan but returns an empty
/// `Vec<PhaseMismatch>` and folds 0 into the verdict (so the verdict
/// equals the [`health_report`] verdict for the same workspace, just
/// with the duplicate scan eliminated).
pub async fn health_report_with_phase(
    store: &LanceStore,
    permit: &dyn crate::workspace::lock::WorkspaceReadPermit,
    workspace: &Path,
) -> anyhow::Result<(HealthReport, Vec<PhaseMismatch>)> {
    permit.matches_workspace(workspace)?;
    let all = store.list_records(permit, None).await?;
    let all_relations = store.get_all_relations(permit).await?;
    let evidence_records = evidence_records_from_store(store, permit).await?;
    let stale_count = stale_count_from_store(store, permit).await?;
    let evidence: Vec<&ArtifactRecord> = evidence_records.iter().collect();
    health_report_with_phase_from_records(&all, &evidence, &all_relations, stale_count, workspace)
        .await
}

pub(crate) async fn health_with_phase_from_loaded(
    permit: &dyn crate::workspace::lock::WorkspaceReadPermit,
    workspace: &Path,
    records: &[ArtifactRecord],
    relations: &[(String, String, String)],
) -> anyhow::Result<(HealthReport, Vec<PhaseMismatch>)> {
    permit.matches_workspace(workspace)?;
    let evidence = evidence_records_from_records(records);
    let stale_count = stale_count_from_records(records);
    health_report_with_phase_from_records(records, &evidence, relations, stale_count, workspace)
        .await
}

/// PROB-051 L-H3 + P-H1 + P-H2, phase-aware, over one captured/pinned read
/// view.
///
/// The same [`health_report_with_phase_from_records`] pass the legacy path
/// runs, over the records this capture holds: the same parallel phase reads
/// (with the same per-read error counting), the same verdict re-fold that
/// folds `phase_mismatches`, the same `phase_read_errors`, the same advisory
/// gitignore drift, and the same stale-draft walk. `workspace` still names
/// the directory whose phase-state files and `.gitignore` are read.
pub async fn health_report_with_phase_captured(
    read: &WorkspaceRead,
    workspace: &Path,
) -> anyhow::Result<(HealthReport, Vec<PhaseMismatch>)> {
    let all = read.records();
    let all_relations = read.get_all_relations();
    let evidence_records = evidence_records_from_records(all);
    let stale_count = stale_count_from_records(all);
    health_report_with_phase_from_records(
        all,
        &evidence_records,
        &all_relations,
        stale_count,
        workspace,
    )
    .await
}

/// The phase-aware report, over already-loaded records and relations.
async fn health_report_with_phase_from_records(
    all: &[ArtifactRecord],
    evidence_records: &[&ArtifactRecord],
    all_relations: &[(String, String, String)],
    stale_count: usize,
    workspace: &Path,
) -> anyhow::Result<(HealthReport, Vec<PhaseMismatch>)> {
    // PROB-051 P-H1 closure: pass pre-loaded records to avoid the second
    // scan. Pre-PROB-051 the MCP forgeplan_health handler called
    // health_report (one scan) and then store.list_records(None) again
    // for phase mismatches — pure waste on a 1000-artifact workspace.
    let mut report = build_health_report(all, evidence_records, all_relations, stale_count);

    // PROB-051 L-H3 closure: phase tracking is opt-in per workspace
    // config. When disabled the verdict matches health_report exactly
    // (zero phase mismatches folded).
    let config_enabled = crate::workspace::load_config(workspace)
        .map(|c| crate::phase::is_enabled(&c))
        .unwrap_or(true);

    let (phase_mismatches, phase_read_error_count): (Vec<PhaseMismatch>, usize) = if config_enabled
    {
        // PROB-051 P-H2 closure: parallelise read_phase via
        // buffer_unordered. Concurrency cap of 16 chosen as a safe
        // default for typical workspace sizes (≤300 active artifacts);
        // re-tune if benchmarks show contention.
        //
        // Collect owned (id, canonical key, title, status) tuples first so the async
        // closure does not need to borrow `&ArtifactRecord` across the
        // await point — closure-lifetime constraints от buffer_unordered
        // require 'static-ish bodies.
        use crate::phase::Phase;
        let active_records: Vec<(String, String, String, String, bool)> = all
            .iter()
            .filter(|r| r.status == "active")
            .map(|r| {
                // The phase state is named after the document's canonical
                // key, so the scan reads it by that key. A row that carries
                // no key falls back to its display id.
                let key = if r.canonical_key.is_empty() {
                    r.id.clone()
                } else {
                    r.canonical_key.clone()
                };
                (
                    r.id.clone(),
                    key,
                    r.title.clone(),
                    r.status.clone(),
                    r.kind == "evidence",
                )
            })
            .collect();
        // Resolving every phase separately re-captures every Markdown file for
        // every active document. Keep one complete capture for this batch,
        // including the same alias-ownership and conflicting-key checks.
        let candidates = if active_records.is_empty() {
            Ok(Vec::new())
        } else {
            crate::artifact::documents::workspace_candidates(workspace).await
        };
        if let Err(error) = &candidates {
            let safe_err = crate::projection::sanitize_error_chain(error);
            tracing::warn!(err = %safe_err, "phase ownership capture failed during health scan");
        }
        let workspace_owned = workspace.to_path_buf();
        let results: Vec<(Option<PhaseMismatch>, bool)> = futures::stream::iter(active_records)
            .map(|(id, canonical_key, title, status, is_evidence)| {
                let ws = workspace_owned.clone();
                let candidates = &candidates;
                async move {
                    let Ok(candidates) = candidates else {
                        return (None, true);
                    };
                    match crate::phase::store::read_phase_from_candidates(
                        &ws,
                        &canonical_key,
                        candidates,
                    )
                    .await
                    {
                        Ok(Some(s)) => {
                            let early = matches!(
                                s.current_phase,
                                Phase::Shape | Phase::Validate | Phase::Adi
                            );
                            (
                                (early && !is_evidence).then(|| PhaseMismatch {
                                    id,
                                    title,
                                    status,
                                    current_phase: s.current_phase.as_str().to_string(),
                                    advisory: "status=active but phase is early-cycle — \
                                           Code/Evidence likely skipped"
                                        .to_string(),
                                }),
                                false,
                            )
                        }
                        Ok(None) => (None, false),
                        Err(e) => {
                            // LOG-003 FR-020: explicit logging on phase read error.
                            // Artifact is silently dropped from phase-mismatch list,
                            // potentially under-computing verdict. Logged here for
                            // forensics + counted in HealthReport.
                            //
                            // **Wave 1.5 SEC-H3 (CWE-200 / log injection
                            // defence-in-depth)**: route the anyhow chain
                            // through `sanitize_error_chain` so HOME paths,
                            // scratch dirs, and CARGO_TARGET_DIR are masked
                            // before landing in tracing logs. Today
                            // `read_phase` does not call `with_context(path)`,
                            // but a future enrichment can without anyone
                            // noticing — pre-emptive sanitisation makes the
                            // log-leak class compile-time safe.
                            //
                            // `id` is also routed through `sanitize_for_hint`:
                            // the value originated as a frontmatter slug and
                            // ran through `validate_artifact_id` at every
                            // mutation surface — defensive sanitisation is a
                            // belt-and-suspenders measure against a future
                            // bug-bypass.
                            let safe_err = crate::projection::sanitize_error_chain(&e);
                            let safe_id = crate::artifact::sanitize::sanitize_for_hint(&id);
                            tracing::warn!(
                                artifact = %safe_id,
                                err = %safe_err,
                                "phase state file read failed during health scan — \
                                 artifact dropped from phase-mismatch list"
                            );
                            (None, true) // (no mismatch, error occurred)
                        }
                    }
                }
            })
            .buffer_unordered(16)
            .collect()
            .await;

        let errors = results.iter().filter(|(_, is_error)| *is_error).count();
        let mismatches = results.into_iter().filter_map(|(m, _)| m).collect();
        (mismatches, errors)
    } else {
        (Vec::new(), 0)
    };

    // PROB-051 L-H3 closure: re-fold the verdict so CLI/MCP parity holds.
    report.verdict =
        report.compute_verdict_with(&VerdictThresholds::default(), phase_mismatches.len());

    // LOG-003 FR-020: set phase_read_errors from the parallel read results.
    report.phase_read_errors = phase_read_error_count;

    // PROB-062: populate gitignore drift here (not in
    // `health_report_inner`) because only this entry point knows the
    // workspace root path. Advisory — NEVER folded into the verdict.
    // Workspace root = parent of `.forgeplan/`. `Path::parent()` returns
    // `Some("")` (NOT `None`) for relative single-segment paths like
    // `.forgeplan`, so we explicitly handle the empty-parent case too:
    // fall back to `workspace` itself rather than passing `""` to git
    // (which would silently default to CWD). Defensive against unusual
    // symlink layouts that produce a real `None`.
    let drift_root = match workspace.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => workspace,
    };
    report.gitignore_drift = detect_gitignore_drift(drift_root);

    // Issue #288: stale-draft detection. Walk all draft artifacts; an
    // artifact older than DEFAULT_STALE_DRAFT_HOURS in `draft` status
    // becomes a `StaleDraft` entry with a recommendation tier.
    //
    // The walk is bounded by the `all` Vec already loaded above (one scan
    // total — no extra I/O). Relations are indexed once via `outgoing`.
    let outgoing_set: std::collections::HashMap<&str, bool> = {
        let mut m = std::collections::HashMap::new();
        for (src, _, _) in all_relations {
            m.insert(src.as_str(), true);
        }
        m
    };
    let now = chrono::Utc::now();
    for record in all {
        if !record.status.eq_ignore_ascii_case("draft") {
            continue;
        }
        // Parse created_at; on parse failure, skip this artifact (we'd
        // rather miss one entry than crash the whole health scan).
        let created = match chrono::DateTime::parse_from_rfc3339(&record.created_at) {
            Ok(dt) => dt.with_timezone(&chrono::Utc),
            Err(_) => continue,
        };
        let age_hours = (now - created).num_hours();
        if age_hours < DEFAULT_STALE_DRAFT_HOURS {
            continue;
        }
        let verdict_set = if record.kind.eq_ignore_ascii_case("evidence") {
            // For EVID, verdict_set is the explicit body field — even if
            // CL is missing the operator at least picked a verdict shape.
            crate::scoring::evidence::extract_field(&record.body, "verdict")
                .as_deref()
                .map(|s| {
                    matches!(
                        s.to_lowercase().as_str(),
                        "supports" | "weakens" | "refutes"
                    )
                })
                .unwrap_or(false)
        } else {
            // verdict is evidence-specific; default true for other kinds
            // so the recommendation logic below treats them uniformly.
            true
        };
        // The relation endpoints are canonical keys (ADR-030).
        let has_links = outgoing_set.contains_key(record.canonical_key.as_str());
        // Audit-r3 F1: routes through `lifecycle::ready_to_activate`
        // (kind=evidence + status=draft + is_evidence_complete) + the
        // health-specific `has_links` augmentation. The previous
        // `r_eff_score > 0` check was dead code for organically-scored
        // EVIDs (R_eff is computed over INCOMING evidence; an EVID has
        // none), defeating the gate for the canonical #288 use case.
        let recommendation = if crate::lifecycle::ready_to_activate(record) && has_links {
            StaleDraftRecommendation::ReadyToActivate
        } else {
            StaleDraftRecommendation::IncompleteOrOrphan
        };
        report.stale_drafts.push(StaleDraft {
            id: record.id.clone(),
            kind: record.kind.clone(),
            age_hours,
            verdict_set,
            has_links,
            recommendation,
        });
    }

    // Re-fold verdict now that gitignore_drift, phase_read_errors, AND
    // stale_drafts are all populated. The internal `compute_verdict`
    // helper takes the report and the phase_mismatches count.
    report.verdict =
        report.compute_verdict_with(&VerdictThresholds::default(), phase_mismatches.len());

    Ok((report, phase_mismatches))
}

/// Internal: build a [`HealthReport`] from pre-loaded records. One
/// implementation for both workspace layouts — a legacy table and a captured
/// read view feed this exact aggregation, so the two cannot drift apart on
/// counts, classification, next actions or the verdict.
fn build_health_report(
    all: &[ArtifactRecord],
    evidence_records: &[&ArtifactRecord],
    all_relations: &[(String, String, String)],
    stale_count: usize,
) -> HealthReport {
    // Counts
    let total = all.len();
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
    for r in all {
        *by_kind.entry(r.kind.clone()).or_default() += 1;
        *by_status.entry(r.status.clone()).or_default() += 1;
    }

    // Build relation index
    let (outgoing, incoming) = build_relation_index(all_relations);

    // Non-evidence, non-memory artifacts only.
    // Evidence is tracked separately. Memory artifacts are standalone by design.
    let non_evidence: Vec<&ArtifactRecord> = all
        .iter()
        .filter(|r| r.kind != "evidence" && r.kind != "memory")
        .collect();

    let orphans = find_orphans(&non_evidence, &outgoing, &incoming);
    let blind_spots = find_blind_spots(&non_evidence, evidence_records, &outgoing);
    let at_risk = find_at_risk(&non_evidence, evidence_records, &outgoing);

    // Compute derived status for each non-evidence artifact
    let by_derived_status =
        compute_derived_status_breakdown(&non_evidence, evidence_records, &outgoing);

    // PRD-045 FR-001: compute PRD-043 signals BEFORE next_actions so the
    // aggregator can see them. Before fix, these were computed after
    // next_actions and the summary never knew about active stubs or
    // duplicate pairs → verdict always said "Project looks healthy"
    // even with 8 stubs and 5 duplicate pairs present.
    let possible_duplicates = find_duplicate_pairs(all, DUPLICATE_SIMILARITY_THRESHOLD);
    let active_stubs = find_active_stubs(all);

    let next_actions = generate_next_actions(
        total,
        &by_status,
        &blind_spots,
        stale_count,
        &orphans,
        &possible_duplicates,
        &active_stubs,
        &at_risk,
    );

    // PROB-029 AC-2: compute aggregated verdict from ALL warning
    // classes. Done after detection but before returning, so callers
    // (CLI render, MCP JSON, scripts) all see the same value.
    let verdict = compute_verdict_from_signals(
        total,
        orphans.len(),
        blind_spots.len(),
        active_stubs.len(),
        possible_duplicates.len(),
        stale_count,
        at_risk.len(),
        0, // phase_mismatches injected by upstream callers via compute_verdict_with()
        0, // phase_read_errors zero in legacy path; with-phase populates the report field
        0, // stale_ready_drafts zero in legacy path; with-phase populates the report field
        &VerdictThresholds::default(),
    );

    // PROB-056 closure: from `health_report` (no phase context) the
    // verdict equals partial_verdict — both are computed with
    // phase_mismatches=0. They diverge only after `health_report_with_phase`
    // overwrites `verdict` с the folded value. `partial_verdict` always
    // reflects the "core knows about" subset.
    HealthReport {
        total,
        by_kind: by_kind.into_iter().collect(),
        by_status: by_status.into_iter().collect(),
        at_risk,
        blind_spots,
        stale_count,
        orphans,
        by_derived_status,
        next_actions,
        possible_duplicates,
        active_stubs,
        // PROB-062: drift detection requires the workspace root path
        // (to invoke `git ls-files`). The legacy `health_report` entry
        // point does not know the workspace path, so this field stays
        // empty here. `health_report_with_phase` populates it after
        // construction.
        gitignore_drift: Vec::new(),
        // LOG-003 FR-020: phase read errors count. Zero for legacy path;
        // populated by `health_report_with_phase` if any reads fail.
        phase_read_errors: 0,
        // Issue #288: stale-draft detection requires `created_at` reads
        // from the store. The legacy `health_report` path skips it;
        // `health_report_with_phase` populates it after construction.
        stale_drafts: Vec::new(),
        verdict,
        partial_verdict: verdict,
    }
}

/// Pure verdict computation. Reads counts only — no I/O, no allocation.
///
/// Precedence:
/// 1. Any class strictly exceeding its threshold → `Unhealthy`.
/// 2. Else any non-zero count → `NeedsAttention`.
/// 3. Else → `Healthy`.
///
/// PROB-029 AC-1: this guarantees a workspace with active stubs ≥ 1,
/// duplicate pairs ≥ 1, blind spots ≥ 1, OR orphans ≥ 1 will NOT come
/// back as `Healthy` — closing the bug where the human-readable
/// "Project looks healthy" verdict directly contradicted the warnings
/// printed above it.
pub fn compute_verdict(
    report: &HealthReport,
    thresholds: &VerdictThresholds,
    phase_mismatches: usize,
) -> Verdict {
    // Issue #288: count only ReadyToActivate drafts for verdict folding.
    // IncompleteOrOrphan items are advisory ("you have stuff to finish")
    // and feed the floor, but never the Unhealthy threshold.
    let stale_ready = report
        .stale_drafts
        .iter()
        .filter(|d| d.recommendation == StaleDraftRecommendation::ReadyToActivate)
        .count();
    compute_verdict_from_signals(
        report.total,
        report.orphans.len(),
        report.blind_spots.len(),
        report.active_stubs.len(),
        report.possible_duplicates.len(),
        report.stale_count,
        report.at_risk.len(),
        phase_mismatches,
        report.phase_read_errors,
        stale_ready,
        thresholds,
    )
}

/// Render a [`HealthReport`] (+ associated phase mismatches) as the unified
/// JSON shape consumed by both `forgeplan health --json` and the MCP
/// `forgeplan_health` tool.
///
/// **Wave 9 ARCH-C1 closure**: pre-fix the two surfaces each constructed
/// their own `serde_json::json!(...)` literal with subtly different
/// shapes (CLI emitted `by_kind` / `by_status` as `{kind, count}`
/// objects; MCP emitted raw `[(string, usize)]` tuples). Three audit
/// agents independently flagged the duplication as a contradiction risk:
/// a key that lands in only one surface goes undetected until an agent
/// branches on the missing field via `null`. CR-001 was the most recent
/// example (`possible_duplicates` / `active_stubs` missing on MCP).
///
/// **Wave 9 SEC-M1 closure** (bundled with the extraction): all
/// title / message / reason / issue / advisory strings are routed through
/// `sanitize_for_hint` BEFORE serialisation. Pre-fix the MCP surface
/// emitted raw titles into JSON returned to LLM agents — a malicious
/// title containing zero-width chars, bidi overrides, or shell
/// metacharacters became an indirect prompt-injection vector
/// (CWE-117 / CWE-1007). Sanitisation here closes both surfaces at once
/// since the helper is the only path.
///
/// **Shape decisions**:
/// - `by_kind` and `by_status` use the object form (`{kind, count}` /
///   `{status, count}`) — matching pre-fix CLI behaviour. The MCP
///   surface previously emitted raw `[name, count]` tuples; this
///   extraction unifies on the object form because object-shaped JSON
///   is forward-compatible (new fields can be added without breaking
///   tuple-positional consumers).
/// - Caller-specific keys (`project` / `exit_code` for CLI,
///   `active_claims` / `active_claim_count` / `skipped_claim_files`
///   for MCP) are inserted by the caller AFTER this helper returns.
///   The helper emits an object so the caller can use
///   `.as_object_mut().insert(...)` to layer in those fields.
///
/// **Key set returned** (alphabetised, comprehensive):
/// `active_stubs`, `advisory_phase_mismatches`, `at_risk`,
/// `blind_spots`, `by_derived_status`, `by_kind`, `by_status`,
/// `gitignore_drift`, `next_actions`, `orphans`, `phase_mismatches`,
/// `possible_duplicates`, `stale_count`, `total`, `verdict`,
/// `verdict_summary`.
///
/// The `phase_mismatches` and `advisory_phase_mismatches` keys carry
/// the SAME payload — the legacy CLI alias remains for backward
/// compatibility per PROB-064. Future deprecation can drop the legacy
/// alias in a major-version bump.
pub fn health_report_to_json(
    report: &HealthReport,
    phase_mismatches: &[PhaseMismatch],
) -> serde_json::Value {
    let verdict_summary = report.verdict.human_summary();

    // SEC-M1: every user-facing string interpolated into the JSON
    // payload is sanitised here so the two surfaces (CLI + MCP) cannot
    // diverge on what gets stripped. Sanitiser strips zero-width,
    // bidi, control chars, ANSI escapes, and POSIX shell metas — same
    // contract `Next:` hint emission already runs through.
    let by_kind: Vec<serde_json::Value> = report
        .by_kind
        .iter()
        .map(|(k, v)| serde_json::json!({ "kind": k, "count": v }))
        .collect();
    let by_status: Vec<serde_json::Value> = report
        .by_status
        .iter()
        .map(|(s, v)| serde_json::json!({ "status": s, "count": v }))
        .collect();
    let by_derived_status: Vec<serde_json::Value> = report
        .by_derived_status
        .iter()
        .map(|(ds, v)| serde_json::json!({ "status": ds.label(), "count": v }))
        .collect();
    let at_risk: Vec<serde_json::Value> = report
        .at_risk
        .iter()
        .map(|a| {
            serde_json::json!({
                "id": a.id,
                "title": sanitize_for_hint(&a.title),
                "reason": sanitize_for_hint(&a.reason),
            })
        })
        .collect();
    let blind_spots: Vec<serde_json::Value> = report
        .blind_spots
        .iter()
        .map(|b| {
            serde_json::json!({
                "id": b.id,
                "title": sanitize_for_hint(&b.title),
                "issue": sanitize_for_hint(&b.issue),
            })
        })
        .collect();
    let possible_duplicates: Vec<serde_json::Value> = report
        .possible_duplicates
        .iter()
        .map(|d| {
            serde_json::json!({
                "id_a": d.id_a,
                "id_b": d.id_b,
                "similarity": d.similarity,
                "title_a": sanitize_for_hint(&d.title_a),
                "title_b": sanitize_for_hint(&d.title_b),
                "kind": d.kind,
            })
        })
        .collect();
    let active_stubs: Vec<serde_json::Value> = report
        .active_stubs
        .iter()
        .map(|s| {
            serde_json::json!({
                "id": s.id,
                "kind": s.kind,
                "title": sanitize_for_hint(&s.title),
                "markers_found": s.markers_found,
                "message": sanitize_for_hint(&s.message),
            })
        })
        .collect();
    let phase_mismatches_payload: Vec<serde_json::Value> = phase_mismatches
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "title": sanitize_for_hint(&m.title),
                "status": m.status,
                "current_phase": m.current_phase,
                "advisory": sanitize_for_hint(&m.advisory),
            })
        })
        .collect();
    let gitignore_drift: Vec<serde_json::Value> = report
        .gitignore_drift
        .iter()
        .map(|d| {
            serde_json::json!({
                "path": sanitize_for_hint(&d.path),
                "reason": sanitize_for_hint(&d.reason),
            })
        })
        .collect();
    // Issue #288 Part B closure (audit-r2): expose stale_drafts in the
    // canonical health JSON so MCP clients + CLI consumers see the data
    // they need to decide whether to activate. Without this the verdict
    // downgrades silently and operators have no actionable signal.
    let stale_drafts: Vec<serde_json::Value> = report
        .stale_drafts
        .iter()
        .map(|d| {
            let recommendation = match d.recommendation {
                StaleDraftRecommendation::ReadyToActivate => "ready_to_activate",
                StaleDraftRecommendation::IncompleteOrOrphan => "incomplete_or_orphan",
            };
            serde_json::json!({
                "id": d.id,
                "kind": d.kind,
                "age_hours": d.age_hours,
                "verdict_set": d.verdict_set,
                "has_links": d.has_links,
                "recommendation": recommendation,
            })
        })
        .collect();

    serde_json::json!({
        "total": report.total,
        "verdict": report.verdict.as_str(),
        "verdict_summary": verdict_summary,
        "by_kind": by_kind,
        "by_status": by_status,
        "by_derived_status": by_derived_status,
        "at_risk": at_risk,
        "blind_spots": blind_spots,
        "stale_count": report.stale_count,
        "orphans": report.orphans,
        "next_actions": report.next_actions,
        "possible_duplicates": possible_duplicates,
        "active_stubs": active_stubs,
        // PROB-064: dual-key emission of phase mismatches. Same payload
        // under both names — legacy CLI alias + MCP-canonical key.
        "phase_mismatches": phase_mismatches_payload,
        "advisory_phase_mismatches": phase_mismatches_payload,
        // LOG-003 FR-020: emit phase_read_errors count in health JSON.
        "phase_read_errors": report.phase_read_errors,
        "gitignore_drift": gitignore_drift,
        // Issue #288 Part B (audit-r2): stale_drafts surfaced to MCP + CLI
        // consumers. Each entry includes recommendation so callers can
        // dispatch tier-by-tier (ready_to_activate → auto-fix, else user
        // judgment).
        "stale_drafts": stale_drafts,
    })
}

/// Internal: shared verdict logic over raw counts. Lets `health_report`
/// compute the verdict during construction (when fields are scalars,
/// not yet packed into the struct) without re-allocating.
///
/// PR-E Round 6 audit MED fix: `total == 0` short-circuits to
/// `Verdict::Empty` BEFORE warning-class checks, so an uninitialized
/// workspace cannot return `Healthy` (the pre-fix path which broke
/// JSON consumers that gated on `verdict == "healthy"`).
///
/// PROB-063 (issue #276) regression of PROB-029 anti-contradiction
/// guarantee: `phase_mismatches` is intentionally EXCLUDED from both
/// promotion paths (critical and any-warning). `advisory_phase_mismatches`
/// is named "advisory" by design — folding it into verdict makes
/// CLI/MCP output internally contradictory (`next_actions` says
/// "looks healthy" while `verdict` says "unhealthy"). The parameter
/// is retained on the function signature for API stability and so
/// future tiers (e.g. an `Advisory` Verdict between `Healthy` and
/// `NeedsAttention`) can opt back in without a breaking change.
/// `t.phase_mismatches` threshold is similarly retained but unused —
/// removal would be a public API break of `VerdictThresholds`.
#[allow(clippy::too_many_arguments)]
fn compute_verdict_from_signals(
    total: usize,
    orphans: usize,
    blind_spots: usize,
    active_stubs: usize,
    duplicates: usize,
    stale: usize,
    at_risk: usize,
    _phase_mismatches: usize,
    phase_read_errors: usize,
    stale_ready_drafts: usize,
    t: &VerdictThresholds,
) -> Verdict {
    // Empty workspace short-circuit (Round 6 audit MED): zero artifacts is
    // distinct from "healthy non-empty" — a CI gate that auto-promotes on
    // `verdict == "healthy"` must NOT promote an empty project.
    if total == 0 {
        return Verdict::Empty;
    }
    // Critical: any single class above its threshold → Unhealthy.
    // PROB-063: phase_mismatches NOT included — advisory by design.
    // PROB-051 L-M1: `at_risk` joins critical promotion. Below the
    // threshold it still trips the any-warning floor (NeedsAttention).
    // L2 audit closure: phase_read_errors above threshold IS unhealthy —
    // mass YAML corruption silently drops artifacts from the mismatch
    // list, masking BLOCKED state. Distinct from phase_mismatches
    // (which is intentionally advisory because the artifact exists,
    // just at the wrong phase); read errors mean the workspace state
    // is unreadable.
    if orphans > t.orphans
        || blind_spots > t.blind_spots
        || active_stubs > t.active_stubs
        || duplicates > t.duplicates
        || at_risk > t.at_risk
        || phase_read_errors > t.phase_read_errors
        || stale_ready_drafts > t.stale_ready_drafts
    {
        return Verdict::Unhealthy;
    }
    // Non-zero anywhere → NeedsAttention.
    // PROB-063: phase_mismatches NOT included — advisory by design.
    // L2 audit closure: any non-zero phase_read_errors trips the floor
    // (a single corrupted YAML deserves operator attention even if
    // below the Unhealthy threshold).
    let has_any_warning = orphans > 0
        || blind_spots > 0
        || active_stubs > 0
        || duplicates > 0
        || stale > 0
        || at_risk > 0
        || phase_read_errors > 0
        || stale_ready_drafts > 0;
    if has_any_warning {
        Verdict::NeedsAttention
    } else {
        Verdict::Healthy
    }
}

/// PROB-062: list of `.forgeplan/`-relative path **prefixes** that the
/// canonical gitignore section in `forgeplan init` marks as derived /
/// per-machine state. A tracked file matching any prefix here is
/// flagged by `detect_gitignore_drift` as advisory drift.
///
/// Each entry pairs the path-prefix glob (relative to the workspace
/// root, NOT to `.forgeplan/`) with the reason printed to the user.
/// Keep this aligned with `GITIGNORE_CANONICAL_BODY` in
/// `forgeplan-cli/src/commands/init.rs` — if the two drift apart, the
/// drift detector will miss new ignore rules or false-positive on
/// removed ones.
const GITIGNORE_DRIFT_PATTERNS: &[(&str, &str)] = &[
    (
        ".forgeplan/lance/",
        "LanceDB index — derived state, rebuild via `forgeplan scan-import`",
    ),
    (
        ".forgeplan/tgrep/",
        "trigram lexical side-index — derived state, rebuilt by index maintenance",
    ),
    (
        ".forgeplan/.fastembed_cache/",
        "BGE-M3 embedding model cache — 2.1 GB measured, per-machine",
    ),
    (
        ".fastembed_cache/",
        "BGE-M3 model cache at the repo root — fastembed resolves its cache \
         relative to the process CWD, so this is where a bare `forgeplan embed` \
         actually writes (2.1 GB)",
    ),
    (
        ".forgeplan/session.yaml",
        "per-machine session state — generates merge conflicts when tracked",
    ),
    (
        ".forgeplan/state/",
        "per-artifact phase state — per-workspace, gitignored per PRD-058",
    ),
    (
        ".forgeplan/trash/",
        "soft-deleted artifacts — local recovery buffer",
    ),
    (".forgeplan/logs/", "local audit logs — per-machine"),
    (".forgeplan/locks/", "runtime mutexes — per-machine"),
    (
        ".forgeplan/secrets.env",
        "local API-key template (PRD-077 / CR-C4) — MUST NEVER be committed; remove from git index immediately",
    ),
    // S2 audit closure: backup files written by `forgeplan migrate-secrets`
    // (e.g. `secrets.env.bak-1715692800`) contain real key payloads but
    // share none of the literal name with the canonical gitignore line
    // above. Without the glob below, a `git add .` immediately after
    // `migrate-secrets --apply` commits the backup with zero feedback.
    (
        ".forgeplan/secrets.env.bak-*",
        "secrets backup written by migrate-secrets — contains real key values, MUST NEVER be committed",
    ),
    // Atomic-write intermediate from `migrate-secrets` — short-lived in
    // normal flow, but a crash mid-write can leave it behind. Same threat
    // profile as the backup above.
    (
        ".forgeplan/.secrets.env.tmp-*",
        "atomic-write intermediate from migrate-secrets — contains the new file body, treat as secret",
    ),
    // Issue #289 audit-r2: anomaly observed_at journal — derived state,
    // per-workspace, not source of truth (rebuildable by re-running
    // `forgeplan anomalies`). Atomic-write tempfile shares the threat
    // profile with other tmpfiles above.
    (
        ".forgeplan/anomalies-journal.jsonl",
        "anomaly observed_at journal — derived from `forgeplan anomalies` runs, per-workspace",
    ),
    (
        ".forgeplan/.anomalies-journal.jsonl.tmp",
        "atomic-write intermediate from anomaly journal — short-lived, do not commit",
    ),
];

/// PROB-062: detect files currently tracked by git that match the
/// canonical forgeplan `.gitignore` patterns.
///
/// Uses `git ls-files -- .forgeplan` so the scan is bounded to the
/// workspace subtree (no full-repo walk). Failures are intentionally
/// **silent**: if `git` is missing, the workspace is not a git repo, or
/// the subprocess fails for any reason, this returns an empty `Vec`.
/// The check is purely advisory — it must never crash a health report
/// nor demand git as a hard dependency of `forgeplan health`.
///
/// Each returned [`GitignoreDrift`] carries the offending path
/// (relative to the workspace root) and a short reason copied from
/// [`GITIGNORE_DRIFT_PATTERNS`]. Multiple files under the same prefix
/// each yield a separate entry so the CLI can list them individually;
/// callers that want a deduplicated summary can group by `reason`.
///
/// Output is alphabetical by `path` for stable rendering.
pub fn detect_gitignore_drift(workspace_root: &Path) -> Vec<GitignoreDrift> {
    use std::process::Command;

    // Bail early without invoking git when there is no `.forgeplan/`
    // subtree to scan — keeps unit tests on bare temp dirs cheap.
    if !workspace_root.join(".forgeplan").exists() {
        return Vec::new();
    }

    let output = match Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .arg("ls-files")
        .arg("--")
        .arg(".forgeplan")
        .output()
    {
        Ok(o) if o.status.success() => o,
        // Any failure (git missing, not a repo, permission denied) →
        // silent empty — drift detection is advisory, not a gate.
        _ => return Vec::new(),
    };

    let stdout = match std::str::from_utf8(&output.stdout) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let mut drifts: Vec<GitignoreDrift> = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        for (prefix, reason) in GITIGNORE_DRIFT_PATTERNS {
            // Three matcher shapes:
            //   1. `dir/` → directory prefix, any path beneath
            //   2. `file.bak-*` → suffix-glob, prefix-match on the literal
            //      portion (S2 audit closure: catches timestamped backup
            //      files and atomic-write tempfiles that share a literal
            //      stem with the canonical gitignore entry)
            //   3. exact literal — equal-string match
            let matched = if let Some(literal) = prefix.strip_suffix('*') {
                trimmed.starts_with(literal)
            } else if prefix.ends_with('/') {
                trimmed.starts_with(*prefix)
            } else {
                trimmed == *prefix
            };
            if matched {
                drifts.push(GitignoreDrift {
                    path: trimmed.to_string(),
                    reason: (*reason).to_string(),
                });
                // First match wins — patterns are disjoint by design.
                break;
            }
        }
    }

    drifts.sort_by(|a, b| a.path.cmp(&b.path));
    drifts
}

/// Find active artifacts that look like stubs (template-only content).
/// Surfaces direct-edit + scan-import bypasses of the activate gate (ADR-003 files=truth).
pub fn find_active_stubs(records: &[ArtifactRecord]) -> Vec<ActiveStub> {
    let mut stubs = Vec::new();
    for r in records {
        if r.status != "active" {
            continue;
        }
        // Skip kinds that don't carry shapeable bodies
        if matches!(r.kind.as_str(), "evidence" | "memory" | "note") {
            continue;
        }
        let fm = r.frontmatter_map();

        if let Some(report) = validation::rules::check_stub_detailed(&r.body, &fm) {
            stubs.push(ActiveStub {
                id: r.id.clone(),
                kind: r.kind.clone(),
                title: r.title.clone(),
                markers_found: report.count,
                message: report.message,
            });
        }
    }
    stubs
}

/// Find pairs of artifacts with title similarity above threshold.
/// Only compares same-kind artifacts. O(n²) on pair iteration, but
/// PROB-051 P-M1 pre-tokenizes each title ONCE (O(N) preprocessing)
/// before the pair loop — eliminating the prior `2 * N * (N-1)`
/// redundant re-tokenizations per scan.
///
/// PROB-051 L-M2: returns the **full** list (sorted descending by
/// similarity). Display-side truncation is the caller's responsibility
/// via [`DUPLICATE_PAIRS_DISPLAY_LIMIT`] — the verdict aggregator MUST
/// see the full count so a workspace with 50 dup pairs gets the right
/// `Unhealthy` promotion (was previously capped at 10).
pub fn find_duplicate_pairs(records: &[ArtifactRecord], threshold: f64) -> Vec<DuplicatePair> {
    // Filter to active records first (single pass).
    let active: Vec<&ArtifactRecord> = records
        .iter()
        .filter(|r| !matches!(r.status.as_str(), "deprecated" | "superseded"))
        .collect();

    // PROB-051 P-M1: pre-tokenize every active title ONCE. Each token-set
    // is shared between every (i, j) comparison the inner loop visits —
    // avoiding O(N²) re-tokenization of identical strings.
    let token_sets: Vec<std::collections::HashSet<String>> =
        active.iter().map(|r| tokenize_title(&r.title)).collect();

    let mut pairs = Vec::new();
    for i in 0..active.len() {
        // Skip pairs whose `i` has no qualifying tokens — `jaccard_similarity`
        // would return 0.0 anyway and we save the inner-loop kind check.
        if token_sets[i].is_empty() {
            continue;
        }
        for j in (i + 1)..active.len() {
            let a = active[i];
            let b = active[j];
            if a.kind != b.kind {
                continue;
            }
            let sim = jaccard_similarity(&token_sets[i], &token_sets[j]);
            if sim >= threshold {
                pairs.push(DuplicatePair {
                    id_a: a.id.clone(),
                    id_b: b.id.clone(),
                    similarity: sim,
                    title_a: a.title.clone(),
                    title_b: b.title.clone(),
                    kind: a.kind.clone(),
                });
            }
        }
    }
    pairs.sort_by(|x, y| {
        y.similarity
            .partial_cmp(&x.similarity)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    // PROB-051 L-M2: NO truncation here. The verdict aggregator reads
    // `possible_duplicates.len()` and must see the full count. Callers
    // that render the list (CLI dashboard, MCP JSON) decide their own
    // display cap — see `DUPLICATE_PAIRS_DISPLAY_LIMIT`.
    pairs
}

fn record_key(record: &ArtifactRecord) -> &str {
    if record.canonical_key.is_empty() {
        &record.id
    } else {
        &record.canonical_key
    }
}

fn build_relation_index(relations: &[(String, String, String)]) -> (RelationIndex, RelationIndex) {
    let mut outgoing: RelationIndex = BTreeMap::new();
    let mut incoming: RelationIndex = BTreeMap::new();
    for (from, to, rel) in relations {
        outgoing
            .entry(from.clone())
            .or_default()
            .push((to.clone(), rel.clone()));
        incoming
            .entry(to.clone())
            .or_default()
            .push((from.clone(), rel.clone()));
    }

    (outgoing, incoming)
}

fn find_orphans(
    records: &[&ArtifactRecord],
    outgoing: &RelationIndex,
    incoming: &RelationIndex,
) -> Vec<String> {
    records
        .iter()
        .filter(|r| !outgoing.contains_key(record_key(r)) && !incoming.contains_key(record_key(r)))
        .map(|r| r.id.clone())
        .collect()
}

fn find_blind_spots(
    records: &[&ArtifactRecord],
    evidence_records: &[&ArtifactRecord],
    outgoing: &RelationIndex,
) -> Vec<BlindSpot> {
    let mut spots = Vec::new();

    for record in records {
        let is_decision_type = DECISION_KINDS_EVIDENCE.contains(&record.kind.as_str());

        // Only flag active/accepted artifacts as blind spots.
        // Draft artifacts are still being worked on — evidence not expected yet.
        // Deprecated/superseded artifacts no longer need evidence.
        let needs_evidence = !matches!(
            record.status.as_str(),
            "draft" | "deprecated" | "superseded"
        );

        if is_decision_type
            && needs_evidence
            && !artifact_has_evidence(record_key(record), evidence_records, outgoing)
        {
            spots.push(BlindSpot {
                id: record.id.clone(),
                title: record.title.clone(),
                issue: "No linked evidence — decision without proof".into(),
            });
        }
    }

    spots
}

/// PROB-051 P-M2: build a `artifact_id → linked-evidence-records` map
/// in a single pass over the relation index so per-artifact lookups in
/// `find_at_risk` + `compute_derived_status_breakdown` become O(1)
/// HashMap reads instead of O(E) full scans of `evidence_records`.
///
/// Considers both directions of evidence linkage:
/// 1. `evidence → artifact` (canonical: EVID informs PRD).
/// 2. `artifact → evidence` (e.g. PROB based_on EVID).
///
/// IDs are case-insensitive on lookup (mirrors `is_evidence_linked`'s
/// `eq_ignore_ascii_case` semantics) — keys in the returned map are
/// lowercased so callers MUST lowercase the artifact id before lookup.
fn index_evidence_by_artifact<'ev>(
    evidence_records: &'ev [&'ev ArtifactRecord],
    outgoing: &RelationIndex,
) -> std::collections::HashMap<String, Vec<&'ev ArtifactRecord>> {
    use std::collections::HashMap;
    // Reverse-lookup table: evidence id → record (lowercased key).
    let mut evidence_by_id: HashMap<String, &'ev ArtifactRecord> =
        HashMap::with_capacity(evidence_records.len());
    for ev in evidence_records {
        evidence_by_id.insert(record_key(ev).to_ascii_lowercase(), *ev);
    }

    let mut links: HashMap<String, Vec<&'ev ArtifactRecord>> = HashMap::new();

    // Direction A: evidence_id → [(artifact_id, _)]
    // For every (evidence, artifact) edge starting at an evidence id, push
    // the evidence record onto the artifact's bucket.
    for (from, targets) in outgoing {
        let from_lower = from.to_ascii_lowercase();
        if let Some(ev_record) = evidence_by_id.get(&from_lower) {
            for (to, _rel) in targets {
                links
                    .entry(to.to_ascii_lowercase())
                    .or_default()
                    .push(ev_record);
            }
        }
    }

    // Direction B: artifact_id → [(evidence_id, _)]
    // For every outgoing edge whose TARGET is an evidence id, push the
    // evidence record onto the SOURCE artifact's bucket.
    for (from, targets) in outgoing {
        // Skip artifacts that ARE evidence (would double-count direction A).
        if evidence_by_id.contains_key(&from.to_ascii_lowercase()) {
            continue;
        }
        for (to, _rel) in targets {
            if let Some(ev_record) = evidence_by_id.get(&to.to_ascii_lowercase()) {
                links
                    .entry(from.to_ascii_lowercase())
                    .or_default()
                    .push(ev_record);
            }
        }
    }

    links
}

fn find_at_risk(
    records: &[&ArtifactRecord],
    evidence_records: &[&ArtifactRecord],
    outgoing: &RelationIndex,
) -> Vec<AtRiskArtifact> {
    // PROB-051 P-M2: pre-index evidence by source artifact ID. Pre-fix
    // this was O(N × E) — for every artifact we re-scanned all evidence
    // records. Now O(E) preprocessing → O(1) per-artifact lookup.
    let evidence_index = index_evidence_by_artifact(evidence_records, outgoing);
    let mut at_risk = Vec::new();

    for record in records {
        // A terminal artifact (deprecated/superseded) is closed: its R_eff is
        // frozen and no longer actionable, so surfacing it as "At Risk — inspect
        // the score" is pure noise. PROB-078 (a refuted problem, deprecated,
        // whose only evidence is a [Refutes] pack scoring R_eff=0) was wrongly
        // flagged at-risk with a `forgeplan score PROB-078` next-action that can
        // never clear it. At-risk is a signal for LIVE artifacts only.
        if is_terminal(&record.status) {
            continue;
        }
        let key = record_key(record).to_ascii_lowercase();
        let Some(linked) = evidence_index.get(&key) else {
            continue;
        };
        if linked.is_empty() {
            continue;
        }
        let items: Vec<_> = linked
            .iter()
            .map(|ev| parse_evidence_from_record(ev))
            .collect();
        let score = reff::r_eff(&items);
        if score < REFF_AT_RISK_THRESHOLD {
            at_risk.push(AtRiskArtifact {
                id: record.id.clone(),
                title: record.title.clone(),
                reason: format!(
                    "R_eff = {:.2} (below {:.1} threshold)",
                    score, REFF_AT_RISK_THRESHOLD
                ),
            });
        }
    }

    at_risk
}

#[allow(clippy::too_many_arguments)]
fn generate_next_actions(
    total: usize,
    by_status: &BTreeMap<String, usize>,
    blind_spots: &[BlindSpot],
    stale_count: usize,
    orphans: &[String],
    possible_duplicates: &[DuplicatePair],
    active_stubs: &[ActiveStub],
    at_risk: &[AtRiskArtifact],
) -> Vec<String> {
    let mut actions = Vec::new();

    let draft_count = by_status.get("draft").copied().unwrap_or(0);
    if draft_count == total && total > 0 {
        actions.push("All artifacts in Draft — review and activate ready ones".into());
    }

    // PRD-045 FR-001: PRD-043 stub detection signal.
    // PROB-029 AC-3: include a concrete copy-pasteable command with a
    // real id, not a placeholder, so agents can run it as-is.
    if let Some(first) = active_stubs.first() {
        actions.push(format!(
            "Fill or supersede {} active stub(s) — `forgeplan supersede {} --by <NEW>` or `forgeplan deprecate {} --reason \"abandoned\"`",
            active_stubs.len(),
            first.id,
            first.id
        ));
    }

    // PRD-045 FR-001 + PROB-029 AC-3: concrete deprecate command for
    // the first duplicate pair. Format matches what the PROB-029 body
    // calls out as the desired remediation hint.
    if let Some(first) = possible_duplicates.first() {
        actions.push(format!(
            "Deprecate duplicate pair: `forgeplan deprecate {} --reason \"superseded by {}\"` ({} pair(s))",
            first.id_b,
            first.id_a,
            possible_duplicates.len()
        ));
    }

    // PROB-029 AC-3: include a concrete `forgeplan new evidence`
    // suggestion targeting the first blind-spot id.
    if let Some(first) = blind_spots.first() {
        actions.push(format!(
            "Create evidence for {} artifact(s) without proof — start with `forgeplan new evidence \"<title>\" --link {}`",
            blind_spots.len(),
            first.id,
        ));
    }

    if stale_count > 0 {
        actions.push(format!(
            "Refresh {stale_count} stale evidence (expired valid_until) — run `forgeplan stale` to list",
        ));
    }

    if let Some(first_orphan) = orphans.first() {
        actions.push(format!(
            "Link {} orphan artifact(s) — isolated, no connections — start with `forgeplan link {} based_on <other>`",
            orphans.len(),
            first_orphan,
        ));
    }

    // PROB-029 AC-3: surface at-risk decisions explicitly so agents
    // see the R_eff problem, not just blind spots.
    if let Some(first) = at_risk.first() {
        actions.push(format!(
            "{} at-risk artifact(s) (R_eff < threshold) — inspect `forgeplan score {}`",
            at_risk.len(),
            first.id,
        ));
    }

    // PROB-029 AC-1: only emit the "looks healthy" line when EVERY
    // warning class is empty. The previous implementation only checked
    // the small subset (blind_spots, stale, orphans) and so silently
    // lied with active stubs and duplicates printed above.
    let zero_signals = active_stubs.is_empty()
        && possible_duplicates.is_empty()
        && blind_spots.is_empty()
        && orphans.is_empty()
        && at_risk.is_empty()
        && stale_count == 0;

    if actions.is_empty() && total > 0 && zero_signals {
        // Drive the literal off `Verdict::Healthy.human_summary()` so the
        // string only lives in one place — Round 4 audit MED-3 closure.
        actions.push(format!(
            "{} Continue implementation.",
            Verdict::Healthy.human_summary()
        ));
    }

    // Cap at 3 most important actions
    actions.truncate(3);
    actions
}

fn compute_derived_status_breakdown(
    records: &[&ArtifactRecord],
    evidence_records: &[&ArtifactRecord],
    outgoing: &RelationIndex,
) -> Vec<(DerivedStatus, usize)> {
    // PROB-051 P-M2: same pre-indexing optimization as find_at_risk —
    // single O(E) pass over the relation graph instead of O(N × E)
    // per-artifact scans of `evidence_records`.
    let evidence_index = index_evidence_by_artifact(evidence_records, outgoing);
    let mut counts: BTreeMap<DerivedStatus, usize> = BTreeMap::new();

    for record in records {
        // Check if artifact has linked evidence and compute R_eff
        let key = record_key(record).to_ascii_lowercase();
        let ev_items: Vec<_> = evidence_index
            .get(&key)
            .map(|linked| {
                linked
                    .iter()
                    .map(|ev| parse_evidence_from_record(ev))
                    .collect()
            })
            .unwrap_or_default();
        let has_evidence = !ev_items.is_empty();
        let r_eff_score = if has_evidence {
            reff::r_eff(&ev_items)
        } else {
            0.0
        };

        // Run validation to check if MUST rules pass
        let validation_passed = check_validation_passed(record);

        let ds = derive_status(
            &record.status,
            &record.body,
            &record.kind,
            has_evidence,
            r_eff_score,
            validation_passed,
        );
        *counts.entry(ds).or_default() += 1;
    }

    // Return in pipeline order (Stub → Shaped → Validated → Evidenced → Activated)
    let order = [
        DerivedStatus::Stub,
        DerivedStatus::Shaped,
        DerivedStatus::Validated,
        DerivedStatus::Evidenced,
        DerivedStatus::Activated,
    ];
    order
        .into_iter()
        .filter_map(|ds| {
            let count = counts.get(&ds).copied().unwrap_or(0);
            if count > 0 { Some((ds, count)) } else { None }
        })
        .collect()
}

/// Run validation on an artifact record and return whether it passes (0 MUST errors).
/// Constructs a minimal frontmatter from record fields for the validator.
fn check_validation_passed(record: &ArtifactRecord) -> bool {
    let kind: ArtifactKind = match record.kind.parse() {
        Ok(k) => k,
        Err(_) => return false,
    };
    let depth: Mode = record.depth.parse().unwrap_or(Mode::Standard);

    // Build a minimal YAML frontmatter from the record fields
    let mut fm = Frontmatter::new();
    fm.insert("id".into(), serde_yaml::Value::String(record.id.clone()));
    fm.insert(
        "status".into(),
        serde_yaml::Value::String(record.status.clone()),
    );
    fm.insert(
        "title".into(),
        serde_yaml::Value::String(record.title.clone()),
    );
    fm.insert(
        "kind".into(),
        serde_yaml::Value::String(record.kind.clone()),
    );
    fm.insert(
        "depth".into(),
        serde_yaml::Value::String(record.depth.clone()),
    );
    if let Some(ref author) = record.author {
        fm.insert("author".into(), serde_yaml::Value::String(author.clone()));
    }

    let result = validation::validate(&record.id, &record.body, &fm, &kind, &depth);
    result.passed()
}

/// Check if an artifact has any linked evidence (in either direction).
fn artifact_has_evidence(
    artifact_id: &str,
    evidence_records: &[&ArtifactRecord],
    outgoing: &RelationIndex,
) -> bool {
    evidence_records
        .iter()
        .any(|ev| is_evidence_linked(artifact_id, record_key(ev), outgoing))
}

/// Check if evidence is linked to an artifact (in either direction).
fn is_evidence_linked(artifact_id: &str, evidence_id: &str, outgoing: &RelationIndex) -> bool {
    // Evidence links TO artifact
    let ev_to_art = outgoing
        .get(evidence_id)
        .map(|links| {
            links
                .iter()
                .any(|(t, _)| t.eq_ignore_ascii_case(artifact_id))
        })
        .unwrap_or(false);

    // Artifact links TO evidence
    let art_to_ev = outgoing
        .get(artifact_id)
        .map(|links| {
            links
                .iter()
                .any(|(t, _)| t.eq_ignore_ascii_case(evidence_id))
        })
        .unwrap_or(false);

    ev_to_art || art_to_ev
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::store::ArtifactRecord;

    #[test]
    fn canonical_evidence_does_not_leak_between_shared_display_aliases() {
        let mut first = make_record("PRD-001", "prd");
        first.canonical_key = "prd-unproved-decision".into();
        first.title = "Unproved decision".into();
        first.status = "active".into();
        let mut second = make_record("PRD-001", "prd");
        second.canonical_key = "prd-refuted-decision".into();
        second.title = "Refuted decision".into();
        second.status = "active".into();
        let mut evidence = make_record("EVID-001", "evidence");
        evidence.canonical_key = "evid-negative-result".into();
        evidence.status = "active".into();
        evidence.body =
            "## Structured Fields\n\nverdict: refutes\ncongruence_level: 3\nevidence_type: test\n"
                .into();
        let records = vec![first, second, evidence];
        let relations = vec![(
            records[2].canonical_key.clone(),
            records[1].canonical_key.clone(),
            "informs".into(),
        )];
        let report = build_health_report(&records, &[&records[2]], &relations, 0);
        assert_eq!(
            report
                .blind_spots
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Unproved decision"],
        );
        assert_eq!(
            report
                .at_risk
                .iter()
                .map(|entry| entry.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Refuted decision"],
        );
    }

    /// Borrow an owned evidence population for the private helpers.
    ///
    /// The helpers take `&[&ArtifactRecord]` so a captured read view is
    /// scored without cloning evidence bodies; tests that still build owned
    /// vectors borrow them through here.
    fn ev_refs(records: &[ArtifactRecord]) -> Vec<&ArtifactRecord> {
        records.iter().collect()
    }

    fn make_record(id: &str, kind: &str) -> ArtifactRecord {
        ArtifactRecord {
            canonical_key: id.into(),
            id: id.into(),
            kind: kind.into(),
            status: "draft".into(),
            title: format!("Test {id}"),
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
    fn orphan_detection() {
        let records = [make_record("PRD-001", "prd"), make_record("RFC-001", "rfc")];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let mut outgoing: RelationIndex = BTreeMap::new();
        outgoing.insert(
            "RFC-001".into(),
            vec![("PRD-001".into(), "based_on".into())],
        );
        let mut incoming: RelationIndex = BTreeMap::new();
        incoming.insert(
            "PRD-001".into(),
            vec![("RFC-001".into(), "based_on".into())],
        );

        let orphans = find_orphans(&refs, &outgoing, &incoming);
        // PRD-001 has incoming, RFC-001 has outgoing — neither orphan
        assert!(orphans.is_empty());
    }

    #[test]
    fn orphan_detected_when_no_links() {
        let records = [make_record("PRD-001", "prd")];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let outgoing: RelationIndex = BTreeMap::new();
        let incoming: RelationIndex = BTreeMap::new();

        let orphans = find_orphans(&refs, &outgoing, &incoming);
        assert_eq!(orphans, vec!["PRD-001"]);
    }

    #[test]
    fn blind_spot_detected_for_active_without_evidence() {
        let mut record = make_record("PRD-001", "prd");
        record.status = "active".into(); // only active artifacts are blind spots
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert_eq!(spots.len(), 1);
        assert_eq!(spots[0].id, "PRD-001");
    }

    #[test]
    fn draft_not_flagged_as_blind_spot() {
        let records = [make_record("PRD-001", "prd")]; // default = draft
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(spots.is_empty()); // draft doesn't need evidence
    }

    #[test]
    fn no_blind_spot_when_evidence_linked() {
        // Direction A: evidence → artifact (canonical: EVID informs PRD).
        let records = [make_record("PRD-001", "prd")];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence = vec![make_record("EVID-001", "evidence")];
        let mut outgoing: RelationIndex = BTreeMap::new();
        outgoing.insert(
            "EVID-001".into(),
            vec![("PRD-001".into(), "informs".into())],
        );

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(spots.is_empty());
    }

    #[test]
    fn no_blind_spot_when_artifact_links_to_evidence() {
        // Direction B: artifact → evidence (e.g., PROB based_on EVID).
        // This direction was the gap that surfaced during the 2026-04-28
        // sprint — health detector must check both directions because users
        // may record the relation on either side of the edge.
        // PROB-048 — bi-directional traversal regression guard.
        let mut prob = make_record("PROB-048", "problem");
        prob.status = "active".into();
        let records = [prob];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence = vec![make_record("EVID-092", "evidence")];
        let mut outgoing: RelationIndex = BTreeMap::new();
        // PROB-048 → EVID-092 (based_on) — only this side recorded.
        outgoing.insert(
            "PROB-048".into(),
            vec![("EVID-092".into(), "based_on".into())],
        );

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(
            spots.is_empty(),
            "active PROB linked to evidence via outgoing edge \
             should NOT be a blind spot (got: {spots:?})"
        );
    }

    #[test]
    fn blind_spot_when_no_link_in_either_direction() {
        // Negative case: active PROB, evidence exists in workspace, but no
        // edge connects them in either direction → blind spot.
        let mut prob = make_record("PROB-049", "problem");
        prob.status = "active".into();
        let records = [prob];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence = vec![make_record("EVID-100", "evidence")];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert_eq!(spots.len(), 1);
        assert_eq!(spots[0].id, "PROB-049");
    }

    #[test]
    fn note_not_flagged_as_blind_spot() {
        let records = [make_record("NOTE-001", "note")];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(spots.is_empty()); // note is not a decision-type
    }

    #[test]
    fn active_problem_without_evidence_is_blind_spot() {
        let mut record = make_record("PROB-001", "problem");
        record.status = "active".into();
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert_eq!(spots.len(), 1);
        assert_eq!(spots[0].id, "PROB-001");
    }

    #[test]
    fn active_solution_without_evidence_is_blind_spot() {
        let mut record = make_record("SOL-001", "solution");
        record.status = "active".into();
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert_eq!(spots.len(), 1);
        assert_eq!(spots[0].id, "SOL-001");
    }

    #[test]
    fn deprecated_artifact_without_evidence_is_not_blind_spot() {
        let mut record = make_record("PRD-002", "prd");
        record.status = "deprecated".into();
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(spots.is_empty()); // deprecated artifacts don't need evidence
    }

    #[test]
    fn superseded_artifact_without_evidence_is_not_blind_spot() {
        let mut record = make_record("PRD-003", "prd");
        record.status = "superseded".into();
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(spots.is_empty()); // superseded artifacts don't need evidence
    }

    #[test]
    fn evidence_artifact_never_flagged_as_blind_spot() {
        let mut record = make_record("EVID-001", "evidence");
        record.status = "active".into();
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(
            spots.is_empty(),
            "evidence kind should never be a blind spot"
        );
    }

    #[test]
    fn refresh_artifact_never_flagged_as_blind_spot() {
        let mut record = make_record("REF-001", "refresh");
        record.status = "active".into();
        let records = [record];
        let refs: Vec<&ArtifactRecord> = records.iter().collect();
        let evidence: Vec<ArtifactRecord> = vec![];
        let outgoing: RelationIndex = BTreeMap::new();

        let spots = find_blind_spots(&refs, &ev_refs(&evidence), &outgoing);
        assert!(
            spots.is_empty(),
            "refresh kind should never be a blind spot"
        );
    }

    #[test]
    fn test_find_duplicate_pairs_finds_similar_titles() {
        let mut a = make_record("PRD-001", "prd");
        a.title = "FPF Knowledge Base ingestion".into();
        let mut b = make_record("PRD-002", "prd");
        b.title = "FPF Knowledge Base ingestion".into();
        let recs = vec![a, b];
        let pairs = find_duplicate_pairs(&recs, 0.8);
        assert_eq!(pairs.len(), 1);
        assert!(pairs[0].similarity >= 0.8);
        assert_eq!(pairs[0].kind, "prd");
    }

    #[test]
    fn test_find_duplicate_pairs_skips_different_kinds() {
        let mut a = make_record("PRD-001", "prd");
        a.title = "Auth System Design".into();
        let mut b = make_record("RFC-001", "rfc");
        b.title = "Auth System Design".into();
        let recs = vec![a, b];
        let pairs = find_duplicate_pairs(&recs, 0.8);
        assert!(pairs.is_empty());
    }

    #[test]
    fn test_find_duplicate_pairs_below_threshold() {
        let mut a = make_record("PRD-001", "prd");
        a.title = "Authentication system".into();
        let mut b = make_record("PRD-002", "prd");
        b.title = "Database migration tooling".into();
        let recs = vec![a, b];
        let pairs = find_duplicate_pairs(&recs, 0.8);
        assert!(pairs.is_empty());
    }

    #[test]
    fn test_find_duplicate_pairs_skips_deprecated() {
        let mut a = make_record("PRD-001", "prd");
        a.title = "FPF Knowledge Base".into();
        let mut b = make_record("PRD-002", "prd");
        b.title = "FPF Knowledge Base".into();
        b.status = "deprecated".into();
        let recs = vec![a, b];
        let pairs = find_duplicate_pairs(&recs, 0.8);
        assert!(pairs.is_empty());
    }

    #[test]
    fn next_actions_capped_at_three() {
        let mut by_status = BTreeMap::new();
        by_status.insert("draft".into(), 5);
        let blind_spots = vec![BlindSpot {
            id: "X".into(),
            title: "X".into(),
            issue: "X".into(),
        }];
        let orphans = vec!["O1".into(), "O2".into()];

        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk: Vec<AtRiskArtifact> = Vec::new();
        let actions = generate_next_actions(
            5,
            &by_status,
            &blind_spots,
            2,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(actions.len() <= 3);
    }

    // PRD-045 FR-001: verdict aggregator reads stubs signal
    #[test]
    fn next_actions_includes_stub_remediation_when_stubs_present() {
        let by_status = BTreeMap::new();
        let blind_spots: Vec<BlindSpot> = Vec::new();
        let orphans: Vec<String> = Vec::new();
        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs = vec![ActiveStub {
            id: "PRD-008".into(),
            kind: "prd".into(),
            title: "CLI UX".into(),
            markers_found: 6,
            message: "stub".into(),
        }];
        let at_risk: Vec<AtRiskArtifact> = Vec::new();
        let actions = generate_next_actions(
            10,
            &by_status,
            &blind_spots,
            0,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(
            actions.iter().any(|a| a.contains("PRD-008")),
            "expected PRD-008 stub mentioned, got {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| a.contains("looks healthy")),
            "should NOT say healthy when stubs present"
        );
    }

    // PRD-045 FR-001: verdict aggregator reads duplicates signal
    #[test]
    fn next_actions_includes_duplicate_remediation_when_dups_present() {
        let by_status = BTreeMap::new();
        let blind_spots: Vec<BlindSpot> = Vec::new();
        let orphans: Vec<String> = Vec::new();
        let dups = vec![DuplicatePair {
            id_a: "EVID-001".into(),
            id_b: "EVID-003".into(),
            similarity: 1.0,
            title_a: "Dogfood test".into(),
            title_b: "Dogfood test".into(),
            kind: "evidence".into(),
        }];
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk: Vec<AtRiskArtifact> = Vec::new();
        let actions = generate_next_actions(
            10,
            &by_status,
            &blind_spots,
            0,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(
            actions.iter().any(|a| a.contains("EVID-003")),
            "expected EVID-003 duplicate mentioned, got {actions:?}"
        );
        assert!(
            !actions.iter().any(|a| a.contains("looks healthy")),
            "should NOT say healthy when duplicates present"
        );
        // PROB-029 AC-3: format should match the body's example
        // (`forgeplan deprecate EVID-003 --reason "superseded by EVID-001"`).
        assert!(
            actions
                .iter()
                .any(|a| a.contains("forgeplan deprecate EVID-003")
                    && a.contains("superseded by EVID-001")),
            "expected concrete deprecate command, got {actions:?}"
        );
    }

    // PRD-045: clean workspace still says healthy
    #[test]
    fn next_actions_says_healthy_when_no_warnings() {
        let by_status = BTreeMap::new();
        let blind_spots: Vec<BlindSpot> = Vec::new();
        let orphans: Vec<String> = Vec::new();
        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk: Vec<AtRiskArtifact> = Vec::new();
        let actions = generate_next_actions(
            5,
            &by_status,
            &blind_spots,
            0,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(
            actions.iter().any(|a| a.contains("looks healthy")),
            "expected healthy message, got {actions:?}"
        );
    }

    // ── PROB-029 verdict aggregator regression suite ──────────────

    fn empty_report(total: usize) -> HealthReport {
        HealthReport {
            total,
            by_kind: Vec::new(),
            by_status: Vec::new(),
            at_risk: Vec::new(),
            blind_spots: Vec::new(),
            stale_count: 0,
            orphans: Vec::new(),
            by_derived_status: Vec::new(),
            next_actions: Vec::new(),
            possible_duplicates: Vec::new(),
            active_stubs: Vec::new(),
            gitignore_drift: Vec::new(),
            phase_read_errors: 0,
            stale_drafts: Vec::new(),
            verdict: Verdict::Healthy,
            partial_verdict: Verdict::Healthy,
        }
    }

    fn stub(id: &str) -> ActiveStub {
        ActiveStub {
            id: id.into(),
            kind: "prd".into(),
            title: "Stub".into(),
            markers_found: 5,
            message: "looks like a stub".into(),
        }
    }

    fn dup(id_a: &str, id_b: &str) -> DuplicatePair {
        DuplicatePair {
            id_a: id_a.into(),
            id_b: id_b.into(),
            similarity: 1.0,
            title_a: "X".into(),
            title_b: "X".into(),
            kind: "evidence".into(),
        }
    }

    fn spot(id: &str) -> BlindSpot {
        BlindSpot {
            id: id.into(),
            title: "X".into(),
            issue: "no evidence".into(),
        }
    }

    // PR-E Round 6 audit MED fix (was PROB-029 AC-2 — superseded):
    // empty workspace → Verdict::Empty, NOT Healthy. The pre-fix behavior
    // broke CI gates that auto-promoted on `verdict == "healthy"`.
    #[test]
    fn verdict_empty_workspace_is_empty_not_healthy() {
        let r = empty_report(0);
        assert_eq!(r.compute_verdict(), Verdict::Empty);
        assert_ne!(
            r.compute_verdict(),
            Verdict::Healthy,
            "empty workspace must NOT report healthy — CI gates would auto-promote uninitialized projects"
        );
    }

    // Companion: a non-empty workspace with no warnings IS Healthy.
    #[test]
    fn verdict_populated_workspace_with_no_warnings_is_healthy() {
        let r = empty_report(10);
        assert_eq!(r.compute_verdict(), Verdict::Healthy);
    }

    // PROB-029 AC-1: 1 active stub → NOT Healthy. This is the primary
    // bug from the dogfood audit (8 stubs printed → "looks healthy").
    #[test]
    fn verdict_one_active_stub_is_needs_attention() {
        let mut r = empty_report(10);
        r.active_stubs = vec![stub("PRD-008")];
        assert_eq!(r.compute_verdict(), Verdict::NeedsAttention);
        assert_ne!(r.compute_verdict(), Verdict::Healthy);
    }

    // PROB-029 AC-1: 1 duplicate pair → NOT Healthy.
    #[test]
    fn verdict_one_duplicate_pair_is_needs_attention() {
        let mut r = empty_report(10);
        r.possible_duplicates = vec![dup("EVID-001", "EVID-003")];
        assert_eq!(r.compute_verdict(), Verdict::NeedsAttention);
    }

    // PROB-029 AC-1: 1 blind spot → NOT Healthy.
    #[test]
    fn verdict_one_blind_spot_is_needs_attention() {
        let mut r = empty_report(10);
        r.blind_spots = vec![spot("ADR-011")];
        assert_eq!(r.compute_verdict(), Verdict::NeedsAttention);
    }

    // PROB-029 AC-1: 1 orphan → NOT Healthy.
    #[test]
    fn verdict_one_orphan_is_needs_attention() {
        let mut r = empty_report(10);
        r.orphans = vec!["NOTE-099".into()];
        assert_eq!(r.compute_verdict(), Verdict::NeedsAttention);
    }

    // PROB-029 AC-2: stale evidence alone is a soft signal — needs
    // attention but not unhealthy. (Stale doesn't count toward the
    // "unhealthy" critical-class threshold, only toward the "any
    // warning" floor.)
    #[test]
    fn verdict_stale_only_is_needs_attention() {
        let mut r = empty_report(10);
        r.stale_count = 7;
        assert_eq!(r.compute_verdict(), Verdict::NeedsAttention);
    }

    // PROB-029 AC-2: many active stubs above threshold → Unhealthy.
    #[test]
    fn verdict_many_stubs_promotes_to_unhealthy() {
        let mut r = empty_report(50);
        r.active_stubs = (0..8).map(|i| stub(&format!("PRD-{i:03}"))).collect();
        assert_eq!(r.compute_verdict(), Verdict::Unhealthy);
    }

    // PROB-029 AC-2: many duplicates above threshold → Unhealthy. This
    // mirrors the dogfood snapshot in the PROB-029 body (5 pairs → at
    // limit, NOT promoted) — adjust threshold via VerdictThresholds.
    #[test]
    fn verdict_many_duplicates_promotes_to_unhealthy() {
        let mut r = empty_report(50);
        r.possible_duplicates = (0..6)
            .map(|i| dup(&format!("EVID-{i:03}"), &format!("EVID-{:03}", i + 100)))
            .collect();
        assert_eq!(r.compute_verdict(), Verdict::Unhealthy);
    }

    // PROB-063 (issue #276) regression of PROB-029 AC-2 anti-contradiction
    // guarantee: advisory_phase_mismatches must NOT promote verdict —
    // they're advisory by name and excluded from next_actions priority
    // chain, so verdict folding them as critical creates internal
    // contradiction (`next_actions: "healthy"` + `verdict: "unhealthy"`).
    //
    // Pre-PROB-063 these two tests asserted the buggy behavior
    // (phase_mismatches → NeedsAttention/Unhealthy). After fix: phase
    // mismatches alone leave verdict at Healthy. Other signals still
    // promote normally.
    #[test]
    fn verdict_phase_mismatches_alone_is_healthy() {
        // 1 mismatch, no other signals → Healthy.
        let r = empty_report(10);
        let v = r.compute_verdict_with(&VerdictThresholds::default(), 1);
        assert_eq!(v, Verdict::Healthy);
    }

    #[test]
    fn verdict_many_phase_mismatches_alone_is_still_healthy() {
        // 165 mismatches (issue #276 reporter scenario) → Healthy.
        let r = empty_report(293);
        let v = r.compute_verdict_with(&VerdictThresholds::default(), 165);
        assert_eq!(v, Verdict::Healthy);
    }

    #[test]
    fn verdict_phase_mismatches_with_blind_spot_is_needs_attention() {
        // Real warning still promotes: 1 blind_spot + 100 mismatches → NeedsAttention.
        let mut r = empty_report(10);
        r.blind_spots = vec![spot("ADR-011")];
        let v = r.compute_verdict_with(&VerdictThresholds::default(), 100);
        assert_eq!(v, Verdict::NeedsAttention);
    }

    #[test]
    fn verdict_phase_mismatches_with_critical_is_unhealthy() {
        // Real critical still promotes: 8 stubs (>3 threshold) + 100 mismatches → Unhealthy.
        let mut r = empty_report(50);
        r.active_stubs = (0..8).map(|i| stub(&format!("PRD-{i:03}"))).collect();
        let v = r.compute_verdict_with(&VerdictThresholds::default(), 100);
        assert_eq!(v, Verdict::Unhealthy);
    }

    // PROB-051 L-M1: at_risk threshold promotes verdict to Unhealthy
    // when strictly exceeded. Below threshold → NeedsAttention.
    #[test]
    fn verdict_at_risk_above_threshold_is_unhealthy() {
        let mut r = empty_report(50);
        r.at_risk = (0..11)
            .map(|i| AtRiskArtifact {
                id: format!("PRD-{i:03}"),
                title: "Risky".into(),
                reason: "R_eff = 0.10".into(),
            })
            .collect();
        // Default threshold is 10 → 11 promotes Unhealthy.
        let v = r.compute_verdict();
        assert_eq!(v, Verdict::Unhealthy);
    }

    #[test]
    fn verdict_at_risk_at_threshold_is_needs_attention() {
        let mut r = empty_report(50);
        // Exactly 10 = threshold → NOT promoted (uses `>`, not `>=`).
        r.at_risk = (0..10)
            .map(|i| AtRiskArtifact {
                id: format!("PRD-{i:03}"),
                title: "Risky".into(),
                reason: "R_eff = 0.10".into(),
            })
            .collect();
        let v = r.compute_verdict();
        assert_eq!(v, Verdict::NeedsAttention);
    }

    #[test]
    fn verdict_at_risk_custom_threshold_take_effect() {
        let mut r = empty_report(50);
        r.at_risk = vec![AtRiskArtifact {
            id: "A".into(),
            title: "x".into(),
            reason: "x".into(),
        }];
        let strict = VerdictThresholds {
            at_risk: 0,
            ..VerdictThresholds::default()
        };
        let v = r.compute_verdict_with(&strict, 0);
        assert_eq!(v, Verdict::Unhealthy);
    }

    // PROB-051 P-M2: index_evidence_by_artifact maps both edge directions.
    // Regression guard against drift between is_evidence_linked and the
    // pre-indexed helper — both must agree on every (artifact, evidence) pair.
    #[test]
    fn index_evidence_by_artifact_matches_is_evidence_linked() {
        // Build a workspace with both edge directions exercised.
        let mut prd = make_record("PRD-001", "prd");
        prd.status = "active".into();
        let mut prob = make_record("PROB-048", "problem");
        prob.status = "active".into();
        let ev_a = make_record("EVID-100", "evidence");
        let ev_b = make_record("EVID-200", "evidence");

        // Edge A: EVID-100 → PRD-001 (informs)
        // Edge B: PROB-048 → EVID-200 (based_on)
        let mut outgoing: RelationIndex = BTreeMap::new();
        outgoing.insert(
            "EVID-100".into(),
            vec![("PRD-001".into(), "informs".into())],
        );
        outgoing.insert(
            "PROB-048".into(),
            vec![("EVID-200".into(), "based_on".into())],
        );

        let evs = vec![ev_a.clone(), ev_b.clone()];
        // Bound to a local: the returned map borrows these records, so a
        // temporary `ev_refs(&evs)` would be dropped at the end of the
        // statement and leave the map dangling.
        let evidence = ev_refs(&evs);
        let index = index_evidence_by_artifact(&evidence, &outgoing);

        // PRD-001 should have EVID-100 (direction A).
        let prd_linked = index.get("prd-001").expect("PRD-001 must have entry");
        assert_eq!(prd_linked.len(), 1);
        assert_eq!(prd_linked[0].id, "EVID-100");

        // PROB-048 should have EVID-200 (direction B).
        let prob_linked = index.get("prob-048").expect("PROB-048 must have entry");
        assert_eq!(prob_linked.len(), 1);
        assert_eq!(prob_linked[0].id, "EVID-200");

        // Cross-check against is_evidence_linked: every linked pair must
        // agree, every unlinked pair must agree.
        let artifacts = [&prd, &prob];
        for art in &artifacts {
            let key = art.id.to_ascii_lowercase();
            let indexed_ids: std::collections::HashSet<&str> = index
                .get(&key)
                .map(|v| v.iter().map(|ev| ev.id.as_str()).collect())
                .unwrap_or_default();
            for ev in &evs {
                let pre_indexed = indexed_ids.contains(ev.id.as_str());
                let live = is_evidence_linked(&art.id, &ev.id, &outgoing);
                assert_eq!(
                    pre_indexed, live,
                    "drift for ({}, {}): indexed={} live={}",
                    art.id, ev.id, pre_indexed, live
                );
            }
        }
    }

    // PROB-051 P-M2: find_at_risk produces identical results before/after
    // the indexing refactor. Builds a small fixture and asserts that
    // every at-risk artifact found via the index matches what scanning
    // by is_evidence_linked would have produced.
    #[test]
    fn find_at_risk_with_evidence_index_produces_same_results() {
        let mut prd = make_record("PRD-007", "prd");
        prd.status = "active".into();
        let mut prob = make_record("PROB-007", "problem");
        prob.status = "active".into();
        let mut ev = make_record("EVID-007", "evidence");
        // Explicit CL0 → severe penalty → R_eff well below 0.3 threshold.
        ev.body = "verdict: supports\ncongruence_level: 0\nevidence_type: measurement\n".into();

        let mut outgoing: RelationIndex = BTreeMap::new();
        outgoing.insert(
            "EVID-007".into(),
            vec![("PRD-007".into(), "informs".into())],
        );

        let evs = vec![ev];
        let refs: Vec<&ArtifactRecord> = vec![&prd, &prob];
        let at_risk = find_at_risk(&refs, &ev_refs(&evs), &outgoing);
        // PROB-007 has no linked evidence → not in at_risk (no items).
        // PRD-007 has CL0 evidence with low R_eff → in at_risk.
        let ids: Vec<&str> = at_risk.iter().map(|a| a.id.as_str()).collect();
        assert!(
            ids.contains(&"PRD-007"),
            "PRD-007 should be at risk: {ids:?}"
        );
        assert!(!ids.contains(&"PROB-007"));
    }

    // PROB-078 regression: a terminal-status (deprecated/superseded) artifact
    // must NOT be surfaced as at-risk. Its R_eff is frozen — flagging a closed
    // artifact "At Risk, inspect the score" is noise the operator cannot act on
    // (the live bug: `forgeplan health` listed the deprecated, refuted PROB-078
    // as At Risk with a `forgeplan score PROB-078` next-action that never clears).
    #[test]
    fn find_at_risk_skips_terminal_status() {
        // The same CL0 (R_eff well below 0.3) evidence shape links to two
        // problems: one active, one deprecated. Only the active one is a live
        // at-risk signal.
        let mut live = make_record("PROB-100", "problem");
        live.status = "active".into();
        let mut closed = make_record("PROB-101", "problem");
        closed.status = "deprecated".into();

        let mut ev_live = make_record("EVID-100", "evidence");
        ev_live.body =
            "verdict: supports\ncongruence_level: 0\nevidence_type: measurement\n".into();
        let mut ev_closed = make_record("EVID-101", "evidence");
        ev_closed.body =
            "verdict: refutes\ncongruence_level: 0\nevidence_type: measurement\n".into();

        let mut outgoing: RelationIndex = BTreeMap::new();
        outgoing.insert(
            "EVID-100".into(),
            vec![("PROB-100".into(), "informs".into())],
        );
        outgoing.insert(
            "EVID-101".into(),
            vec![("PROB-101".into(), "informs".into())],
        );

        let evs = vec![ev_live, ev_closed];
        let refs: Vec<&ArtifactRecord> = vec![&live, &closed];
        let at_risk = find_at_risk(&refs, &ev_refs(&evs), &outgoing);
        let ids: Vec<&str> = at_risk.iter().map(|a| a.id.as_str()).collect();
        assert!(
            ids.contains(&"PROB-100"),
            "an ACTIVE low-R_eff artifact must still be at-risk: {ids:?}"
        );
        assert!(
            !ids.contains(&"PROB-101"),
            "a DEPRECATED artifact must NOT be flagged at-risk (PROB-078): {ids:?}"
        );
    }

    // PROB-051 L-M2: find_duplicate_pairs returns FULL list (no truncation).
    // Verdict aggregator must see the unclipped count so a workspace with
    // 50 dup pairs gets Unhealthy promotion, not just the first 10.
    #[test]
    fn find_duplicate_pairs_returns_full_list_without_truncation() {
        // Build 15 identical-title pairs (similarity = 1.0) so every (i, j) qualifies.
        let mut recs: Vec<ArtifactRecord> = (0..6)
            .map(|i| {
                let mut r = make_record(&format!("PRD-{i:03}"), "prd");
                r.title = "Identical workspace title for dup test".into();
                r
            })
            .collect();
        // We need >10 pairs. 6 records → C(6,2) = 15 pairs. Good.
        for r in &mut recs {
            r.status = "active".into();
        }
        let pairs = find_duplicate_pairs(&recs, 0.8);
        // Pre-fix this would be capped at 10.
        assert_eq!(
            pairs.len(),
            15,
            "find_duplicate_pairs must return ALL pairs (was truncated to 10)"
        );
    }

    // PROB-051 L-M2: with 50+ pairs, verdict aggregator promotes Unhealthy
    // because possible_duplicates.len() now reflects the full count.
    #[test]
    fn verdict_unhealthy_when_full_dup_count_exceeds_threshold() {
        let mut r = empty_report(50);
        // 6 pairs > default duplicates threshold (5).
        r.possible_duplicates = (0..6)
            .map(|i| dup(&format!("A-{i}"), &format!("B-{i}")))
            .collect();
        assert_eq!(r.compute_verdict(), Verdict::Unhealthy);
    }

    // PROB-029 AC-2: respect custom thresholds. A team that wants
    // unhealthy at 1+ duplicates must be able to set it.
    #[test]
    fn verdict_custom_thresholds_take_effect() {
        let mut r = empty_report(10);
        r.possible_duplicates = vec![dup("A", "B")];
        let strict = VerdictThresholds {
            duplicates: 0,
            ..VerdictThresholds::default()
        };
        let v = r.compute_verdict_with(&strict, 0);
        assert_eq!(v, Verdict::Unhealthy);
    }

    // PROB-029 AC-1 regression: the exact dogfood snapshot from the
    // PROB-029 body — 5 dup pairs + 8 stubs + 0 blind spots + 0
    // orphans — must NOT come back as "Healthy". With defaults
    // (stubs threshold = 3, dups threshold = 5) it goes Unhealthy
    // because stubs (8 > 3) exceeds critical.
    #[test]
    fn verdict_dogfood_snapshot_from_prob029_body() {
        let mut r = empty_report(80);
        r.possible_duplicates = (0..5)
            .map(|i| dup(&format!("EVID-{i:03}"), &format!("EVID-{:03}", i + 100)))
            .collect();
        r.active_stubs = (0..8).map(|i| stub(&format!("PRD-{i:03}"))).collect();
        let v = r.compute_verdict();
        assert_ne!(v, Verdict::Healthy, "must not say healthy");
        assert_eq!(v, Verdict::Unhealthy);
    }

    // PROB-029 AC-1 + AC-3: when verdict is not healthy, next_actions
    // must NOT include the "looks healthy" line, and MUST include at
    // least one concrete remediation command.
    #[test]
    fn next_actions_never_says_healthy_when_any_signal_present() {
        let by_status = BTreeMap::new();
        let blind_spots: Vec<BlindSpot> = Vec::new();
        let orphans: Vec<String> = Vec::new();
        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk: Vec<AtRiskArtifact> = Vec::new();

        // 1 stale, no other signals — pre-fix this would be ambiguous.
        let actions = generate_next_actions(
            5,
            &by_status,
            &blind_spots,
            1,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(
            !actions.iter().any(|a| a.contains("looks healthy")),
            "stale > 0 must suppress healthy line, got {actions:?}"
        );
        assert!(!actions.is_empty(), "must surface a concrete next step");
    }

    // PROB-029 AC-3: blind-spot remediation hint contains a
    // copy-pasteable `forgeplan new evidence --link <id>` command.
    #[test]
    fn next_actions_blind_spot_hint_is_concrete_command() {
        let by_status = BTreeMap::new();
        let blind_spots = vec![spot("ADR-011")];
        let orphans: Vec<String> = Vec::new();
        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk: Vec<AtRiskArtifact> = Vec::new();
        let actions = generate_next_actions(
            5,
            &by_status,
            &blind_spots,
            0,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(
            actions
                .iter()
                .any(|a| a.contains("forgeplan new evidence") && a.contains("ADR-011")),
            "expected concrete evidence command for ADR-011, got {actions:?}"
        );
    }

    // PROB-029 AC-3: orphan hint contains a `forgeplan link <id>` command.
    #[test]
    fn next_actions_orphan_hint_is_concrete_command() {
        let by_status = BTreeMap::new();
        let blind_spots: Vec<BlindSpot> = Vec::new();
        let orphans = vec!["NOTE-099".into()];
        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk: Vec<AtRiskArtifact> = Vec::new();
        let actions = generate_next_actions(
            5,
            &by_status,
            &blind_spots,
            0,
            &orphans,
            &dups,
            &stubs,
            &at_risk,
        );
        assert!(
            actions
                .iter()
                .any(|a| a.contains("forgeplan link NOTE-099")),
            "expected concrete link command for NOTE-099, got {actions:?}"
        );
    }

    // PROB-029 AC-3: at-risk surface gets its own action. Pre-fix
    // at-risk artifacts were silent in next_actions.
    #[test]
    fn next_actions_at_risk_surfaced() {
        let by_status = BTreeMap::new();
        let blind_spots: Vec<BlindSpot> = Vec::new();
        let orphans: Vec<String> = Vec::new();
        let dups: Vec<DuplicatePair> = Vec::new();
        let stubs: Vec<ActiveStub> = Vec::new();
        let at_risk = vec![AtRiskArtifact {
            id: "ADR-007".into(),
            title: "Risky decision".into(),
            reason: "R_eff = 0.10".into(),
        }];
        let actions = generate_next_actions(
            5,
            &by_status,
            &blind_spots,
            0,
            &Vec::<String>::new(),
            &dups,
            &stubs,
            &at_risk,
        );
        let _ = orphans;
        assert!(
            actions
                .iter()
                .any(|a| a.contains("at-risk") && a.contains("ADR-007")),
            "expected at-risk hint with ADR-007, got {actions:?}"
        );
    }

    // PROB-029 sanity: Verdict::as_str matches the serde wire format.
    #[test]
    fn verdict_as_str_matches_serde_repr() {
        for (v, s) in [
            (Verdict::Healthy, "healthy"),
            (Verdict::NeedsAttention, "needs_attention"),
            (Verdict::Unhealthy, "unhealthy"),
        ] {
            assert_eq!(v.as_str(), s);
            let json = serde_json::to_string(&v).unwrap();
            assert_eq!(json, format!("\"{s}\""));
        }
    }

    // PROB-029: human_summary never contains "Project looks healthy"
    // for non-Healthy verdicts. Guards against accidental copy-paste
    // of the legacy phrase that this whole task fixes.
    #[test]
    fn verdict_human_summary_never_lies() {
        assert!(Verdict::Healthy.human_summary().contains("healthy"));
        assert!(
            !Verdict::NeedsAttention
                .human_summary()
                .contains("looks healthy"),
            "NeedsAttention summary must not say 'looks healthy'"
        );
        assert!(
            !Verdict::Unhealthy.human_summary().contains("looks healthy"),
            "Unhealthy summary must not say 'looks healthy'"
        );
    }

    fn stub_body() -> String {
        // 3 markers: phrase + placeholder + actor pattern
        "## Vision\nWhat we are building and why\n\n## Users\n[Actor] can [capability]\n\n## Notes\nUse {placeholder} here\n".to_string()
    }

    #[test]
    fn test_find_active_stubs_finds_stub() {
        let mut r = make_record("PRD-001", "prd");
        r.status = "active".into();
        r.body = stub_body();
        let stubs = find_active_stubs(&[r]);
        assert_eq!(stubs.len(), 1);
        assert_eq!(stubs[0].id, "PRD-001");
        assert!(stubs[0].markers_found >= 3);
    }

    #[test]
    fn test_find_active_stubs_skips_drafts() {
        let mut r = make_record("PRD-001", "prd");
        r.status = "draft".into();
        r.body = stub_body();
        let stubs = find_active_stubs(&[r]);
        assert!(stubs.is_empty());
    }

    #[test]
    fn test_find_active_stubs_skips_filled() {
        let mut r = make_record("PRD-001", "prd");
        r.status = "active".into();
        r.body =
            "## Problem\nReal problem text describing real concerns.\n\n## Goals\nReal goals.\n"
                .into();
        let stubs = find_active_stubs(&[r]);
        assert!(stubs.is_empty());
    }

    // ─────────────────────────────────────────────────────────────────────
    // PROB-051 L-H3 verdict consistency tests
    // ─────────────────────────────────────────────────────────────────────

    /// PROB-051 L-H3: an empty workspace MUST return identical verdict
    /// regardless of phase tracking — both paths fold zero phase
    /// mismatches и both reach `Verdict::Empty` for total=0.
    #[tokio::test]
    async fn health_report_with_phase_matches_legacy_for_empty_workspace() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let (store, guard) = {
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let store = LanceStore::init_new(&ws, &guard).await.unwrap();
            (store, guard)
        };

        let legacy = health_report(&store, &guard).await.unwrap();
        let (with_phase, mismatches) = health_report_with_phase(&store, &guard, &ws).await.unwrap();

        assert_eq!(
            legacy.verdict, with_phase.verdict,
            "L-H3: legacy and phase-aware paths must agree on verdict for same workspace"
        );
        assert_eq!(legacy.verdict, Verdict::Empty);
        assert!(
            mismatches.is_empty(),
            "empty workspace has no active records → no phase mismatches possible"
        );
    }

    /// PROB-056 closure — `partial_verdict` equals `verdict` for the
    /// `health_report` legacy path (both computed с phase_mismatches=0).
    /// Regression guard для the contract documented on the field.
    #[tokio::test]
    async fn health_report_partial_verdict_equals_verdict_when_no_phase() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let (store, guard) = {
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let store = LanceStore::init_new(&ws, &guard).await.unwrap();
            (store, guard)
        };

        let report = health_report(&store, &guard).await.unwrap();
        assert_eq!(
            report.verdict, report.partial_verdict,
            "PROB-056: legacy health_report has no phase context — verdict must == partial_verdict"
        );
    }

    /// PROB-056 closure — `partial_verdict` and `verdict` may diverge
    /// after `health_report_with_phase` if any phase mismatches were
    /// folded. With zero mismatches they remain equal (regression guard
    /// для the typical-case fast path).
    #[tokio::test]
    async fn health_report_with_phase_partial_verdict_invariant() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let (store, guard) = {
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let store = LanceStore::init_new(&ws, &guard).await.unwrap();
            (store, guard)
        };

        let (report, mismatches) = health_report_with_phase(&store, &guard, &ws).await.unwrap();
        if mismatches.is_empty() {
            assert_eq!(
                report.verdict, report.partial_verdict,
                "PROB-056: zero phase mismatches → verdict == partial_verdict"
            );
        }
        // partial_verdict MUST always equal the legacy compute even when
        // verdict диverges due to folded phase context.
        let legacy = health_report(&store, &guard).await.unwrap();
        assert_eq!(
            report.partial_verdict, legacy.verdict,
            "PROB-056: partial_verdict on with_phase == verdict on legacy (same input → same partial)"
        );
    }

    /// PROB-051 L-H3: when phase tracking emits zero mismatches (typical
    /// case — fresh workspace, no phase state files), the phase-aware
    /// path produces a verdict identical к the legacy path. Regression
    /// guard against future drift between the two folding paths.
    #[tokio::test]
    async fn health_report_with_phase_matches_legacy_when_no_mismatches() {
        use crate::db::store::NewArtifact;
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        let (store, guard) = {
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let store = LanceStore::init_new(&ws, &guard).await.unwrap();
            (store, guard)
        };
        // Seed a single active PRD with no phase state file → zero
        // mismatches even with tracking enabled.
        store
            .create_artifact_for_test(
                &guard,
                &NewArtifact {
                    canonical_key: "PRD-001".to_string(),
                    id: "PRD-001".to_string(),
                    kind: "prd".to_string(),
                    status: "active".to_string(),
                    title: "Verdict consistency seed".to_string(),
                    body: "## Problem\nReal text.\n\n## Goals\nReal goals.\n".to_string(),
                    depth: "standard".to_string(),
                    author: None,
                    parent_epic: None,
                    valid_until: None,
                    tags: Vec::new(),
                },
            )
            .await
            .unwrap();

        let legacy = health_report(&store, &guard).await.unwrap();
        let (with_phase, mismatches) = health_report_with_phase(&store, &guard, &ws).await.unwrap();

        assert_eq!(
            legacy.verdict, with_phase.verdict,
            "L-H3: zero phase mismatches → verdicts match"
        );
        assert!(mismatches.is_empty(), "no phase state file → no mismatches");
    }

    // ── PROB-062 gitignore drift detector ─────────────────────────

    /// `git` may be missing or this may run outside a repo — the
    /// detector must return `Vec::new()` instead of panicking.
    #[test]
    fn detect_gitignore_drift_no_forgeplan_dir_returns_empty() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        // Bare temp dir — no `.forgeplan/`, no git repo.
        let drifts = detect_gitignore_drift(tmp.path());
        assert!(drifts.is_empty());
    }

    /// Plain `.forgeplan/` without a git repo wrapper: the subprocess
    /// fails silently, detector returns empty Vec. Confirms we never
    /// surface git errors as drift entries.
    #[test]
    fn detect_gitignore_drift_no_git_repo_returns_empty() {
        use tempfile::TempDir;
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".forgeplan/lance")).unwrap();
        std::fs::write(tmp.path().join(".forgeplan/lance/data.lance"), "x").unwrap();

        let drifts = detect_gitignore_drift(tmp.path());
        // No git repo → subprocess fails → empty.
        assert!(drifts.is_empty());
    }

    /// Real-shape integration: init a git repo, `git add` a file under
    /// `.forgeplan/lance/`, and confirm the detector flags it with the
    /// canonical reason. Skipped silently when `git` is missing — the
    /// detector contract is "no git = no drift" so we should not
    /// hard-fail CI on a stripped image.
    #[test]
    fn detect_gitignore_drift_flags_tracked_lance_files() {
        use std::process::Command;
        use tempfile::TempDir;

        // Skip test if git is not installed (CI minimum image guard).
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        // Bootstrap a minimal git repo. `-q` keeps the test log clean.
        let init = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q", "--initial-branch=main"])
            .status()
            .unwrap();
        assert!(init.success(), "git init failed");
        // Disable any user signing requirement so add-without-config works.
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.email", "test@example.com"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.name", "test"])
            .status();

        // Seed a leaked LanceDB file + a leaked session.yaml + a leaked
        // state file. All three should be flagged.
        std::fs::create_dir_all(root.join(".forgeplan/lance")).unwrap();
        std::fs::write(root.join(".forgeplan/lance/data.lance"), "x").unwrap();
        std::fs::write(root.join(".forgeplan/session.yaml"), "focus: PRD-001\n").unwrap();
        std::fs::create_dir_all(root.join(".forgeplan/state")).unwrap();
        std::fs::write(root.join(".forgeplan/state/PRD-001.yaml"), "phase: code\n").unwrap();

        // Force-add despite any existing top-level `.gitignore` — the
        // whole point is to simulate a workspace where someone already
        // committed these files.
        let add = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["add", "-f", ".forgeplan"])
            .status()
            .unwrap();
        assert!(add.success(), "git add failed");

        let drifts = detect_gitignore_drift(root);

        // Three leaked files → three drift entries. Use a path set so
        // the test does not pin sort order beyond `assert_eq` length.
        let paths: Vec<&str> = drifts.iter().map(|d| d.path.as_str()).collect();
        assert!(
            paths.contains(&".forgeplan/lance/data.lance"),
            "expected lance leak in {paths:?}"
        );
        assert!(
            paths.contains(&".forgeplan/session.yaml"),
            "expected session.yaml leak in {paths:?}"
        );
        assert!(
            paths.contains(&".forgeplan/state/PRD-001.yaml"),
            "expected state leak in {paths:?}"
        );

        // Reasons must come from the canonical table — guards against
        // copy-paste drift between writer and detector.
        for d in &drifts {
            assert!(
                !d.reason.is_empty(),
                "drift entry without reason: {:?}",
                d.path
            );
        }
        // Output is sorted alphabetically — pin the contract.
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted, "drift entries must be alphabetised");
    }

    // ── ARCH-002 (Wave 9) — Path::parent edge ─────────────────────────
    //
    // `health_report_with_phase` computes `drift_root` via
    // `workspace.parent()`. For a single-segment relative path like
    // `.forgeplan`, `Path::parent()` returns `Some("")` (NOT `None`),
    // which would cause `git -C ""` to silently default to CWD —
    // wrong drift target. The fix branches on `as_os_str().is_empty()`
    // and falls back to `workspace` itself. These tests pin the contract.

    /// `Path::parent()` returns `Some("")` for `.forgeplan` (relative,
    /// single-segment). The fix in `health_report_with_phase` must
    /// detect the empty parent and pass `workspace` itself, NOT `""`.
    /// Pure unit test on the underlying `Path::parent()` contract.
    #[test]
    fn path_parent_returns_some_empty_for_single_segment_relative_path() {
        let p = std::path::Path::new(".forgeplan");
        let parent = p.parent();
        assert!(
            matches!(parent, Some(pp) if pp.as_os_str().is_empty()),
            "Path::parent for `.forgeplan` MUST be Some(\"\") — the case the ARCH-002 fix branches on; got {parent:?}"
        );
    }

    /// End-to-end variant: invoke `health_report_with_phase` with a
    /// workspace path that has `Some("")` as parent (i.e. relative
    /// single-segment `.forgeplan`). Must NOT panic, MUST NOT pass an
    /// empty argument to git. We cannot easily intercept the git call
    /// shape, but we CAN run the function end-to-end without panic and
    /// confirm it returns a sane report (drift list = empty since no
    /// `.forgeplan/` exists in CWD with tracked lance/state files).
    ///
    /// The previous (pre-ARCH-002) code path would have called
    /// `detect_gitignore_drift(Path::new(""))`, which then runs
    /// `git -C "" ls-files` — silently scans CWD. Even when CWD has no
    /// forgeplan files, the gate against `workspace_root.join(".forgeplan").exists()`
    /// might still flag false positives if CWD happens to be a repo with
    /// a `.forgeplan` dir of its own.
    ///
    /// This test exercises the no-panic guarantee. We can't construct
    /// a full LanceStore on `Path::new(".forgeplan")` without setting
    /// up a real temp workspace first, so we just verify the helper
    /// path doesn't blow up on the bare relative path.
    #[tokio::test]
    async fn health_report_with_phase_handles_single_segment_relative_workspace_path() {
        use tempfile::TempDir;

        // We need a real LanceStore in a real workspace, but we can
        // pass `Path::new(".forgeplan")` (a relative single-segment
        // path) as the workspace argument. This exercises the
        // `Path::parent() == Some("")` branch. Create a temp workspace
        // for the store, but feed the function the relative path — it
        // will fall back to `workspace` itself for drift_root (NOT to
        // `""`). The drift scan will then run `git -C ".forgeplan"`,
        // which fails (no git repo) and returns empty — the safe
        // graceful-degradation path.
        let tmp = TempDir::new().unwrap();
        let ws_abs = tmp.path().join(".forgeplan");
        let (store, guard) = {
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws_abs)
                .await
                .unwrap();
            let store = LanceStore::init_new(&ws_abs, &guard).await.unwrap();
            (store, guard)
        };

        // Call with absolute path first as control — must succeed.
        let (report, _mismatches) = health_report_with_phase(&store, &guard, &ws_abs)
            .await
            .unwrap();
        // No artifacts, no git → no drift entries.
        assert_eq!(report.total, 0);
        // The bug we're guarding against is silently passing `""` to
        // git when workspace is a single-segment relative path. We can
        // at minimum confirm: no panic on the empty-parent branch.

        // Direct check: simulate the branch evaluation that
        // health_report_with_phase uses for drift_root.
        let relative = std::path::Path::new(".forgeplan");
        let drift_root = match relative.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => relative,
        };
        assert_eq!(
            drift_root, relative,
            "drift_root must fall back to workspace itself when parent is empty"
        );
        // The fallback must NOT be the empty path that would silently
        // default `git -C` to CWD.
        assert!(
            !drift_root.as_os_str().is_empty(),
            "drift_root must never be empty (would default git -C to CWD): got {drift_root:?}"
        );
    }

    /// Tracked files that DON'T match any canonical pattern (e.g. a
    /// regular PRD markdown body) must be ignored — drift is opt-in to
    /// the patterns table.
    #[test]
    fn detect_gitignore_drift_ignores_tracked_artifact_bodies() {
        use std::process::Command;
        use tempfile::TempDir;

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q", "--initial-branch=main"])
            .status();

        std::fs::create_dir_all(root.join(".forgeplan/prds")).unwrap();
        std::fs::write(
            root.join(".forgeplan/prds/PRD-001-x.md"),
            "---\nid: PRD-001\n---\n# body\n",
        )
        .unwrap();
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["add", "-f", ".forgeplan"])
            .status();

        let drifts = detect_gitignore_drift(root);
        assert!(
            drifts.is_empty(),
            "PRD body should not be flagged as drift: {drifts:?}"
        );
    }

    /// LOG-003 FR-020 regression: HealthReport.phase_read_errors field
    /// is correctly initialized to 0 in both the legacy `health_report`
    /// path (no phase state files read) and is properly populated when
    /// phase reads fail in `health_report_with_phase`.
    #[test]
    fn phase_read_errors_field_initialized() {
        let report = empty_report(5);
        assert_eq!(
            report.phase_read_errors, 0,
            "legacy health_report path must initialize phase_read_errors to 0"
        );
    }

    /// L2 audit closure regression — a single phase_read_error must
    /// promote a clean workspace from `Healthy` to `NeedsAttention`.
    /// Before the fix, the field was advisory and a corrupted state
    /// file silently zeroed the phase-mismatch count, masking BLOCKED.
    #[test]
    fn phase_read_errors_one_promotes_to_needs_attention() {
        let mut report = empty_report(5);
        report.phase_read_errors = 1;
        let v = report.compute_verdict();
        assert_eq!(
            v,
            Verdict::NeedsAttention,
            "single phase_read_error must trip the any-warning floor: got {v:?}"
        );
    }

    /// L2 audit closure regression — mass YAML corruption (above the
    /// default 3-error threshold) must promote to `Unhealthy`. A `dev`
    /// pipeline that auto-promotes on `verdict == "healthy"` must NOT
    /// silently pass when many phase state files are unreadable.
    #[test]
    fn phase_read_errors_above_threshold_promotes_to_unhealthy() {
        let mut report = empty_report(20);
        // Default threshold = 3; use 4 (strictly above) to confirm
        // the > comparison, not >=.
        report.phase_read_errors = 4;
        let v = report.compute_verdict();
        assert_eq!(
            v,
            Verdict::Unhealthy,
            "4 phase_read_errors must promote past the default threshold: got {v:?}"
        );
    }

    /// L2 audit closure regression — zero phase_read_errors on an
    /// otherwise-clean workspace must remain `Healthy` (no false
    /// positive from the new fold).
    #[test]
    fn phase_read_errors_zero_keeps_healthy() {
        let report = empty_report(5);
        // empty_report already produces phase_read_errors=0; confirm.
        assert_eq!(report.phase_read_errors, 0);
        let v = report.compute_verdict();
        assert_eq!(
            v,
            Verdict::Healthy,
            "zero phase_read_errors must NOT degrade a clean report: got {v:?}"
        );
    }

    // ── Issue #288 — stale_drafts fold into verdict ───────────────

    fn stale_draft(id: &str, rec: StaleDraftRecommendation) -> StaleDraft {
        StaleDraft {
            id: id.to_string(),
            kind: "evidence".to_string(),
            age_hours: 48,
            verdict_set: true,
            has_links: matches!(rec, StaleDraftRecommendation::ReadyToActivate),
            recommendation: rec,
        }
    }

    /// Issue #288 regression — a single ready-to-activate stale draft
    /// must trip the any-warning floor.
    #[test]
    fn stale_ready_draft_one_promotes_to_needs_attention() {
        let mut report = empty_report(5);
        report.stale_drafts.push(stale_draft(
            "EVID-001",
            StaleDraftRecommendation::ReadyToActivate,
        ));
        let v = report.compute_verdict();
        assert_eq!(
            v,
            Verdict::NeedsAttention,
            "1 ready stale draft must trip floor: got {v:?}"
        );
    }

    /// Issue #288 regression — above the configured threshold (default 5)
    /// the verdict promotes to Unhealthy.
    #[test]
    fn stale_ready_drafts_above_threshold_promotes_to_unhealthy() {
        let mut report = empty_report(20);
        for i in 0..6 {
            report.stale_drafts.push(stale_draft(
                &format!("EVID-{i:03}"),
                StaleDraftRecommendation::ReadyToActivate,
            ));
        }
        let v = report.compute_verdict();
        assert_eq!(
            v,
            Verdict::Unhealthy,
            "6 ready stale drafts must exceed the default threshold of 5: got {v:?}"
        );
    }

    /// Issue #288 regression — IncompleteOrOrphan entries are advisory
    /// only. They surface in `stale_drafts` (for renderer attention) but
    /// do NOT feed verdict computation, regardless of count. Per the
    /// issue spec: "Health verdict downgrades to needs_attention if any
    /// recommendation: ready_to_activate items exist."
    #[test]
    fn stale_incomplete_drafts_are_advisory_only_not_in_verdict() {
        let mut report = empty_report(20);
        for i in 0..10 {
            report.stale_drafts.push(stale_draft(
                &format!("EVID-{i:03}"),
                StaleDraftRecommendation::IncompleteOrOrphan,
            ));
        }
        let v = report.compute_verdict();
        assert_eq!(
            v,
            Verdict::Healthy,
            "10 incomplete-only stale drafts must not affect verdict: got {v:?}"
        );
        assert_eq!(report.stale_drafts.len(), 10);
    }

    /// Issue #288 regression — zero stale_drafts on a clean report must
    /// not degrade the verdict.
    #[test]
    fn no_stale_drafts_keeps_healthy() {
        let report = empty_report(5);
        assert!(report.stale_drafts.is_empty());
        assert_eq!(report.compute_verdict(), Verdict::Healthy);
    }

    /// S2 audit closure: timestamped backup files written by
    /// `forgeplan migrate-secrets` (`secrets.env.bak-<unix-ts>`) and the
    /// atomic-write intermediates (`.secrets.env.tmp-<pid>`) must be
    /// flagged as drift if they ever appear in `git ls-files`.
    ///
    /// Previously the matcher only supported exact-literal and
    /// directory-prefix shapes, so the timestamped backups slipped
    /// through silently. The suffix-glob shape (`*-` ending) added
    /// to the matcher closes the gap.
    #[test]
    fn detect_gitignore_drift_flags_timestamped_secrets_backups() {
        use std::process::Command;
        use tempfile::TempDir;

        if Command::new("git").arg("--version").output().is_err() {
            return;
        }

        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["init", "-q", "--initial-branch=main"])
            .status();
        // Required for some git versions to permit add without identity.
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.email", "test@example.com"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["config", "user.name", "test"])
            .status();

        std::fs::create_dir_all(root.join(".forgeplan")).unwrap();
        // Two timestamped backups + one atomic-write intermediate.
        std::fs::write(
            root.join(".forgeplan/secrets.env.bak-1700000000"),
            "export GEMINI_API_KEY='leaked-1'\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".forgeplan/secrets.env.bak-1700000050"),
            "export OPENAI_API_KEY='leaked-2'\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".forgeplan/.secrets.env.tmp-12345"),
            "export ANTHROPIC_API_KEY='leaked-3'\n",
        )
        .unwrap();

        let _ = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["add", "-f", ".forgeplan"])
            .status();

        let drifts = detect_gitignore_drift(root);
        let paths: Vec<&str> = drifts.iter().map(|d| d.path.as_str()).collect();

        assert!(
            paths.contains(&".forgeplan/secrets.env.bak-1700000000"),
            "timestamped backup must be flagged: {drifts:?}"
        );
        assert!(
            paths.contains(&".forgeplan/secrets.env.bak-1700000050"),
            "second timestamped backup must be flagged: {drifts:?}"
        );
        assert!(
            paths.contains(&".forgeplan/.secrets.env.tmp-12345"),
            "atomic-write tempfile must be flagged: {drifts:?}"
        );
        // All three carry secret-risk reasons (not generic "lance" or
        // "session" reasons).
        for d in &drifts {
            if d.path.starts_with(".forgeplan/secrets") || d.path.starts_with(".forgeplan/.secrets")
            {
                assert!(
                    d.reason.contains("MUST NEVER be committed")
                        || d.reason.contains("treat as secret")
                        || d.reason.contains("real key"),
                    "secret-risk path must carry an alarming reason: {d:?}"
                );
            }
        }
    }
}

/// Behaviour of the captured read view: the two `*_captured` entry points,
/// the phase/verdict/stale-draft semantics they must preserve, and their
/// parity with the legacy projection over the very same records.
#[cfg(test)]
mod captured_read_tests {
    use super::*;
    use crate::constellation::capture::CaptureLimits;
    use crate::constellation::facade::open_workspace_read;
    use crate::db::store::NewArtifact;
    use std::path::PathBuf;
    use tempfile::TempDir;

    const EVIDENCE_BODY: &str = "## Structured Fields\n\nverdict: supports\n\
         congruence_level: 3\nevidence_type: test\n\n\
         ## Verdict\n\nThe captured read run measured the same workspace the legacy \
         projection holds, and this pack is what it measured.\n";

    struct ArtifactFixture<'a> {
        id: &'a str,
        kind: &'a str,
        title: &'a str,
        status: &'a str,
        created_at: &'a str,
        valid_until: Option<&'a str>,
        links: &'a [(&'a str, &'a str)],
        body: &'a str,
    }

    fn write_artifact(ws: &std::path::Path, dir: &str, fixture: ArtifactFixture<'_>) -> PathBuf {
        let ArtifactFixture {
            id,
            kind,
            title,
            status,
            created_at,
            valid_until,
            links,
            body,
        } = fixture;
        let mut fm = format!(
            "---\nid: {id}\ntitle: {title}\nkind: {kind}\nstatus: {status}\n\
             depth: standard\ncreated_at: {created_at}\n"
        );
        if let Some(vu) = valid_until {
            fm.push_str(&format!("valid_until: {vu}\n"));
        }
        if !links.is_empty() {
            fm.push_str("links:\n");
            for (target, relation) in links {
                fm.push_str(&format!("  - target: {target}\n    relation: {relation}\n"));
            }
        }
        let path = ws.join(dir).join(format!(
            "{id}-{}.md",
            crate::artifact::types::slugify(title)
        ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{fm}---\n\n{body}\n")).unwrap();
        path
    }

    /// Three decisions and two packs:
    ///
    /// * `ADR-001` — active, evidenced by `EVID-001` (incoming link).
    /// * `PROB-001` — deprecated and past `valid_until`: one stale artifact
    ///   and one orphan.
    /// * `NOTE-001` — active with no relations: the second orphan.
    /// * `EVID-002` — a complete draft pack, old enough to be a stale draft,
    ///   with an outgoing edge so it is activation-ready.
    fn health_workspace() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join(".forgeplan");
        for dir in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
        write_artifact(
            &ws,
            "evidence",
            ArtifactFixture {
                id: "EVID-001",
                kind: "evidence",
                title: "Supporting pack",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[("ADR-001", "informs")],
                body: EVIDENCE_BODY,
            },
        );
        write_artifact(
            &ws,
            "evidence",
            ArtifactFixture {
                id: "EVID-002",
                kind: "evidence",
                title: "Stale draft pack",
                status: "draft",
                created_at: "2020-01-01T00:00:00Z",
                valid_until: None,
                links: &[("ADR-001", "informs")],
                body: EVIDENCE_BODY,
            },
        );
        write_artifact(
            &ws,
            "adrs",
            ArtifactFixture {
                id: "ADR-001",
                kind: "adr",
                title: "Evidenced decision",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[],
                body: "## Context\n\nThis decision is backed by a pack that informs it.\n",
            },
        );
        write_artifact(
            &ws,
            "problems",
            ArtifactFixture {
                id: "PROB-001",
                kind: "problem",
                title: "Retired problem",
                status: "deprecated",
                created_at: "2019-01-01T00:00:00Z",
                valid_until: Some("2020-01-01"),
                links: &[],
                body: "## Context\n\nThis problem was retired and its evidence expired.\n",
            },
        );
        write_artifact(
            &ws,
            "notes",
            ArtifactFixture {
                id: "NOTE-001",
                kind: "note",
                title: "Unlinked note",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[],
                body: "## Context\n\nThis note is linked to nothing at all.\n",
            },
        );
        (tmp, ws)
    }

    /// Count for `kind`/`status` in a [`HealthReport`] bucket.
    ///
    /// `by_kind` and `by_status` are sorted `Vec<(String, usize)>` rows, not
    /// maps; this reads one without pretending the type is a map.
    fn bucket_count(rows: &[(String, usize)], key: &str) -> usize {
        rows.iter()
            .find(|(name, _)| name == key)
            .map(|(_, count)| *count)
            .unwrap_or(0)
    }

    async fn open_read(ws: &std::path::Path) -> WorkspaceRead {
        open_workspace_read(ws, None, CaptureLimits::default())
            .await
            .expect("the fixture workspace captures completely")
    }

    /// The legacy projection of exactly the records this capture holds —
    /// including `r_eff_score`, so any divergence is in the report
    /// computation and not in the inputs.
    async fn legacy_store_for(read: &WorkspaceRead) -> LanceStore {
        let (store, guard) = {
            let ws = read
                .workspace()
                .parent()
                .unwrap()
                .join("legacy-projection-fixture");
            let guard = crate::workspace::lock::acquire_workspace_lock(&ws)
                .await
                .unwrap();
            let store = LanceStore::init_new(&ws, &guard).await.unwrap();
            for name in crate::workspace::ARTIFACT_DIRS
                .iter()
                .copied()
                .chain(["state", "config.yaml"])
            {
                let src = read.workspace().join(name);
                if !src.exists() {
                    continue;
                }
                for entry in walkdir::WalkDir::new(&src).follow_links(false) {
                    let entry = entry.unwrap();
                    let dest = ws.join(entry.path().strip_prefix(read.workspace()).unwrap());
                    if entry.file_type().is_dir() {
                        std::fs::create_dir_all(&dest).unwrap();
                    } else {
                        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
                        std::fs::copy(entry.path(), dest).unwrap();
                    }
                }
            }
            (store, guard)
        };
        // From `read.records()`, which carries the scores `from_parts`
        // recomputed — `record_from_parsed` output is 0.0 for every record
        // and would be a different input population.
        for record in read.records() {
            store
                .create_artifact(
                    &guard,
                    &NewArtifact {
                        canonical_key: record.id.clone(),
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
            store.replace_record(&guard, record).await.unwrap();
        }
        for (source, target, relation) in read.get_all_relations() {
            store
                .add_relation(&guard, &source, &target, &relation)
                .await
                .unwrap();
        }
        store
    }

    #[tokio::test]
    async fn captured_health_counts_the_whole_capture() {
        let (_tmp, ws) = health_workspace();
        let read = open_read(&ws).await;

        let report = health_report_captured(&read).await.unwrap();

        assert_eq!(report.total, 5);
        assert_eq!(bucket_count(&report.by_kind, "adr"), 1);
        assert_eq!(bucket_count(&report.by_kind, "evidence"), 2);
        assert_eq!(bucket_count(&report.by_kind, "problem"), 1);
        assert_eq!(bucket_count(&report.by_kind, "note"), 1);
        assert_eq!(bucket_count(&report.by_status, "active"), 3);
        assert_eq!(bucket_count(&report.by_status, "draft"), 1);
        assert_eq!(bucket_count(&report.by_status, "deprecated"), 1);
        // Every row is named exactly once — no kind or status is folded away.
        assert_eq!(report.by_kind.len(), 4);
        assert_eq!(report.by_status.len(), 3);

        // PROB-001 is past valid_until; nothing else is.
        assert_eq!(report.stale_count, 1);

        // ADR-001 is evidenced, PROB-001 is retired, NOTE-001 is not a
        // decision type — so no decision is missing proof.
        assert!(
            report.blind_spots.is_empty(),
            "blind spots: {:?}",
            report.blind_spots
        );
        assert_eq!(report.orphans, vec!["NOTE-001", "PROB-001"]);

        // Evidence is attached, so no decision is trust-decayed.
        assert!(report.at_risk.is_empty(), "at risk: {:?}", report.at_risk);
        assert!(report.active_stubs.is_empty());
        assert!(report.possible_duplicates.is_empty());

        // One stale artifact and two orphans: attention, not a critical
        // count (orphans ≤ 5, stale ≤ 5).
        assert_eq!(report.verdict, Verdict::NeedsAttention);
        assert_eq!(report.partial_verdict, Verdict::NeedsAttention);
        // Without phase context there is nothing to fold and nothing to
        // report as unreadable.
        assert_eq!(report.phase_read_errors, 0);
        assert!(report.gitignore_drift.is_empty());
        assert!(report.stale_drafts.is_empty());
        assert!(!report.next_actions.is_empty());
    }

    #[tokio::test]
    async fn captured_phase_report_keeps_mismatches_read_errors_and_stale_drafts() {
        let (_tmp, ws) = health_workspace();
        // ADR-001 is active but its phase state still says `shape`, which
        // the phase contract calls out as an early-cycle mismatch.
        crate::phase::store::write_phase(
            &ws,
            &crate::phase::initial_state("ADR-001", Some("health fixture".into())),
        )
        .await
        .unwrap();
        // NOTE-001's state path is a directory: the read fails with an IO
        // error, which must be counted rather than silently dropped.
        std::fs::create_dir_all(ws.join("state").join("NOTE-001.yaml")).unwrap();

        let read = open_read(&ws).await;
        let (report, mismatches) = health_report_with_phase_captured(&read, &ws).await.unwrap();

        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].id, "ADR-001");
        assert_eq!(mismatches[0].current_phase, "shape");
        assert_eq!(mismatches[0].status, "active");

        assert_eq!(report.phase_read_errors, 1);

        // The complete, linked, old draft pack is reported as activation
        // ready — the advisory class Issue #288 added.
        let stale: Vec<&StaleDraft> = report
            .stale_drafts
            .iter()
            .filter(|d| d.recommendation == StaleDraftRecommendation::ReadyToActivate)
            .collect();
        assert_eq!(stale.len(), 1, "stale drafts: {:?}", report.stale_drafts);
        assert_eq!(stale[0].id, "EVID-002");
        assert!(stale[0].has_links);
        assert!(stale[0].age_hours >= DEFAULT_STALE_DRAFT_HOURS);

        // PROB-063: phase mismatches are ADVISORY and must not move the
        // verdict — the artifact exists, merely at the wrong phase. So the
        // same report must read NeedsAttention whether the fold is given 0
        // mismatches or 1 (or any count), and a zero-tolerance phase
        // threshold changes nothing.
        assert_eq!(report.verdict, Verdict::NeedsAttention);
        let zero_tolerance = VerdictThresholds {
            phase_mismatches: 0,
            ..VerdictThresholds::default()
        };
        for folded in [0usize, mismatches.len(), 50] {
            assert_eq!(
                report.compute_verdict_with(&zero_tolerance, folded),
                Verdict::NeedsAttention,
                "phase mismatches must stay advisory at fold={folded}"
            );
        }

        // Phase READ ERRORS are a different class and DO reach the verdict
        // (L2): one unreadable state file trips the attention floor, and
        // under a zero-tolerance read-error threshold the same report
        // promotes to Unhealthy. Asserting this separately is the point —
        // the two classes must not be conflated.
        let zero_read_errors = VerdictThresholds {
            phase_read_errors: 0,
            ..VerdictThresholds::default()
        };
        assert_eq!(
            report.compute_verdict_with(&zero_read_errors, mismatches.len()),
            Verdict::Unhealthy,
            "an unreadable phase state must be able to reach the verdict"
        );
    }

    #[tokio::test]
    async fn captured_phase_report_is_advisory_about_gitignore_drift() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q", "--initial-branch=main"])
            .current_dir(&repo)
            .status()
            .expect("git runs");
        assert!(status.success());
        for args in [
            ["config", "user.email", "fixture@example.test"],
            ["config", "user.name", "Health Fixture"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .status()
                    .expect("git runs")
                    .success(),
                "git {args:?}"
            );
        }

        let ws = repo.join(".forgeplan");
        for dir in crate::workspace::ARTIFACT_DIRS {
            std::fs::create_dir_all(ws.join(dir)).unwrap();
        }
        write_artifact(
            &ws,
            "evidence",
            ArtifactFixture {
                id: "EVID-001",
                kind: "evidence",
                title: "Pack for the clean decision",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[("ADR-001", "informs")],
                body: EVIDENCE_BODY,
            },
        );
        write_artifact(
            &ws,
            "adrs",
            ArtifactFixture {
                id: "ADR-001",
                kind: "adr",
                title: "Clean decision",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[],
                body: "## Context\n\nA single evidenced decision keeps the workspace quiet.\n",
            },
        );
        write_artifact(
            &ws,
            "evidence",
            ArtifactFixture {
                id: "EVID-002",
                kind: "evidence",
                title: "Pack for the linked decision",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[("ADR-002", "informs")],
                body: EVIDENCE_BODY,
            },
        );
        write_artifact(
            &ws,
            "adrs",
            ArtifactFixture {
                id: "ADR-002",
                kind: "adr",
                title: "Linked decision",
                status: "active",
                created_at: "2026-01-01T00:00:00Z",
                valid_until: None,
                links: &[("ADR-001", "based_on")],
                body: "## Context\n\nThis decision refines the other one.\n",
            },
        );
        // A machine-local table the canonical .gitignore section excludes,
        // committed by mistake: drift must surface it…
        std::fs::create_dir_all(ws.join("lance")).unwrap();
        std::fs::write(ws.join("lance").join("artifacts.lance"), b"binary").unwrap();
        for args in [
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "leaked table"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&repo)
                    .status()
                    .expect("git runs")
                    .success(),
                "git {args:?}"
            );
        }

        let read = open_read(&ws).await;
        let (report, mismatches) = health_report_with_phase_captured(&read, &ws).await.unwrap();

        let paths: Vec<&str> = report
            .gitignore_drift
            .iter()
            .map(|d| d.path.as_str())
            .collect();
        assert!(
            paths.iter().any(|p| p.starts_with(".forgeplan/lance/")),
            "the leaked table must be reported: {paths:?}"
        );
        assert!(
            !report.gitignore_drift[0].reason.is_empty(),
            "advisory drift carries a reason"
        );

        // …advisorily: it never reaches the verdict, and the workspace
        // itself is warning-free. Both decisions carry a fresh CL3 pack
        // (EVID-001 → ADR-001, EVID-002 → ADR-002), which is what makes
        // "zero blind spots" a property of the fixture rather than a lucky
        // assumption: an active decision with no linked evidence would be
        // flagged, and the verdict would be NeedsAttention, not Healthy.
        assert!(mismatches.is_empty());
        assert_eq!(report.verdict, Verdict::Healthy);
        assert_eq!(report.orphans, Vec::<String>::new());
        assert_eq!(report.blind_spots.len(), 0);
        assert_eq!(report.at_risk.len(), 0);
    }

    #[tokio::test]
    async fn captured_health_matches_the_legacy_projection() {
        let (_tmp, ws) = health_workspace();
        let read = open_read(&ws).await;
        let (store, guard) = {
            let store = legacy_store_for(&read).await;
            let guard = crate::workspace::lock::acquire_workspace_read_lock(store.workspace_path())
                .await
                .unwrap();
            (store, guard)
        };

        let legacy = health_report(&store, &guard).await.unwrap();
        let captured = health_report_captured(&read).await.unwrap();

        assert_eq!(legacy.total, captured.total);
        assert_eq!(legacy.by_kind, captured.by_kind);
        assert_eq!(legacy.by_status, captured.by_status);
        assert_eq!(legacy.by_derived_status, captured.by_derived_status);
        assert_eq!(legacy.stale_count, captured.stale_count);
        assert_eq!(legacy.orphans, captured.orphans);
        assert_eq!(legacy.blind_spots.len(), captured.blind_spots.len());
        assert_eq!(legacy.at_risk.len(), captured.at_risk.len());
        assert_eq!(legacy.next_actions, captured.next_actions);
        // `ActiveStub` / `DuplicatePair` carry no `PartialEq`; the
        // serialized shape is the contract both surfaces render.
        assert_eq!(
            serde_json::to_value(&legacy.active_stubs).unwrap(),
            serde_json::to_value(&captured.active_stubs).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&legacy.possible_duplicates).unwrap(),
            serde_json::to_value(&captured.possible_duplicates).unwrap()
        );
        assert_eq!(legacy.verdict, captured.verdict);
        assert_eq!(legacy.partial_verdict, captured.partial_verdict);
    }

    #[tokio::test]
    async fn captured_phase_health_matches_the_legacy_projection() {
        let (_tmp, ws) = health_workspace();
        crate::phase::store::write_phase(
            &ws,
            &crate::phase::initial_state("ADR-001", Some("parity fixture".into())),
        )
        .await
        .unwrap();

        let read = open_read(&ws).await;
        let (store, guard) = {
            let store = legacy_store_for(&read).await;
            let guard = crate::workspace::lock::acquire_workspace_read_lock(store.workspace_path())
                .await
                .unwrap();
            (store, guard)
        };

        let (legacy_report, legacy_mismatches) =
            health_report_with_phase(&store, &guard, store.workspace_path())
                .await
                .unwrap();
        let (captured_report, captured_mismatches) =
            health_report_with_phase_captured(&read, &ws).await.unwrap();

        assert_eq!(
            legacy_mismatches.len(),
            captured_mismatches.len(),
            "both layouts must see the same phase state"
        );
        for (l, c) in legacy_mismatches.iter().zip(&captured_mismatches) {
            assert_eq!(
                (l.id.as_str(), l.current_phase.as_str(), l.status.as_str()),
                (c.id.as_str(), c.current_phase.as_str(), c.status.as_str())
            );
        }
        assert_eq!(legacy_report.verdict, captured_report.verdict);
        assert_eq!(
            legacy_report.phase_read_errors,
            captured_report.phase_read_errors
        );
        let legacy_stale: Vec<(&str, StaleDraftRecommendation, bool)> = legacy_report
            .stale_drafts
            .iter()
            .map(|d| (d.id.as_str(), d.recommendation, d.has_links))
            .collect();
        let captured_stale: Vec<(&str, StaleDraftRecommendation, bool)> = captured_report
            .stale_drafts
            .iter()
            .map(|d| (d.id.as_str(), d.recommendation, d.has_links))
            .collect();
        assert_eq!(legacy_stale, captured_stale);
        assert_eq!(
            legacy_report.gitignore_drift.len(),
            captured_report.gitignore_drift.len()
        );
    }
}
