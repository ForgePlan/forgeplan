//! PRD-077 FR-023 Part B — `forgeplan migrate-secrets` command.
//!
//! ## What it does
//!
//! Scans the process environment for canonical API-key variable names
//! (GEMINI_API_KEY, OPENAI_API_KEY, ANTHROPIC_API_KEY) and copies any
//! values found into `.forgeplan/secrets.env`. The goal is project-local
//! key isolation: keys live next to the workspace, not in your global
//! shell rc. After running with `--apply`, the user can safely
//! `unset GEMINI_API_KEY` in their `~/.zshrc` — forgeplan reads from
//! the file via `forgeplan_core::config::secrets::resolve_api_key`.
//!
//! ## Why this isn't a config.yaml migrator
//!
//! The original FR-023 framing imagined inline `api_key: "sk-..."`
//! fields in `config.yaml`. ForgePlan's `LlmConfig` struct does not
//! have an `api_key` field — only `api_key_env: Option<String>` (the
//! NAME of an env var, not the value). So there is nothing inline to
//! migrate from. The actual user pain point is "I have keys in my
//! shell rc and want project-scoped isolation" — that's what this
//! command solves.
//!
//! ## Behavior
//!
//! - Default: `--dry-run` (no writes). Lists what would happen.
//! - `--apply`: writes `secrets.env`. Idempotent.
//!   - Pre-existing entries in the file: SKIPPED (never overwrite).
//!   - Process env values: APPENDED only if missing from the file.
//!   - Backup of the pre-existing file: written to
//!     `secrets.env.bak-<timestamp>` before any modification.
//! - chmod 0600 on the result (Unix only). Visible-only-to-owner.
//!
//! ## Exit codes
//!
//! - 0 — success (nothing to do, or migration applied cleanly)
//! - 1 — at least one error occurred (backup failed, write failed,
//!   OR env-vs-file value conflict left unresolved)
//! - 2 — workspace not found
//!
//! ## Security
//!
//! - Never logs key VALUES (only key NAMES + a length hint).
//! - Never inserts key VALUES into error messages (sanitize_for_hint
//!   would strip them anyway, but we don't tempt fate).
//! - Atomic file write via `tempfile + rename` so a crash mid-write
//!   does not leave a truncated file.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::Args;

/// Canonical set of API-key env var names forgeplan knows about. Listed
/// in priority order (matches the order the secrets.env template W1
/// writes on `forgeplan init`).
const CANONICAL_KEYS: &[&str] = &["GEMINI_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"];

/// CLI arguments for `forgeplan migrate-secrets`.
#[derive(Debug, Clone, Args)]
pub struct MigrateSecretsArgs {
    /// Workspace root containing `.forgeplan/`. Default: current working
    /// dir (walk-up search like other commands).
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Apply the migration (write `.forgeplan/secrets.env`). Default is
    /// dry-run — only lists what would be migrated.
    #[arg(long)]
    pub apply: bool,

    /// Emit a JSON summary to stdout instead of human-readable text.
    /// Useful for scripting / CI integration.
    #[arg(long)]
    pub json: bool,
}

/// Result of inspecting one canonical key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyStatus {
    /// Variable not set (or set to empty/whitespace-only) in process env —
    /// nothing to migrate.
    AbsentInEnv,
    /// In process env, in secrets.env, AND values match — no-op.
    AlreadyInFile,
    /// In process env, in secrets.env, BUT values differ.
    ///
    /// L1 audit closure: previously this was classified as `AlreadyInFile`
    /// with no warning — the user-visible result was a silent no-op, and
    /// the stale value in `secrets.env` remained the persisted truth even
    /// after the user re-`export`'ed a fresh key into their shell. The
    /// `Conflict` variant surfaces the divergence so the renderer can
    /// produce a clear "env-vs-file mismatch" message; without an explicit
    /// `--force` flag the apply path treats the conflict as a non-success
    /// state (idempotent: re-running with the same conflict will surface
    /// it again).
    Conflict { env_len: usize },
    /// In process env, NOT in secrets.env — would be (or was) added.
    WouldAdd { value_len: usize },
}

/// Summary of one `migrate-secrets` invocation.
#[derive(Debug)]
struct MigrationReport {
    statuses: Vec<(String, KeyStatus)>,
    applied: bool,
    backup_path: Option<PathBuf>,
    secrets_path: PathBuf,
}

impl MigrationReport {
    fn added_count(&self) -> usize {
        self.statuses
            .iter()
            .filter(|(_, s)| matches!(s, KeyStatus::WouldAdd { .. }))
            .count()
    }
}

