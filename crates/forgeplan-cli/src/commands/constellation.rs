//! `forgeplan constellation` — the source-registry commands (stage 2).
//!
//! The registry is a per-user file, `~/.forgeplan/constellations.yaml`, so
//! these verbs work from any directory and from any ForgePlan build — a
//! constellation made by one CLI instance is visible to every other.
//!
//! `search` and `get` fan out over the active constellation's sources
//! through the federation facade: a source with a published index answers
//! from its pinned generation, one without is read from canonical
//! markdown, and a source that cannot answer is a named failure — never
//! zero silent matches.

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Subcommand;

use forgeplan_core::constellation::context_pack::{self, ContextPack};
use forgeplan_core::constellation::export as exp;
use forgeplan_core::constellation::facade;
use forgeplan_core::constellation::federation::{self, QueryMode};
use forgeplan_core::constellation::graph::{self, GraphBounds, GraphOutcome};
use forgeplan_core::constellation::impact::{self, ImpactBounds, ImpactReport, ImpactSeverity};
use forgeplan_core::constellation::registry::{self, SourceRole};
use forgeplan_core::constellation::snapshot as snap;

use super::common;

fn print_get_failures(failures: &[federation::SourceFailure]) {
    for _failure in failures {
        println!("  (incomplete: source unavailable)");
    }
}

#[derive(Debug)]
struct PublicReadError {
    legacy_code: String,
    v2_code: &'static str,
    details: serde_json::Map<String, serde_json::Value>,
    /// PRD-071 remediation, set only for failures that name one repair.
    fix: Option<String>,
}

impl std::fmt::Display for PublicReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.legacy_code)?;
        // Human path only: JSON envelopes carry `details.class` instead,
        // and their stderr bytes are contract-frozen.
        if let Some(fix) = &self.fix
            && crate::json_envelope::selected_version().is_none()
        {
            write!(formatter, "\n{fix}")?;
        }
        Ok(())
    }
}

impl std::error::Error for PublicReadError {}

fn public_read_error(error: forgeplan_core::constellation::ConstellationError) -> anyhow::Error {
    use forgeplan_core::artifact::canonical_key::ResolveError;
    use forgeplan_core::constellation::ConstellationError;
    let legacy_code = error.code().as_str().to_owned();
    let mut details = serde_json::Map::new();
    let mut fix = None;
    let v2_code = match error {
        ConstellationError::SourceUnavailable { detail } => {
            // A stored `root_binding` the live root no longer matches (e.g.
            // a dev-based binding from before a macOS reboot): typed class
            // for machines, a same-path rebind `Fix:` line for humans.
            if registry::root_binding_changed(&detail) {
                details.insert(
                    "class".into(),
                    serde_json::json!(registry::ROOT_BINDING_CHANGED_CLASS),
                );
                fix = registry::root_binding_rebind_hint(&detail);
            }
            "constellation_source_unavailable"
        }
        ConstellationError::InvalidPackRequest { .. } => "invalid_pack_options",
        ConstellationError::Resolve(ResolveError::InvalidSelector { .. }) => "invalid_cursor",
        ConstellationError::IncompletePack { .. } => {
            details.insert("detail".into(), serde_json::json!("pack is incomplete"));
            "incomplete_pack"
        }
        ConstellationError::InsufficientBudget {
            budget_tokens,
            smallest_unit_tokens,
        } => {
            details.insert("budget_tokens".into(), serde_json::json!(budget_tokens));
            details.insert(
                "smallest_unit_tokens".into(),
                serde_json::json!(smallest_unit_tokens),
            );
            "insufficient_budget"
        }
        _ => "internal",
    };
    anyhow::Error::new(PublicReadError {
        legacy_code,
        v2_code,
        details,
        fix,
    })
}

fn public_pack_error(error: forgeplan_core::constellation::ConstellationError) -> anyhow::Error {
    // The pack builders use this variant only for a stale continuation;
    // snapshot loading is classified separately before calling them.
    let stale = matches!(
        error,
        forgeplan_core::constellation::ConstellationError::IndexGenerationUnavailable { .. }
    );
    let mut public = public_read_error(error);
    if stale && let Some(classified) = public.downcast_mut::<PublicReadError>() {
        classified.v2_code = "invalid_cursor";
    }
    public
}

/// Classify only errors whose typed source is valid for this command's schema.
pub fn json_v2_failure<'a>(
    error: &'a anyhow::Error,
    leaf: &str,
) -> Option<(&'static str, &'a serde_json::Map<String, serde_json::Value>)> {
    let error = error.downcast_ref::<PublicReadError>()?;
    // A busy strict search refuses with no data; its typed code is
    // `source_busy`. Mapped here for the search leaf only, so pack and
    // every other leaf keep emitting exactly what they emitted before.
    if leaf == "search" && error.legacy_code == "source_busy" {
        return Some(("source_busy", &error.details));
    }
    let allowed = match leaf {
        "search" => error.v2_code == "constellation_source_unavailable",
        "pack" => true,
        _ => false,
    };
    allowed.then_some((error.v2_code, &error.details))
}

fn refuse_resolution(
    error: forgeplan_core::artifact::canonical_key::ResolveError,
    input: &str,
    json: bool,
) -> Result<()> {
    let error = match error {
        forgeplan_core::artifact::canonical_key::ResolveError::IncompleteCapture { .. } => {
            forgeplan_core::artifact::canonical_key::ResolveError::IncompleteCapture {
                message: "source capture is incomplete".into(),
            }
        }
        other => other,
    };
    let outcome: common::Resolution = Err(error).into();
    let failure = common::resolution_failure(&outcome, input, &[]);
    if json {
        let candidates: Vec<_> = failure
            .candidates
            .iter()
            .map(|candidate| {
                serde_json::json!({
                    "canonical_key": candidate.canonical_key,
                    "display_id": candidate.display_id,
                    "title": candidate.title,
                    "relative_path": candidate.relative_path,
                })
            })
            .collect();
        let legacy = serde_json::json!({
            "error": failure.code, "input": failure.input,
            "candidates": candidates, "message": failure.message,
        });
        let details = legacy.as_object().expect("resolution payload");
        let code = match failure.code {
            "not_found" | "conflicting_canonical_key" | "ambiguous" => failure.code,
            _ => "internal",
        };
        crate::json_envelope::emit_failure(&legacy, code, "artifact resolution failed", details)?;
        // The rich payload above IS the machine answer — richer than the
        // generic `{"ok":false,"error":…}` envelope `main` would append on
        // top of it via `report_error`. Returning `Err` here produced two
        // JSON documents on stdout (SPEC-013 P3 regression). Keep the
        // stderr side identical to the error path and exit directly.
        common::print_resolution_failure(&failure);
        eprintln!("Error: {}", failure.message);
        std::process::exit(match failure.code {
            "not_found" => 3,
            "conflicting_canonical_key" => 4,
            "ambiguous" => 5,
            _ => 1,
        });
    }
    common::print_resolution_failure(&failure);
    Err(common::resolution_failure_error(&failure))
}

