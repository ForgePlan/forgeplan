//! `forgeplan index` — run one Constellation maintenance pass.
//!
//! The Constellation index is the corrected 0A/0B index: capture → reconcile →
//! staged writes → pinned verification → atomic `CURRENT` publish, with a
//! durability barrier before any durability claim. This command runs one pass
//! explicitly; it changes no local command and reads the same `.forgeplan/`
//! markdown every other command does.
//!
//! `--embed-profile <id>` additionally drains the embedding queue for that
//! profile — the 0B "queue" half. Requires the `semantic-search` feature: the
//! core takes the embedder as an injected callback so the queue machinery is
//! model-agnostic.

use std::path::PathBuf;

use anyhow::Result;

use forgeplan_core::constellation::capture::CaptureLimits;
use forgeplan_core::constellation::facade::{self, MaintainCapability};
use forgeplan_core::constellation::runtime::MaintenanceRunner;
use forgeplan_core::workspace;

#[cfg(not(feature = "semantic-search"))]
use crate::ui;

/// Display one page from the published projection without running maintenance.
pub async fn list(offset: usize) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let ws = workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first."))?;
    let canonical = ws.canonicalize()?;
    let capability = MaintainCapability::for_strict_maintenance(canonical);
    let page = facade::list_pinned_documents(capability.index_root(), offset, 100).await?;
    println!(
        "Published generation {} (artifacts@v{})",
        page.generation_id, page.pinned_artifacts_version
    );
    for document in &page.documents {
        println!(
            "{:<24} {:<12} {}",
            document.canonical_key,
            document.semantic_state.as_deref().unwrap_or("unknown"),
            document.relative_path
        );
    }
    if page.has_more {
        println!("Next: forgeplan index --list --offset {}", offset + 100);
    } else {
        println!("Done.");
    }
    Ok(())
}

/// The generation index: every published generation with its size and
/// protection state — current, pinned by a live reader, keepable. Read-only.
pub fn generations() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let ws = workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first."))?;
    let canonical = ws.canonicalize()?;
    let capability = MaintainCapability::for_strict_maintenance(canonical);
    let index =
        forgeplan_core::constellation::generations::generation_index(capability.index_root())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("generations under {}:", capability.index_root().display());
    for g in &index.generations {
        let mut flags = Vec::new();
        if g.is_current {
            flags.push("current".to_string());
        }
        if !g.leased_by.is_empty() {
            flags.push(format!("pinned:{}", g.leased_by.join(",")));
        }
        if !g.manifest_ok {
            flags.push("manifest-unreadable".to_string());
        }
        println!(
            "  {:<40} {:>8}B  v{}/{}/{}  {}",
            g.generation_id,
            g.manifest_bytes,
            g.artifacts_version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".into()),
            g.relations_version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".into()),
            g.sections_version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into()),
            flags.join(" ")
        );
    }
    println!(
        "total: {}B over {} generation(s)",
        index.lance_bytes,
        index.generations.len()
    );
    Ok(())
}

/// Manual GC — the only deletion path, and it is a verb the operator
/// runs. Removes generations that are neither CURRENT, pinned by a live
/// reader, nor among the newest `keep` deletable ones. Every verdict is
/// printed.
pub async fn gc(keep: usize) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let ws = workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first."))?;
    let canonical = ws.canonicalize()?;
    let capability = MaintainCapability::for_strict_maintenance(canonical);
    let report =
        forgeplan_core::constellation::generations::gc_generations(capability.index_root(), keep)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    for (id, why) in &report.protected {
        println!("kept   {id} ({why})");
    }
    for id in &report.removed_manifests {
        println!("removed {id} (manifest)");
    }
    for prune in &report.pruned {
        match &prune.skipped {
            Some(why) => println!("prune  {}: skipped — {why}", prune.table),
            None => println!(
                "prune  {}: {} version(s), {}B freed (kept after {})",
                prune.table, prune.versions_removed, prune.bytes_removed, prune.kept_after
            ),
        }
    }
    if let Some(why) = &report.physical_prune_skipped {
        println!("prune  (all tables): skipped — {why}");
    }
    println!(
        "{} manifest(s) removed, {} protected (keep={})",
        report.removed_manifests.len(),
        report.protected.len(),
        report.keep
    );
    Ok(())
}