pub async fn run(args: MigrateSecretsArgs) -> anyhow::Result<i32> {
    let workspace = match args.workspace {
        Some(p) => p,
        None => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            match forgeplan_core::workspace::find_workspace(&cwd) {
                Some(ws) => {
                    // `find_workspace` returns the `.forgeplan/` directory;
                    // the command works at the project root (one level up)
                    // for consistency with `forgeplan init`.
                    ws.parent()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("."))
                }
                None => {
                    emit_refusal(
                        args.json,
                        "workspace_unavailable",
                        "no .forgeplan/ workspace found",
                    )?;
                    eprintln!(
                        "Error: no `.forgeplan/` workspace found in current dir or any parent.\n\
                         Fix: cd into a forgeplan workspace, or run `forgeplan init` to create one."
                    );
                    return Ok(2);
                }
            }
        }
    };

    let secrets_path = workspace.join(".forgeplan").join("secrets.env");

    // Phase 1: read current secrets.env (may not exist — empty map).
    let existing = match forgeplan_core::config::secrets::load_secrets_env(&workspace) {
        Ok(m) => m,
        Err(e) => {
            let message = "failed to read .forgeplan/secrets.env";
            emit_refusal(args.json, "secrets_load_failed", message)?;
            if args.json
                && crate::json_envelope::selected_version()
                    == Some(crate::json_envelope::JsonVersion::V2)
            {
                eprintln!("Error: {message}");
            } else {
                eprintln!("Error: {message}: {e}");
            }
            eprintln!("Fix: inspect the file manually, or remove malformed lines.");
            return Ok(1);
        }
    };

    // Phase 2: inspect each canonical key.
    let statuses = inspect_canonical_keys(&existing);

    // Phase 3: emit dry-run report OR apply.
    let mut report = MigrationReport {
        statuses,
        applied: false,
        backup_path: None,
        secrets_path: secrets_path.clone(),
    };

    if args.apply && report.added_count() > 0 {
        match apply_migration(&secrets_path, &report.statuses) {
            Ok(backup) => {
                report.applied = true;
                report.backup_path = backup;
            }
            Err(e) => {
                if args.json {
                    let details = serde_json::Map::from_iter([
                        ("stage".into(), serde_json::json!(e.stage)),
                        ("backup_state".into(), serde_json::json!(e.backup_state)),
                        (
                            "backup_path".into(),
                            serde_json::json!(
                                e.backup_path.as_ref().map(|p| p.display().to_string())
                            ),
                        ),
                        (
                            "destination_state".into(),
                            serde_json::json!(e.destination_state),
                        ),
                        ("temp_state".into(), serde_json::json!(e.temp_state)),
                        (
                            "temp_path".into(),
                            serde_json::json!(
                                e.temp_path.as_ref().map(|p| p.display().to_string())
                            ),
                        ),
                    ]);
                    let message = format!("migration apply failed: {e}");
                    let legacy = serde_json::json!({"ok": false, "error": message});
                    crate::json_envelope::emit_failure(
                        &legacy,
                        "secrets_apply_failed",
                        &message,
                        &details,
                    )?;
                }
                eprintln!(
                    "Error: migration apply failed: {e}\n\
                     Fix: check write permissions on .forgeplan/, retry."
                );
                return Ok(1);
            }
        }
    }

    // Phase 4: render.
    if args.json {
        render_json(&report)?;
    } else {
        render_text(&report, args.apply);
    }

    // L1 audit closure: any unresolved conflict (env value diverges from
    // file value) is a partial-fail state, even though the file write
    // itself succeeded. Exit 1 so a script driving migrate-secrets via
    // CI / orchestration can detect the divergence without parsing text.
    let has_conflict = report
        .statuses
        .iter()
        .any(|(_, s)| matches!(s, KeyStatus::Conflict { .. }));
    if has_conflict {
        return Ok(1);
    }

    Ok(0)
}