#[derive(Subcommand)]
pub enum ConstellationAction {
    /// Create a named constellation. The first one created becomes active.
    Create { name: String },
    /// Add a `.forgeplan` directory as a source. Rejects symlinks and
    /// non-workspaces at registration. Live reads recheck the registered
    /// source boundary.
    Add {
        /// Path to the source's `.forgeplan` directory
        path: PathBuf,
        /// Constellation to add to (default: the active one)
        #[arg(long)]
        to: Option<String>,
        /// Mark the source optional: a strict query tolerates its outage
        /// as a named `failures` entry instead of refusing to answer
        #[arg(long)]
        optional: bool,
    },
    /// Remove a source from a constellation.
    Remove {
        /// Path as it was added (canonicalized before matching)
        path: PathBuf,
        /// Constellation to remove from (default: the active one)
        #[arg(long)]
        from: Option<String>,
    },
    /// Rebind a source after its checkout moved. Source identity is
    /// path-derived, so a moved checkout is a new source. Rebind updates
    /// the registry and, by default, publishes a generation bound to the
    /// new location if an index exists. The old `src:` id stops resolving.
    Rebind {
        /// Stored path, path fragment, or `src:` id (or fragment) of the source
        source: String,
        /// The `.forgeplan` directory's new location
        new_path: PathBuf,
        /// Constellation to rebind in (default: the active one)
        #[arg(long)]
        of: Option<String>,
        /// Update only the registry. A stale index stays unavailable until rebound.
        #[arg(long)]
        skip_index_marker: bool,
        /// Rebind even when the marker at the new path names a checkout
        /// other than the moved one
        #[arg(long)]
        force: bool,
    },
    /// List all constellations and which is active.
    List,
    /// Select the active constellation for `search`/`get`.
    Use { name: String },
    /// List the sources of a constellation (default: active).
    Sources {
        /// Constellation to inspect (default: the active one)
        #[arg(long)]
        of: Option<String>,
    },
    /// Health-check every registered source: reachable, looks like a
    /// workspace, has a published index.
    Doctor,
    /// Pin every source of the active constellation at its current Git
    /// HEAD and write the lockfile to `~/.forgeplan/snapshots/`. Sources
    /// that are not git checkouts are reported, not pinned.
    Snapshot,
    /// Search across the active constellation's sources.
    Search {
        query: String,
        /// Maximum hits (default: 10)
        #[arg(long, short = 'n', default_value = "10")]
        limit: usize,
        /// Read at a recorded snapshot instead of the live sources
        #[arg(long)]
        snapshot: Option<String>,
        /// Tolerate dead sources: even a required source's outage becomes
        /// a `failures` entry on a partial answer instead of an error
        #[arg(long)]
        allow_partial: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch one artifact by id across the active constellation. When two
    /// sources claim the same id the answer is `ambiguous` and names them.
    Get {
        id: String,
        /// Read at a recorded snapshot instead of the live sources
        #[arg(long)]
        snapshot: Option<String>,
        /// Tolerate dead sources: even a required source's outage becomes
        /// a `failures` entry on a partial answer instead of an error
        #[arg(long)]
        allow_partial: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stage 6 — build a budgeted ContextPack for a task: lexical ranking,
    /// evidence units with roles, omissions and a spend receipt.
    Pack {
        /// What the agent must do — the ranking terms come from this text
        task: String,
        /// Estimated token allowance for the complete response (UTF-8 bytes / 4).
        #[arg(long, default_value = "8000")]
        budget: usize,
        /// Exact maximum bytes in the complete output.
        #[arg(long, default_value = "1000000")]
        byte_cap: usize,
        /// Explicit artifact selector, optionally qualified as KEY@source.
        #[arg(long)]
        seed: Vec<String>,
        /// Maximum declared relation depth.
        #[arg(long, default_value = "4")]
        max_depth: usize,
        /// Maximum visited nodes.
        #[arg(long, default_value = "256")]
        max_nodes: usize,
        /// Maximum traversed edges.
        #[arg(long, default_value = "1024")]
        max_edges: usize,
        /// Maximum traversal time in milliseconds.
        #[arg(long, default_value = "5000")]
        max_millis: u64,
        /// Refuse incomplete sources, obligations or page delivery.
        #[arg(long)]
        require_complete: bool,
        /// Continue a previous response on the same basis and presentation.
        #[arg(long)]
        cursor: Option<String>,
        /// Retrieval mode (only lexical is supported).
        #[arg(long, default_value = "lexical")]
        retrieval_mode: String,
        /// Include Mermaid graph navigation.
        #[arg(long)]
        mermaid: bool,
        /// Pack at a recorded snapshot instead of the live sources
        #[arg(long)]
        snapshot: Option<String>,
        /// Tolerate dead sources: even a required source's outage becomes
        /// a `failures` entry on a partial answer instead of an error
        #[arg(long)]
        allow_partial: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// The relation graph of the active constellation (or a recorded
    /// snapshot): every artifact as a source-qualified node, every
    /// declared link as a typed edge with its provenance.
    Graph {
        /// Maximum nodes and edges each (default 500)
        #[arg(long, default_value = "500")]
        limit: usize,
        /// Read at a recorded snapshot instead of the live sources
        #[arg(long)]
        snapshot: Option<String>,
        /// Tolerate dead sources: even a required source's outage becomes
        /// a `failures` entry on a partial answer instead of an error
        #[arg(long)]
        allow_partial: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stage 7 — explainable impact: who depends on this artifact, by
    /// which relation path, and where the bounded walk stopped.
    Impact {
        /// The changed artifact's canonical key or display id
        id: String,
        /// Maximum structural hops (default 4)
        #[arg(long, default_value = "4")]
        depth: usize,
        /// Maximum impacted nodes (default 256)
        #[arg(long, default_value = "256")]
        max_nodes: usize,
        /// Walk at a recorded snapshot instead of the live sources
        #[arg(long)]
        snapshot: Option<String>,
        /// Tolerate dead sources: even a required source's outage becomes
        /// a `failures` entry on a partial answer instead of an error
        #[arg(long)]
        allow_partial: bool,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Stage 9 — portable export: every document and edge of the active
    /// constellation (or a recorded snapshot) as JSONL or SCIP-shaped
    /// records, with provenance and no absolute local paths.
    Export {
        /// Record format: `jsonl` (constellation-export-v1) or `scip`
        #[arg(long, default_value = "jsonl")]
        format: String,
        /// Export at a recorded snapshot instead of the live sources
        #[arg(long)]
        snapshot: Option<String>,
        /// Tolerate dead sources: even a required source's outage becomes
        /// a `failures` record in the stream instead of an error
        #[arg(long)]
        allow_partial: bool,
        /// Write to this file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

/// Load the per-user registry (`~/.forgeplan/constellations.yaml`).
///
/// `pub(crate)` so `link` can check a `KEY@qualifier` target against the
/// registered sources — warn-only there, never a gate.
pub(crate) fn load_registry() -> Result<(PathBuf, registry::ConstellationRegistry)> {
    let path = registry::default_registry_path().map_err(|e| anyhow::anyhow!("{e}"))?;
    let registry = registry::load(&path).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((path, registry))
}

fn bind_active(
    registry: &registry::ConstellationRegistry,
    budget: &mut forgeplan_core::constellation::capture::CaptureBudget,
) -> Result<federation::RegisteredSources> {
    let name = registry
        .current
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no active constellation"))?;
    let selected = registry::bind_named_sources(registry, name, budget)
        .ok_or_else(|| anyhow::anyhow!("active constellation is not registered"))?;
    if selected.is_empty() {
        anyhow::bail!("the active constellation has no sources");
    }
    Ok(selected)
}

fn save_registry(path: &std::path::Path, registry: &registry::ConstellationRegistry) -> Result<()> {
    registry::save(path, registry).map_err(|e| anyhow::anyhow!("{e}"))
}

/// `--allow-partial` → the query mode the read runs under. Strict is the
/// default: a required source that cannot answer fails the command with
/// `source_unavailable` instead of producing a partial answer that would
/// read as complete.
fn query_mode(allow_partial: bool) -> QueryMode {
    if allow_partial {
        QueryMode::AllowPartial
    } else {
        QueryMode::Strict
    }
}

/// The constellation `--to`/`--from`/`--of` names, or the active one.
fn resolve_name(
    registry: &registry::ConstellationRegistry,
    explicit: Option<&str>,
) -> Result<String> {
    if let Some(name) = explicit {
        return Ok(name.to_string());
    }
    registry.current.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "no active constellation — create one with `forgeplan constellation create <name>`"
        )
    })
}

pub async fn run(action: ConstellationAction) -> Result<()> {
    match action {
        ConstellationAction::Create { name } => {
            let (path, mut registry) = load_registry()?;
            registry::create(&mut registry, &name).map_err(|e| anyhow::anyhow!("{e}"))?;
            save_registry(&path, &registry)?;
            println!("Created constellation '{name}' (active)");
            Ok(())
        }
        ConstellationAction::Add { path, to, optional } => {
            let (reg_path, mut registry) = load_registry()?;
            let name = resolve_name(&registry, to.as_deref())?;
            let role = if optional {
                SourceRole::Optional
            } else {
                SourceRole::Required
            };
            let canonical = registry::add_source(&mut registry, &name, &path, role)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            save_registry(&reg_path, &registry)?;
            println!("Added {canonical} to '{name}' (role: {})", role.as_str());
            Ok(())
        }
        ConstellationAction::Remove { path, from } => {
            let (reg_path, mut registry) = load_registry()?;
            let name = resolve_name(&registry, from.as_deref())?;
            let canonical = registry::remove_source(&mut registry, &name, &path)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            save_registry(&reg_path, &registry)?;
            println!("Removed {canonical} from '{name}'");
            Ok(())
        }
        ConstellationAction::Rebind {
            source,
            new_path,
            of,
            skip_index_marker,
            force,
        } => {
            let (reg_path, mut registry) = load_registry()?;
            let name = resolve_name(&registry, of.as_deref())?;
            // Save the registry only after the rooted index handoff succeeded.
            let outcome = registry::rebind_source(&mut registry, &name, &source, &new_path)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let index = if skip_index_marker {
                None
            } else {
                // Use the ordinary explicit `forgeplan index` maintenance budget.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
                Some(facade::rebind_index_identity(&outcome, force, deadline).await?)
            };
            save_registry(&reg_path, &registry)?;
            println!("Rebound in '{name}':");
            println!("  path:      {} → {}", outcome.old_path, outcome.new_path);
            println!(
                "  source id: {} → {}",
                outcome.old_source_id, outcome.new_source_id
            );
            match index {
                None => println!("  index:     marker left untouched (--skip-index-marker)"),
                Some(facade::RebindIndexOutcome::NoMarker) => {
                    println!(
                        "  index:     no marker at {} — nothing to rewrite",
                        Path::new(&outcome.new_path).join("lance").display()
                    );
                }
                Some(facade::RebindIndexOutcome::AlreadyBound) => {
                    println!("  index:     marker already bound to this path");
                }
                Some(facade::RebindIndexOutcome::Rebound(report)) => println!(
                    "  index:     checkout {} → {}, epoch {} → {}",
                    report.old_checkout_id,
                    report.new_checkout_id,
                    report.old_epoch,
                    report.new_epoch
                ),
            }
            if !skip_index_marker {
                match Path::new(&outcome.new_path).parent() {
                    Some(root) => println!("Next: cd {} && forgeplan index", root.display()),
                    None => println!("Next: forgeplan index"),
                }
            }
            Ok(())
        }
        ConstellationAction::List => {
            let (_path, registry) = load_registry()?;
            if registry.constellations.is_empty() {
                println!("No constellations. Create one: forgeplan constellation create <name>");
                return Ok(());
            }
            for (name, def) in &registry.constellations {
                let marker = if registry.current.as_deref() == Some(name.as_str()) {
                    "*"
                } else {
                    " "
                };
                println!("{marker} {name} — {} source(s)", def.sources.len());
            }
            Ok(())
        }
        ConstellationAction::Use { name } => {
            let (path, mut registry) = load_registry()?;
            registry::use_constellation(&mut registry, &name)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            save_registry(&path, &registry)?;
            println!("Active constellation: {name}");
            Ok(())
        }
        ConstellationAction::Sources { of } => {
            let (_path, registry) = load_registry()?;
            let name = resolve_name(&registry, of.as_deref())?;
            let def = registry
                .constellations
                .get(&name)
                .ok_or_else(|| anyhow::anyhow!("no constellation named {name:?}"))?;
            if def.sources.is_empty() {
                println!("'{name}' has no sources. Add one: forgeplan constellation add <path>");
                return Ok(());
            }
            for source in &def.sources {
                println!("{:<8} {}", source.role.as_str(), source.path);
            }
            Ok(())
        }
        ConstellationAction::Doctor => {
            let (_path, registry) = load_registry()?;
            if registry
                .constellations
                .values()
                .all(|scope| scope.sources.is_empty())
            {
                println!("No sources registered.");
                return Ok(());
            }
            let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
            for name in registry.constellations.keys() {
                let selected = registry::bind_named_sources(&registry, name, &mut budget)
                    .ok_or_else(|| anyhow::anyhow!("registered constellation disappeared"))?;
                let outcome = federation::search_registered(
                    &selected,
                    "",
                    1,
                    QueryMode::AllowPartial,
                    &mut budget,
                )
                .await
                .map_err(public_read_error)?;
                for source in &outcome.diagnostics.sources {
                    let state = match source.coverage {
                        federation::SearchCoverage::Complete if source.observed_group_count > 0 => {
                            "searchable-conflicted"
                        }
                        federation::SearchCoverage::Complete if !source.diagnostics.is_empty() => {
                            "searchable-with-warnings"
                        }
                        federation::SearchCoverage::Complete => "healthy",
                        federation::SearchCoverage::Partial => "partial",
                        federation::SearchCoverage::Unavailable => "unavailable",
                        federation::SearchCoverage::Skipped => "skipped",
                    };
                    println!(
                        "{state} [{name}] {} @ {}",
                        source.source_id,
                        source.version.as_deref().unwrap_or("unknown")
                    );
                    for diagnostic in &source.diagnostics {
                        println!("  {}", serde_json::to_string(diagnostic)?);
                    }
                }
            }
            Ok(())
        }
        ConstellationAction::Snapshot => {
            let (_path, registry) = load_registry()?;
            let name = registry
                .current
                .clone()
                .ok_or_else(|| anyhow::anyhow!("no active constellation to snapshot"))?;
            let specs = registry::current_sources(&registry).unwrap_or_default();
            if specs.is_empty() {
                anyhow::bail!("the active constellation has no sources");
            }
            let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
            let bound = registry::bind_named_sources(&registry, &name, &mut budget)
                .ok_or_else(|| anyhow::anyhow!("no active constellation to snapshot"))?;
            let snapshot = snap::capture_registered_snapshot(&bound, Some(&name), &mut budget)
                .map_err(public_read_error)?;
            let home = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
            let path = snap::snapshot_path(&home, &snapshot.snapshot_id);
            snap::write_snapshot(&path, &snapshot).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("Snapshot {} → saved", snapshot.snapshot_id);
            for entry in &snapshot.sources {
                println!("  . @ {} ({} files)", &entry.git_oid[..12], entry.files);
            }
            for _skip in &snapshot.skipped {
                eprintln!("  skipped source — unavailable");
            }
            Ok(())
        }
        ConstellationAction::Search {
            query,
            limit,
            snapshot,
            allow_partial,
            json,
        } => {
            let (_path, registry) = load_registry()?;
            let mode = query_mode(allow_partial);
            let outcome = if let Some(id) = &snapshot {
                let home = dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
                let snap = snap::load_snapshot(&snap::snapshot_path(&home, id))
                    .map_err(public_read_error)?;
                snap::snapshot_search(&snap, &query, limit, mode).map_err(public_read_error)?
            } else {
                let name = registry.current.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "no active constellation — `forgeplan constellation create` then `add`"
                    )
                })?;
                // One aggregate capture budget for binding and the live
                // search, sized from the selected registry scope: the count
                // comes from the definition itself, without copying specs.
                let source_count = registry
                    .constellations
                    .get(name)
                    .map(|definition| definition.sources.len())
                    .unwrap_or(0);
                let mut budget =
                    forgeplan_core::constellation::capture::CaptureBudget::for_live_federation(
                        source_count,
                    );
                let selected = registry::bind_named_sources(&registry, name, &mut budget)
                    .ok_or_else(|| anyhow::anyhow!("active constellation is not registered"))?;
                if selected.is_empty() {
                    anyhow::bail!(
                        "the active constellation has no sources — `forgeplan constellation add <path>`"
                    );
                }
                federation::search_registered(&selected, &query, limit, mode, &mut budget)
                    .await
                    .map_err(public_read_error)?
            };
            if json {
                print_search_json(&outcome)?;
            } else {
                print_search_text(&outcome);
            }
            Ok(())
        }
        ConstellationAction::Get {
            id: requested_id,
            snapshot,
            allow_partial,
            json,
        } => {
            let (_path, registry) = load_registry()?;
            let mode = query_mode(allow_partial);
            // Stage 4 — qualified refs: `ADR-001@fp-ws-b` or
            // `ADR-001@src:b7d6…`. The qualifier narrows the source set
            // before reading; an unmatched qualifier is an error that
            // names what was registered, never a silent wider search.
            let (bare_id, qualifier) = federation::parse_qualified_ref(requested_id.as_str());
            let qualifier = qualifier.map(str::to_string);
            let id = bare_id.to_string();
            if let Some(snap_id) = &snapshot {
                let home = dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
                let snap = snap::load_snapshot(&snap::snapshot_path(&home, snap_id))
                    .map_err(public_read_error)?;
                let found = match snap::snapshot_get(&snap, &id, qualifier.as_deref()) {
                    Ok(found) => found,
                    Err(forgeplan_core::constellation::ConstellationError::Resolve(error)) => {
                        return refuse_resolution(error, &requested_id, json);
                    }
                    Err(error) => return Err(public_read_error(error)),
                };
                return match found.len() {
                    0 => {
                        if json {
                            crate::json_envelope::emit_result(&serde_json::json!({
                                "result": "not_found", "id": id, "snapshot": snap_id,
                            }))?;
                        } else {
                            println!("Not found at snapshot {snap_id}: {id}");
                        }
                        Ok(())
                    }
                    1 => {
                        let (source, rel, bytes) = &found[0];
                        if json {
                            crate::json_envelope::emit_result(&serde_json::json!({
                                "result": "found", "source": federation::public_source(source),
                                "relative_path": rel, "body": String::from_utf8_lossy(bytes),
                            }))?;
                        } else {
                            println!("{id} at {} [{}]", rel, &source.version_key[..40]);
                            print!("{}", String::from_utf8_lossy(bytes));
                        }
                        Ok(())
                    }
                    _ => {
                        if json {
                            crate::json_envelope::emit_result(&serde_json::json!({
                                "result": "ambiguous", "id": id, "snapshot": snap_id,
                                "sources": found.iter().map(|(source, rel, _)| serde_json::json!({
                                    "relative_path": rel, "source_id": source.source_id,
                                })).collect::<Vec<_>>(),
                            }))?;
                        } else {
                            println!(
                                "'{id}' is claimed by {} sources at this snapshot:",
                                found.len()
                            );
                            for (source, rel, _) in &found {
                                println!("  {} ({})", rel, source.source_id);
                            }
                        }
                        Ok(())
                    }
                };
            }
            let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
            let mut selected = bind_active(&registry, &mut budget)?;
            if let Some(qualifier) = &qualifier {
                selected = selected.matching(qualifier);
                if selected.is_empty() {
                    anyhow::bail!("qualifier @{qualifier} matches no source");
                }
            }
            let result = federation::get_registered(&selected, &id, mode, &mut budget)
                .await
                .map_err(public_read_error)?;
            let federation::FederatedGet { result, read } = result;
            match result {
                federation::FederatedGetResult::Found(artifact) => {
                    if json {
                        crate::json_envelope::emit_result(&serde_json::json!({
                            "result": "found",
                            "canonical_key": artifact.canonical_key,
                            "display_id": artifact.display_id,
                            "title": artifact.title,
                            "kind": artifact.kind,
                            "status": artifact.status,
                            "semantic_state": artifact.semantic_state,
                            "body": artifact.body,
                            "source": federation::public_source(&artifact.source),
                            "sources": read.sources.iter().map(federation::public_source).collect::<Vec<_>>(),
                            "failures": read.failures.iter().map(federation::public_failure).collect::<Vec<_>>(),
                            "partial": read.partial,
                        }))?;
                    } else {
                        println!(
                            "{} ({}) — {} [{}:{}]",
                            artifact
                                .display_id
                                .as_deref()
                                .unwrap_or(&artifact.canonical_key),
                            artifact.kind.as_deref().unwrap_or("artifact"),
                            artifact.title,
                            artifact.source.channel.channel_str(),
                            &artifact.source.source_id,
                        );
                        println!("{}", artifact.body);
                        print_get_failures(&read.failures);
                    }
                }
                federation::FederatedGetResult::Ambiguous { sources } => {
                    if json {
                        crate::json_envelope::emit_result(&serde_json::json!({
                            "result": "ambiguous", "id": id,
                            "sources": sources.iter().map(|s| serde_json::json!({
                                "path": ".", "source_id": s.source_id,
                            })).collect::<Vec<_>>(),
                            "scanned_sources": read.sources.iter().map(federation::public_source).collect::<Vec<_>>(),
                            "failures": read.failures.iter().map(federation::public_failure).collect::<Vec<_>>(),
                            "partial": read.partial,
                        }))?;
                    } else {
                        println!(
                            "'{id}' is claimed by {} sources — qualify which you mean:",
                            sources.len()
                        );
                        for source in &sources {
                            println!("  . ({})", source.source_id);
                        }
                        print_get_failures(&read.failures);
                    }
                }
                federation::FederatedGetResult::NotFound => {
                    if json {
                        crate::json_envelope::emit_result(&serde_json::json!({
                            "result": "not_found", "id": id,
                            "sources": read.sources.iter().map(federation::public_source).collect::<Vec<_>>(),
                            "failures": read.failures.iter().map(federation::public_failure).collect::<Vec<_>>(),
                            "partial": read.partial,
                        }))?;
                    } else {
                        println!("Not found: {id}");
                        print_get_failures(&read.failures);
                    }
                }
                federation::FederatedGetResult::ResolveError(error) => {
                    return refuse_resolution(error, &requested_id, json);
                }
            }
            Ok(())
        }
        ConstellationAction::Pack {
            task,
            budget,
            byte_cap,
            seed,
            max_depth,
            max_nodes,
            max_edges,
            max_millis,
            require_complete,
            cursor,
            mermaid,
            retrieval_mode,
            snapshot,
            allow_partial,
            json,
        } => {
            let (_path, registry) = load_registry()?;
            let mode = query_mode(allow_partial);
            let json_version = json.then(|| {
                crate::json_envelope::selected_version()
                    .unwrap_or(crate::json_envelope::JsonVersion::V1)
            });
            let options = context_pack::PackOptions {
                budget_tokens: budget,
                byte_cap,
                seeds: seed,
                max_depth,
                max_nodes,
                max_edges,
                max_millis,
                require_complete,
                cursor,
                presentation: match json_version {
                    Some(crate::json_envelope::JsonVersion::V1) => "cli-json",
                    Some(crate::json_envelope::JsonVersion::V2) => "cli-json-v2",
                    None => "cli-text",
                }
                .into(),
                request_context: snapshot.clone().unwrap_or_else(|| "active".into()),
                mermaid,
                retrieval_mode,
            };
            let measure = |pack: &ContextPack| measure_pack(pack, json_version);
            let pack = if let Some(id) = &snapshot {
                let home = dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
                let snap = snap::load_snapshot(&snap::snapshot_path(&home, id))
                    .map_err(public_read_error)?;
                context_pack::pack_snapshot(&snap, &task, &options, &measure)
                    .map_err(public_pack_error)?
            } else {
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                let selected = bind_active(&registry, &mut budget)?;
                context_pack::pack_registered(
                    &selected,
                    &task,
                    &options,
                    mode,
                    &measure,
                    &mut budget,
                )
                .await
                .map_err(public_pack_error)?
            };
            if json {
                crate::json_envelope::emit_result(&context_pack::public_pack(&pack))?;
            } else {
                let bytes = render_pack_text(&pack).map_err(|e| anyhow::anyhow!("{e}"))?;
                let stdout = std::io::stdout();
                let mut output = stdout.lock();
                std::io::Write::write_all(&mut output, &bytes)
                    .map_err(crate::json_envelope::EmissionError::Publish)?;
                std::io::Write::flush(&mut output)
                    .map_err(crate::json_envelope::EmissionError::Publish)?;
            }
            Ok(())
        }
        ConstellationAction::Graph {
            limit,
            snapshot,
            allow_partial,
            json,
        } => {
            let (_path, registry) = load_registry()?;
            let mode = query_mode(allow_partial);
            let bounds = GraphBounds { limit };
            let outcome = if let Some(snap_id) = &snapshot {
                let home = dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
                let snap = snap::load_snapshot(&snap::snapshot_path(&home, snap_id))
                    .map_err(public_read_error)?;
                graph::graph_snapshot(&snap, bounds).map_err(public_read_error)?
            } else {
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                let selected = bind_active(&registry, &mut budget)?;
                graph::graph_registered(&selected, bounds, mode, &mut budget)
                    .await
                    .map_err(public_read_error)?
            };
            let outcome = graph::public_graph(&outcome);
            if json {
                crate::json_envelope::emit_result(&outcome)?;
            } else {
                print_graph_text(&outcome);
            }
            Ok(())
        }
        ConstellationAction::Impact {
            id,
            depth,
            max_nodes,
            snapshot,
            allow_partial,
            json,
        } => {
            let (_path, registry) = load_registry()?;
            let mode = query_mode(allow_partial);
            let bounds = ImpactBounds {
                max_depth: depth,
                max_nodes,
            };
            let report = if let Some(snap_id) = &snapshot {
                let home = dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
                let snap = snap::load_snapshot(&snap::snapshot_path(&home, snap_id))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                impact::impact_snapshot(&snap, &id, bounds)
            } else {
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                let selected = bind_active(&registry, &mut budget)?;
                impact::impact_registered(&selected, &id, bounds, mode, &mut budget).await
            };
            let report = match report {
                Ok(report) => report,
                Err(forgeplan_core::constellation::ConstellationError::Resolve(error))
                | Err(forgeplan_core::constellation::ConstellationError::ResolveRead {
                    error,
                    ..
                }) => return refuse_resolution(error, &id, json),
                Err(error) => return Err(public_read_error(error)),
            };
            let report = impact::public_impact(&report);
            if json {
                crate::json_envelope::emit_result(&report)?;
            } else {
                print_impact_text(&report);
            }
            Ok(())
        }
        ConstellationAction::Export {
            format,
            snapshot,
            allow_partial,
            out,
        } => {
            let (scope, mut parsed) = if let Some(id) = &snapshot {
                let home = dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("cannot locate the user home directory"))?;
                let snap = snap::load_snapshot(&snap::snapshot_path(&home, id))
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let (scope, _jsonl, parsed) =
                    exp::export_snapshot(&snap).map_err(|e| anyhow::anyhow!("{e}"))?;
                (scope, parsed)
            } else {
                let (_path, registry) = load_registry()?;
                let name = registry
                    .current
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("no active constellation"))?;
                let mut budget = forgeplan_core::constellation::capture::CaptureBudget::default();
                let selected = registry::bind_named_sources(&registry, name, &mut budget)
                    .ok_or_else(|| anyhow::anyhow!("active constellation is not registered"))?;
                if selected.is_empty() {
                    anyhow::bail!("the active constellation has no sources");
                }
                let (scope, _jsonl, parsed) =
                    exp::export_registered(&selected, name, query_mode(allow_partial), &mut budget)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                (scope, parsed)
            };
            for source in &mut parsed.sources {
                source.label = ".".into();
            }
            for failure in &mut parsed.failures {
                *failure = federation::public_failure(failure);
            }
            let text = match format.as_str() {
                "jsonl" => exp::render_jsonl(
                    &scope,
                    &parsed.sources,
                    &parsed.documents,
                    &parsed.edges,
                    &parsed.failures,
                ),
                "scip" => {
                    exp::render_scip(&scope, &parsed.sources, &parsed.documents, &parsed.edges)
                }
                other => anyhow::bail!("unknown export format '{other}' — use jsonl or scip"),
            };
            if let Some(path) = &out {
                std::fs::write(path, &text)?;
                println!(
                    "exported {} documents, {} edges → {}",
                    parsed.documents.len(),
                    parsed.edges.len(),
                    path.display()
                );
            } else {
                print!("{text}");
            }
            Ok(())
        }
    }
}