/// Explicit vector repair quarantines first and never downloads a model.
pub async fn repair_vectors(deadline_secs: u64) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let workspace = workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first."))?
        .canonicalize()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(deadline_secs);
    repair_vectors_for_workspace(&workspace, deadline).await
}

async fn repair_vectors_for_workspace(
    workspace: &std::path::Path,
    deadline: std::time::Instant,
) -> Result<()> {
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        workspace,
        &mut forgeplan_core::constellation::capture::CaptureBudget::until(deadline),
    )?;
    let capability = MaintainCapability::from_opened_root(workspace, root)?;
    let report =
        forgeplan_core::constellation::runtime::repair_vectors(&capability, deadline).await?;
    println!(
        "Repair {}: {} member(s), {} completed in this invocation.",
        report.repair_id, report.members, report.completed_in_this_run
    );
    Ok(())
}

/// One maintenance pass plus an optional queue drain.
pub async fn run(embed_profile: Option<String>, deadline_secs: u64) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let ws = workspace::find_workspace(&cwd)
        .ok_or_else(|| anyhow::anyhow!("No .forgeplan/ found. Run `forgeplan init` first."))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(deadline_secs);
    let canonical = ws.canonicalize()?;
    let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
        &canonical,
        &mut forgeplan_core::constellation::capture::CaptureBudget::until(deadline),
    )?;
    let capability = MaintainCapability::from_opened_root_for_legacy_handoff(&canonical, root)?;

    let (view, outcome) = facade::maintain_index(&capability, CaptureLimits::default(), deadline)
        .await
        .map_err(|e| anyhow::anyhow!("index maintenance failed: {e}"))?;

    println!("Index maintenance ({})", ws.display());
    println!("  generation:  {}", view.manifest.generation_id);
    println!("  progress:    {:?}", outcome.progress);
    println!("  commits:     {}", outcome.commits.len());
    for commit in &outcome.commits {
        println!(
            "    {:<18} version={} rows={}",
            commit.kind, commit.version, commit.rows_affected
        );
    }
    // All three tables are always pinned, so the version is printed directly.
    // A `-` branch here would advertise "no sections version", a state the
    // index can no longer be in.
    println!(
        "  tables:      artifacts@v{} relations@v{} sections@v{}",
        outcome.table_versions.artifacts,
        outcome.table_versions.relations,
        outcome.table_versions.sections
    );
    match &outcome.verification {
        Some(report) => {
            println!(
                "  verified:    {}/{} keys, {}/{} edges, {}/{} sections (pinned v{}, relations v{}, sections v{})",
                report.verified_keys,
                report.expected_keys,
                report.verified_edges,
                report.expected_edges,
                report.verified_sections,
                report.expected_sections,
                report.reader_version,
                report.relations_version,
                report.sections_version
            );
        }
        None => println!("  verified:    nothing staged (no-op pass)"),
    }
    println!("  entries:     {}", view.manifest.source_entries.len());

    if let Some(profile_id) = embed_profile {
        drain(&capability, &profile_id, deadline).await?;
    } else {
        #[cfg(feature = "semantic-search")]
        {
            use forgeplan_core::constellation::{authority::Operation, runtime};
            let home = runtime::semantic_user_home()?;
            if let Some(authorization) = runtime::load_optional_semantic_authority_for(
                capability.clone(),
                &home,
                Operation::CachedMaintenance,
                deadline,
            )
            .await?
            {
                runtime::settle_semantics(&authorization, deadline).await?;
                println!("  semantic:    verified ready");
            }
        }
    }

    Ok(())
}

