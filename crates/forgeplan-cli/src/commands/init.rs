use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::Result;
use console::style;

use forgeplan_core::config::Config;
use forgeplan_core::db::store::LanceStore;
use forgeplan_core::hints::{self, Hint};
use forgeplan_core::plugins::{
    KnownPlaybook, build_recommendations, detect_plugins, detect_signals, extended_registry,
    format_recommendations,
};
use forgeplan_core::scan::import::{ImportStatus, ScanImportOptions, scan_and_import_to_workspace};
use forgeplan_core::workspace::{ARTIFACT_DIRS, FORGEPLAN_DIR, find_workspace, init_workspace};

use crate::commands::common;
use crate::ui;

/// Default project name fallback (unified for both paths).
const DEFAULT_PROJECT_NAME: &str = "my-project";

pub async fn run(
    force: bool,
    non_interactive: bool,
    scan: bool,
    no_backup: bool,
    with_model: bool,
) -> Result<()> {
    let cwd = env::current_dir()?;

    // Check if already initialized
    if let Some(existing) = find_workspace(&cwd) {
        if !force {
            if non_interactive {
                println!("  Already initialized at {}", existing.display());
            } else {
                cliclack::log::warning(format!(
                    "Already initialized at {}. Use --force to reinitialize.",
                    existing.display()
                ))?;
            }
            // Even if already initialized, run scan if requested
            if scan {
                run_scan_import(&cwd, &existing).await?;
            }
            emit_recommendation_hints(&cwd);
            // PRD-071 contract: hint to start shaping (or to force reinit).
            let hints_vec = vec![
                Hint::suggestion("Start shaping a PRD")
                    .with_action("forgeplan new prd \"<title>\"".to_string()),
            ];
            print!("{}", hints::render_next_action_line(&hints_vec));
            return Ok(());
        }

        // PROB-068: --force is now strictly additive.
        // - Existing artifact .md bodies are NEVER overwritten.
        // - config.yaml is regenerated (with backup) so stale defaults
        //   from older versions can be refreshed.
        // - LanceDB index is rebuilt from the existing markdown via the
        //   subsequent scan-import flow (when --scan is requested).
        //
        // An auto-backup of the artifact directories is taken unless
        // --no-backup is set. This protects against any future logic
        // bug that might mutate file bodies under --force.

        // [SECURITY] Guard against symlink attack and workspace outside cwd
        ensure_workspace_under_cwd(&existing, &cwd)?;

        if !no_backup {
            let summary = create_force_backup(&existing, &cwd).await?;
            if let Some(s) = summary.as_deref() {
                if non_interactive {
                    println!("  Auto-backup created at {} — use --no-backup to skip", s);
                } else {
                    cliclack::log::success(format!(
                        "Auto-backup created at {} — use --no-backup to skip",
                        s
                    ))?;
                }
            }
        } else if non_interactive {
            eprintln!(
                "  Skipping auto-backup (--no-backup). Existing artifact bodies are preserved."
            );
        }

        // Additive reinit: refresh config + dirs + LanceDB index without
        // touching existing artifact .md files.
        let project_name = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| DEFAULT_PROJECT_NAME.into());
        refresh_existing_workspace(&existing, &project_name).await?;

        if non_interactive {
            println!(
                "  Reinitialized {}/ in {} (config + indices refreshed, artifact bodies preserved)",
                FORGEPLAN_DIR,
                cwd.display()
            );
            if scan {
                run_scan_import(&cwd, &existing).await?;
            }
            emit_recommendation_hints(&cwd);
            let hints_vec = vec![
                Hint::suggestion("Verify integrity").with_action("forgeplan health".to_string()),
            ];
            print!("{}", hints::render_next_action_line(&hints_vec));
            return Ok(());
        }

        // Interactive: emit a success note via cliclack, run scan if asked,
        // then exit before falling through to the create-from-scratch path.
        ui::print_banner();
        cliclack::intro(style(" forgeplan init --force ").bold())?;
        cliclack::log::success(format!(
            "Reinitialized config + indices at {} (artifact bodies preserved)",
            existing.display()
        ))?;
        if scan {
            run_scan_import(&cwd, &existing).await?;
        }
        cliclack::outro(format!("Done! Next: {}", style("forgeplan health").cyan()))?;
        emit_recommendation_hints(&cwd);
        let hints_vec =
            vec![Hint::suggestion("Verify integrity").with_action("forgeplan health".to_string())];
        print!("{}", hints::render_next_action_line(&hints_vec));
        return Ok(());
    }

    // Non-interactive mode (for CI, tests, scripts)
    if non_interactive {
        let project_name = cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| DEFAULT_PROJECT_NAME.into());

        init_with_rollback(&cwd, &project_name).await?;

        println!("  Initialized {}/ in {}", FORGEPLAN_DIR, cwd.display());
        println!("  Project: {}", project_name);

        if scan {
            let workspace = cwd.join(FORGEPLAN_DIR);
            run_scan_import(&cwd, &workspace).await?;
        }

        // The non-interactive path returns here, so this call has to be
        // repeated rather than left to the shared tail below. `--with-model`
        // is explicit opt-in and must be honoured even under `-y`; without
        // this line the flag silently did nothing, which an E2E run caught
        // and no unit test would have.
        maybe_prepare_semantic(non_interactive, with_model);

        emit_recommendation_hints(&cwd);
        // PRD-071 contract: hint at the next step in the workflow.
        let hints_vec = vec![
            Hint::suggestion("Shape your first PRD")
                .with_action("forgeplan new prd \"<title>\"".to_string()),
        ];
        print!("{}", hints::render_next_action_line(&hints_vec));
        return Ok(());
    }

    // ─── Interactive wizard ──────────────────────────────────────

    ui::print_banner();
    cliclack::intro(style(" forgeplan init ").bold())?;

    // Project name
    let default_name = cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_PROJECT_NAME.into());

    let project_name: String = cliclack::input("Project name?")
        .placeholder(&default_name)
        .default_input(&default_name)
        .validate(|input: &String| {
            if input.len() > 128 {
                Err("Project name too long (max 128 characters)")
            } else if input.contains('\n') || input.contains('\r') {
                Err("Project name cannot contain newlines")
            } else {
                Ok(())
            }
        })
        .interact()?;

    // Agent selection
    let agents: Vec<&str> = cliclack::multiselect("Which AI agents to configure?")
        .initial_values(vec!["claude"])
        .item("claude", "Claude Code", ".mcp.json + CLAUDE.md section")
        .item("cursor", "Cursor", ".mcp.json + .cursorrules")
        .item("codex", "Codex", "AGENTS.md (coming soon)")
        .item(
            "gemini",
            "Gemini CLI",
            ".gemini/settings.json (coming soon)",
        )
        .item(
            "copilot",
            "GitHub Copilot",
            "copilot-instructions.md (coming soon)",
        )
        .interact()?;

    // Spinner — create workspace (with rollback on failure)
    let spinner = cliclack::spinner();
    spinner.start("Creating workspace...");

    init_with_rollback(&cwd, &project_name).await?;

    spinner.stop("Workspace created");

    // Generate agent configs
    let generate_mcp = agents.iter().any(|a| *a == "claude" || *a == "cursor");
    if generate_mcp {
        generate_mcp_json(&cwd)?;
    }

    if agents.contains(&"cursor") {
        generate_cursorrules(&cwd)?;
    }

    // Log "coming soon" for unimplemented agents
    for agent in &agents {
        match *agent {
            "codex" => {
                cliclack::log::info("Codex: AGENTS.md support coming soon")?;
            }
            "gemini" => {
                cliclack::log::info("Gemini CLI: config support coming soon")?;
            }
            "copilot" => {
                cliclack::log::info("Copilot: instructions support coming soon")?;
            }
            _ => {}
        }
    }

    // Configure hooks
    let configure_hooks = cliclack::confirm("Configure SessionStart hook? (auto health check)")
        .initial_value(true)
        .interact()?;

    let hooks_configured = if configure_hooks {
        let claude_settings_dir = cwd.join(".claude");
        fs::create_dir_all(&claude_settings_dir)?;
        let settings_path = claude_settings_dir.join("settings.json");

        // Read existing or create new
        let mut settings: serde_json::Value = if settings_path.exists() {
            let content = fs::read_to_string(&settings_path)?;
            serde_json::from_str(&content).unwrap_or(serde_json::json!({}))
        } else {
            serde_json::json!({})
        };

        // Add hook if not already present — safe handling of malformed JSON
        let settings_obj = match settings.as_object_mut() {
            Some(obj) => obj,
            None => {
                settings = serde_json::json!({});
                settings.as_object_mut().expect("just created")
            }
        };

        let hooks = settings_obj.entry("hooks").or_insert(serde_json::json!({}));

        // Ensure hooks is an object
        if !hooks.is_object() {
            *hooks = serde_json::json!({});
        }

        let user_prompt = hooks
            .as_object_mut()
            .expect("just ensured object")
            .entry("UserPromptSubmit")
            .or_insert(serde_json::json!([]));

        // Ensure UserPromptSubmit is an array
        if !user_prompt.is_array() {
            *user_prompt = serde_json::json!([]);
        }

        // Check if forgeplan hook already exists
        let already_has = user_prompt
            .as_array()
            .map(|arr| {
                arr.iter().any(|h| {
                    h.get("hooks")
                        .and_then(|h| h.as_array())
                        .map(|hooks| {
                            hooks.iter().any(|hook| {
                                hook.get("command")
                                    .and_then(|c| c.as_str())
                                    .map(|s| s.contains("forgeplan"))
                                    .unwrap_or(false)
                            })
                        })
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

        if !already_has {
            let hook_entry = serde_json::json!({
                "hooks": [{
                    "type": "command",
                    "command": "forgeplan health --compact --json 2>/dev/null || true",
                    "timeout": 5
                }]
            });
            user_prompt
                .as_array_mut()
                .expect("just ensured array")
                .push(hook_entry);
            fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
            cliclack::log::success("SessionStart hook configured in .claude/settings.json")?;
            true
        } else {
            cliclack::log::info("Forgeplan hook already configured — skipped")?;
            false
        }
    } else {
        false
    };

    // Summary
    let mut summary_lines = vec![
        ".forgeplan/     created".to_string(),
        "LanceDB         initialized".to_string(),
    ];
    if generate_mcp {
        summary_lines.push(".mcp.json       ready".into());
    }
    if agents.contains(&"cursor") {
        summary_lines.push(".cursorrules    ready".into());
    }
    if hooks_configured {
        summary_lines.push("Hooks           configured".into());
    }
    summary_lines.push(format!(
        "Agents:         {}",
        agents
            .iter()
            .map(|a| agent_display_name(a))
            .collect::<Vec<_>>()
            .join(", ")
    ));

    cliclack::note("Installation Summary", summary_lines.join("\n"))?;

    cliclack::outro(format!(
        "Done! Next: {} or {}",
        style("forgeplan health").cyan(),
        style("/forge \"your task\"").cyan()
    ))?;

    if scan {
        let workspace = cwd.join(FORGEPLAN_DIR);
        run_scan_import(&cwd, &workspace).await?;
    }

    maybe_prepare_semantic(non_interactive, with_model);

    emit_recommendation_hints(&cwd);
    // PRD-071 contract: deterministic Next: line for agents (CLI text contract).
    let hints_vec = vec![
        Hint::suggestion("Shape your first PRD")
            .with_action("forgeplan new prd \"<title>\"".to_string()),
    ];
    print!("{}", hints::render_next_action_line(&hints_vec));

    Ok(())
}

/// Offer to fetch the embedding model while the user is still here.
///
/// The alternative is worse: the first `search --semantic` silently downloads
/// ~2.1 GB mid-task, looking like a hang. Asking now costs one prompt and makes
/// the wait a decision instead of a surprise.
///
/// Three paths, deliberately different:
///
/// - `--with-model` — fetch, no question. For scripted installs that DO want it.
/// - `--yes` / non-interactive — never fetch. Agents and CI runners must not
///   pull gigabytes because someone ran `init -y` in a container.
/// - interactive — ask, default no. A user who wants keyword search only should
///   not have to know a flag to avoid a 2 GB download.
///
/// Failure here is never fatal: the workspace is already initialised, and
/// everything except semantic search works without the model.
fn maybe_prepare_semantic(non_interactive: bool, with_model: bool) {
    use crate::commands::setup;

    if !setup::has_semantic_search() {
        // Nothing to offer — this build cannot embed at all. Saying so beats a
        // prompt that leads to a refusal.
        return;
    }

    let wants_model = if with_model {
        true
    } else if non_interactive {
        false
    } else {
        cliclack::confirm(format!(
            "Download the embedding model for semantic search? ({} once per machine)",
            forgeplan_core::embed::MODEL_DOWNLOAD_SIZE_HINT
        ))
        .initial_value(false)
        .interact()
        .unwrap_or(false)
    };

    if !wants_model {
        if !non_interactive {
            crate::ui::info(
                "Skipped. Keyword search works now; run `forgeplan setup` when you want vectors.",
            );
        }
        return;
    }

    match setup::warm_model() {
        Ok(true) => crate::ui::success("Embedding model ready."),
        Ok(false) => {}
        Err(e) => crate::ui::warning(&format!(
            "Could not fetch the embedding model: {e}\n\
             The workspace is fine — retry later with `forgeplan setup`."
        )),
    }
}

/// Initialize workspace + LanceDB with rollback on failure.
/// If LanceStore::init fails, removes the partially created .forgeplan/ directory.
async fn init_with_rollback(cwd: &std::path::Path, project_name: &str) -> Result<()> {
    let ws = init_workspace(cwd, project_name)?;
    let guard = forgeplan_core::workspace::lock::acquire_workspace_lock(&ws).await?;
    let initialized = LanceStore::init_new(&ws, &guard).await;
    drop(guard);
    if let Err(e) = initialized {
        // Rollback: remove partially created workspace
        let _ = tokio::fs::remove_dir_all(&ws).await;
        return Err(e);
    }
    // PROB-062: ensure root .gitignore has the canonical forgeplan section.
    // Failure is non-fatal — workspace is already created and usable; the
    // user just won't get the auto-managed ignore rules. Log a warning so
    // they can fix it manually.
    if let Err(e) = ensure_canonical_gitignore_section(cwd) {
        eprintln!(
            "warning: could not write canonical .gitignore section: {e} \
             (workspace created successfully; add the forgeplan section manually)"
        );
    }
    Ok(())
}

/// PROB-062: marker line that opens the forgeplan-managed `.gitignore`
/// section. Anything between `GITIGNORE_BEGIN_MARKER` and
/// `GITIGNORE_END_MARKER` is rewritten on every `forgeplan init`; lines
/// outside are preserved verbatim so user-authored rules survive.
pub(crate) const GITIGNORE_BEGIN_MARKER: &str =
    "# === forgeplan workspace runtime state (managed by `forgeplan init`) ===";
pub(crate) const GITIGNORE_END_MARKER: &str = "# === end forgeplan section ===";

/// PROB-062: canonical body of the forgeplan-managed `.gitignore` section.
///
/// Lists every path under `.forgeplan/` that is derived state, per-machine
/// runtime data, or local cache — files git should never see. The marker
/// boundaries let `forgeplan init` rewrite this block idempotently without
/// disturbing user-authored rules.
///
/// Mirrors the patterns also enforced by `detect_gitignore_drift` in
/// `forgeplan-core/src/health/mod.rs` — adding a new ignored path here
/// SHOULD be paired with a drift-detector update so the two surfaces
/// agree.
pub(crate) const GITIGNORE_CANONICAL_BODY: &str = "\
.forgeplan/lance/
.forgeplan/tgrep/
.forgeplan/.fastembed_cache/
.fastembed_cache/
.forgeplan/session.yaml
.forgeplan/state/
.forgeplan/trash/
.forgeplan/logs/
.forgeplan/locks/
.forgeplan/secrets.env
.forgeplan/secrets.env.bak-*
.forgeplan/.secrets.env.tmp-*
.forgeplan/anomalies-journal.jsonl
.forgeplan/.anomalies-journal.jsonl.tmp
";

/// PROB-062: render the full forgeplan-managed block, including its
/// marker boundaries. Used by both the writer and the unit tests so the
/// canonical shape is defined in exactly one place.
pub(crate) fn canonical_gitignore_block() -> String {
    format!(
        "{begin}\n{body}{end}\n",
        begin = GITIGNORE_BEGIN_MARKER,
        body = GITIGNORE_CANONICAL_BODY,
        end = GITIGNORE_END_MARKER,
    )
}

/// PROB-062: create or refresh the canonical forgeplan section in the
/// **root** `.gitignore` (next to `.forgeplan/`).
///
/// Behaviour:
/// - If `.gitignore` does not exist → create it with just the managed block.
/// - If `.gitignore` exists without our markers → append the managed block,
///   preserving the existing content as-is.
/// - If `.gitignore` exists WITH our markers → replace whatever is between
///   them with `GITIGNORE_CANONICAL_BODY` (idempotent for re-runs;
///   self-healing when an older managed block needs an update).
///
/// The function never deletes user-authored rules and never edits content
/// outside the marker block.
pub(crate) fn ensure_canonical_gitignore_section(workspace_root: &Path) -> Result<()> {
    let gitignore_path = workspace_root.join(".gitignore");
    let managed_block = canonical_gitignore_block();

    if !gitignore_path.exists() {
        fs::write(&gitignore_path, managed_block)?;
        return Ok(());
    }

    let existing = fs::read_to_string(&gitignore_path)?;
    let new_contents = rewrite_gitignore(&existing, &managed_block);
    if new_contents != existing {
        fs::write(&gitignore_path, new_contents)?;
    }
    Ok(())
}

/// PROB-062: pure rewrite — given the current `.gitignore` text and the
/// canonical managed block, return the text that the file should hold.
///
/// Extracted from `ensure_canonical_gitignore_section` so unit tests can
/// pin the exact replace/append semantics without touching the disk.
pub(crate) fn rewrite_gitignore(existing: &str, managed_block: &str) -> String {
    match (
        existing.find(GITIGNORE_BEGIN_MARKER),
        existing.find(GITIGNORE_END_MARKER),
    ) {
        (Some(begin_idx), Some(end_idx)) if end_idx > begin_idx => {
            // Replace the marker block (including markers themselves)
            // with the canonical version. Preserve everything before
            // the begin marker and after the end marker (plus its
            // trailing newline, if any).
            let before = &existing[..begin_idx];
            // Advance past the end marker line, swallowing its `\n` so
            // we don't leave a blank line behind on repeated rewrites.
            let after_end = end_idx + GITIGNORE_END_MARKER.len();
            let tail_start = if existing[after_end..].starts_with('\n') {
                after_end + 1
            } else {
                after_end
            };
            let after = &existing[tail_start..];
            format!("{before}{managed_block}{after}")
        }
        _ => {
            // No managed block present — append.
            if existing.is_empty() {
                managed_block.to_string()
            } else if existing.ends_with('\n') {
                format!("{existing}\n{managed_block}")
            } else {
                format!("{existing}\n\n{managed_block}")
            }
        }
    }
}

/// PROB-068: assert workspace is safe to operate on under --force without
/// any destructive action. Mirrors the historical symlink/escape guard
/// from `safe_remove_workspace`, but never deletes — the additive
/// `--force` flow only refreshes config + indices.
fn ensure_workspace_under_cwd(workspace: &std::path::Path, cwd: &std::path::Path) -> Result<()> {
    let canonical_ws = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let canonical_cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    if !canonical_ws.starts_with(&canonical_cwd) {
        anyhow::bail!(
            "Workspace {} is outside current directory, refusing --force",
            workspace.display()
        );
    }

    let meta = fs::symlink_metadata(workspace)?;
    if meta.file_type().is_symlink() {
        anyhow::bail!(
            "Workspace {} is a symlink, refusing --force for safety",
            workspace.display()
        );
    }
    Ok(())
}

/// PROB-068 Option C: snapshot artifact directories into
/// `.forgeplan-backup-<UTC-timestamp>/` before any `--force` refresh.
///
/// Returns `Ok(Some(path))` with the backup directory name (relative to
/// `cwd`) when artifacts were found and copied. Returns `Ok(None)` when
/// the workspace had no artifact files worth backing up — there is
/// nothing to lose so we skip the noise.
///
/// Failures (disk full, permissions, etc.) are returned as `Err` so
/// `--force` aborts before doing anything else. The user can then free
/// space, fix permissions, or pass `--no-backup` if they've already
/// exported.
async fn create_force_backup(
    workspace: &std::path::Path,
    cwd: &std::path::Path,
) -> Result<Option<String>> {
    // Count existing markdown bodies — skip the backup if there's
    // nothing to protect.
    let mut artifact_count: usize = 0;
    for dir_name in ARTIFACT_DIRS {
        let dir = workspace.join(dir_name);
        if !dir.exists() {
            continue;
        }
        let mut rd = match tokio::fs::read_dir(&dir).await {
            Ok(r) => r,
            Err(_) => continue,
        };
        while let Some(entry) = rd.next_entry().await.transpose() {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.ends_with(".md") {
                artifact_count += 1;
            }
        }
    }
    if artifact_count == 0 {
        return Ok(None);
    }

    let timestamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let backup_name = format!(".forgeplan-backup-{}", timestamp);
    let backup_root = cwd.join(&backup_name);
    // Defensive: refuse to clobber an existing path with the same name.
    if backup_root.exists() {
        anyhow::bail!(
            "Backup target {} already exists — refusing to overwrite. Move or remove it.",
            backup_root.display()
        );
    }
    tokio::fs::create_dir_all(&backup_root).await?;

    for dir_name in ARTIFACT_DIRS {
        let src = workspace.join(dir_name);
        if !src.exists() {
            continue;
        }
        let dst = backup_root.join(dir_name);
        copy_dir_recursive(&src, &dst).await?;
    }

    Ok(Some(backup_name))
}

/// Recursively copy a directory tree — used by `create_force_backup`.
/// Only walks regular files / directories; symlinks are followed via
/// the standard `fs::copy` semantics (target file contents are copied).
async fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    tokio::fs::create_dir_all(dst).await?;
    let mut rd = tokio::fs::read_dir(src).await?;
    while let Some(entry) = rd.next_entry().await? {
        let entry_path = entry.path();
        let file_name = entry.file_name();
        let dst_path = dst.join(&file_name);
        let ft = entry.file_type().await?;
        if ft.is_dir() {
            Box::pin(copy_dir_recursive(&entry_path, &dst_path)).await?;
        } else if ft.is_file() {
            tokio::fs::copy(&entry_path, &dst_path).await?;
        }
        // Skip symlinks / specials; backup is best-effort for those.
    }
    Ok(())
}

/// PROB-068 Option A + SEC-H1: additive refresh of an existing workspace.
///
/// - Ensures every `ARTIFACT_DIRS` entry exists (idempotent).
/// - Writes a `.gitkeep` placeholder into every artifact subdir where one
///   is missing (SEC-H1 — existing workspaces created before PRD-077
///   FR-001 landed have no `.gitkeep` files, so empty subdirs vanish on
///   `git add`. `forgeplan init --force` is the migration path: idempotent
///   writes only fill the gaps; user-customised placeholders are
///   preserved.)
/// - Writes a `secrets.env` template if it is missing (SEC-H1 — same
///   migration story for PRD-077 FR-002 / CR-C4. Never clobbers an
///   existing template the user may have customised.)
/// - Rewrites `config.yaml` so users on older versions pick up new
///   commented defaults. The previous config (if any) is moved aside
///   as `config.yaml.bak-<timestamp>` so a manual diff is possible.
/// - Classifies index ownership while holding the workspace lock. Managed
///   constellation state (including damaged state and migration backups) is
///   never sent through the legacy initializer; a real legacy dataset keeps
///   the supported writer; files without an index are admitted through the
///   explicit files-only initialization while this lock remains held.
///
/// CRITICALLY: artifact .md files are never touched. Bodies, links,
/// custom frontmatter, agent stamps — all preserved.
async fn refresh_existing_workspace(workspace: &std::path::Path, project_name: &str) -> Result<()> {
    let guard = forgeplan_core::workspace::lock::acquire_workspace_lock(workspace).await?;
    common::ensure_ordinary_mutation_allowed(workspace)?;
    let migrated = common::index_migrated(workspace);
    let legacy_index_exists = !migrated && has_legacy_index(workspace)?;
    // Ensure every artifact subdir exists.
    for dir_name in ARTIFACT_DIRS {
        let dir = workspace.join(dir_name);
        tokio::fs::create_dir_all(&dir).await?;
    }

    // SEC-H1: backfill `.gitkeep` placeholders into every artifact subdir
    // where one is missing. Existing workspaces created before PRD-077
    // FR-001 (v0.31.0+) have empty subdirs that git silently drops on
    // commit/push — the bug PRD-077 was meant to fix. `forgeplan init`
    // short-circuits when `.forgeplan/` already exists, so without this
    // backfill the fix never reaches the very workspaces it was authored
    // for. Idempotent: skip if `.gitkeep` already exists (preserves any
    // user-customised placeholder content).
    for dir_name in ARTIFACT_DIRS {
        let keep = workspace.join(dir_name).join(".gitkeep");
        if !keep.exists() {
            // Best-effort: failure to write a single placeholder must
            // not abort the whole refresh — the rest of the migration
            // still has value (config refresh, gitignore section, etc.).
            if let Err(e) = tokio::fs::write(&keep, b"").await {
                eprintln!("warning: could not backfill {}: {e}", keep.display());
            }
        }
    }

    // SEC-H1: backfill the `secrets.env` template if missing. Same
    // motivation: existing workspaces need this file to appear on the
    // first `forgeplan init --force` after PRD-077 / CR-C4 land. The
    // template content lives in `forgeplan_core::workspace::init`; we
    // duplicate the body inline here rather than expose it as a public
    // constant so the canonical creation path (`init_workspace`) stays
    // the single source of truth (and a future template change there
    // gets backfilled here on the next `--force`).
    //
    // Idempotent: if the user already edited the file (real keys
    // copy-pasted in), we leave it alone — no clobber under any
    // circumstance.
    let secrets_path = workspace.join("secrets.env");
    if !secrets_path.exists() {
        // Round-2 audit SEC-M-R2-4: re-use the canonical template from
        // forgeplan-core instead of an inline duplicate. Drift between
        // fresh-init and refresh body would be a silent UX failure on
        // a security-sensitive file.
        use forgeplan_core::workspace::init::SECRETS_TEMPLATE;
        if let Err(e) = tokio::fs::write(&secrets_path, SECRETS_TEMPLATE).await {
            eprintln!(
                "warning: could not backfill {}: {e}",
                secrets_path.display()
            );
        }
    }

    // Rewrite config.yaml; move the old one aside so the user can diff.
    let config_path = workspace.join("config.yaml");
    if config_path.exists() {
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let backup_path = workspace.join(format!("config.yaml.bak-{}", ts));
        let _ = tokio::fs::rename(&config_path, &backup_path).await;
    }
    let config = Config {
        project_name: project_name.to_string(),
        ..Config::default()
    };
    let yaml = serde_yaml::to_string(&config)?;
    tokio::fs::write(&config_path, yaml).await?;

    // A managed Constellation index keeps its protocol. Other supported
    // layouts use identity-v5; --force must not silently switch protocols.
    if migrated {
        println!(
            "  {} Index owned by the constellation protocol — kept as is \
             (`forgeplan index` reconciles it)",
            style("→").cyan()
        );
    } else if legacy_index_exists {
        // Only a real legacy dataset keeps the legacy writer.
        LanceStore::open_for_write(workspace, &guard).await?;
    } else {
        // Files-only initialization is explicit; ordinary migration still
        // refuses a missing legacy dataset. Published v5 state is verified.
        LanceStore::init_from_markdown(workspace, &guard).await?;
        LanceStore::open_for_write(workspace, &guard).await?;
    }

    // PROB-062: refresh the canonical .gitignore section. The workspace
    // root is the parent of `.forgeplan/` for the standard layout; fall
    // back gracefully if we cannot derive it (atypical setups, e.g.
    // `.forgeplan` symlinked elsewhere).
    if let Some(root) = workspace.parent()
        && let Err(e) = ensure_canonical_gitignore_section(root)
    {
        eprintln!(
            "warning: could not refresh canonical .gitignore section during --force \
             reinit: {e}"
        );
    }
    drop(guard);
    if !migrated {
        common::drain_legacy_semantic_after_mutation(workspace).await?;
    }
    Ok(())
}

fn has_legacy_index(workspace: &Path) -> Result<bool> {
    let index_root = workspace.join("lance");
    for table in forgeplan_core::constellation::manifest::LEGACY_TABLES {
        let path = index_root.join(format!("{table}.lance"));
        match fs::symlink_metadata(path) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

/// Generate .mcp.json for Claude Code / Cursor.
fn generate_mcp_json(cwd: &std::path::Path) -> Result<()> {
    let mcp_path = cwd.join(".mcp.json");
    if mcp_path.exists() {
        cliclack::log::info(".mcp.json already exists — skipped")?;
        return Ok(());
    }
    let mcp_content = serde_json::json!({
        "mcpServers": {
            "forgeplan": {
                "command": "forgeplan",
                "args": ["serve"]
            }
        }
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&mcp_content)?)?;
    cliclack::log::success(".mcp.json created")?;
    Ok(())
}

/// Generate .cursorrules for Cursor.
fn generate_cursorrules(cwd: &std::path::Path) -> Result<()> {
    let rules_path = cwd.join(".cursorrules");
    if rules_path.exists() {
        cliclack::log::info(".cursorrules already exists — skipped")?;
        return Ok(());
    }
    let rules = include_str!("../../templates/cursorrules.md");
    fs::write(&rules_path, rules)?;
    cliclack::log::success(".cursorrules created")?;
    Ok(())
}

/// Human-readable display name for agent ID.
fn agent_display_name(agent: &str) -> &str {
    match agent {
        "claude" => "Claude Code",
        "cursor" => "Cursor",
        "codex" => "Codex",
        "gemini" => "Gemini CLI",
        "copilot" => "Copilot",
        _ => agent,
    }
}

/// Bundled minimal playbook descriptors (PRD-072 FR-6, PRD-067 AC-3/AC-4/AC-5).
///
/// Wave 2 ships these descriptors so the recommendation engine can emit
/// `Next:` hints from the very first `forgeplan init` invocation; the full
/// canonical YAML files arrive in Wave 3 (`marketplace/playbooks/*.yaml`).
///
/// `KnownPlaybook` and `TriggeredBy` are `#[non_exhaustive]` — direct
/// struct-literal construction is forbidden outside `forgeplan-core`, so we
/// build them via `serde_json::from_value`, which is the supported escape
/// hatch for non-exhaustive types.
fn bundled_known_playbooks() -> Vec<KnownPlaybook> {
    let raw = serde_json::json!([
        {
            "name": "greenfield-kickoff",
            "source_pack": "forgeplan",
            "triggered_by": { "empty_repo": true, "has_git": true },
            "requires_plugins": ["forgeplan"]
        },
        {
            "name": "brownfield-docs",
            "source_pack": "brownfield-docs-pack",
            "triggered_by": { "has_obsidian": true },
            "requires_plugins": ["forgeplan"]
        },
        {
            "name": "brownfield-code",
            "source_pack": "forgeplan",
            "triggered_by": {
                "has_git": true,
                "commit_count_min": 100,
                "has_docs": false
            },
            "requires_plugins": ["c4-architecture", "forgeplan"]
        }
    ]);
    serde_json::from_value(raw).expect("bundled playbook descriptors are well-formed")
}

/// Discover known playbooks from disk (workspace-local + installed plugin packs)
/// and merge with bundled descriptors. Discovery failures are non-fatal —
/// the bundled list is always returned.
fn discover_known_playbooks(workspace_root: &Path) -> Vec<KnownPlaybook> {
    let mut found = bundled_known_playbooks();
    let mut seen: std::collections::HashSet<String> =
        found.iter().map(|p| p.name.clone()).collect();

    let mut search_dirs: Vec<PathBuf> = Vec::new();
    search_dirs.push(workspace_root.join("playbooks"));
    search_dirs.push(workspace_root.join(".forgeplan").join("playbooks"));
    if let Ok(home) = std::env::var("HOME") {
        let plugins_root = PathBuf::from(home).join(".claude").join("plugins");
        if let Ok(entries) = std::fs::read_dir(&plugins_root) {
            for entry in entries.flatten() {
                let pb_dir = entry.path().join("playbooks");
                if pb_dir.is_dir() {
                    search_dirs.push(pb_dir);
                }
            }
        }
    }

    for dir in search_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("yaml") {
                continue;
            }
            if let Some(pb) = parse_known_playbook(&path)
                && seen.insert(playbook_name(&pb).to_string())
            {
                found.push(pb);
            }
        }
    }

    found
}

/// Extract the `name` from a `KnownPlaybook` without requiring direct field
/// access (the struct is `#[non_exhaustive]`). Round-trips via `serde_json`.
fn playbook_name(pb: &KnownPlaybook) -> String {
    serde_json::to_value(pb)
        .ok()
        .and_then(|v| v.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .unwrap_or_default()
}

/// Best-effort YAML parse of a playbook descriptor. Reads the YAML, converts
/// to a JSON `Value`, then deserializes through `serde_json` (the supported
/// route for `#[non_exhaustive]` targets).
fn parse_known_playbook(path: &Path) -> Option<KnownPlaybook> {
    let raw_text = std::fs::read_to_string(path).ok()?;
    let yaml_value: serde_yaml::Value = serde_yaml::from_str(&raw_text).ok()?;
    let json_value = serde_json::to_value(yaml_value).ok()?;
    // Reject documents that don't even carry a `name` so we don't pollute the
    // recommendation list with empty-named entries.
    json_value.get("name")?.as_str()?;
    serde_json::from_value::<KnownPlaybook>(json_value).ok()
}

/// Emit playbook recommendation hints to stderr after workspace creation.
///
/// Honours `FORGEPLAN_HINTS=0` (PRD-067 AC-7) and stderr TTY status so
/// machine-readable consumers (CI, piped agents) are not polluted. Any
/// signal/plugin detection failure is logged but never propagated.
fn emit_recommendation_hints(workspace_root: &Path) {
    let env_flag = std::env::var("FORGEPLAN_HINTS").ok();
    if env_flag.as_deref() == Some("0") {
        return;
    }
    // When `FORGEPLAN_HINTS=1` is explicitly set, bypass the TTY guard so
    // CI / agentic pipelines that read stderr can opt in to hints. Default
    // (env unset) keeps the no-TTY suppression so piped consumers stay quiet.
    let force = env_flag.as_deref() == Some("1");
    if !force && !std::io::stderr().is_terminal() {
        return;
    }

    let signals = match detect_signals(workspace_root) {
        Ok(s) => s,
        Err(err) => {
            eprintln!(
                "warning: skipping playbook recommendations — signal detection failed: {err}"
            );
            return;
        }
    };
    let installed = detect_plugins(&extended_registry());
    let known = discover_known_playbooks(workspace_root);
    let recs = build_recommendations(&signals, &installed, &known);
    let formatted = format_recommendations(&recs);
    if !formatted.is_empty() {
        eprintln!("{}", formatted);
    }
}

/// Run scan-import after init to discover and import existing docs.
///
/// Canonical-first: the importer writes `.forgeplan/<kind>/<ID>-<slug>.md` and
/// only then takes a legacy projection where one exists. On a
/// constellation-managed workspace that projection is absent, so nothing here
/// opens a `LanceStore` — which is why this path now runs there instead of
/// skipping.
async fn run_scan_import(project_root: &Path, workspace: &Path) -> Result<()> {
    println!(
        "\n  {} Scanning for existing documents...",
        style("◉").cyan()
    );

    // Lock FIRST, decide ownership SECOND. Sampling `index_migrated` before
    // acquiring the lock leaves a window in which a concurrent migration
    // completes and this call then takes the legacy branch —
    // `LanceStore::init` would then recreate the retired artifact tables
    // beside the live index, with no way back. Deciding under the lock is the
    // same ordering `common::open_store_locked_tolerating_constellation`
    // uses, and for the same reason.
    let lock = forgeplan_core::workspace::lock::acquire_workspace_lock(workspace).await?;
    common::ensure_ordinary_mutation_allowed(workspace)?;
    let migrated = common::index_migrated(workspace);
    // `LanceStore::init` CREATES the tables when they are absent. It is only
    // safe on a layout that still owns a legacy index.
    let store = if migrated {
        None
    } else {
        Some(LanceStore::open_for_write(workspace, &lock).await?)
    };
    let options = ScanImportOptions::default();

    // PRD-058 FR-001 + S1-R2: Markdown first, optional projection second.
    let result = scan_and_import_to_workspace(
        project_root,
        workspace,
        Some(&lock),
        None,
        store.as_ref(),
        &options,
    )
    .await?;
    drop(store);
    drop(lock);

    if result.total_found == 0 {
        println!("  No documents found to import.");
        return Ok(());
    }

    // Failures are reported BEFORE any reconcile, and before the success
    // summary. A canonical write that fails silently would otherwise print a
    // clean "Imported N" over a batch that is actually incomplete — and a
    // fully failed batch would print "Imported 0" and return success.
    let failed: Vec<&forgeplan_core::scan::import::ScanImportEntry> = result
        .entries
        .iter()
        .filter(|e| matches!(e.status, ImportStatus::Failed(_)))
        .collect();
    if !failed.is_empty() {
        println!(
            "  {} {} document(s) FAILED to import:",
            style("✗").red().bold(),
            style(failed.len()).red().bold()
        );
        for entry in &failed {
            let reason = match &entry.status {
                ImportStatus::Failed(reason) => reason.as_str(),
                _ => unreachable!("filtered to Failed above"),
            };
            println!(
                "    {} — {}",
                style(entry.relative_path.as_str()).dim(),
                style(reason).red()
            );
        }
    }
    if result.imported > 0 {
        // A partial batch is not a complete one: the reconcile publishes only
        // what landed, and saying so is part of the output, not a footnote.
        if !failed.is_empty() {
            println!(
                "  {} partial import — {} artifact(s) landed, {} did not. Fix the failures \
                 and re-run {}.",
                style("⚠").yellow().bold(),
                result.imported,
                failed.len(),
                style("forgeplan scan-import").cyan()
            );
        }
        if migrated {
            common::reconcile_after_file_mutation(workspace)
                .await
                .map_err(|error| {
                    anyhow::Error::new(error).context(format!(
                        "{} scan-imported documents committed",
                        result.imported
                    ))
                })?;
        } else {
            common::drain_legacy_semantic_after_mutation(workspace).await?;
        }
    }

    let mut by_kind: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for entry in &result.entries {
        if entry.status == ImportStatus::Imported {
            let kind = entry
                .detected_kind
                .as_ref()
                .map(|k| k.template_key().to_uppercase())
                .unwrap_or_else(|| "???".to_string());
            *by_kind.entry(kind).or_insert(0) += 1;
        }
    }

    let kind_summary: Vec<String> = by_kind
        .iter()
        .map(|(k, v)| format!("{} {}", v, k))
        .collect();

    println!(
        "  Imported {} artifact(s): {}",
        style(result.imported).green().bold(),
        if kind_summary.is_empty() {
            "none".to_string()
        } else {
            kind_summary.join(", ")
        }
    );

    if result.skipped > 0 {
        println!(
            "  Skipped {} (already exist)",
            style(result.skipped).yellow()
        );
    }
    if result.unknown > 0 {
        println!(
            "  {} unknown file(s) — run {} for details",
            style(result.unknown).dim(),
            style("forgeplan scan-import --dry-run").cyan()
        );
    }

    // R2 audit rust-pro HIGH: surface warnings from core (unknown
    // frontmatter status, projection write failure). PRD-058 R-2 fail-
    // loud.
    let warnings_total: usize = result.entries.iter().map(|e| e.warnings.len()).sum();
    if warnings_total > 0 {
        println!(
            "  {} {} warning(s) — run {} to inspect",
            style("⚠").yellow(),
            style(warnings_total).yellow().bold(),
            style("forgeplan scan-import").cyan()
        );
    }

    Ok(())
}

#[cfg(test)]
mod gitignore_tests {
    //! PROB-062 — canonical `.gitignore` section management.
    //!
    //! Each test isolates its own scratch dir to keep the rewriter pure
    //! (no shared state, parallel-safe). The behaviour pinned here is
    //! the contract `ensure_canonical_gitignore_section` advertises to
    //! `forgeplan init` and to the drift detector in `health/mod.rs`.

    use super::{
        GITIGNORE_BEGIN_MARKER, GITIGNORE_CANONICAL_BODY, GITIGNORE_END_MARKER,
        canonical_gitignore_block, ensure_canonical_gitignore_section, rewrite_gitignore,
    };
    use std::fs;
    use tempfile::TempDir;

    /// The canonical block embeds the markers and body verbatim — drift
    /// here means `detect_gitignore_drift` and the writer disagree.
    #[test]
    fn canonical_block_contains_markers_and_body() {
        let block = canonical_gitignore_block();
        assert!(block.starts_with(GITIGNORE_BEGIN_MARKER));
        assert!(block.trim_end().ends_with(GITIGNORE_END_MARKER));
        assert!(block.contains(GITIGNORE_CANONICAL_BODY));
        // All canonical patterns must be present so a single missing
        // entry trips this test rather than silently leaking later.
        for line in GITIGNORE_CANONICAL_BODY.lines() {
            assert!(
                block.contains(line),
                "canonical block missing pattern: {line}"
            );
        }
    }

    /// Missing `.gitignore` → create one with just the managed block.
    #[test]
    fn ensure_canonical_gitignore_section_creates_when_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".gitignore");
        assert!(!path.exists());

        ensure_canonical_gitignore_section(dir.path()).unwrap();

        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(written, canonical_gitignore_block());
    }

    /// Re-running on an already-managed file MUST leave the file bit-
    /// identical — that's the "idempotent" contract.
    #[test]
    fn ensure_canonical_gitignore_section_idempotent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".gitignore");

        ensure_canonical_gitignore_section(dir.path()).unwrap();
        let first_pass = fs::read_to_string(&path).unwrap();
        let first_modified = fs::metadata(&path).unwrap().modified().unwrap();

        ensure_canonical_gitignore_section(dir.path()).unwrap();
        let second_pass = fs::read_to_string(&path).unwrap();

        assert_eq!(first_pass, second_pass);
        // mtime should also be untouched on a no-op rewrite — we early-
        // return when the contents match, sparing the disk a write.
        let second_modified = fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(first_modified, second_modified);
    }

    /// Existing user rules outside the marker block MUST survive a
    /// rewrite — only the managed section is rewritten.
    #[test]
    fn ensure_canonical_gitignore_section_preserves_user_rules() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".gitignore");
        let user_rules = "# user-authored rules\ntarget/\nnode_modules/\n";
        fs::write(&path, user_rules).unwrap();

        ensure_canonical_gitignore_section(dir.path()).unwrap();

        let written = fs::read_to_string(&path).unwrap();
        // Original lines must be present, exactly as written.
        assert!(written.contains("# user-authored rules"));
        assert!(written.contains("target/"));
        assert!(written.contains("node_modules/"));
        // Canonical block must also be present.
        assert!(written.contains(GITIGNORE_BEGIN_MARKER));
        assert!(written.contains(GITIGNORE_END_MARKER));
        assert!(written.contains(".forgeplan/lance/"));
    }

    /// An older or hand-edited managed block must be replaced wholesale.
    /// The marker boundaries define the rewrite scope; everything else
    /// stays put.
    #[test]
    fn ensure_canonical_gitignore_section_updates_existing_marker_block() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".gitignore");
        let stale = format!(
            "# user\ntarget/\n\n{begin}\n.forgeplan/old-derived/\n{end}\n# trailing user\n*.log\n",
            begin = GITIGNORE_BEGIN_MARKER,
            end = GITIGNORE_END_MARKER,
        );
        fs::write(&path, &stale).unwrap();

        ensure_canonical_gitignore_section(dir.path()).unwrap();

        let written = fs::read_to_string(&path).unwrap();
        // Stale entry inside the managed block is gone.
        assert!(!written.contains(".forgeplan/old-derived/"));
        // Fresh entries are present.
        assert!(written.contains(".forgeplan/lance/"));
        assert!(written.contains(".forgeplan/state/"));
        // Content outside the managed block is preserved on both sides.
        assert!(written.contains("# user\ntarget/"));
        assert!(written.contains("# trailing user\n*.log"));
    }

    /// Unit-level coverage on the pure rewriter so we can pin the
    /// append semantics without hitting the filesystem.
    #[test]
    fn rewrite_gitignore_appends_with_blank_line_when_missing() {
        let block = canonical_gitignore_block();
        let existing = "target/\nnode_modules/\n";
        let result = rewrite_gitignore(existing, &block);
        assert!(result.starts_with("target/\nnode_modules/\n\n"));
        assert!(result.ends_with(GITIGNORE_END_MARKER.trim_end()) || result.ends_with('\n'));
        assert!(result.contains(GITIGNORE_BEGIN_MARKER));
    }

    /// Empty file → write just the block (no leading newlines).
    #[test]
    fn rewrite_gitignore_empty_input_writes_block_as_is() {
        let block = canonical_gitignore_block();
        let result = rewrite_gitignore("", &block);
        assert_eq!(result, block);
    }
}