/// Human-readable impact: each reached node with severity and the path
/// that explains it, then the named stops and dangling edges.
fn print_impact_text(report: &ImpactReport) {
    for failure in &report.failures {
        eprintln!(
            "warning: source {} unread — {}",
            failure.path, failure.reason
        );
    }
    for source_id in &report.absent_in {
        println!("'{}' is not defined in {source_id}", report.changed);
    }
    for node in &report.impacted {
        let severity = match node.severity {
            ImpactSeverity::Direct => "direct",
            ImpactSeverity::Transitive => "transitive",
            ImpactSeverity::Noted => "noted",
        };
        println!(
            "{:<10} depth={} {:<10} {} — {}",
            severity,
            node.depth,
            node.display_id.as_deref().unwrap_or(&node.canonical_key),
            node.kind,
            node.title,
        );
        // Path is stored leafward (changed → node); print it node-first
        // so the chain reads "who depends on whom".
        print!("    ");
        for step in node.path.iter().rev() {
            print!(
                "{}@{} --{}--> ",
                step.dependent, step.source_id, step.relation
            );
        }
        println!("{}", report.changed);
        println!("    {} ({})", node.source.path, node.source.source_id);
    }
    if report.impacted.is_empty()
        && report.failures.is_empty()
        && report.unresolved.is_empty()
        && report.stops.is_empty()
    {
        println!("Nothing depends on '{}' structurally.", report.changed);
    }
    if !report.stops.is_empty() {
        println!("stops:");
        for stop in &report.stops {
            println!("  {}@{} — {}", stop.at, stop.source_id, stop.reason);
        }
    }
    if !report.unresolved.is_empty() {
        println!("unresolved edges:");
        for u in &report.unresolved {
            println!(
                "  {} --{}--> {} ({})",
                u.from, u.relation, u.target, u.source_id
            );
        }
    }
}

