// PROB-060 Phase 0b: integration tests need to call select command modules
// in-process. To avoid duplicating module trees, share via the (small)
// library facade in `src/lib.rs` and import from there in the binary.
use forgeplan::commands;

use clap::{Parser, Subcommand};

/// Load `.env` from the nearest `.forgeplan/` workspace (walk-up from cwd).
///
/// dotenvy's default `dotenv()` only reads `.env` from the current directory,
/// which misses `.forgeplan/.env` — the canonical location for forgeplan
/// API keys (PROB-041). This walks up from cwd to find a workspace and
/// loads its `.env` first. Does not override already-set env vars, so
/// precedence is: shell env > workspace .env > cwd .env.
fn load_workspace_env() {
    if let Ok(cwd) = std::env::current_dir()
        && let Some(ws) = forgeplan_core::workspace::find_workspace(&cwd)
    {
        dotenvy::from_path(ws.join(".env")).ok();
    }
}

#[derive(Parser)]
#[command(
    name = "forgeplan",
    about = "Forge your plan -- structured artifacts with quality scoring"
)]
#[command(version, propagate_version = true)]
struct Cli {
    /// Select the machine-output wire version.
    #[arg(long, global = true, value_name = "VERSION")]
    json_version: Option<std::ffi::OsString>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Query the activity log — append-only JSONL record of every MCP tool
    /// invocation at .forgeplan/logs/tools-YYYY-MM-DD.jsonl. Use this to
    /// reconstruct what the agent did over a time window, attribute LLM-token
    /// spend, or audit destructive operations.
    Activity {
        /// Time window in hours back from now (1..=720, default 24)
        #[arg(long, default_value_t = 24)]
        since_hours: u32,
        /// Filter by tool name. Comma-separated for multiple:
        /// "forgeplan_score,forgeplan_activate"
        #[arg(long)]
        tool: Option<String>,
        /// Filter by status: ok, tool_err, or rpc_err. Omit for all.
        #[arg(long)]
        status: Option<String>,
        /// Cap result set (most recent N). 1..=5000, default 500.
        #[arg(long, default_value_t = 500)]
        limit: u32,
        /// Query the journal for a named constellation instead of a project.
        #[arg(long, conflicts_with = "server")]
        constellation: Option<String>,
        /// Query the server-wide journal.
        #[arg(long, conflicts_with = "constellation")]
        server: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Aggregate statistics from the activity log grouped by tool name:
    /// count, error count, p50/p95 duration, total time. Use to attribute
    /// LLM-token spend and identify slow tools.
    ActivityStats {
        /// Time window in hours (1..=720, default 24)
        #[arg(long, default_value_t = 24)]
        since_hours: u32,
        /// Query the journal for a named constellation instead of a project.
        #[arg(long, conflicts_with = "server")]
        constellation: Option<String>,
        /// Query the server-wide journal.
        #[arg(long, conflicts_with = "constellation")]
        server: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Restore a soft-deleted artifact from the most recent non-consumed
    /// receipt in `.forgeplan/trash/`. Works for delete (recreates row +
    /// moves projection back), supersede (resets status + drops link), and
    /// deprecate (resets status). Refuses if a different artifact with the
    /// same ID currently exists. TTL default: 30 days from the destructive op.
    Restore {
        /// Artifact ID to recover from the most recent non-consumed receipt
        id: String,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Reverse the most recent destructive operation (delete, supersede, or
    /// deprecate) by reading the soft-delete trash and applying restore to
    /// the most recently written non-consumed receipt. If no matching receipt
    /// is found, returns an error with guidance; the tool never guesses.
    UndoLast {
        /// Time window (hours) to search for the last destructive op (1..=720, default 24)
        #[arg(long, default_value_t = 24)]
        within_hours: u32,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Initialize a new .forgeplan/ workspace
    Init {
        /// Reinitialize config + indices in an existing .forgeplan/.
        /// PROB-068: --force is now strictly additive — it never
        /// overwrites existing artifact .md bodies. Only `config.yaml`
        /// is rewritten and missing directories / the LanceDB index
        /// are recreated. An auto-backup is taken unless
        /// `--no-backup` is also passed.
        #[arg(long)]
        force: bool,
        /// Non-interactive mode (skip prompts, use defaults)
        #[arg(long, short = 'y')]
        yes: bool,
        /// Scan for existing documents and import them
        #[arg(long)]
        scan: bool,
        /// Skip the safety auto-backup that `--force` would otherwise
        /// create (`.forgeplan-backup-<timestamp>/`). PROB-068: backups
        /// are on by default to protect against the historical data
        /// loss vector; opt out only when you've already exported.
        #[arg(long)]
        no_backup: bool,
        /// Download the embedding model without asking.
        ///
        /// Interactive runs are asked (default no); `--yes` never downloads,
        /// so agents and CI cannot pull ~2.1 GB by accident. Use this when a
        /// scripted install genuinely wants semantic search ready up front.
        #[arg(long)]
        with_model: bool,
    },
    /// Create a new artifact from template
    New {
        /// Artifact kind: prd, epic, spec, rfc, adr, problem, solution, evidence, note, refresh
        kind: String,
        /// Artifact title
        title: String,
        /// Skip duplicate-detection prompt and create anyway
        #[arg(long, visible_alias = "force")]
        allow_duplicate: bool,
    },
    /// List artifacts
    List {
        /// Filter by kind (prd, epic, spec, rfc, adr, etc.)
        #[arg(long, short = 't')]
        r#type: Option<String>,
        /// Filter by status (draft, active, etc.)
        #[arg(long, short)]
        status: Option<String>,
        /// Filter by tag. Supports "key=value" or bare "key" (matches any value).
        /// Examples: --tag source=code, --tag legacy
        #[arg(long)]
        tag: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show project status dashboard
    Status {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Add tags to an artifact
    Tag {
        /// Artifact ID (e.g. PRD-001)
        id: String,
        /// Tags to add (e.g. source=code layer=auth legacy)
        #[arg(required = true)]
        tags: Vec<String>,
    },
    /// Remove tags from an artifact
    Untag {
        /// Artifact ID
        id: String,
        /// Tags to remove
        #[arg(required = true)]
        tags: Vec<String>,
    },
    /// Start brownfield discovery — creates session, prints protocol for agent
    Discover {
        #[command(subcommand)]
        action: DiscoverAction,
    },
    /// Validate artifact completeness against schema rules
    Validate {
        /// Artifact ID (validates all if omitted)
        id: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
        /// Run adversarial (devil's advocate) review
        #[arg(long)]
        adversarial: bool,
        /// CI mode: exit code 1 if any MUST rules fail
        #[arg(long)]
        ci: bool,
    },
    /// Compute R_eff quality score for decisions with evidence
    Score {
        /// Artifact ID (omit with --all to score everything)
        id: Option<String>,
        /// Score all active decision artifacts and update cached R_eff
        #[arg(long)]
        all: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Estimate effort for an artifact based on FR and Phase items
    Estimate {
        /// Artifact ID to estimate
        id: String,
        /// Override grade for all items (junior|middle|senior|principal|ai)
        #[arg(long)]
        grade: Option<String>,
        /// Use grade profile from config (domain-aware)
        #[arg(long)]
        my_grade: bool,
        /// Use LLM-based complexity scoring instead of rule-based heuristics
        #[arg(long)]
        llm_score: bool,
        /// Manual complexity overrides: FR-001=5,FR-002=3 (Fibonacci: 1,2,3,5,8,13)
        #[arg(long)]
        complexity: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Link two artifacts with a typed relationship
    Link {
        /// Source artifact ID
        source: String,
        /// Target artifact ID
        target: String,
        /// Relationship type: informs, based_on, supersedes, contradicts, refines
        #[arg(long, default_value = "informs")]
        relation: String,
        /// Issue #286: if an edge already exists between source and target with
        /// a DIFFERENT relation, replace it (idempotent upsert). Without this
        /// flag, an existing edge with a different relation surfaces as an
        /// error and the call fails — matching the pre-issue-#286 behaviour.
        /// Used to fix mis-typed `based_on` / `informs` choices without
        /// destroying the artifact via `forgeplan delete`.
        #[arg(long)]
        replace: bool,
        /// Issue #288 Part A: when the link source is a complete evidence
        /// artifact (kind=evidence + status=draft + body has verdict +
        /// congruence_level), silently activate it draft → active in the
        /// same call. Mirrors `auto_activate_source_if_complete` on the
        /// MCP `forgeplan_link` tool. No-op when the source doesn't meet
        /// the criteria.
        #[arg(long)]
        auto_activate_complete: bool,
    },
    /// Remove a relation between two artifacts
    Unlink {
        /// Source artifact ID
        source: String,
        /// Target artifact ID
        target: String,
        /// Relationship type to remove
        #[arg(long, default_value = "informs")]
        relation: String,
    },
    /// Generate mermaid dependency graph of linked artifacts
    Graph {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
        /// Issue #287 Phase F: filter edges to brownfield kinds only
        /// (UC / GLOS / INV / SCEN / HYP / DM). Pipeline edges
        /// (PRD / RFC / ADR / EPIC / SPEC) are dropped from output.
        /// Domain-model subgraph clusters are preserved.
        #[arg(long)]
        brownfield_only: bool,
    },
    /// Search artifacts (smart by default: keyword + semantic + boosters)
    Search {
        /// Search query
        query: String,
        /// Filter by kind (prd, rfc, adr, note, ...)
        #[arg(long, short = 't')]
        r#type: Option<String>,
        /// Filter by status (draft, active, superseded, deprecated, stale)
        #[arg(long, short = 's')]
        status: Option<String>,
        /// Filter by depth (tactical, standard, deep, critical)
        #[arg(long)]
        depth: Option<String>,
        /// Only artifacts with evidence linked (R_eff > 0)
        #[arg(long)]
        with_evidence: bool,
        /// Only artifacts WITHOUT evidence (blind spots)
        #[arg(long, conflicts_with = "with_evidence")]
        no_evidence: bool,
        /// Only artifacts created after this date (YYYY-MM-DD)
        #[arg(long)]
        since: Option<String>,
        /// Disable graph expansion (1-hop neighbors in results)
        #[arg(long)]
        no_expand: bool,
        /// Force keyword-only search (substring grep)
        #[arg(long, conflicts_with = "semantic")]
        keyword: bool,
        /// Force semantic-only search (vector similarity)
        #[arg(long, conflicts_with = "keyword")]
        semantic: bool,
        /// Max results to return (default: 20)
        #[arg(long, short = 'n', default_value = "20")]
        limit: usize,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Detect stale artifacts with expired valid_until
    Stale {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show methodology session state (current phase, active artifact)
    Session {
        /// Reset session to Idle
        #[arg(long)]
        reset: bool,
        /// Output as JSON for machine consumption (status view only)
        #[arg(long)]
        json: bool,
    },
    /// Show checkbox progress for artifacts
    Progress {
        /// Artifact ID (shows all if omitted)
        id: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Claim an artifact (PRD-057 multi-agent coordination — soft signal "I'm working on this")
    Claim {
        /// Artifact ID to claim (e.g. PRD-057)
        id: String,
        /// Agent identity ("name/version"). Defaults to `cli/<version>`.
        #[arg(long)]
        agent: Option<String>,
        /// Time-to-live in minutes (default 30, max 1440 = 24h, min 1)
        #[arg(long, default_value = "30")]
        ttl_minutes: u32,
        /// Optional free-form note surfaced by `forgeplan claims`
        #[arg(long)]
        note: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// List active claims (sorted by expiry, soonest first)
    Claims {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show evidence decay impact on R_eff scores
    Decay {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Compare estimated vs actual hours — calibrate estimation accuracy
    CalibrateEstimate {
        /// Artifact ID to calibrate
        id: String,
        /// Actual hours spent
        #[arg(long)]
        actual_hours: f64,
        /// Grade to compare (junior, mid, senior). Defaults to total score.
        #[arg(long)]
        grade: Option<String>,
    },
    /// Suggest depth level (Tactical/Standard/Deep/Critical) based on artifact content
    Calibrate {
        /// Artifact ID (checks all if omitted)
        id: Option<String>,
    },
    /// Promote a memory to a full artifact (e.g., forgeplan promote mem-xxx --kind prd)
    Promote {
        /// Memory ID to promote (e.g., mem-auth-decisions)
        memory_id: String,
        /// Target artifact kind: prd, rfc, adr, note, problem, etc.
        #[arg(long)]
        kind: String,
    },
    /// Generate an artifact using AI from a natural language description
    Generate {
        /// Artifact kind: prd, epic, spec, rfc, adr, problem, solution, evidence
        kind: String,
        /// Description of what to generate
        description: String,
    },
    /// Analyze an artifact using FPF ADI reasoning cycle (Abduction→Deduction→Induction)
    ///
    /// REQUIRES LLM: generates structured three-hypothesis ADI output through
    /// the provider configured in `.forgeplan/config.yaml::llm`.
    ///
    /// AUTHENTICATION: HTTP providers use the API-key environment variable
    /// named by `llm.api_key_env`. Local subscription providers reuse an
    /// existing stock CLI login and need no API key in ForgePlan:
    ///
    ///     llm:
    ///       provider: codex-cli
    ///       model: gpt-5.1-codex
    ///
    /// Supported local profiles are `claude-code`, `codex-cli`, `devin-cli`,
    /// `gemini-cli`, and `cursor-agent`. They are explicit opt-ins for personal
    /// local development, not production/shared/CI use. Each invocation consumes
    /// the corresponding vendor plan and is subject to that vendor's terms.
    #[command(long_about)]
    Reason {
        /// Artifact ID to analyze
        id: String,
        /// Output structured JSON instead of markdown
        #[arg(long)]
        json: bool,
        /// Save ADI analysis as a Note artifact linked to the source
        #[arg(long)]
        save: bool,
        /// Inject relevant FPF patterns into the ADI prompt
        #[arg(long)]
        fpf: bool,
    },
    /// Decompose a PRD into RFC tasks using AI
    Decompose {
        /// PRD artifact ID to decompose
        id: String,
    },
    /// Single-call reasoning context — artifact + graph + validation + scoring
    Context {
        /// Artifact ID
        id: String,
        /// Output as JSON for machine consumption (primary mode for AI agents)
        #[arg(long)]
        json: bool,
    },
    /// Read a full artifact by ID
    Get {
        /// Artifact ID
        id: String,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Update artifact metadata or body
    Update {
        /// Artifact ID
        id: String,
        /// New status (draft, active, superseded, deprecated)
        #[arg(long)]
        status: Option<String>,
        /// New title
        #[arg(long)]
        title: Option<String>,
        /// New depth (tactical, standard, deep)
        #[arg(long)]
        depth: Option<String>,
        /// New body content (use @filepath to read from file)
        #[arg(long)]
        body: Option<String>,
    },
    /// Delete an artifact
    Delete {
        /// Artifact ID
        id: String,
        /// Skip confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Suggest depth level and artifact pipeline for a task description
    Route {
        /// Task description in natural language
        description: String,
        /// Optional: use LLM to explain the routing decision (deprecated, use --level 1)
        #[arg(long)]
        explain: bool,
        /// Routing level: 0 = keywords (default), 1 = LLM-classified
        #[arg(long)]
        level: Option<u8>,
    },
    /// Review an artifact — run validation and show lifecycle checklist
    Review {
        /// Artifact ID
        id: String,
    },
    /// Activate an artifact (draft → active) with validation gate
    Activate {
        /// Artifact ID
        id: String,
        /// Force activation even if validation has MUST errors
        #[arg(long)]
        force: bool,
    },
    /// Supersede an artifact (active → superseded) with replacement link
    Supersede {
        /// Artifact ID to supersede
        id: String,
        /// Replacement artifact ID
        #[arg(long)]
        by: String,
    },
    /// Deprecate an artifact (active/stale → deprecated) with reason
    Deprecate {
        /// Artifact ID
        id: String,
        /// Reason for deprecation
        #[arg(long)]
        reason: String,
    },
    /// Release a claim (PRD-057). Idempotent — missing claim = success.
    Release {
        /// Artifact ID to release
        id: String,
        /// Agent identity. Defaults to `cli/<version>` (or empty when --force).
        #[arg(long)]
        agent: Option<String>,
        /// Force-release regardless of holder (orchestrator escape hatch)
        #[arg(long)]
        force: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Generate Keep-a-Changelog–shaped release notes from artifacts that
    /// changed between two git refs. Walks `git log` over
    /// `.forgeplan/{prds,problems,evidence,rfcs,adrs,specs,epics,solutions}/`
    /// and categorises each touched artifact: PRD→Added, PROB→Fixed,
    /// EVID-on-security→Security, RFC/ADR→Changed. Quality gate: only
    /// artifacts with `status==active` or `r_eff_score > 0` are emitted
    /// (override with `--draft`).
    #[command(name = "release-notes")]
    ReleaseNotes {
        /// Git ref to start from (default: latest tag).
        #[arg(long)]
        since: Option<String>,
        /// Git ref to end at (default: HEAD).
        #[arg(long)]
        until: Option<String>,
        /// Output format: text, markdown (alias md), json. Default: markdown.
        #[arg(long, default_value = "markdown")]
        output: String,
        /// Disable the quality gate — include active artifacts without
        /// evidence and drafts with r_eff_score=0.
        #[arg(long)]
        draft: bool,
    },
    /// Renew a stale artifact (stale → active) with extended validity
    Renew {
        /// Artifact ID
        id: String,
        /// Reason for renewal
        #[arg(long)]
        reason: String,
        /// New valid_until date (YYYY-MM-DD)
        #[arg(long)]
        until: String,
    },
    /// Reopen an artifact — creates a NEW draft artifact, deprecates the old one
    Reopen {
        /// Artifact ID to reopen
        id: String,
        /// Reason for reopening
        #[arg(long)]
        reason: String,
    },
    /// Install /forge skill for Claude Code
    SetupSkill,
    /// One-time per-machine preparation: `fpl` alias + embedding model
    ///
    /// `cargo install` has no post-install hook and does not create the `fpl`
    /// alias that brew and install.sh get from cargo-dist's `bin-aliases`, so
    /// a source install has `forgeplan` but no `fpl`. This creates it, and
    /// downloads the ~2.1 GB embedding model up front rather than letting the
    /// first semantic search stall for minutes with no explanation.
    ///
    /// Idempotent, and neither step is required for ForgePlan to work.
    Setup {
        /// Explicitly authorize semantic access for this workspace and prepare its configured model.
        #[arg(long, conflicts_with_all = ["skip_model", "skip_alias", "skip_hooks"])]
        semantic: bool,
        /// Skip the embedding-model download.
        #[arg(long)]
        skip_model: bool,
        /// Skip creating the `fpl` alias.
        #[arg(long)]
        skip_alias: bool,
        /// Skip installing the git hooks that keep the index in step with
        /// `git pull` and branch switches (PROB-097).
        #[arg(long)]
        skip_hooks: bool,
    },
    /// FPF Knowledge Base — dashboard, ingest, search, sections
    #[command(subcommand)]
    Fpf(FpfCommands),
    /// Show pipeline compliance gaps by depth
    Gaps {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show F-G-R quality scores (Formality, Granularity, Reliability)
    Fgr {
        /// Artifact ID (scores all if omitted)
        id: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Scan codebase for source modules
    Scan {
        /// Path to project root (default: current dir)
        #[arg(long)]
        path: Option<String>,
    },
    /// Show decision coverage per code module
    Coverage {
        /// Backfill "Affected Files" section into artifacts missing it
        #[arg(long)]
        backfill: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Compute a parallel-safe work plan for N sub-agents (PRD-057 dispatcher)
    Dispatch {
        /// Number of sub-agents the orchestrator can hand work to (>=1, max 64)
        #[arg(long, short = 'n')]
        agents: u32,
        /// Optional filter: only artifacts with this parent Epic ID
        #[arg(long)]
        epic: Option<String>,
        /// Optional filter: only consider artifacts of this kind (prd/rfc/spec/...)
        #[arg(long, short = 't')]
        kind: Option<String>,
        /// Status filter (default `draft`; pass `any` for all states)
        #[arg(long, short = 's', default_value = "draft")]
        status: String,
        /// Jaccard threshold for file-overlap conflict detection (default 0.3)
        #[arg(long, default_value = "0.3")]
        overlap_threshold: f64,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Check for drifted decisions (affected files changed after decision)
    Drift {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show blocked artifacts and their dependencies
    Blocked {
        /// Specific artifact ID to check (optional)
        id: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show blind spots — decisions without evidence, orphan artifacts
    Blindspots {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Issue #287 Phase C — surface brownfield orphans: uncovered use cases,
    /// unverified invariants, orphan glossary terms, untriangulated hypotheses
    Orphans {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Issue #287 Phase C — detect cross-artifact contradictions
    /// (v1: hypothesis_duplicate via Jaccard on titles)
    Contradictions {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Issue #289 — detect pipeline anomalies (stuck drafts, orphan links,
    /// mis-typed based_on, etc.). Each entry carries severity + tier +
    /// suggested_resolution so orchestrators can dispatch fixes.
    Anomalies {
        /// Filter by anomaly kind (snake_case: stuck_draft, orphan_link,
        /// mistyped_based_on, missing_must_section, expired_evidence,
        /// weakest_link_unresolvable, phase_mismatch, circular_dependency,
        /// duplicate_artifact)
        #[arg(long)]
        kind: Option<String>,
        /// Filter by severity (low, medium, high)
        #[arg(long)]
        severity: Option<String>,
        /// Only return anomalies observed at or after this RFC 3339 timestamp
        #[arg(long)]
        since: Option<String>,
        /// Output as JSON instead of human-readable table
        #[arg(long)]
        json: bool,
    },
    /// Show decision journal — chronological timeline with R_eff scores
    Journal {
        /// Filter by kind (adr, note, problem, solution)
        #[arg(long, short = 't')]
        r#type: Option<String>,
        /// Show only at-risk decisions (no evidence, stale, low R_eff)
        #[arg(long)]
        risk: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Show project health dashboard — gaps, risks, blind spots, next actions
    Health {
        /// Compact one-line output for hooks/scripts
        #[arg(long)]
        compact: bool,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
        /// CI mode: exit code 1 if issues found (for pipeline gates)
        #[arg(long)]
        ci: bool,
        /// Fail thresholds for --ci (e.g., "orphans=5,blind_spots=3,stale=2")
        #[arg(long)]
        fail_on: Option<String>,
        /// Strict mode: exit 1 if verdict is NeedsAttention/Unhealthy or
        /// any of {orphans, blind_spots, active_stubs, at_risk} > 0.
        /// Designed for CI gates that want a single boolean signal.
        /// Empty workspaces and advisory-only signals (e.g. phase mismatches)
        /// keep exit 0.
        #[arg(long)]
        strict: bool,
    },
    /// Capture a decision from conversation into a Note or ADR artifact
    Capture {
        /// The decision statement
        decision: String,
        /// Additional context (optional)
        #[arg(long)]
        context: Option<String>,
    },
    /// Export all artifacts to JSON file
    Export {
        /// Output file path (default: .forgeplan/export.json)
        #[arg(long, short)]
        output: Option<String>,
        /// Output as JSON for machine consumption — without --output prints
        /// the export bundle to stdout; with --output prints the write
        /// confirmation object.
        #[arg(long)]
        json: bool,
    },
    /// Import artifacts from JSON file
    Import {
        /// Path to JSON export file
        path: String,
        /// Overwrite existing artifacts
        #[arg(long)]
        force: bool,
    },
    /// Scan for existing docs and import as artifacts
    #[command(name = "scan-import")]
    ScanImport {
        /// Directory to scan (default: standard doc dirs)
        #[arg(long)]
        path: Option<String>,
        /// Preview only, don't actually import
        #[arg(long)]
        dry_run: bool,
    },
    /// Show artifact hierarchy as ASCII tree
    Tree {
        /// Root artifact ID (shows all roots if omitted)
        id: Option<String>,
        /// Maximum depth (default: unlimited)
        #[arg(long, default_value = "99")]
        depth: usize,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show artifacts in topological order (dependency order)
    Order {
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Read advisory phase state for an artifact. Returns current_phase,
    /// workflow_type, timestamps, and the full append-only transition history
    /// from `.forgeplan/state/<id>.yaml`. If no state file exists yet
    /// (pre-PRD-056 artifact or phase tracking was disabled), returns
    /// `current_phase: unknown` -- never an error. Phase tracking is advisory
    /// and never blocks other tools.
    Phase {
        /// Artifact ID whose phase state to read
        id: String,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Manually advance (or set) the advisory phase marker for an artifact.
    /// Appends a transition to the history. Does NOT validate phase ordering --
    /// advisory layer allows out-of-order jumps (e.g. direct `done` override).
    /// Full phase enforcement lands in a later PRD under EPIC-005. Use when
    /// auto-advancement missed a transition or when reclassifying workflow state.
    #[command(name = "phase-advance")]
    PhaseAdvance {
        /// Artifact ID to advance
        id: String,
        /// Target phase: shape, validate, adi, code, test, audit, evidence, done
        #[arg(long, value_enum)]
        to: commands::phase_advance::PhaseArg,
        /// Optional reason / justification (recorded in history)
        #[arg(long)]
        reason: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Run schema migrations on existing workspace
    Migrate,
    /// PROB-060 Phase 0b — atomic CI assigner of `assigned_number`. Walks
    /// `.forgeplan/**/*.md` in `--head`, finds candidates with
    /// `assigned_number: null`, computes `next = max(assigned_number)+1`
    /// per kind from `--base` git ref, rewrites frontmatter (no file
    /// rename — Phase 2.1). LanceDB-free per ADR-003. Wrapped in production
    /// by `.github/workflows/assign-id.yml` `concurrency: forgeplan-id-assign`.
    CiAssignId {
        /// PR number (informational, used in commit message). Required in CI.
        #[arg(long, default_value_t = 0)]
        pr: u64,
        /// Repo slug "owner/name" (informational). Default: detect from origin.
        #[arg(long)]
        repo: Option<String>,
        /// Git ref for "destination" state for max(assigned_number) lookup.
        #[arg(long, default_value = "origin/dev")]
        base: String,
        /// Git ref for "incoming" PR state.
        #[arg(long, default_value = "HEAD")]
        head: String,
        /// Workspace root. Default: cwd.
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
        /// Do not write frontmatter; print what would change.
        #[arg(long)]
        dry_run: bool,
        /// On slug collision (slug already exists on --base), suggest
        /// `<slug>-<assigned_number>` rename. Phase 0b: warning only.
        #[arg(long)]
        auto_suffix: bool,
        /// Emit machine-readable JSON to stdout.
        #[arg(long)]
        json: bool,
    },
    /// PROB-060 Phase 0b — EVID-C migration dry-run. Scans all artifacts
    /// in `.forgeplan/`, computes the slug each would receive under
    /// SPEC-005 rules, and detects per-kind collisions before Phase 4
    /// migration. Read-only — never mutates `.md` files.
    ///
    /// Hybrid resolution: default = fail-and-list (exit 1 on collisions);
    /// `--auto-suffix` adds `suggested_resolution` per collision in JSON.
    MigrateDryRun(commands::migrate_dry_run::MigrateDryRunArgs),
    /// PRD-077 FR-023 Part B — import known API-key env vars
    /// (GEMINI_API_KEY, OPENAI_API_KEY, ANTHROPIC_API_KEY) from the
    /// process environment into `.forgeplan/secrets.env` so keys live
    /// project-local instead of in your shell rc. Default is dry-run;
    /// pass `--apply` to write.
    #[command(name = "migrate-secrets")]
    MigrateSecretsCommand(commands::migrate_secrets::MigrateSecretsArgs),
    /// PROB-060 Phase 2.4 (W2.C) — manual cleanup tool for post-merge
    /// identity drift. Scans `.forgeplan/<kind>/*.md`, detects four
    /// drift categories (filename mismatch, missing `predicted_number`,
    /// body-links drift, duplicate `assigned_number`), and either
    /// reports (`--check-only`) or auto-fixes the safe categories.
    /// LanceDB is never touched; run `forgeplan scan-import` afterwards
    /// if the index needs to be rebuilt.
    ReconcileIds(commands::reconcile_ids::ReconcileIdsArgs),
    /// Rebuild LanceDB index from .md files (files-first sync)
    Reindex,
    /// Run one Constellation index maintenance pass (capture → reconcile →
    /// publish, verified), optionally draining the embedding queue
    Index {
        /// Also drain the embedding queue for this profile (requires the
        /// semantic-search build feature)
        #[arg(long)]
        embed_profile: Option<String>,
        /// Deadline for the whole pass, in seconds
        #[arg(long, default_value = "300")]
        deadline_secs: u64,
        /// List a read-only page of documents in the published generation
        #[arg(long, conflicts_with = "embed_profile")]
        list: bool,
        /// First document to show with --list
        #[arg(long, default_value = "0", requires = "list")]
        offset: usize,
        /// List all generations under lance/ with size and protection
        /// state (current / leased / keepable) — the generation index
        #[arg(long, conflicts_with_all = ["embed_profile", "list"])]
        generations: bool,
        /// Garbage-collect generations: keep the newest N deletable ones
        /// plus CURRENT and anything a live reader holds pinned
        #[arg(long, conflicts_with_all = ["embed_profile", "list", "generations"],
               value_name = "KEEP")]
        gc: Option<usize>,
        /// Explicitly repair invalid or quarantined vectors.
        #[arg(long, conflicts_with_all = ["embed_profile", "list", "generations", "gc"])]
        repair_vectors: bool,
    },
    /// Generate embeddings for all artifacts (semantic search)
    Embed,
    /// Show change log — audit trail of artifact mutations
    Log {
        /// Filter by artifact ID
        id: Option<String>,
        /// Maximum number of entries (default: 20)
        #[arg(long, short = 'n', default_value = "20")]
        limit: usize,
        /// Filter by source (cli, file_edit, git_sync, reindex)
        #[arg(long)]
        source: Option<String>,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Save a memory (fact, convention, procedure) for later recall
    Remember {
        /// Text to remember (omit for --list or --forget)
        text: Option<String>,
        /// Memory category: fact, convention, procedure, insight
        #[arg(long, short)]
        category: Option<String>,
        /// List all memories
        #[arg(long)]
        list: bool,
        /// Forget (delete) a memory by ID
        #[arg(long)]
        forget: Option<String>,
    },
    /// Recall memories — search, filter, list
    Recall {
        /// Search query (substring match in title/body)
        query: Option<String>,
        /// Filter by category
        #[arg(long, short)]
        category: Option<String>,
        /// Max results (default: 10)
        #[arg(long, short = 'n', default_value = "10")]
        limit: usize,
        /// Output as JSON for machine consumption
        #[arg(long)]
        json: bool,
    },
    /// Watch .forgeplan/ files and sync changes to LanceDB in real time
    Watch {
        /// Also run a Constellation maintenance pass after each change batch:
        /// the corrected 0A/0B index stays fresh alongside the legacy sync
        #[arg(long)]
        constellation: bool,
    },
    /// Sync artifact changes from git operations (pull/merge) into LanceDB
    GitSync {
        /// Git ref to diff against (default: ORIG_HEAD from last pull/merge)
        #[arg(long)]
        since: Option<String>,
    },
    /// Start MCP server (stdio transport) for AI agent integration
    Serve {
        /// Run a Constellation maintenance pass + embedding-queue drain in the
        /// background while serving (explicit opt-in; the index itself is
        /// never required for reads)
        #[arg(long)]
        auto_index: bool,
        /// Server profile: `full` (default — all tools) or
        /// `constellation-read` (stage-5 read profile — only scope/snapshot
        /// handle reads; no write tools, no raw paths accepted)
        #[arg(long, default_value = "full")]
        profile: String,
        /// Workspace this process maintains, when it is not the one the server
        /// was started in.
        ///
        /// Absent, the maintenance host follows the process's working directory.
        /// Present, it follows **this** path — so `serve --auto-index
        /// --workspace Y` in a checkout of X maintains Y and never X. Without
        /// the flag, `forgeplan serve` started in X had no way to keep a second
        /// workspace current at all, and any attempt to infer one from the
        /// server's own default resolution would silently pick X again.
        #[arg(long, value_name = "PATH")]
        workspace: Option<std::path::PathBuf>,
    },
    /// MCP integration helpers (install config for AI agent clients)
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
    /// Playbook runtime (PRD-065 / SPEC-003) — declarative YAML
    /// orchestration with delegations to external plugins.
    Playbook {
        #[command(subcommand)]
        action: PlaybookAction,
    },
    /// Ingest engine (PRD-066 / SPEC-004) — apply mapping YAML to plugin
    /// outputs, generate forge artifacts with file:line source refs.
    Ingest {
        /// Path to mapping YAML file
        #[arg(long)]
        mapping: std::path::PathBuf,
        /// Source path (file or dir to ingest)
        #[arg(long)]
        source: std::path::PathBuf,
        /// Print drafts without writing
        #[arg(long)]
        dry_run: bool,
        /// Allow update of existing artifacts (vs skip on hash match)
        #[arg(long)]
        update: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Plugin detection + recommendations (PRD-067) — list installed
    /// plugins, doctor health-check, info on specific plugin.
    Plugins {
        #[command(subcommand)]
        action: PluginsAction,
    },
    /// Constellation registry — named sets of `.forgeplan` sources that
    /// `search`/`get` fan out over. The registry lives in
    /// `~/.forgeplan/constellations.yaml`: per-user, shared by every
    /// ForgePlan instance on the machine.
    Constellation {
        #[command(subcommand)]
        action: commands::constellation::ConstellationAction,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Start MCP server (alias for `forgeplan serve`)
    Serve {
        /// Run a Constellation maintenance pass + embedding-queue drain in the
        /// background while serving. Same meaning as `forgeplan serve
        /// --auto-index`, and on an already-migrated workspace it is implied.
        #[arg(long)]
        auto_index: bool,
        /// Workspace this process maintains, when it is not the one the server
        /// was started in. Same meaning as `forgeplan serve --workspace`.
        #[arg(long, value_name = "PATH")]
        workspace: Option<std::path::PathBuf>,
    },
    /// Install forgeplan MCP config into a client (Claude / Cursor / Windsurf).
    ///
    /// Smart-merge: replaces command/args/transport, preserves existing `env`.
    /// Idempotent — safe to re-run.
    Install {
        /// Target client: claude, cursor, or windsurf
        #[arg(long, short)]
        client: String,
        /// Config scope: user (global) or project (local). Default: user.
        #[arg(long, short, default_value = "user")]
        scope: String,
        /// Override binary path (default: detected from current_exe)
        #[arg(long, conflicts_with = "use_name")]
        binary_path: Option<std::path::PathBuf>,
        /// Use short name instead of absolute path: forgeplan or fpl.
        /// Requires PATH to include the binary's directory at MCP launch time.
        /// macOS GUI apps may not inherit shell PATH — use absolute path
        /// (the default) for maximum portability.
        #[arg(long, conflicts_with = "binary_path")]
        use_name: Option<String>,
        /// Print proposed change without writing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum PlaybookAction {
    /// List available playbooks (built-in + installed packs) with applicable
    /// recommendations based on project signals.
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show playbook structure (steps, delegations, requires).
    Show {
        /// Playbook name (e.g. brownfield-code) or path to .yaml file
        target: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Validate playbook YAML against SPEC-003 schema.
    Validate {
        /// Playbook name (e.g. brownfield-code) or path to .yaml file
        target: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Run a playbook — sequential step execution with delegations.
    Run {
        /// Playbook name or path
        target: String,
        /// Confirm execution (required — prevents accidental runs)
        #[arg(long)]
        yes: bool,
        /// Allow `Delegation::Command` (shell-exec) steps to run.
        /// PROB-053 / PRD-074 §FR-1: default-deny gate for the CWE-78
        /// surface. Implies `--yes`. Alternative: set `[playbook]
        /// allow_shell = true` in workspace `config.yaml`.
        #[arg(long)]
        allow_shell: bool,
        /// Print steps without executing
        #[arg(long)]
        dry_run: bool,
        /// Start from specific step (1-indexed)
        #[arg(long)]
        step: Option<usize>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum PluginsAction {
    /// List installed plugins (Claude / agent-skills / Cursor / Forgeplan).
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Health check across known plugins — reports missing, outdated, OK.
    Doctor {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show details for a specific plugin (path, version, description).
    Info {
        /// Plugin name (e.g. c4-architecture)
        name: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DiscoverAction {
    /// Start a new discovery session — prints protocol for AI agent
    Start {
        /// Project name for the discovery session
        name: String,
    },
    /// List all discovery sessions in the workspace
    List,
    /// Show status of a discovery session
    Show {
        /// Session ID (e.g. disc-20260407-abc)
        session_id: String,
    },
    /// Mark a discovery session as completed
    Complete {
        /// Session ID to complete
        session_id: String,
    },
}

#[derive(Subcommand)]
enum FpfCommands {
    /// Show FPF dashboard — bounded contexts, quality scores, explore-exploit actions
    Dashboard,
    /// Ingest FPF spec into knowledge base
    Ingest {
        /// Path to FPF sections directory
        #[arg(long)]
        path: Option<String>,
    },
    /// Search FPF knowledge base
    Search {
        /// Search query
        query: String,
        /// Max results
        #[arg(long, default_value = "5")]
        limit: usize,
        /// Use semantic vector search (requires --features semantic-search; falls back to keyword otherwise)
        #[arg(long)]
        semantic: bool,
    },
    /// Show a specific FPF section
    Section {
        /// Section ID (e.g. "B.3", "C.2.2")
        id: String,
        /// Show summary only (first 500 chars)
        #[arg(long)]
        summary: bool,
    },
    /// List all FPF sections
    List,
    /// Show FPF knowledge base status — source, ingested count, staleness
    Status,
    /// List active FPF rules grouped by action (EXPLORE/INVESTIGATE/EXPLOIT)
    Rules {
        /// Flat priority-linear table instead of action-grouped tree
        #[arg(long)]
        flat: bool,
        /// Output full rule dump as JSON
        #[arg(long)]
        json: bool,
    },
    /// Check which FPF rules match a given artifact
    Check {
        /// Artifact ID (e.g. PRD-041)
        id: String,
        /// Show unmatched rule names too
        #[arg(long)]
        verbose: bool,
        /// Output full RuleCheckResult as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Default)]
struct MachineSelectors {
    version: Option<std::ffi::OsString>,
    json: bool,
    native_json: bool,
    invalid_version: bool,
}

// Use clap's option declarations to avoid interpreting option values as flags.
fn machine_selectors(args: &[std::ffi::OsString], root: &clap::Command) -> MachineSelectors {
    let mut command = root;
    let mut result = MachineSelectors::default();
    let mut args = args.iter().skip(1).peekable();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let Some(text) = arg.to_str() else { continue };
        if text == "--json-version" || text.starts_with("--json-version=") {
            if result.version.is_some() || result.invalid_version {
                result.invalid_version = true;
            }
            let value = if let Some((_, value)) = text.split_once('=') {
                Some(std::ffi::OsString::from(value))
            } else if args
                .peek()
                .is_some_and(|next| !next.to_string_lossy().starts_with('-'))
            {
                args.next().cloned()
            } else {
                None
            };
            match value {
                Some(value) if result.version.is_none() && !result.invalid_version => {
                    result.version = Some(value)
                }
                _ => result.invalid_version = true,
            }
            continue;
        }
        if text == "--json" || text.starts_with("--json=") {
            result.json = true;
            continue;
        }
        if let Some(name) = text.strip_prefix("--") {
            let (name, attached) = name
                .split_once('=')
                .map_or((name, None), |(name, value)| (name, Some(value)));
            if command.get_name() == "release-notes" && name == "output" {
                result.native_json = attached.map_or_else(
                    || args.peek().is_some_and(|value| value.as_os_str() == "json"),
                    |value| value == "json",
                );
            }
            if attached.is_none()
                && let Some(option) = command.get_arguments().find(|option| {
                    option.get_long() == Some(name) && option.get_action().takes_values()
                })
                && args.peek().is_some_and(|next| {
                    next.as_os_str() != "--"
                        && (option.is_allow_hyphen_values_set()
                            || !next.to_string_lossy().starts_with('-'))
                })
            {
                args.next();
            }
            continue;
        }
        if let Some(short) = text.strip_prefix('-') {
            for (offset, flag) in short.char_indices() {
                if let Some(option) = command.get_arguments().find(|option| {
                    option.get_short() == Some(flag) && option.get_action().takes_values()
                }) {
                    if offset + flag.len_utf8() == short.len()
                        && args.peek().is_some_and(|next| {
                            next.as_os_str() != "--"
                                && (option.is_allow_hyphen_values_set()
                                    || !next.to_string_lossy().starts_with('-'))
                        })
                    {
                        args.next();
                    }
                    break;
                }
            }
            continue;
        }
        if let Some(next) = command.find_subcommand(text) {
            command = next;
        }
    }
    result
}

fn emit_machine_error(version: forgeplan::json_envelope::JsonVersion, code: &str, message: &str) {
    let legacy = serde_json::json!({"ok": false, "error": format!("{code}: {message}")});
    if let Err(error) = forgeplan::json_envelope::emit_failure_version(
        version,
        &legacy,
        code,
        message,
        &serde_json::Map::new(),
    ) {
        eprintln!("Error emitting machine response: {error}");
    }
    eprintln!("Error: {code}: {message}");
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    #[cfg(feature = "semantic-search")]
    match forgeplan_core::embed::run_internal_model_worker_if_requested() {
        Ok(true) => return std::process::ExitCode::SUCCESS,
        Ok(false) => {}
        Err(_) => {
            eprintln!("Error: internal model worker failed");
            return std::process::ExitCode::from(1);
        }
    }
    use clap::{CommandFactory, FromArgMatches};
    use forgeplan::json_envelope::{JsonVersion, select_version};

    let mut args: Vec<_> = std::env::args_os().collect();
    let declarations = Cli::command();
    let selectors = machine_selectors(&args, &declarations);
    let parsed = declarations.clone().try_get_matches_from(&args);
    if let Err(error) = &parsed
        && !error.use_stderr()
    {
        let code = error.exit_code();
        if let Err(print_error) = error.print() {
            eprintln!("Error writing clap diagnostic: {print_error}");
        }
        return std::process::ExitCode::from(code as u8);
    }
    let environment = std::env::var_os("FORGEPLAN_JSON");
    let selected = if selectors.invalid_version {
        Err("missing or repeated JSON version")
    } else {
        select_version(
            selectors.version.as_deref(),
            selectors.json || selectors.native_json,
            environment.as_deref(),
        )
    };
    let selected = match selected {
        Ok(selected) => selected,
        Err(message) => {
            emit_machine_error(JsonVersion::V1, "invalid_json_selection", message);
            return std::process::ExitCode::from(2);
        }
    };
    let matches = match parsed {
        Ok(matches) => matches,
        Err(error) => {
            if let Some(version) = selected {
                let message = if version == JsonVersion::V2 {
                    "invalid command arguments".to_string()
                } else {
                    error.to_string()
                };
                emit_machine_error(version, "invalid_arguments", &message);
            }
            let code = error.exit_code();
            if selected != Some(JsonVersion::V2)
                && let Err(print_error) = error.print()
            {
                eprintln!("Error writing clap diagnostic: {print_error}");
            }
            return std::process::ExitCode::from(code as u8);
        }
    };
    let mut declaration = &declarations;
    let mut leaf = &matches;
    while let Some((name, child)) = leaf.subcommand() {
        if let Some(next) = declaration.find_subcommand(name) {
            declaration = next;
        }
        leaf = child;
    }
    // `release-notes --output json` already selects its v1 formatter.
    // Do not inject an undeclared `--json` flag or opt it into v2.
    let native_v1 = selectors.native_json && selected == Some(JsonVersion::V1);
    let needs_injection = selected.is_some() && !selectors.json && !native_v1;
    if let Some(version) = selected {
        if !native_v1
            && !declaration
                .get_arguments()
                .any(|arg| arg.get_long() == Some("json"))
        {
            emit_machine_error(
                version,
                "unsupported_json_operation",
                "this command does not declare machine output",
            );
            return std::process::ExitCode::from(2);
        }
        if needs_injection {
            let at = args
                .iter()
                .position(|arg| arg == "--")
                .unwrap_or(args.len());
            args.insert(at, "--json".into());
        }
    }
    let decoded = if needs_injection {
        Cli::try_parse_from(args)
    } else {
        Cli::from_arg_matches(&matches)
    };
    let cli = match decoded {
        Ok(cli) => cli,
        Err(error) => {
            if let Some(version) = selected {
                let message = if version == JsonVersion::V2 {
                    "invalid command arguments".to_string()
                } else {
                    error.to_string()
                };
                emit_machine_error(version, "invalid_arguments", &message);
            } else if let Err(print_error) = error.print() {
                eprintln!("Error writing clap diagnostic: {print_error}");
            }
            return std::process::ExitCode::from(2);
        }
    };
    let _ = &cli.json_version;
    if matches!(
        &cli.command,
        Commands::Session { reset: true, .. } | Commands::Coverage { backfill: true, .. }
    ) && let Some(version) = selected
    {
        emit_machine_error(
            version,
            "unsupported_json_operation",
            "machine output is not supported for this operation",
        );
        return std::process::ExitCode::from(2);
    }
    if selected == Some(JsonVersion::V2)
        && !(matches!(
            matches.subcommand_name(),
            Some(
                "activity"
                    | "activity-stats"
                    | "claims"
                    | "plugins"
                    | "migrate-dry-run"
                    | "migrate-secrets"
                    | "restore"
                    | "undo-last"
                    | "playbook"
                    | "ci-assign-id"
                    | "coverage"
                    | "session"
                    | "reason"
                    | "log"
                    | "score"
                    | "ingest"
                    | "reconcile-ids"
                    | "anomalies"
                    | "search"
                    | "get"
                    | "dispatch"
                    | "blindspots"
                    | "blocked"
                    | "claim"
                    | "context"
                    | "contradictions"
                    | "decay"
                    | "drift"
                    | "estimate"
                    | "export"
                    | "fgr"
                    | "gaps"
                    | "graph"
                    | "health"
                    | "journal"
                    | "list"
                    | "order"
                    | "orphans"
                    | "phase"
                    | "phase-advance"
                    | "progress"
                    | "recall"
                    | "release"
                    | "stale"
                    | "status"
                    | "tree"
                    | "validate"
            )
        ) || matches!(
            &cli.command,
            Commands::Fpf(FpfCommands::Rules { .. } | FpfCommands::Check { .. })
        ) || matches.subcommand_name() == Some("constellation")
            && matches!(
                matches
                    .subcommand()
                    .and_then(|(_, child)| child.subcommand_name()),
                Some("get" | "search" | "graph" | "impact" | "pack")
            ))
    {
        emit_machine_error(
            JsonVersion::V2,
            "unsupported_json_operation",
            "this command has not yet adopted version 2 output",
        );
        return std::process::ExitCode::from(2);
    }
    if forgeplan::json_envelope::set_selected_version(selected).is_err() {
        eprintln!("Error: machine-output selection was already initialized");
        return std::process::ExitCode::from(1);
    }
    match run(cli).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            if matches!(
                error.downcast_ref::<forgeplan::json_envelope::EmissionError>(),
                Some(forgeplan::json_envelope::EmissionError::Publish(_))
            ) {
                eprintln!("Error: {error:#}");
                return std::process::ExitCode::from(1);
            }
            match selected {
                Some(JsonVersion::V2) => {
                    if let Some(failure) =
                        forgeplan::commands::common::resolution_failure_details(&error)
                    {
                        let candidates: Vec<_> = failure
                            .candidates
                            .iter()
                            .map(|candidate| {
                                serde_json::json!({
                                    "canonical_key": candidate.canonical_key,
                                    "display_id": candidate.display_id,
                                    "title": candidate.title,
                                    "relative_path": candidate.relative_path.to_string_lossy(),
                                })
                            })
                            .collect();
                        let details = serde_json::Map::from_iter([
                            ("input".into(), serde_json::json!(failure.input)),
                            ("candidates".into(), serde_json::json!(candidates)),
                        ]);
                        let legacy =
                            serde_json::json!({"ok": false, "error": "artifact resolution failed"});
                        if let Err(emission) = forgeplan::json_envelope::emit_failure(
                            &legacy,
                            failure.code,
                            "artifact resolution failed",
                            &details,
                        ) {
                            eprintln!("Error emitting machine response: {emission}");
                        }
                    } else if let Some(unavailable) =
                        error.downcast_ref::<forgeplan::commands::search::SemanticUnavailable>()
                    {
                        let details = match unavailable {
                            forgeplan::commands::search::SemanticUnavailable::FeatureDisabled => {
                                serde_json::Map::new()
                            }
                            forgeplan::commands::search::SemanticUnavailable::NoEligibleRows {
                                eligible_rows,
                                expected_rows,
                            } => serde_json::Map::from_iter([
                                ("eligible_rows".into(), serde_json::json!(eligible_rows)),
                                ("expected_rows".into(), serde_json::json!(expected_rows)),
                            ]),
                        };
                        let legacy = serde_json::json!({"ok": false, "error": "semantic results unavailable"});
                        if let Err(emission) = forgeplan::json_envelope::emit_failure(
                            &legacy,
                            "semantic_unavailable",
                            &unavailable.to_string(),
                            &details,
                        ) {
                            eprintln!("Error emitting machine response: {emission}");
                        }
                    } else if let Some((code, details)) = matches
                        .subcommand()
                        .filter(|(name, _)| *name == "constellation")
                        .and_then(|(_, child)| child.subcommand_name())
                        .and_then(|leaf| {
                            forgeplan::commands::constellation::json_v2_failure(&error, leaf)
                        })
                    {
                        let legacy = serde_json::json!({"ok": false, "error": "command failed"});
                        if let Err(emission) = forgeplan::json_envelope::emit_failure(
                            &legacy,
                            code,
                            "command failed",
                            details,
                        ) {
                            eprintln!("Error emitting machine response: {emission}");
                        }
                    } else {
                        let code = if error
                            .downcast_ref::<forgeplan::json_envelope::EmissionError>()
                            .is_some()
                        {
                            "internal"
                        } else {
                            match matches.subcommand_name() {
                                Some("activity" | "activity-stats") => "activity_io_error",
                                Some("list" | "claims" | "status" | "graph" | "stale") => {
                                    "read_failed"
                                }
                                Some("decay") => "scoring_failed",
                                Some(
                                    "progress" | "validate" | "score" | "context" | "get"
                                    | "reason",
                                ) => "source_or_resolution_error",
                                Some("estimate") => "estimate_failed",
                                Some("claim") => "claim_failed",
                                Some("search") => "search_failed",
                                Some("restore" | "undo-last") => "restore_failed",
                                _ => "internal",
                            }
                        };
                        emit_machine_error(JsonVersion::V2, code, "command failed");
                    }
                }
                Some(JsonVersion::V1) => {
                    let (legacy, code, message) = if let Some(unavailable) =
                        error.downcast_ref::<forgeplan::commands::search::SemanticUnavailable>()
                    {
                        (
                            serde_json::json!({"ok": false, "error": format!("semantic_unavailable: {unavailable}")}),
                            "semantic_unavailable",
                            "semantic results unavailable",
                        )
                    } else {
                        (
                            serde_json::json!({"ok": false, "error": format!("{error:#}")}),
                            "internal",
                            "command failed",
                        )
                    };
                    if let Err(emission) = forgeplan::json_envelope::emit_failure(
                        &legacy,
                        code,
                        message,
                        &serde_json::Map::new(),
                    ) {
                        eprintln!("Error emitting machine response: {emission}");
                    }
                    eprintln!("Error: {error:#}");
                }
                None => eprintln!("Error: {error:#}"),
            }
            std::process::ExitCode::from(
                forgeplan::commands::common::resolution_exit_code(&error).unwrap_or(1),
            )
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    // Load .env from workspace first (.forgeplan/.env via walk-up from cwd),
    // then fall back to cwd .env. Neither call overrides shell env vars —
    // precedence: shell env > workspace .env > cwd .env.
    load_workspace_env();
    dotenvy::dotenv().ok();

    match cli.command {
        Commands::Activity {
            since_hours,
            tool,
            status,
            limit,
            constellation,
            server,
            json,
        } => {
            commands::activity::run(
                since_hours,
                tool.as_deref(),
                status.as_deref(),
                limit,
                json,
                constellation.as_deref(),
                server,
            )
            .await
        }
        Commands::ActivityStats {
            since_hours,
            json,
            constellation,
            server,
        } => {
            commands::activity_stats::run(since_hours, json, constellation.as_deref(), server).await
        }
        Commands::Restore { id, json } => commands::restore::run(&id, json).await,
        Commands::UndoLast { within_hours, json } => {
            commands::undo_last::run(within_hours, json).await
        }
        Commands::Init {
            force,
            yes,
            scan,
            no_backup,
            with_model,
        } => commands::init::run(force, yes, scan, no_backup, with_model).await,
        Commands::New {
            kind,
            title,
            allow_duplicate,
        } => commands::new::run(&kind, &title, allow_duplicate).await,
        Commands::List {
            r#type,
            status,
            tag,
            json,
        } => commands::list::run(r#type.as_deref(), status.as_deref(), tag.as_deref(), json).await,
        Commands::Status { json } => commands::status::run(json).await,
        Commands::Tag { id, tags } => commands::tag::run_add(&id, &tags).await,
        Commands::Untag { id, tags } => commands::tag::run_remove(&id, &tags).await,
        Commands::Discover { action } => match action {
            DiscoverAction::Start { name } => commands::discover::run_start(&name).await,
            DiscoverAction::List => commands::discover::run_list().await,
            DiscoverAction::Show { session_id } => commands::discover::run_show(&session_id).await,
            DiscoverAction::Complete { session_id } => {
                commands::discover::run_complete(&session_id).await
            }
        },
        Commands::Validate {
            id,
            json,
            adversarial,
            ci,
        } => commands::validate::run(id.as_deref(), json, adversarial, ci).await,
        Commands::Score { id, all, json } => {
            if all {
                commands::score::run_all(json).await
            } else {
                commands::score::run(id.as_deref(), json).await
            }
        }
        Commands::Estimate {
            id,
            grade,
            my_grade,
            llm_score,
            complexity,
            json,
        } => {
            commands::estimate::run(
                &id,
                grade.as_deref(),
                my_grade,
                llm_score,
                complexity.as_deref(),
                json,
            )
            .await
        }
        Commands::Link {
            source,
            target,
            relation,
            replace,
            auto_activate_complete,
        } => {
            commands::link::run(&source, &target, &relation, replace, auto_activate_complete).await
        }
        Commands::Unlink {
            source,
            target,
            relation,
        } => commands::link::run_unlink(&source, &target, &relation).await,
        Commands::Graph {
            json,
            brownfield_only,
        } => commands::graph::run(json, brownfield_only).await,
        Commands::Search {
            query,
            r#type,
            status,
            depth,
            with_evidence,
            no_evidence,
            since,
            no_expand,
            keyword,
            semantic,
            limit,
            json,
        } => {
            let mode = if keyword {
                commands::search::SearchMode::Keyword
            } else if semantic {
                commands::search::SearchMode::Semantic
            } else {
                commands::search::SearchMode::Smart
            };
            commands::search::run(
                &query,
                r#type.as_deref(),
                status.as_deref(),
                depth.as_deref(),
                with_evidence,
                no_evidence,
                since.as_deref(),
                no_expand,
                mode,
                limit,
                json,
            )
            .await
        }
        Commands::Stale { json } => commands::stale::run(json).await,
        Commands::Session { reset, json } => {
            if reset {
                commands::session::run_reset();
                Ok(())
            } else {
                commands::session::run_status(json)
            }
        }
        Commands::Progress { id, json } => commands::progress::run(id.as_deref(), json).await,
        Commands::Claim {
            id,
            agent,
            ttl_minutes,
            note,
            json,
        } => {
            commands::claim::run(
                &id,
                agent.as_deref(),
                Some(ttl_minutes),
                note.as_deref(),
                json,
            )
            .await
        }
        Commands::Claims { json } => commands::claims::run(json).await,
        Commands::Decay { json } => commands::decay::run(json).await,
        Commands::Calibrate { id } => commands::calibrate::run(id.as_deref()).await,
        Commands::CalibrateEstimate {
            id,
            actual_hours,
            grade,
        } => commands::calibrate_estimate::run(&id, actual_hours, grade.as_deref()).await,
        Commands::Promote { memory_id, kind } => commands::promote::run(&memory_id, &kind).await,
        Commands::Generate { kind, description } => {
            commands::generate::run(&kind, &description).await
        }
        Commands::Reason {
            id,
            json,
            save,
            fpf,
        } => commands::reason::run(&id, json, save, fpf).await,
        Commands::Decompose { id } => commands::decompose::run(&id).await,
        Commands::Context { id, json } => commands::context::run(&id, json).await,
        Commands::Get { id, json } => commands::get::run(&id, json).await,
        Commands::Update {
            id,
            status,
            title,
            depth,
            body,
        } => {
            commands::update::run(
                &id,
                status.as_deref(),
                title.as_deref(),
                depth.as_deref(),
                body.as_deref(),
            )
            .await
        }
        Commands::Delete { id, yes } => commands::delete::run(&id, yes).await,
        Commands::Scan { path } => commands::coverage::run_scan(path.as_deref()).await,
        Commands::Coverage { backfill, json } => {
            if backfill {
                commands::coverage::run_backfill().await
            } else {
                commands::coverage::run_coverage(json).await
            }
        }
        Commands::Dispatch {
            agents,
            epic,
            kind,
            status,
            overlap_threshold,
            json,
        } => {
            commands::dispatch::run(
                agents,
                epic.as_deref(),
                kind.as_deref(),
                Some(status.as_str()),
                Some(overlap_threshold),
                json,
            )
            .await
        }
        Commands::Drift { json } => commands::drift::run(json).await,
        Commands::Blocked { id, json } => commands::blocked::run(id.as_deref(), json).await,
        Commands::Blindspots { json } => commands::blindspots::run(json).await,
        Commands::Orphans { json } => commands::orphans::run(json).await,
        Commands::Contradictions { json } => commands::contradictions::run(json).await,
        Commands::Anomalies {
            kind,
            severity,
            since,
            json,
        } => commands::anomalies::run(kind, severity, since, json).await,
        Commands::Journal { r#type, risk, json } => {
            commands::journal::run(r#type.as_deref(), risk, json).await
        }
        Commands::Health {
            compact,
            json,
            ci,
            fail_on,
            strict,
        } => commands::health::run(compact, json, ci, fail_on, strict).await,
        Commands::Route {
            description,
            explain,
            level,
        } => commands::route::run(&description, explain, level).await,
        Commands::Review { id } => commands::review::run(&id).await,
        Commands::Activate { id, force } => commands::activate::run(&id, force).await,
        Commands::Supersede { id, by } => commands::supersede::run(&id, &by).await,
        Commands::Deprecate { id, reason } => commands::deprecate::run(&id, &reason).await,
        Commands::Release {
            id,
            agent,
            force,
            json,
        } => commands::release::run(&id, agent.as_deref(), force, json).await,
        Commands::ReleaseNotes {
            since,
            until,
            output,
            draft,
        } => commands::release_notes::run(since.as_deref(), until.as_deref(), &output, draft).await,
        Commands::Renew { id, reason, until } => commands::renew::run(&id, &reason, &until).await,
        Commands::Reopen { id, reason } => commands::reopen::run(&id, &reason).await,
        Commands::SetupSkill => commands::setup_skill::run().await,
        Commands::Setup {
            semantic,
            skip_model,
            skip_alias,
            skip_hooks,
        } => {
            if semantic {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
                let workspace = commands::common::find_workspace_path()?;
                let home = dirs::home_dir()
                    .filter(|path| path.is_dir())
                    .ok_or_else(|| {
                        anyhow::anyhow!("Cannot determine an existing home directory")
                    })?;
                commands::setup::run_semantic_setup(&workspace, &home, deadline).await
            } else {
                commands::setup::run(skip_model, skip_alias, skip_hooks).await
            }
        }
        Commands::Fpf(sub) => match sub {
            FpfCommands::Dashboard => commands::fpf::run_dashboard().await,
            FpfCommands::Ingest { path } => commands::fpf::run_ingest(path.as_deref()).await,
            FpfCommands::Search {
                query,
                limit,
                semantic,
            } => commands::fpf::run_search(&query, limit, semantic).await,
            FpfCommands::Section { id, summary } => commands::fpf::run_section(&id, summary).await,
            FpfCommands::List => commands::fpf::run_list().await,
            FpfCommands::Status => commands::fpf::run_status().await,
            FpfCommands::Rules { flat, json } => commands::fpf::run_rules(flat, json).await,
            FpfCommands::Check { id, verbose, json } => {
                commands::fpf::run_check(&id, verbose, json).await
            }
        },
        Commands::Gaps { json } => commands::gaps::run(json).await,
        Commands::Fgr { id, json } => commands::fgr::run(id.as_deref(), json).await,
        Commands::Capture { decision, context } => {
            commands::capture::run(&decision, context.as_deref()).await
        }
        Commands::Export { output, json } => commands::export::run(output.as_deref(), json).await,
        Commands::Import { path, force } => commands::import_cmd::run(&path, force).await,
        Commands::ScanImport { path, dry_run } => {
            commands::scan_import::run(path.as_deref(), dry_run).await
        }
        Commands::Tree { id, depth, json } => commands::tree::run(id.as_deref(), depth, json).await,
        Commands::Order { json } => commands::order::run(json).await,
        Commands::Phase { id, json } => commands::phase::run(&id, json).await,
        Commands::PhaseAdvance {
            id,
            to,
            reason,
            json,
        } => commands::phase_advance::run(&id, to, reason.as_deref(), json).await,
        Commands::Migrate => commands::migrate::run().await,
        Commands::CiAssignId {
            pr,
            repo,
            base,
            head,
            workspace,
            dry_run,
            auto_suffix,
            json,
        } => {
            // PROB-060 Phase 0b — propagate exit codes 0/1/2/3/4 per CD-1.
            let args = commands::ci_assign_id::CiAssignIdArgs {
                pr,
                repo,
                base,
                head,
                workspace,
                dry_run,
                auto_suffix,
                json,
            };
            let code = commands::ci_assign_id::run(args).await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::MigrateDryRun(args) => {
            // PROB-060 Phase 0b — propagate non-zero exit codes via std::process::exit
            // so shells distinguish "no collisions (0)" / "collisions (1)" /
            // "scan error (2)". Returning anyhow::Result<()> alone collapses
            // 1/2 to a generic 1.
            let code = commands::migrate_dry_run::run(args).await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::MigrateSecretsCommand(args) => {
            // PRD-077 FR-023 Part B — same exit-code propagation as
            // migrate-dry-run: 0 success, 1 partial failure, 2 workspace
            // not found.
            let code = commands::migrate_secrets::run(args).await?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::ReconcileIds(args) => {
            // PROB-060 Phase 2.4 — same exit-code propagation as
            // migrate-dry-run. 0 = clean, 1 = drift detected, 2 = scan error.
            let code = commands::reconcile_ids::run(args)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Commands::Reindex => commands::reindex::run().await,
        Commands::Index {
            embed_profile,
            deadline_secs,
            list,
            offset,
            generations,
            gc,
            repair_vectors,
        } => {
            if repair_vectors {
                commands::index::repair_vectors(deadline_secs).await
            } else if list {
                commands::index::list(offset).await
            } else if generations {
                commands::index::generations()
            } else if let Some(keep) = gc {
                commands::index::gc(keep).await
            } else {
                commands::index::run(embed_profile, deadline_secs).await
            }
        }
        Commands::Embed => commands::embed::run().await,
        Commands::Log {
            id,
            limit,
            source,
            json,
        } => commands::log_cmd::run(id.as_deref(), source.as_deref(), limit, json).await,
        Commands::Remember {
            text,
            category,
            list,
            forget,
        } => {
            commands::remember::run(
                text.as_deref(),
                category.as_deref(),
                list,
                forget.as_deref(),
            )
            .await
        }
        Commands::Recall {
            query,
            category,
            limit,
            json,
        } => commands::recall::run(query.as_deref(), category.as_deref(), limit, json).await,
        Commands::Watch { constellation } => commands::watch::run(constellation).await,
        Commands::Constellation { action } => commands::constellation::run(action).await,
        Commands::GitSync { since } => commands::git_sync::run(since.as_deref()).await,
        Commands::Serve {
            auto_index,
            profile,
            workspace,
        } => match profile.as_str() {
            "constellation-read" => forgeplan_mcp::constellation_read::run_read_stdio().await,
            "full" => {
                let cwd = std::env::current_dir()?;
                forgeplan_mcp::serve_with_maintenance(cwd, workspace.as_deref(), auto_index).await
            }
            other => {
                anyhow::bail!("unknown serve profile {other:?} — `full` or `constellation-read`")
            }
        },
        Commands::Mcp { action } => match action {
            McpAction::Serve {
                auto_index,
                workspace,
            } => {
                let cwd = std::env::current_dir()?;
                // `forgeplan mcp serve` is an alias for `forgeplan serve`, so
                // it takes the same `--workspace` scoping for maintenance: an
                // alias that silently ignored the flag would be a second way to
                // maintain the wrong workspace.
                forgeplan_mcp::serve_with_maintenance(cwd, workspace.as_deref(), auto_index).await
            }
            McpAction::Install {
                client,
                scope,
                binary_path,
                use_name,
                dry_run,
            } => {
                let opts = commands::mcp::InstallOptions {
                    client: commands::mcp::McpClient::parse(&client)?,
                    scope: commands::mcp::Scope::parse(&scope)?,
                    binary_path,
                    use_name,
                    dry_run,
                };
                commands::mcp::run_install(opts).await
            }
        },
        Commands::Playbook { action } => match action {
            PlaybookAction::List { json } => commands::playbook::run_list(json).await,
            PlaybookAction::Show { target, json } => {
                commands::playbook::run_show(&target, json).await
            }
            PlaybookAction::Validate { target, json } => {
                commands::playbook::run_validate(&target, json).await
            }
            PlaybookAction::Run {
                target,
                yes,
                allow_shell,
                dry_run,
                step,
                json,
            } => {
                commands::playbook::run_execute(&target, yes, allow_shell, dry_run, step, json)
                    .await
            }
        },
        Commands::Ingest {
            mapping,
            source,
            dry_run,
            update,
            json,
        } => commands::ingest::run(&mapping, &source, dry_run, update, json).await,
        Commands::Plugins { action } => match action {
            PluginsAction::List { json } => commands::plugins::run_list(json).await,
            PluginsAction::Doctor { json } => commands::plugins::run_doctor(json).await,
            PluginsAction::Info { name, json } => commands::plugins::run_info(&name, json).await,
        },
    }
}

#[cfg(test)]
mod machine_selector_tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn options_consuming_values_and_literal_terminator_hide_selectors() {
        let args = [
            "forgeplan",
            "list",
            "--tag=--json",
            "--",
            "--json-version=2",
        ]
        .map(std::ffi::OsString::from);
        let selected = machine_selectors(&args, &Cli::command());
        assert!(!selected.json);
        assert!(selected.version.is_none());
        assert!(!selected.invalid_version);
        let args = ["forgeplan", "list", "--tag", "--", "--json"].map(std::ffi::OsString::from);
        let selected = machine_selectors(&args, &Cli::command());
        assert!(!selected.json);
        let args = ["forgeplan", "list", "--tag", "--json"].map(std::ffi::OsString::from);
        assert!(machine_selectors(&args, &Cli::command()).json);
    }

    #[test]
    fn duplicate_and_missing_version_are_invalid() {
        for args in [
            vec!["forgeplan", "session", "--json-version"],
            vec![
                "forgeplan",
                "session",
                "--json-version=1",
                "--json-version=1",
            ],
        ] {
            let args: Vec<_> = args.into_iter().map(std::ffi::OsString::from).collect();
            assert!(machine_selectors(&args, &Cli::command()).invalid_version);
        }
    }

    #[test]
    fn semantic_setup_requires_an_explicit_nonconflicting_flag() {
        use clap::Parser;
        let plain = Cli::try_parse_from(["forgeplan", "setup"]).unwrap();
        assert!(matches!(
            plain.command,
            Commands::Setup {
                semantic: false,
                ..
            }
        ));
        let explicit = Cli::try_parse_from(["forgeplan", "setup", "--semantic"]).unwrap();
        assert!(matches!(
            explicit.command,
            Commands::Setup { semantic: true, .. }
        ));
        for flag in ["--skip-model", "--skip-alias", "--skip-hooks"] {
            assert!(Cli::try_parse_from(["forgeplan", "setup", "--semantic", flag]).is_err());
        }
    }
    #[test]
    fn vector_repair_is_explicit_and_excludes_other_index_modes() {
        use clap::Parser;
        let parsed = Cli::try_parse_from([
            "forgeplan",
            "index",
            "--repair-vectors",
            "--deadline-secs",
            "12",
        ])
        .unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Index {
                repair_vectors: true,
                deadline_secs: 12,
                ..
            }
        ));
        for args in [
            &["forgeplan", "index", "--repair-vectors", "--list"][..],
            &["forgeplan", "index", "--repair-vectors", "--generations"][..],
            &["forgeplan", "index", "--repair-vectors", "--gc", "1"][..],
            &[
                "forgeplan",
                "index",
                "--repair-vectors",
                "--embed-profile",
                "profile",
            ][..],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }
}