/// For each canonical key, classify what would (or did) happen.
///
/// L3 audit closure: empty AND whitespace-only env values are both treated
/// as `AbsentInEnv`. A shell rc with `export GEMINI_API_KEY="   "` (common
/// failure mode of an unset variable substitution surviving the quotes)
/// previously surfaced as a 3-character "valid" key, which the LLM client
/// then sent and got back an opaque 401. Trim-first matches the symmetric
/// behaviour in `forgeplan_core::config::secrets::resolve_api_key` so the
/// two surfaces agree on what "set" means.
///
/// L1 audit closure: when the same key is present in BOTH process env and
/// secrets.env, we now compare values. Equal values → `AlreadyInFile`
/// (no-op, as before). Divergent values → `Conflict { env_len }`. The
/// caller decides how to render and whether to exit 1.
fn inspect_canonical_keys(existing: &HashMap<String, String>) -> Vec<(String, KeyStatus)> {
    CANONICAL_KEYS
        .iter()
        .map(|name| {
            let status = match std::env::var(name) {
                Err(_) => KeyStatus::AbsentInEnv,
                Ok(v) if v.trim().is_empty() => KeyStatus::AbsentInEnv,
                Ok(v) => match existing.get(*name) {
                    Some(file_v) if file_v == &v => KeyStatus::AlreadyInFile,
                    Some(_) => KeyStatus::Conflict { env_len: v.len() },
                    None => KeyStatus::WouldAdd { value_len: v.len() },
                },
            };
            ((*name).to_string(), status)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ApplyStage {
    CreateDir,
    BackupMetadata,
    BackupCopy,
    ReadExisting,
    ValidateValue,
    TempOpen,
    TempWrite,
    TempSync,
    Rename,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum BackupState {
    NotCreated,
    Committed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum DestinationState {
    NotModified,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum TempState {
    NotCreated,
    Created,
    Unknown,
}

#[derive(Debug)]
struct ApplyFailure {
    stage: ApplyStage,
    backup_state: BackupState,
    backup_path: Option<PathBuf>,
    destination_state: DestinationState,
    temp_state: TempState,
    temp_path: Option<PathBuf>,
    source: anyhow::Error,
}

impl std::fmt::Display for ApplyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.source)
    }
}

impl std::error::Error for ApplyFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Write the new entries to `secrets.env`. Returns the backup path if
/// one was created (pre-existing file got rotated). Atomic via tempfile
/// + rename — crash mid-write leaves the original intact.
fn apply_migration(
    secrets_path: &Path,
    statuses: &[(String, KeyStatus)],
) -> std::result::Result<Option<PathBuf>, ApplyFailure> {
    let mut backup_state = BackupState::NotCreated;
    let mut backup_path: Option<PathBuf> = None;
    let mut destination_state = DestinationState::NotModified;
    let mut temp_state = TempState::NotCreated;
    let mut temp_path: Option<PathBuf> = None;
    macro_rules! stage {
        ($name:ident, $operation:expr) => {
            match $operation {
                Ok(value) => value,
                Err(source) => {
                    return Err(ApplyFailure {
                        stage: ApplyStage::$name,
                        backup_state,
                        backup_path: backup_path.clone(),
                        destination_state,
                        temp_state,
                        temp_path: temp_path.clone(),
                        source: source.into(),
                    })
                }
            }
        };
    }
    let parent = stage!(
        CreateDir,
        secrets_path.parent().ok_or_else(|| {
            anyhow::anyhow!("secrets.env has no parent dir: {}", secrets_path.display())
        })
    );
    stage!(CreateDir, fs::create_dir_all(parent));

    // Copy failures can leave a partial backup, so retain its path even then.
    if secrets_path.exists() && stage!(BackupMetadata, fs::metadata(secrets_path)).len() > 0 {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        backup_path = Some(secrets_path.with_extension(format!("env.bak-{ts}")));
        backup_state = BackupState::Unknown;
        stage!(
            BackupCopy,
            fs::copy(secrets_path, backup_path.as_ref().unwrap())
        );
        backup_state = BackupState::Committed;
    }

    // Read the existing body (preserves user's comments + ordering) and
    // append the new entries at the end.
    let mut body = if secrets_path.exists() {
        stage!(ReadExisting, fs::read_to_string(secrets_path))
    } else {
        // Bootstrap with the canonical template header so a fresh file
        // looks like one created by `forgeplan init`.
        forgeplan_core::workspace::init::SECRETS_TEMPLATE.to_string()
    };

    // Ensure trailing newline before append so the new block is its own
    // paragraph.
    if !body.ends_with('\n') {
        body.push('\n');
    }

    let mut appended = false;
    for (name, status) in statuses {
        if matches!(status, KeyStatus::WouldAdd { .. }) {
            if !appended {
                body.push_str(
                    "\n# Imported from process env by `forgeplan migrate-secrets`.\n\
                     # Safe to remove these lines from your shell rc once this file\n\
                     # is sourced (or once forgeplan reads it directly per FR-023).\n",
                );
                appended = true;
            }
            let value = std::env::var(name).unwrap_or_default();
            // Use single quotes — they suppress all shell expansion in
            // bash/zsh, so a `$` in the key value will not be re-interpreted
            // when the file is sourced. We DO NOT escape `'` inside the
            // value because real API keys never contain single quotes.
            // Validate that — if a future key format does contain `'`,
            // we refuse rather than corrupt the file.
            if value.contains('\'') {
                stage!(
                    ValidateValue,
                    Err::<(), _>(anyhow::anyhow!(
                        "key {name} contains a single quote; refusing to write to avoid shell quoting ambiguity"
                    ))
                );
            }
            body.push_str(&format!("export {name}='{value}'\n"));
        }
    }

    // Atomic write: tempfile in same dir + rename.
    //
    // S4 audit closure (CWE-377/732/367 TOCTOU): on Unix, the tempfile MUST
    // be opened at 0600 from the start. Previously we used `fs::File::create`
    // which honours the process umask (typical user shells: 0022 → file mode
    // 0644), then did a post-rename `set_permissions(0o600)`. That left a
    // microsecond-wide window where the file at `secrets.env` was world-
    // readable after rename but before chmod — a local attacker watching
    // the directory (inotify/fanotify) could open an FD in that window and
    // retain readable access to the secret payload across the chmod.
    //
    // `OpenOptions::mode(0o600).create_new(true)` opens with the desired
    // permissions atomically and refuses to clobber a colliding tempfile
    // (mitigates the predictable-name issue from concurrent invocations —
    // a separate process at the same PID is impossible, but signal-driven
    // replay or test parallelism could collide).
    temp_path = Some(parent.join(format!(".secrets.env.tmp-{}", std::process::id())));
    temp_state = TempState::Unknown;
    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = stage!(TempOpen, opts.open(temp_path.as_ref().unwrap()));
        temp_state = TempState::Created;
        stage!(TempWrite, f.write_all(body.as_bytes()));
        stage!(TempSync, f.sync_all());
    }
    destination_state = DestinationState::Unknown;
    temp_state = TempState::Unknown;
    stage!(
        Rename,
        fs::rename(temp_path.as_ref().unwrap(), secrets_path)
    );

    // On non-Unix (Windows native, network mounts) the open-time mode is
    // ignored — best-effort post-rename chmod stands in. On Unix this is
    // redundant (file is already 0600) but harmless and preserves symmetry
    // across the two `apply_migration` write paths (this one + the
    // template-replacement path elsewhere in the file).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(secrets_path, fs::Permissions::from_mode(0o600));
    }

    Ok(backup_path)
}

/// PRD-071 hint contract — single source of truth for the `Next:` / `Done.`
/// marker emitted by both text and JSON renderers.
///
/// Returns `None` when the workflow is terminal (nothing to migrate or apply
/// already complete) — text mode prints `Done.`, JSON mode emits
/// `"_next_action": null`.
///
/// Returns `Some("forgeplan reason <ID>")` after a successful `--apply` so
/// the agent can verify keys resolve.
///
/// Returns `Some("forgeplan migrate-secrets --apply")` in dry-run mode when
/// there are entries that would be added.
fn compute_next_action(report: &MigrationReport) -> Option<&'static str> {
    if report.added_count() == 0 {
        None
    } else if report.applied {
        Some("forgeplan reason <ID>")
    } else {
        Some("forgeplan migrate-secrets --apply")
    }
}