/// Human-readable graph: nodes grouped under their source, then the
/// typed edges with resolution and provenance. Unread sources warn on
/// stderr; `truncated`/`partial` name the boundary at the end.
fn print_graph_text(outcome: &GraphOutcome) {
    for failure in &outcome.failures {
        eprintln!(
            "warning: source {} unread — {}",
            failure.path, failure.reason
        );
    }
    for source in &outcome.sources {
        println!(
            "source {} [{}:{}]",
            source.path,
            source.channel.channel_str(),
            source.source_id,
        );
    }
    if outcome.nodes.is_empty() && outcome.edges.is_empty() && outcome.failures.is_empty() {
        println!("Empty graph — no artifacts in scope.");
    }
    for node in &outcome.nodes {
        println!(
            "node {:<20} {:<8} {} ({})",
            node.display_id.as_deref().unwrap_or(&node.canonical_key),
            node.kind.as_deref().unwrap_or("artifact"),
            node.title,
            node.source.source_id,
        );
    }
    for edge in &outcome.edges {
        print!("edge {} --{}--> ", edge.from, edge.relation);
        match (&edge.resolved, &edge.resolved_source_id) {
            (Some(key), Some(source_id)) => print!("{key}@{source_id}"),
            _ => print!("{}", edge.target),
        }
        print!(" [{}", edge.source_id);
        if let Some(file) = &edge.declared_in {
            print!(":{file}");
        }
        println!("]");
    }
    if outcome.truncated {
        println!("(truncated — raise --limit)");
    }
    if outcome.partial {
        println!("(partial — some sources did not answer)");
    }
}