#[cfg(feature = "semantic-search")]
async fn drain(
    capability: &MaintainCapability,
    profile_id: &str,
    deadline: std::time::Instant,
) -> Result<()> {
    use forgeplan_core::constellation::{authority::Operation, runtime};
    let home = runtime::semantic_user_home()?;
    let authorization = runtime::load_optional_semantic_authority_for(
        capability.clone(),
        &home,
        Operation::CachedMaintenance,
        deadline,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("semantic setup required; run `forgeplan setup --semantic`"))?;
    let resolved = runtime::resolve_authorized_profile_controlled(
        &authorization,
        deadline,
        &runtime::DrainControl::never(),
    )
    .await?;
    if resolved.profile.profile_id() != profile_id {
        anyhow::bail!("--embed-profile does not match the configured verified profile");
    }
    runtime::settle_semantics(&authorization, deadline).await?;
    println!("  semantic:    verified ready");
    Ok(())
}

#[cfg(not(feature = "semantic-search"))]
async fn drain(
    _capability: &MaintainCapability,
    _profile_id: &str,
    _deadline: std::time::Instant,
) -> Result<()> {
    ui::warning("this build has no `semantic-search` feature — the embedder is absent");
    anyhow::bail!("rebuild with --features semantic-search to drain the embedding queue")
}

/// Maintenance for a long-running host (`forgeplan serve --auto-index`).
///
/// Returns a **held** [`MaintenanceHost`], not a detached task. The old shape
/// spawned a `tokio::spawn` that ran one pass and was then dropped: nothing
/// could tell whether it was still running, nothing stopped it, and a save
/// after that single pass stayed unindexed until the next process started. The
/// host keeps watching, keeps the control scan running and can be shut down
/// explicitly when the server stops.
///
/// # Which workspace
///
/// `explicit` is the `--workspace` argument, and it **wins over `cwd`**. That
/// is the whole point of the parameter: a server started in X that is asked to
/// maintain Y must maintain Y, and silently maintaining X would leave the
/// request's own workspace stale while reporting that maintenance was running.
///
/// # Authority
///
/// Only a workspace with a valid local semantic grant may start a host.
/// Existing v5 layouts are settled in place and never migrated by this host.
/// An implicit missing grant returns `None`; an explicit request reports it.
pub async fn spawn_background(
    cwd: PathBuf,
    explicit: Option<&std::path::Path>,
) -> anyhow::Result<Option<MaintenanceRunner>> {
    let start_from = explicit.map(std::path::Path::to_path_buf).unwrap_or(cwd);
    let Some(ws) = workspace::find_workspace(&start_from) else {
        eprintln!(
            "auto-index: no .forgeplan/ under {} — skipped",
            start_from.display()
        );
        return Ok(None);
    };
    #[cfg(not(feature = "semantic-search"))]
    {
        let _ = (ws, explicit);
        Ok(None)
    }
    #[cfg(feature = "semantic-search")]
    {
        use forgeplan_core::constellation::{authority::Operation, runtime};
        let canonical = ws.canonicalize()?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let root = forgeplan_core::constellation::source_root::OpenedSourceRoot::open_registered(
            &canonical,
            &mut forgeplan_core::constellation::capture::CaptureBudget::until(deadline),
        )?;
        let capability = MaintainCapability::from_opened_root(&canonical, root)?;
        let home = runtime::semantic_user_home()?;
        let Some(authorization) = runtime::load_optional_semantic_authority_for(
            capability,
            &home,
            Operation::CachedMaintenance,
            deadline,
        )
        .await?
        else {
            if explicit.is_some() {
                anyhow::bail!("semantic setup required; run `forgeplan setup --semantic`");
            }
            return Ok(None);
        };
        match runtime::settle_semantics(&authorization, deadline).await? {
            runtime::SemanticSettle::LegacyV5(_) => Ok(None),
            runtime::SemanticSettle::Managed(_) => {
                let host = runtime::MaintenanceHost::start(
                    authorization.maintenance_capability().clone(),
                    runtime::ReportSink::Background {
                        label: "auto-index",
                    },
                )
                .await?;
                let mut runner = host.drive();
                runner.wait_ready().await?;
                Ok(Some(runner))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn explicit_repair_refuses_missing_generation_without_bootstrap() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().canonicalize().unwrap().join(".forgeplan");
        std::fs::create_dir(&workspace).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        assert!(
            super::repair_vectors_for_workspace(&workspace, deadline)
                .await
                .is_err()
        );
        assert!(!workspace.join("lance/CURRENT.json").exists());
    }
}