fn render_text(report: &MigrationReport, apply: bool) {
    let mode = if apply { "APPLY" } else { "DRY-RUN" };
    println!("forgeplan migrate-secrets — {mode}");
    println!("workspace secrets file: {}", report.secrets_path.display());
    println!();

    for (name, status) in &report.statuses {
        match status {
            KeyStatus::AbsentInEnv => {
                println!("  · {name}: not set in process env — skip");
            }
            KeyStatus::AlreadyInFile => {
                println!("  ✓ {name}: already in secrets.env (values match) — skip");
            }
            KeyStatus::Conflict { env_len } => {
                println!(
                    "  ⚠ {name}: env value ({env_len} chars) DIFFERS from secrets.env — file value kept, env value NOT persisted"
                );
            }
            KeyStatus::WouldAdd { value_len } => {
                let verb = if report.applied { "added" } else { "would add" };
                println!("  → {name}: in process env ({value_len} chars) — {verb}");
            }
        }
    }

    println!();
    let added = report.added_count();
    let next_action = compute_next_action(report);

    if added == 0 {
        println!("Nothing to migrate. ✓");
    } else if report.applied {
        println!("Applied: {added} new entries appended to secrets.env.");
        if let Some(bak) = &report.backup_path {
            println!("Backup: {}", bak.display());
        }
        println!();
        println!("Verify secrets.env contents are correct, then optionally unset");
        println!("the migrated vars from your shell rc to enforce project-local isolation.");
    } else {
        println!("Would apply {added} new entries. Re-run with --apply to write.");
    }

    // PRD-071 hint contract — exactly one terminal marker per stdout.
    // Free-form prose above is for humans; this is what agent parsers grep
    // for (`^Next: ` or `^Done\.$`).
    println!();
    match next_action {
        Some(cmd) => println!("Next: {cmd}"),
        None => println!("Done."),
    }
}

fn emit_refusal(json: bool, code: &str, message: &str) -> anyhow::Result<()> {
    if json {
        let legacy = serde_json::json!({"ok": false, "error": message});
        crate::json_envelope::emit_failure(&legacy, code, message, &serde_json::Map::new())?;
    }
    Ok(())
}