/// Count the exact encoded bytes without retaining a serialized JSON copy.
fn measure_pack(
    pack: &ContextPack,
    json_version: Option<crate::json_envelope::JsonVersion>,
) -> Result<usize, String> {
    if let Some(version) = json_version {
        struct Counter(usize);
        impl std::io::Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .checked_add(bytes.len())
                    .ok_or_else(|| std::io::Error::other("pack byte count overflow"))?;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counter = Counter(0);
        crate::json_envelope::write_result(&mut counter, version, &context_pack::public_pack(pack))
            .map_err(|error| error.to_string())?;
        Ok(counter.0)
    } else {
        render_pack_text(pack).map(|bytes| bytes.len())
    }
}

/// Render the human-readable output, including its terminating newline.
fn render_pack_text(pack: &ContextPack) -> Result<Vec<u8>, String> {
    let public = context_pack::public_pack(pack);
    let pack = &public;
    let mut metadata = pack.clone();
    metadata.units.clear();
    let mut text = format!(
        "ContextPack metadata:\n{}\n",
        serde_json::to_string_pretty(&metadata).map_err(|e| e.to_string())?
    );
    for unit in &pack.units {
        let mut unit_metadata = serde_json::to_value(unit).map_err(|e| e.to_string())?;
        if let Some(fields) = unit_metadata.as_object_mut() {
            fields.remove("excerpt");
        }
        text.push_str("\nUnit metadata:\n");
        text.push_str(&serde_json::to_string_pretty(&unit_metadata).map_err(|e| e.to_string())?);
        text.push_str("\nSource body (each line prefixed by `  | `):\n");
        for line in unit.excerpt.split('\n') {
            text.push_str("  | ");
            text.push_str(line);
            text.push('\n');
        }
    }
    Ok(text.into_bytes())
}

fn print_search_text(outcome: &federation::FederatedSearchOutcome) {
    for _failure in &outcome.failures {
        eprintln!("warning: a source is unavailable");
    }
    for source in &outcome.diagnostics.sources {
        println!(
            "Source {} version {}: coverage {:?} ({} conflict groups)",
            source.source_id,
            source.version.as_deref().unwrap_or("unknown"),
            source.coverage,
            source.observed_group_count
        );
        for diagnostic in &source.diagnostics {
            match diagnostic {
                federation::SearchDiagnostic::CanonicalCollision {
                    canonical_key,
                    claimants,
                    dedup_key,
                    reference_coverage,
                    check_command,
                    check_context,
                    lookup_instruction,
                    filing_instruction,
                    repair_instruction,
                } => {
                    println!("  canonical collision {canonical_key} ({dedup_key})");
                    for claimant in claimants {
                        println!("    {} [{}]", claimant.relative_path, claimant.display_id);
                    }
                    println!("    reference coverage: {reference_coverage}");
                    println!("    check: {check_command}");
                    println!("    context: {check_context}");
                    println!("    lookup: {lookup_instruction}");
                    println!("    filing: {filing_instruction}");
                    println!("    repair: {repair_instruction}");
                }
                federation::SearchDiagnostic::SourceBusy => {
                    println!("  source busy: no verified read was available in time");
                }
                federation::SearchDiagnostic::InvalidLinks {
                    relative_path,
                    detail,
                } => {
                    println!("  invalid links in {relative_path}: {detail}");
                }
                federation::SearchDiagnostic::IncompleteContent {
                    relative_path,
                    detail,
                } => {
                    println!(
                        "  incomplete {}: {detail}",
                        relative_path.as_deref().unwrap_or("source")
                    );
                }
            }
        }
    }
    if outcome.hits.is_empty() {
        if outcome.partial {
            println!("No matches in readable sources; coverage is incomplete.");
        } else {
            println!("No matches.");
        }
        return;
    }
    for hit in &outcome.hits {
        println!(
            "{:<20} {:<9} {:<8} {}",
            hit.display_id.as_deref().unwrap_or(&hit.canonical_key),
            hit.source.channel.channel_str(),
            hit.semantic_state.as_deref().unwrap_or("—"),
            hit.title,
        );
        println!(
            "    . [{}] {} @ {}{}",
            hit.source.source_id,
            hit.relative_path,
            hit.source.version_key,
            if hit.conflicting {
                " (conflicting key)"
            } else {
                ""
            }
        );
    }
    if outcome.truncated {
        println!("(truncated — raise --limit)");
    }
    if outcome.partial {
        println!("(partial — some sources did not answer)");
    }
}