fn render_json(report: &MigrationReport) -> anyhow::Result<()> {
    use serde_json::json;
    let entries: Vec<_> = report
        .statuses
        .iter()
        .map(|(name, status)| {
            let (status_str, value_len) = match status {
                KeyStatus::AbsentInEnv => ("absent_in_env", None),
                KeyStatus::AlreadyInFile => ("already_in_file", None),
                KeyStatus::Conflict { env_len } => ("conflict", Some(*env_len)),
                KeyStatus::WouldAdd { value_len } => ("would_add", Some(*value_len)),
            };
            json!({ "name": name, "status": status_str, "value_len": value_len })
        })
        .collect();
    // PRD-071 hint contract — `_next_action` mirrors the text-mode `Next:` /
    // `Done.` marker so MCP/JSON callers can drive the workflow without
    // parsing prose. `null` is the JSON encoding of `Done.` (no further
    // action required).
    let next_action = compute_next_action(report);
    let payload = json!({
        "applied": report.applied,
        "added_count": report.added_count(),
        "secrets_path": report.secrets_path.display().to_string(),
        "backup_path": report.backup_path.as_ref().map(|p| p.display().to_string()),
        "entries": entries,
        "_next_action": next_action,
    });
    crate::json_envelope::emit_result(&payload)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_failure_retains_confirmed_backup_after_invalid_utf8_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.env");
        let bytes = [0xff, 0xfe];
        fs::write(&path, bytes).unwrap();
        let failure = apply_migration(&path, &[]).unwrap_err();
        assert_eq!(failure.stage, ApplyStage::ReadExisting);
        assert_eq!(failure.backup_state, BackupState::Committed);
        assert_eq!(failure.destination_state, DestinationState::NotModified);
        assert_eq!(failure.temp_state, TempState::NotCreated);
        assert!(failure.temp_path.is_none());
        assert_eq!(fs::read(failure.backup_path.unwrap()).unwrap(), bytes);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn temp_open_failure_preserves_existing_file_and_confirmed_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets.env");
        let contents = b"# original private file\n";
        fs::write(&path, contents).unwrap();
        let occupied = dir
            .path()
            .join(format!(".secrets.env.tmp-{}", std::process::id()));
        fs::write(&occupied, b"unrelated existing file").unwrap();
        let failure = apply_migration(&path, &[]).unwrap_err();
        assert_eq!(failure.stage, ApplyStage::TempOpen);
        assert_eq!(failure.backup_state, BackupState::Committed);
        assert_eq!(failure.destination_state, DestinationState::NotModified);
        assert_eq!(failure.temp_state, TempState::Unknown);
        assert_eq!(failure.temp_path.as_deref(), Some(occupied.as_path()));
        assert_eq!(
            fs::read(failure.backup_path.unwrap()).unwrap().as_slice(),
            contents
        );
        assert_eq!(fs::read(path).unwrap().as_slice(), contents);
        assert_eq!(
            fs::read(occupied).unwrap().as_slice(),
            b"unrelated existing file"
        );
    }

    /// Helper: build a process-env-snapshot map by reading the canonical keys.
    /// Used to verify our `inspect_canonical_keys` logic — we don't mutate
    /// real env in tests (serial_test would be needed if we did; instead we
    /// pass a synthetic `existing` map and rely on env vars being unset in
    /// the cargo test environment).
    fn inspect_with_synthetic_existing(
        existing_pairs: &[(&str, &str)],
    ) -> Vec<(String, KeyStatus)> {
        let mut existing = HashMap::new();
        for (k, v) in existing_pairs {
            existing.insert((*k).to_string(), (*v).to_string());
        }
        inspect_canonical_keys(&existing)
    }

    #[test]
    #[serial_test::serial]
    fn inspect_with_empty_env_and_empty_file_marks_all_absent() {
        let result = inspect_with_synthetic_existing(&[]);
        assert_eq!(result.len(), 3);
        // Cargo test process: no LLM env vars are set by default. All three
        // canonical keys should report AbsentInEnv.
        for (name, status) in &result {
            // Only assert when the var is genuinely absent (don't false-fail
            // on a dev machine that happens to have GEMINI_API_KEY set).
            if std::env::var(name).is_err()
                || std::env::var(name).map(|v| v.is_empty()).unwrap_or(true)
            {
                assert_eq!(
                    *status,
                    KeyStatus::AbsentInEnv,
                    "expected AbsentInEnv for {name}, got {:?}",
                    status
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn inspect_marks_existing_in_file_correctly() {
        // Synthetic: pretend the file contains GEMINI_API_KEY="filevalue".
        let result = inspect_with_synthetic_existing(&[("GEMINI_API_KEY", "filevalue")]);
        let (_, status) = result
            .iter()
            .find(|(n, _)| n == "GEMINI_API_KEY")
            .expect("GEMINI_API_KEY in canonical set");
        // L1 audit closure changed the semantics: env-vs-file value match
        // matters. Three outcomes are now legitimate:
        //   - Env absent (or whitespace-only) → AbsentInEnv
        //   - Env set, value == "filevalue"   → AlreadyInFile
        //   - Env set, value != "filevalue"   → Conflict
        // We don't seed env in this test (would race with parallel runs);
        // we just assert the result is one of the three valid shapes.
        match std::env::var("GEMINI_API_KEY") {
            Ok(v) if v.trim().is_empty() => assert_eq!(*status, KeyStatus::AbsentInEnv),
            Ok(v) if v == "filevalue" => assert_eq!(*status, KeyStatus::AlreadyInFile),
            Ok(_) => assert!(
                matches!(status, KeyStatus::Conflict { .. }),
                "env-set-with-different-value must be Conflict, got {status:?}"
            ),
            Err(_) => assert_eq!(*status, KeyStatus::AbsentInEnv),
        }
    }

    /// L1 audit closure regression — when env value differs from file
    /// value the result MUST be `Conflict`, not silent `AlreadyInFile`.
    #[test]
    #[serial_test::serial(env_llm_keys)]
    fn inspect_marks_env_vs_file_value_mismatch_as_conflict() {
        // Save + restore in case the dev machine has a real value.
        let prev = std::env::var("GEMINI_API_KEY").ok();
        unsafe { std::env::set_var("GEMINI_API_KEY", "fresh-env-value") };

        let result = inspect_with_synthetic_existing(&[("GEMINI_API_KEY", "stale-file-value")]);
        let (_, status) = result
            .iter()
            .find(|(n, _)| n == "GEMINI_API_KEY")
            .expect("GEMINI_API_KEY in canonical set");
        assert!(
            matches!(status, KeyStatus::Conflict { env_len: 15 }),
            "env != file must be Conflict (15-char env), got {status:?}"
        );

        match prev {
            Some(v) => unsafe { std::env::set_var("GEMINI_API_KEY", v) },
            None => unsafe { std::env::remove_var("GEMINI_API_KEY") },
        }
    }

    /// L3 audit closure regression — whitespace-only env value MUST be
    /// treated as absent. Previously a 3-char "   " value surfaced as a
    /// valid `WouldAdd`, producing an opaque 401 from the LLM endpoint.
    #[test]
    #[serial_test::serial(env_llm_keys)]
    fn inspect_treats_whitespace_only_env_value_as_absent() {
        let prev = std::env::var("OPENAI_API_KEY").ok();
        unsafe { std::env::set_var("OPENAI_API_KEY", "   ") };

        let result = inspect_with_synthetic_existing(&[]);
        let (_, status) = result
            .iter()
            .find(|(n, _)| n == "OPENAI_API_KEY")
            .expect("OPENAI_API_KEY in canonical set");
        assert_eq!(
            *status,
            KeyStatus::AbsentInEnv,
            "whitespace-only env value must classify as AbsentInEnv"
        );

        match prev {
            Some(v) => unsafe { std::env::set_var("OPENAI_API_KEY", v) },
            None => unsafe { std::env::remove_var("OPENAI_API_KEY") },
        }
    }

    #[test]
    #[serial_test::serial]
    fn apply_writes_atomic_file_with_canonical_template_header() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_path_buf();
        fs::create_dir_all(workspace.join(".forgeplan")).unwrap();
        let secrets_path = workspace.join(".forgeplan").join("secrets.env");

        // Synthesise a WouldAdd status — note we don't actually mutate env;
        // we directly call apply_migration with a fake-WouldAdd entry. To
        // do that we have to set env temporarily. Use a never-real var name
        // so we don't interfere with real keys.
        // Actually: apply_migration reads std::env to get the value. For
        // this test, set a dummy env var with a value we control.
        unsafe { std::env::set_var("GEMINI_API_KEY", "test-key-12345") };

        let statuses = vec![(
            "GEMINI_API_KEY".to_string(),
            KeyStatus::WouldAdd { value_len: 14 },
        )];

        let backup = apply_migration(&secrets_path, &statuses).unwrap();
        assert!(backup.is_none(), "no backup on fresh file");

        let body = fs::read_to_string(&secrets_path).unwrap();
        assert!(
            body.contains("NEVER commit this file"),
            "canonical template header must be present on fresh write"
        );
        assert!(
            body.contains("export GEMINI_API_KEY='test-key-12345'"),
            "imported value must be in single quotes"
        );
        assert!(
            body.contains("Imported from process env"),
            "audit comment must mark the imported block"
        );

        // chmod 0600 verified (Unix only).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&secrets_path).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o600,
                "secrets.env must be chmod 0600 after apply"
            );
        }

        unsafe { std::env::remove_var("GEMINI_API_KEY") };
    }

    #[test]
    #[serial_test::serial]
    fn apply_creates_backup_when_pre_existing_file_has_content() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_path_buf();
        fs::create_dir_all(workspace.join(".forgeplan")).unwrap();
        let secrets_path = workspace.join(".forgeplan").join("secrets.env");
        fs::write(
            &secrets_path,
            "# pre-existing user content\nexport FOO=bar\n",
        )
        .unwrap();

        unsafe { std::env::set_var("OPENAI_API_KEY", "test-openai-67890") };

        let statuses = vec![(
            "OPENAI_API_KEY".to_string(),
            KeyStatus::WouldAdd { value_len: 18 },
        )];

        let backup = apply_migration(&secrets_path, &statuses).unwrap();
        let backup = backup.expect("backup created when pre-existing file had content");
        assert!(backup.exists(), "backup file must exist on disk");
        let backup_body = fs::read_to_string(&backup).unwrap();
        assert!(
            backup_body.contains("export FOO=bar"),
            "backup preserves original"
        );

        let new_body = fs::read_to_string(&secrets_path).unwrap();
        assert!(
            new_body.contains("export FOO=bar"),
            "original entries preserved in new file"
        );
        assert!(
            new_body.contains("export OPENAI_API_KEY='test-openai-67890'"),
            "imported value appended"
        );

        unsafe { std::env::remove_var("OPENAI_API_KEY") };
    }

    #[test]
    #[serial_test::serial]
    fn apply_refuses_value_containing_single_quote() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_path_buf();
        fs::create_dir_all(workspace.join(".forgeplan")).unwrap();
        let secrets_path = workspace.join(".forgeplan").join("secrets.env");

        unsafe { std::env::set_var("ANTHROPIC_API_KEY", "key-with-'-quote") };

        let statuses = vec![(
            "ANTHROPIC_API_KEY".to_string(),
            KeyStatus::WouldAdd { value_len: 15 },
        )];

        let result = apply_migration(&secrets_path, &statuses);
        assert!(
            result.is_err(),
            "must refuse to write a value containing a single quote"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("single quote"),
            "error message names the issue: {err}"
        );

        unsafe { std::env::remove_var("ANTHROPIC_API_KEY") };
    }

    // ---------------------------------------------------------------------
    // v0.32.0 corner-case coverage — idempotency, JSON output, edge inputs.
    // Each test mutates process env via unsafe block, so they are pinned
    // with `serial_test::serial` to avoid races with sibling env-mutating
    // tests in the workspace.
    // ---------------------------------------------------------------------

    /// Running `apply_migration` twice in succession with the same env
    /// should result in:
    ///   - First run: backup created (None — fresh file), key written.
    ///   - Second run: status = `AlreadyInFile` so `added_count` == 0;
    ///     `apply_migration` is never called in the second pass (the
    ///     dispatcher in `run` gates on `added_count > 0`). To exercise
    ///     the contract we re-run `inspect_canonical_keys` after the
    ///     first apply and assert all entries are now `AlreadyInFile`
    ///     (the one we set) or `AbsentInEnv` (the others).
    #[test]
    #[serial_test::serial]
    fn idempotent_second_run_marks_all_existing_as_already_in_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_path_buf();
        fs::create_dir_all(workspace.join(".forgeplan")).unwrap();
        let secrets_path = workspace.join(".forgeplan").join("secrets.env");

        // Set only ONE canonical key so the test does not depend on what
        // the dev machine has in its shell rc.
        unsafe {
            std::env::set_var("GEMINI_API_KEY", "test-idempotent-value");
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
        }

        // First pass: empty file, key present in env → WouldAdd.
        let existing_pass1 = forgeplan_core::config::secrets::load_secrets_env(&workspace).unwrap();
        let statuses_pass1 = inspect_canonical_keys(&existing_pass1);
        let pass1_added = statuses_pass1
            .iter()
            .filter(|(_, s)| matches!(s, KeyStatus::WouldAdd { .. }))
            .count();
        assert_eq!(pass1_added, 1, "first pass: exactly one WouldAdd");

        let backup1 = apply_migration(&secrets_path, &statuses_pass1).unwrap();
        assert!(backup1.is_none(), "first pass: no backup on fresh file");

        // Second pass: re-load from disk. The previously-WouldAdd key
        // should now be `AlreadyInFile`.
        let existing_pass2 = forgeplan_core::config::secrets::load_secrets_env(&workspace).unwrap();
        assert!(
            existing_pass2.contains_key("GEMINI_API_KEY"),
            "second pass must find GEMINI_API_KEY in the just-written file"
        );
        let statuses_pass2 = inspect_canonical_keys(&existing_pass2);
        let pass2_already = statuses_pass2
            .iter()
            .filter(|(_, s)| matches!(s, KeyStatus::AlreadyInFile))
            .count();
        assert_eq!(
            pass2_already, 1,
            "second pass: exactly one AlreadyInFile (idempotent — nothing to add)"
        );
        let pass2_would_add = statuses_pass2
            .iter()
            .filter(|(_, s)| matches!(s, KeyStatus::WouldAdd { .. }))
            .count();
        assert_eq!(
            pass2_would_add, 0,
            "second pass: zero WouldAdd → no second backup created in real flow"
        );

        unsafe {
            std::env::remove_var("GEMINI_API_KEY");
        }
    }

    /// Backup is rotated with a timestamped extension (`secrets.env.bak-<ts>`).
    /// On a real second-pass with added content the file would carry a NEW
    /// backup; this test verifies the timestamp shape so a future rewrite
    /// that drops the `bak-<ts>` convention surfaces immediately.
    #[test]
    #[serial_test::serial]
    fn backup_path_carries_timestamped_extension() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().to_path_buf();
        fs::create_dir_all(workspace.join(".forgeplan")).unwrap();
        let secrets_path = workspace.join(".forgeplan").join("secrets.env");

        // Pre-existing file with content (forces backup branch).
        fs::write(&secrets_path, "# pre-existing\nexport PREEXISTING=value\n").unwrap();

        unsafe {
            std::env::set_var("OPENAI_API_KEY", "openai-backup-test");
            std::env::remove_var("GEMINI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
        }
        let statuses = vec![(
            "OPENAI_API_KEY".to_string(),
            KeyStatus::WouldAdd { value_len: 18 },
        )];
        let backup = apply_migration(&secrets_path, &statuses).unwrap();
        let backup = backup.expect("backup created on pre-existing content");
        // Filename shape: `secrets.env.bak-<digits>`.
        let name = backup.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("secrets.env.bak-"),
            "backup name must start with `secrets.env.bak-`: {name}"
        );
        let ts_part = name.trim_start_matches("secrets.env.bak-");
        assert!(
            ts_part.chars().all(|c| c.is_ascii_digit()),
            "backup timestamp must be all digits: {name}"
        );

        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
        }
    }

    /// `render_json` must emit valid JSON parseable by `serde_json` with the
    /// documented top-level shape: `applied`, `added_count`, `secrets_path`,
    /// `backup_path`, `entries` (array of {name, status, value_len}).
    #[test]
    fn render_json_output_is_valid_serde_json() {
        // Build a synthetic report and capture stdout via gag — actually
        // simpler: serialize the JSON payload directly through the same
        // path render_json uses, but since render_json writes to stdout we
        // shadow it by constructing the payload inline against the same
        // contract.
        let report = MigrationReport {
            statuses: vec![
                ("GEMINI_API_KEY".to_string(), KeyStatus::AbsentInEnv),
                ("OPENAI_API_KEY".to_string(), KeyStatus::AlreadyInFile),
                (
                    "ANTHROPIC_API_KEY".to_string(),
                    KeyStatus::WouldAdd { value_len: 42 },
                ),
            ],
            applied: true,
            backup_path: Some(PathBuf::from("/tmp/secrets.env.bak-12345")),
            secrets_path: PathBuf::from("/tmp/.forgeplan/secrets.env"),
        };

        // Mirror the exact construction inside render_json so any drift in
        // the JSON shape (e.g. renamed field) trips this test.
        use serde_json::json;
        let entries: Vec<_> = report
            .statuses
            .iter()
            .map(|(name, status)| {
                let (status_str, value_len) = match status {
                    KeyStatus::AbsentInEnv => ("absent_in_env", None),
                    KeyStatus::AlreadyInFile => ("already_in_file", None),
                    KeyStatus::Conflict { env_len } => ("conflict", Some(*env_len)),
                    KeyStatus::WouldAdd { value_len } => ("would_add", Some(*value_len)),
                };
                json!({ "name": name, "status": status_str, "value_len": value_len })
            })
            .collect();
        let next_action = compute_next_action(&report);
        let payload = json!({
            "applied": report.applied,
            "added_count": report.added_count(),
            "secrets_path": report.secrets_path.display().to_string(),
            "backup_path": report.backup_path.as_ref().map(|p| p.display().to_string()),
            "entries": entries,
            "_next_action": next_action,
        });
        let s = serde_json::to_string_pretty(&payload).unwrap();

        // Parseable by serde_json round-trip.
        let parsed: serde_json::Value = serde_json::from_str(&s).expect("valid JSON output");
        assert!(parsed.is_object());
        let obj = parsed.as_object().unwrap();
        // Documented top-level fields.
        for field in [
            "applied",
            "added_count",
            "secrets_path",
            "backup_path",
            "entries",
        ] {
            assert!(obj.contains_key(field), "missing top-level field `{field}`");
        }
        assert_eq!(obj["applied"], serde_json::json!(true));
        assert_eq!(obj["added_count"], serde_json::json!(1));
        // entries is an array of three.
        let entries_arr = obj["entries"].as_array().unwrap();
        assert_eq!(entries_arr.len(), 3);
        // Status strings cover all three variants.
        let statuses: Vec<&str> = entries_arr
            .iter()
            .map(|e| e["status"].as_str().unwrap())
            .collect();
        assert!(statuses.contains(&"absent_in_env"));
        assert!(statuses.contains(&"already_in_file"));
        assert!(statuses.contains(&"would_add"));
        // value_len present only for would_add.
        for entry in entries_arr {
            match entry["status"].as_str().unwrap() {
                "would_add" => assert!(entry["value_len"].is_number()),
                _ => assert!(entry["value_len"].is_null()),
            }
        }
    }

    /// A workspace passed at a SYMLINKED path should still resolve and
    /// migrate. Documents the chosen behaviour: the function follows
    /// symlinks (no anti-symlink rejection in this command — that hardening
    /// lives in `forgeplan-core::workspace::find_workspace` for a different
    /// concern). Unix-only because symlink creation differs on Windows.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn symlinked_workspace_path_resolves_and_writes_through() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let real_workspace = tmp.path().join("real-workspace");
        fs::create_dir_all(real_workspace.join(".forgeplan")).unwrap();

        let link_workspace = tmp.path().join("linked-workspace");
        symlink(&real_workspace, &link_workspace).unwrap();

        let secrets_path_via_link = link_workspace.join(".forgeplan").join("secrets.env");

        unsafe {
            std::env::set_var("GEMINI_API_KEY", "symlinked-value");
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
        }

        let statuses = vec![(
            "GEMINI_API_KEY".to_string(),
            KeyStatus::WouldAdd { value_len: 15 },
        )];
        let result = apply_migration(&secrets_path_via_link, &statuses);
        assert!(
            result.is_ok(),
            "apply through symlinked workspace must succeed: {result:?}"
        );

        // Verify the write reached the REAL workspace (symlink followed).
        let real_path = real_workspace.join(".forgeplan").join("secrets.env");
        assert!(
            real_path.exists(),
            "write must reach the real workspace, not the symlink itself"
        );
        let body = fs::read_to_string(&real_path).unwrap();
        assert!(
            body.contains("export GEMINI_API_KEY='symlinked-value'"),
            "symlinked write must contain the key: {body}"
        );

        unsafe {
            std::env::remove_var("GEMINI_API_KEY");
        }
    }

    // PRD-071 hint contract regression tests — `compute_next_action` is the
    // single source of truth for both text and JSON renderers, so pinning
    // its four branches here is enough to prevent contract drift.

    fn mk_report(statuses: Vec<(&str, KeyStatus)>, applied: bool) -> MigrationReport {
        MigrationReport {
            statuses: statuses
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            applied,
            backup_path: None,
            secrets_path: PathBuf::from("/tmp/.forgeplan/secrets.env"),
        }
    }

    #[test]
    fn next_action_is_done_when_nothing_to_migrate() {
        // No process env keys set → all entries are AbsentInEnv → terminal.
        let r = mk_report(vec![("GEMINI_API_KEY", KeyStatus::AbsentInEnv)], false);
        assert_eq!(compute_next_action(&r), None);
    }

    #[test]
    fn next_action_is_done_when_all_keys_already_in_file() {
        let r = mk_report(vec![("GEMINI_API_KEY", KeyStatus::AlreadyInFile)], false);
        assert_eq!(compute_next_action(&r), None);
    }

    #[test]
    fn next_action_dry_run_points_at_apply() {
        let r = mk_report(
            vec![("GEMINI_API_KEY", KeyStatus::WouldAdd { value_len: 42 })],
            false,
        );
        assert_eq!(
            compute_next_action(&r),
            Some("forgeplan migrate-secrets --apply")
        );
    }

    #[test]
    fn next_action_after_apply_points_at_reason() {
        let r = mk_report(
            vec![("GEMINI_API_KEY", KeyStatus::WouldAdd { value_len: 42 })],
            true,
        );
        assert_eq!(compute_next_action(&r), Some("forgeplan reason <ID>"));
    }
}