fn print_search_json(outcome: &federation::FederatedSearchOutcome) -> Result<()> {
    let hits: Vec<serde_json::Value> = outcome
        .hits
        .iter()
        .map(|h| {
            serde_json::json!({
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
        .collect();
    crate::json_envelope::emit_result(&serde_json::json!({
        "hits": hits,
        "sources": outcome.sources.iter().map(federation::public_source).collect::<Vec<_>>(),
        "diagnostics": outcome.diagnostics,
        "failures": outcome.failures.iter().map(federation::public_failure).collect::<Vec<_>>(),
        "truncated": outcome.truncated,
        "partial": outcome.partial,
    }))?;
    Ok(())
}

#[cfg(test)]
mod pack_render_tests {
    use super::*;
    use crate::json_envelope::JsonVersion;

    #[test]
    fn pack_v2_receipt_measures_the_complete_envelope_and_newline() {
        let snapshot = snap::ConstellationSnapshot {
            version: snap::SNAPSHOT_FORMAT_VERSION,
            snapshot_id: "snap-fixture".into(),
            taken_at: "2026-01-01T00:00:00Z".into(),
            constellation: None,
            sources: Vec::new(),
            skipped: Vec::new(),
        };
        let options = context_pack::PackOptions {
            presentation: "cli-json-v2".into(),
            ..Default::default()
        };
        let measure = |pack: &ContextPack| measure_pack(pack, Some(JsonVersion::V2));
        let pack = context_pack::pack_snapshot(&snapshot, "task", &options, &measure).unwrap();
        let mut bytes = Vec::new();
        crate::json_envelope::write_result(
            &mut bytes,
            JsonVersion::V2,
            &context_pack::public_pack(&pack),
        )
        .unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        assert_eq!(pack.receipt.measured_bytes, bytes.len());
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["meta"]["v"], 2);
        assert_eq!(parsed["result"]["receipt"]["measured_bytes"], bytes.len());
        let mut legacy = Vec::new();
        crate::json_envelope::write_result(
            &mut legacy,
            JsonVersion::V1,
            &context_pack::public_pack(&pack),
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
        assert!(value.get("result").is_none());
        assert!(bytes.len() > legacy.len());
    }

    fn v2_bytes(pack: &ContextPack) -> Vec<u8> {
        let mut bytes = Vec::new();
        crate::json_envelope::write_result(
            &mut bytes,
            JsonVersion::V2,
            &context_pack::public_pack(pack),
        )
        .unwrap();
        bytes
    }

    fn git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn whole_pinned_policy_units_paginate_with_exact_source_evidence() {
        use forgeplan_core::constellation::federation::SourceSpec;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../eval/corpus");
        let temp = tempfile::TempDir::new().unwrap();
        let documents = [
            ("ws-a", "SPEC-002", "SPEC-002-retry-policy-table.md"),
            ("ws-b", "SPEC-101", "SPEC-101-invoice-retry-pipeline.md"),
        ];
        let mut specs = Vec::new();
        let mut originals = std::collections::BTreeMap::new();
        for (workspace, key, filename) in documents {
            let repository = temp.path().join(workspace);
            let root = repository.join(".forgeplan");
            std::fs::create_dir_all(root.join("specs")).unwrap();
            let raw = std::fs::read_to_string(
                fixture
                    .join(workspace)
                    .join(".forgeplan/specs")
                    .join(filename),
            )
            .unwrap();
            std::fs::write(root.join("specs").join(filename), &raw).unwrap();
            git(&repository, &["init", "-q"]);
            git(&repository, &["add", ".forgeplan"]);
            git(
                &repository,
                &[
                    "-c",
                    "user.name=Eli Rum",
                    "-c",
                    "user.email=eval@forgeplan.local",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            );
            specs.push(SourceSpec::new(root));
            originals.insert(key, raw);
        }
        let snapshot = snap::capture_snapshot(&specs, None).unwrap();
        assert_eq!(snapshot.sources.len(), 2);
        assert!(snapshot.skipped.is_empty());
        // The pinned source must remain unchanged when the checkout is edited.
        std::fs::write(
            specs[0].path.join("specs").join(documents[0].2),
            "external edit\n",
        )
        .unwrap();
        let measure = |pack: &ContextPack| measure_pack(pack, Some(JsonVersion::V2));
        let mut options = context_pack::PackOptions {
            budget_tokens: 100_000,
            byte_cap: 1_000_000,
            seeds: vec!["SPEC-002".into(), "SPEC-101".into()],
            presentation: "cli-json-v2".into(),
            request_context: snapshot.snapshot_id.clone(),
            ..Default::default()
        };
        let task = "retry policy";
        let full = context_pack::pack_snapshot(&snapshot, task, &options, &measure).unwrap();
        assert_eq!(full.units.len(), 2);
        assert!(full.delivery_complete);
        assert!(full.receipt.measured_bytes > 128);
        options.byte_cap = full.receipt.measured_bytes - 128;
        let mut found = std::collections::BTreeMap::new();
        let mut cursors = std::collections::BTreeSet::new();
        let mut saw_continuation = false;
        loop {
            let page = context_pack::pack_snapshot(&snapshot, task, &options, &measure).unwrap();
            let bytes = v2_bytes(&page);
            assert_eq!(bytes.last(), Some(&b'\n'));
            assert_eq!(bytes.len(), page.receipt.measured_bytes);
            assert_eq!(page.receipt.used_tokens, bytes.len().div_ceil(4));
            assert!(bytes.len() <= options.byte_cap);
            assert!(!page.units.is_empty());
            for unit in &page.units {
                let raw = &originals[unit.canonical_key.as_str()];
                let body = raw
                    .split_once("\n---\n")
                    .unwrap()
                    .1
                    .trim_start_matches('\n');
                assert_eq!(unit.span.coordinate_basis, "artifact_body_utf8_bytes");
                assert_eq!((unit.span.byte_start, unit.span.byte_end), (0, body.len()));
                assert_eq!(unit.excerpt, body);
                assert_eq!(
                    unit.source_digest,
                    forgeplan_core::artifact::identity_repair::sha256_hex(raw.as_bytes())
                );
                let entry = snapshot
                    .sources
                    .iter()
                    .find(|entry| entry.source_path == unit.source.path)
                    .unwrap();
                let expected_id = forgeplan_core::artifact::identity_repair::sha256_hex(
                    format!("{}@{}", entry.checkout_root, entry.git_oid).as_bytes(),
                );
                assert_eq!(unit.source.source_id, format!("src:{}", &expected_id[..16]));
                assert_eq!(
                    unit.source.version_key,
                    format!(
                        "{}:{}:{}",
                        entry.git_oid, entry.tree_oid, entry.bytes_digest
                    )
                );
                assert!(
                    found
                        .insert(unit.canonical_key.clone(), unit.excerpt.clone())
                        .is_none()
                );
            }
            match page.next_cursor {
                Some(cursor) => {
                    assert!(!page.delivery_complete);
                    assert!(cursors.insert(cursor.clone()), "cursor must advance");
                    saw_continuation = true;
                    options.cursor = Some(cursor);
                }
                None => {
                    assert!(page.delivery_complete);
                    break;
                }
            }
        }
        assert!(saw_continuation);
        assert_eq!(found.len(), 2);
        let drain = &found["SPEC-002"];
        for rule in [
            "250ms × 2^n",
            "at most 5 attempts, jitter ±20%",
            "Poison failures (deserialization, schema mismatch): dead-letter\n  immediately — no retry budget",
            "After the 5th transient failure",
            "failure class recorded; operator replay is manual",
            "failure without a code is treated as transient",
        ] {
            assert!(drain.contains(rule), "missing drain rule {rule}");
        }
        let billing = &found["SPEC-101"];
        for rule in [
            "3 attempts — fixed backoff 1s, 5s, 30s",
            "last failure code recorded",
            "4xx from the gateway is never retried",
            "before retrying, the worker must\n  reconcile",
            "inv:<invoice_id>",
            "key travels on every attempt unchanged",
            "gateway shows no charge",
            "Replays reuse the same key",
        ] {
            assert!(billing.contains(rule), "missing billing rule {rule}");
        }
        // A bare link cannot resolve into the other source just because it has this key.
        assert!(
            full.graph
                .edges
                .iter()
                .any(|edge| edge.target == "SPEC-101" && edge.to.is_none())
        );
        assert!(
            full.traversal_limits
                .iter()
                .any(|limit| limit == "unresolved_declared_relation")
        );
    }

    #[tokio::test]
    async fn low_cap_returns_progress_then_typed_whole_unit_refusal() {
        use forgeplan_core::constellation::{
            ConstellationError,
            federation::{QueryMode, SourceSpec},
        };
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join(".forgeplan");
        std::fs::create_dir_all(root.join("specs")).unwrap();
        std::fs::write(root.join("specs/SPEC-001-small.md"),
            "---\nid: SPEC-001\nkind: spec\nstatus: active\ntitle: Small\n---\nSmall requirement.\n").unwrap();
        let long_body = format!(
            "{}Late exception: never replay without confirming no charge.\n",
            "Long requirement. ".repeat(1200)
        );
        std::fs::write(
            root.join("specs/SPEC-002-long.md"),
            format!("---\nid: SPEC-002\nkind: spec\nstatus: active\ntitle: Long\n---\n{long_body}"),
        )
        .unwrap();
        let specs = [SourceSpec::new(root)];
        let measurements = std::sync::Mutex::new(Vec::new());
        let measure = |pack: &ContextPack| {
            let size = measure_pack(pack, Some(JsonVersion::V2))?;
            measurements.lock().unwrap().push(size);
            Ok(size)
        };
        let mut options = context_pack::PackOptions {
            budget_tokens: 100_000,
            byte_cap: 4000,
            seeds: vec!["SPEC-001".into(), "SPEC-002".into()],
            presentation: "cli-json-v2".into(),
            request_context: "low-cap-fixture".into(),
            ..Default::default()
        };
        let task = "unmatched task";
        let first = context_pack::pack_live(&specs, task, &options, QueryMode::Strict, &measure)
            .await
            .unwrap();
        assert_eq!(first.units.len(), 1);
        assert_eq!(first.units[0].canonical_key, "SPEC-001");
        assert_eq!(first.units[0].excerpt, "Small requirement.\n");
        let bytes = v2_bytes(&first);
        assert_eq!(bytes.len(), first.receipt.measured_bytes);
        assert!(bytes.len() <= options.byte_cap);
        assert!(!first.delivery_complete);
        let cursor = first.next_cursor.expect("the first page must advance");
        options.cursor = Some(cursor.clone());
        let stale = context_pack::pack_live(
            &specs,
            "changed task",
            &options,
            QueryMode::Strict,
            &measure,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            stale,
            ConstellationError::IndexGenerationUnavailable { .. }
        ));
        assert_eq!(
            json_v2_failure(&public_pack_error(stale), "pack")
                .unwrap()
                .0,
            "invalid_cursor"
        );
        let mut different_version = options.clone();
        different_version.presentation = "cli-json".into();
        let stale = context_pack::pack_live(
            &specs,
            task,
            &different_version,
            QueryMode::Strict,
            &measure,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            stale,
            ConstellationError::IndexGenerationUnavailable { .. }
        ));
        assert_eq!(
            json_v2_failure(&public_pack_error(stale), "pack")
                .unwrap()
                .0,
            "invalid_cursor"
        );
        measurements.lock().unwrap().clear();
        let error = context_pack::pack_live(&specs, task, &options, QueryMode::Strict, &measure)
            .await
            .unwrap_err();
        let message = error.to_string();
        let required = measurements
            .lock()
            .unwrap()
            .last()
            .copied()
            .unwrap()
            .div_ceil(4);
        assert!(matches!(&error, ConstellationError::InsufficientBudget {
            budget_tokens, smallest_unit_tokens
        } if *budget_tokens == options.budget_tokens && *smallest_unit_tokens == required));
        assert!(required * 4 > options.byte_cap);
        assert!(message.contains("insufficient_budget"));
        assert!(message.contains("increase --budget and --byte-cap"));
        let public = public_pack_error(error);
        let (code, details) = json_v2_failure(&public, "pack").unwrap();
        assert_eq!(code, "insufficient_budget");
        assert_eq!(details["budget_tokens"], options.budget_tokens);
        assert_eq!(details["smallest_unit_tokens"], required);
    }
}

#[cfg(test)]
#[test]
fn v2_live_search_keeps_the_busy_code_without_changing_pack() {
    let error = public_read_error(
        forgeplan_core::constellation::ConstellationError::SourceBusy {
            attempts: 1,
            elapsed_ms: 5000,
        },
    );

    let (code, details) = json_v2_failure(&error, "search").unwrap();
    assert_eq!(code, "source_busy");
    assert!(
        details.is_empty(),
        "the public refusal must not disclose source details"
    );
    assert_eq!(json_v2_failure(&error, "pack").unwrap().0, "internal");
}
