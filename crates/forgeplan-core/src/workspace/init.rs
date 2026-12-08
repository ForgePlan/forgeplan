use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::ForgeplanError;
use crate::workspace::git::{git_common_dir, git_dir};

pub const FORGEPLAN_DIR: &str = ".forgeplan";

/// Commented configuration sections appended to config.yaml on init.
/// All optional — uncomment what you need.
const CONFIG_TEMPLATES: &str = r#"
# ─── LLM provider (uncomment one configuration) ──────────────────────
# HTTP provider:
# llm:
#   provider: gemini           # openai | claude | gemini | ollama | custom
#   model: gemini-3-flash-preview
#   api_key_env: GEMINI_API_KEY  # env var containing API key
#   # base_url: https://...    # override for custom endpoints
#   max_tokens: 4096
#   temperature: 0.7
#   # reason_temperature: 0.3
#   timeout_seconds: 120        # ordinary LLM calls
#   reason_timeout_seconds: 600 # `reason` overrides the ordinary timeout
#
# Local subscription CLI (personal development only; no ForgePlan API key):
# llm:
#   provider: codex-cli        # claude-code | codex-cli | devin-cli | gemini-cli | cursor-agent
#   model: ""                  # empty = stock CLI default
#   timeout_seconds: 120
#   reason_timeout_seconds: 600

# ─── Embedding model (uncomment to configure) ────────────────────────
# embedding:
#   model: bge-m3             # bge-m3 | bge-small-en | multilingual-e5-small
#   chunk_size: 2000          # max chars of body included in embedding

# ─── Storage backend (uncomment to configure) ────────────────────────
# storage:
#   driver: lancedb           # lancedb (default) | sqlite | memory
#   # path: /custom/path      # override DB location

# ─── Memory bank (uncomment to configure) ────────────────────────────
# memory:
#   driver: file              # file (default) | none

# ─── Estimate engine (uncomment to customize) ────────────────────────
# estimate:
#   grade_profile:
#     backend: middle          # your grade in backend development
#     frontend: junior         # your grade in frontend
#     devops: senior           # your grade in devops/infra
#     ai_ml: principal         # your grade in AI/ML
#     default: senior          # fallback for unspecified domains
#   grade_multipliers:
#     junior: 2.0              # relative to senior (baseline 1.0)
#     middle: 1.5
#     senior: 1.0
#     principal: 0.7
#     ai: 0.4                  # conservative AI base multiplier
#   ai_task_multipliers:
#     pure_coding: 0.10        # AI does coding tasks ~10x faster
#     coding_infra: 0.25       # mixed coding + infrastructure
#     design_coding: 0.30      # design + implementation
#     pure_infra: 0.50         # infrastructure only
#     coordination: 1.00       # meetings, reviews — AI can't help
#   review_overhead: 0.30      # 30% added to AI time for human review
#   safety_margin: 0.50        # warn if sprint > 50% loaded

# ─── Integrity / health thresholds + MCP DoS limits ─────────────────
# integrity:
#   duplicate_threshold: 0.7       # Jaccard similarity threshold for duplicate detection
#   duplicate_pairs_limit: 10      # max duplicate pairs to show in health output
#   stub_marker_threshold: 3       # min markers to flag body as stub
#   mcp_max_title_len: 256         # max title bytes accepted via MCP (DoS protection)
#   mcp_max_body_len: 1048576      # max body bytes accepted via MCP (1 MB)

# ─── FPF Engine (uncomment to customize trust calculus) ──────────────
# fpf:
#   thresholds:
#     explore_reff: 0.01       # R_eff below this → EXPLORE action
#     investigate_reff: 0.5    # R_eff below this → INVESTIGATE action
#     exploit_reff: 0.7        # R_eff at/above this → EXPLOIT action
#     exploit_fgr: 0.6         # F-G-R overall needed for EXPLOIT
#     explore_fgr: 0.4         # F-G-R overall below this → EXPLORE priority 1
#   weights:
#     reff: 0.5                # R_eff weight in reliability score
#     links: 0.3               # link count weight in reliability score
#     freshness: 0.2           # freshness bonus in reliability score
#   cl_penalties:
#     cl0: 0.9                 # opposed context penalty
#     cl1: 0.4                 # different context penalty
#     cl2: 0.1                 # similar context penalty
#     cl3: 0.0                 # same context penalty (no penalty)
#   decay:
#     expired_score: 0.1       # score for expired evidence (stale, not absent)
#   adi:
#     max_hypotheses: 5        # max hypotheses in ADI reasoning
#     kb_sections_limit: 5     # max FPF KB sections injected into prompt
#     temperature_cap: 0.3     # max temperature for ADI reasoning
#     auto_save: true          # auto-save ADI results
#   # Custom explore-exploit rules (override defaults):
#   # rules:
#   #   - name: "blind-spot"
#   #     when:
#   #       status: "draft"
#   #       r_eff: "< 0.01"
#   #     action: EXPLORE
#   #     priority: 1
#   #     message: "Draft with no evidence"
#   #   - name: "prd-needs-rfc"
#   #     when:
#   #       kind: "prd"
#   #       status: "active"
#   #       links_missing: ["rfc"]     # graph-aware: checks linked artifact kinds
#   #     action: EXPLORE
#   #     priority: 2
#   #     message: "Active PRD without linked RFC"
#   #   - name: "expiring-evidence"
#   #     when:
#   #       kind: "evidence"
#   #       days_until_expiry: "< 14"  # time-aware: days until valid_until
#   #     action: INVESTIGATE
#   #     priority: 3
"#;

/// All artifact subdirectories created inside `.forgeplan/`.
///
/// Also the set the capture scanner enumerates, so it must cover every
/// directory [`crate::artifact::types::ArtifactKind::dir_name`] can name. A
/// kind whose directory is missing here is invisible to reconcile: the file
/// is written, `forgeplan_new` reports success, and the artifact never appears
/// in `get` / `list` / `score` — which is exactly what happened to the six
/// brownfield extraction kinds (`Issue #287` Phase A).
pub const ARTIFACT_DIRS: &[&str] = &[
    "prds",
    "epics",
    "specs",
    "rfcs",
    "adrs",
    "problems",
    "solutions",
    "evidence",
    "notes",
    "refresh",
    "memory",
    "discovery",
    "use_cases",
    "glossary",
    "invariants",
    "scenarios",
    "hypotheses",
    "domain_models",
];

/// PRD-077 FR-002 / CR-C4: commented template appended to
/// `.forgeplan/secrets.env` on init. Documents the **convention** (this
/// file is local-only, never committed) and lists the env vars that
/// `config.yaml::llm.api_key_env` references by default.
///
/// F5+L6 audit closure (was: "Forgeplan code MUST NOT read this file —
/// it is purely a convenience surface"): as of PRD-077 FR-023 Part A
/// (v0.32.0), forgeplan DOES read this file via
/// [`crate::config::secrets::resolve_api_key`] when the corresponding
/// canonical env var is unset in the process environment. Precedence:
/// process env (non-empty, non-whitespace) → `secrets.env` value → None.
/// The "MUST NOT" claim in the original docstring was correct when
/// W1 wrote it during sprint Wave 1, but stale by the time W8 merged
/// the loader. A contributor reading this comment to understand the
/// invariant would have concluded — incorrectly — that they could
/// refactor away the reader.
///
/// File extension is `.env` (dotenv/direnv convention) — not `.yaml`. The
/// body is shell syntax (`export KEY="VALUE"`); a `.yaml` extension would
/// be picked up by YAML linters and `serde_yaml::from_str`, both of which
/// reject `export` lines (CR-C4 audit closure). The placeholder uses
/// `<your-key-here>` rather than a literal `sk-...` prefix so secret
/// scanners (TruffleHog / gitleaks) do not raise false positives on the
/// template itself.
/// Canonical body of `.forgeplan/secrets.env` written on `forgeplan init`
/// and on `forgeplan init --force` (via `refresh_existing_workspace`).
///
/// Exposed as `pub` so the CLI's refresh path uses the same template
/// instead of an inline duplicate (round-2 audit SEC-M-R2-4 closure).
/// A drift between fresh-init and migration-refresh users would be a
/// silent UX failure on a security-sensitive file.
pub const SECRETS_TEMPLATE: &str = "\
# secrets.env — local-only API keys. NEVER commit this file.
# forgeplan reads keys from env vars whose NAMES are declared in config.yaml::llm.api_key_env.
# This file is a convenience: a place to keep your real keys during local dev.
# Copy any line below and uncomment it (and `source .forgeplan/secrets.env` or use direnv).
#
# export GEMINI_API_KEY=\"<your-key-here>\"
# export OPENAI_API_KEY=\"<your-key-here>\"
# export ANTHROPIC_API_KEY=\"<your-key-here>\"
";

/// Resolve existing ancestors, preserving the identity of paths not yet created.
pub(crate) fn normalized_path(path: &Path) -> anyhow::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut missing = Vec::new();
    let mut ancestor = absolute.as_path();
    while !ancestor.exists() {
        let name = ancestor
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("cannot resolve {}", path.display()))?;
        missing.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .ok_or_else(|| anyhow::anyhow!("cannot resolve {}", path.display()))?;
    }
    let mut result = fs::canonicalize(ancestor)?;
    for part in missing.iter().rev() {
        result.push(part);
    }
    Ok(result)
}

pub(crate) fn ensure_project_workspace_dir_in(
    workspace: &Path,
    global: &Path,
) -> anyhow::Result<()> {
    if normalized_path(workspace)?.starts_with(normalized_path(global)?) {
        anyhow::bail!(
            "global ForgePlan directory is not a project workspace: {}",
            workspace.display()
        );
    }
    Ok(())
}

/// Reject the user's global ForgePlan directory as a project workspace.
pub fn ensure_project_workspace_dir(workspace: &Path) -> anyhow::Result<()> {
    let registry = crate::constellation::registry::default_registry_path()?;
    let global = registry
        .parent()
        .ok_or_else(|| anyhow::anyhow!("registry has no parent directory"))?;
    ensure_project_workspace_dir_in(workspace, global)
}

fn init_workspace_in(root: &Path, project_name: &str, global: &Path) -> anyhow::Result<PathBuf> {
    let fp_dir = root.join(FORGEPLAN_DIR);
    ensure_project_workspace_dir_in(&fp_dir, global)?;
    initialize_workspace(root, project_name)
}

/// Initialize a `.forgeplan/` workspace in the given directory.
/// Returns the path to `.forgeplan/`.
pub fn init_workspace(root: &Path, project_name: &str) -> anyhow::Result<PathBuf> {
    let registry = crate::constellation::registry::default_registry_path()?;
    let global = registry
        .parent()
        .ok_or_else(|| anyhow::anyhow!("registry has no parent directory"))?;
    init_workspace_in(root, project_name, global)
}

fn initialize_workspace(root: &Path, project_name: &str) -> anyhow::Result<PathBuf> {
    let fp_dir = root.join(FORGEPLAN_DIR);
    if fp_dir.exists() {
        return Err(ForgeplanError::WorkspaceExists(fp_dir.display().to_string()).into());
    }
    fs::create_dir_all(&fp_dir)?;
    for dir in ARTIFACT_DIRS {
        fs::create_dir_all(fp_dir.join(dir))?;
    }
    // PRD-077 FR-001: write a `.gitkeep` placeholder into every artifact
    // subdir so git tracks the directory even before the user creates
    // any artifacts. Without this, empty subdirs vanish on `git add` and
    // teammates fresh-cloning the repo see no skeleton — they then run
    // `forgeplan init` themselves, generating local-only directories
    // that desync from the committed state. The file is empty (zero
    // bytes); git treats it as a normal tracked file. Idempotent: if a
    // `.gitkeep` already exists in a subdir (re-init scenarios after
    // partial rollback, or manual placement), we leave it untouched so
    // we never clobber a user-customized placeholder.
    for dir in ARTIFACT_DIRS {
        let keep = fp_dir.join(dir).join(".gitkeep");
        if !keep.exists() {
            fs::write(&keep, b"")?;
        }
    }
    // Write config.yaml with commented estimate section
    let config = Config {
        project_name: project_name.into(),
        ..Config::default()
    };
    let mut yaml = serde_yaml::to_string(&config)?;
    // Append commented config templates for all optional sections
    yaml.push_str(CONFIG_TEMPLATES);
    fs::write(fp_dir.join("config.yaml"), yaml)?;
    // PRD-077 FR-002 / CR-C4: create a template `secrets.env` next to
    // config.yaml. This file is **template-only** (forgeplan does NOT
    // read it) and is gitignored by the canonical managed block (PRD-077
    // FR-003) so accidental commits are caught at health-check time
    // (FR-006). Idempotent: skip if a user-edited file already exists.
    let secrets_path = fp_dir.join("secrets.env");
    if !secrets_path.exists() {
        fs::write(&secrets_path, SECRETS_TEMPLATE)?;
    }
    Ok(fp_dir)
}

/// Find `.forgeplan/` by walking up from the given directory.
pub fn find_workspace(start: &Path) -> Option<PathBuf> {
    let registry = crate::constellation::registry::default_registry_path().ok()?;
    find_workspace_in(start, registry.parent()?)
}

fn find_workspace_in(start: &Path, global: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    loop {
        if ensure_project_workspace_dir_in(&current, global).is_err() {
            return None;
        }
        let candidate = current.join(FORGEPLAN_DIR);
        if candidate.is_dir() {
            return if ensure_project_workspace_dir_in(&candidate, global).is_ok() {
                Some(candidate)
            } else {
                None
            };
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Detect whether the process is running inside a git linked worktree
/// (as opposed to the main worktree or a bare/non-git directory).
///
/// # Algorithm (ADR-015 §2.5)
///
/// 1. Run `git rev-parse --git-common-dir` from `cwd` — returns the path to
///    the *shared* `.git` directory (identical for all worktrees of the repo).
/// 2. Run `git rev-parse --show-toplevel` from `cwd` — returns the top-level
///    directory of the *current* worktree.
/// 3. Compare `canonical(common_dir.parent())` with `canonical(show_toplevel)`.
///    - Equal → same root → main/single worktree → `false`.
///    - Different → linked worktree → `true`.
///
/// # Graceful fallback
///
/// Returns `false` (single-worktree assumption) whenever:
/// - `git` is not on the PATH
/// - `cwd` is not inside a git repository
/// - either `canonicalize` call fails (e.g. path does not exist)
///
/// This preserves backward-compatible behaviour for plain repos, CI
/// sandboxes, and environments without `git` (ADR-015 invariant).
///
/// # Note
///
/// The function is synchronous and uses `std::process::Command` — the two
/// subprocess invocations complete in microseconds. It must NOT be made
/// `async` (contract per ADR-015 §2.5 / W2 binding brief).
pub fn detect_multi_worktree(cwd: &Path) -> bool {
    // ADR-016 audit ARCH-3 fix: decide "linked worktree" by git's OWN
    // definition — `git rev-parse --git-dir` differs from `--git-common-dir`
    // IFF the cwd is inside a linked worktree. The previous
    // `common-dir-parent != show-toplevel` heuristic FALSE-POSITIVED inside a
    // git submodule (whose common-dir is `<parent>/.git/modules/<name>`, whose
    // parent `.git/modules` is never the submodule's show-toplevel), wrongly
    // erroring a subagent working inside a submodule. The git-dir/common-dir
    // comparison is correct for plain repos, linked worktrees, submodules
    // (both equal -> single) and bare repos.
    let git_dir = match git_dir(cwd) {
        Some(p) => p,
        None => {
            // git_dir returns None for two reasons, treated identically
            // (graceful single-worktree fallback): (a) git not on PATH, or
            // (b) cwd is not inside a git repository. Debug-level — a plain
            // non-git workspace is the common case and must not be noisy.
            tracing::debug!(
                cwd = %cwd.display(),
                "detect_multi_worktree: git --git-dir unavailable or not a git repo \
                 — assuming single-worktree (ADR-015 graceful fallback)"
            );
            return false;
        }
    };
    let common_dir = match git_common_dir(cwd) {
        Some(p) => p,
        None => {
            // git-dir succeeded but common-dir did not — unexpected (both
            // succeed inside any normal repo); warn so an operator can look.
            tracing::warn!(
                cwd = %cwd.display(),
                git_dir = %git_dir.display(),
                "detect_multi_worktree: git --git-dir succeeded but \
                 git --git-common-dir failed — assuming single-worktree (LOW-8)"
            );
            return false;
        }
    };

    // Canonicalize both sides to resolve symlinks (macOS /var -> /private/var,
    // CI overlay mounts, etc.). If canonicalize fails on either side, assume
    // single-worktree to avoid false-positive errors (graceful fallback).
    let canon_git_dir = match std::fs::canonicalize(&git_dir) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let canon_common = match std::fs::canonicalize(&common_dir) {
        Ok(p) => p,
        Err(_) => return false,
    };

    // Linked worktree <=> per-worktree git-dir differs from the shared common-dir.
    canon_git_dir != canon_common
}

/// Load config from a workspace directory (the `.forgeplan/` path itself).
pub fn load_config(workspace: &Path) -> anyhow::Result<Config> {
    let config_path = workspace.join("config.yaml");
    let content = fs::read(&config_path)?;
    decode_config(&content)
}

/// Decode and validate the exact bytes read from a workspace config.
pub(crate) fn decode_config(content: &[u8]) -> anyhow::Result<Config> {
    let config: Config = serde_yaml::from_slice(content)?;
    // Validate FPF config if present (catches NaN/Infinity/negative from YAML)
    if let Some(ref fpf) = config.fpf {
        fpf.validate()
            .map_err(|e| anyhow::anyhow!("Invalid fpf config: {e}"))?;
    }
    config
        .integrity
        .validate()
        .map_err(|e| anyhow::anyhow!("Invalid integrity config: {e}"))?;
    Ok(config)
}

#[cfg(test)]
mod detect_tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn global_subtree_init_and_discovery_refuse_without_writes() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let global = home.join(".forgeplan");
        fs::create_dir_all(global.join("nested")).unwrap();
        fs::write(global.join("config.yaml"), b"global config").unwrap();
        fs::write(global.join("registry"), b"global registry").unwrap();
        let alias = temp.path().join("alias");
        symlink(&global, &alias).unwrap();
        assert!(ensure_project_workspace_dir_in(&alias, &global).is_err());
        assert!(init_workspace_in(&home, "bad", &global).is_err());
        assert!(init_workspace_in(&alias.join("nested"), "bad", &global).is_err());
        assert!(!global.join("nested/.forgeplan").exists());
        assert_eq!(
            fs::read(global.join("config.yaml")).unwrap(),
            b"global config"
        );
        assert_eq!(
            fs::read(global.join("registry")).unwrap(),
            b"global registry"
        );
        assert!(find_workspace_in(&home, &global).is_none());
        let project = temp.path().join("project");
        fs::create_dir_all(project.join("nested")).unwrap();
        let ws = init_workspace_in(&project, "project", &global).unwrap();
        assert_eq!(
            find_workspace_in(&project.join("nested"), &global),
            Some(ws.clone())
        );
        let bad = project.join("nested/.forgeplan");
        fs::create_dir(&bad).unwrap();
        fs::write(bad.join("config.yaml"), b": malformed: [").unwrap();
        assert_eq!(
            find_workspace_in(&project.join("nested"), &global),
            Some(bad.clone())
        );
        assert!(load_config(&bad).is_err());
        let alias_inside_project = project.join("global-alias");
        symlink(global.join("nested"), &alias_inside_project).unwrap();
        assert!(find_workspace_in(&alias_inside_project, &global).is_none());
        assert_eq!(
            fs::read(global.join("config.yaml")).unwrap(),
            b"global config"
        );
        assert_eq!(
            fs::read(global.join("registry")).unwrap(),
            b"global registry"
        );
        assert!(!global.join("nested/.forgeplan").exists());
        assert!(load_config(&ws).is_ok());
    }

    #[test]
    fn public_guard_rejects_default_global_and_accepts_project() {
        let temp = TempDir::new().unwrap();
        let registry = crate::constellation::registry::default_registry_path().unwrap();
        let global = registry.parent().unwrap();
        assert!(ensure_project_workspace_dir(global).is_err());
        let project = temp.path().join("project/.forgeplan");
        fs::create_dir_all(&project).unwrap();
        assert!(ensure_project_workspace_dir(&project).is_ok());
        assert!(!project.join("config.yaml").exists());
    }

    fn init_git_repo(dir: &Path) {
        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(dir)
            .output()
            .expect("git init");
        Command::new("git")
            .args(["commit", "--allow-empty", "-m", "root"])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "t@t.t")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "t@t.t")
            .output()
            .expect("git commit");
    }

    /// AC: `detect_multi_worktree` returns `false` inside a plain (non-linked)
    /// git repository — single worktree → `common_dir.parent() == show-toplevel`.
    #[test]
    fn detect_returns_false_in_plain_repo() {
        let tmp = TempDir::new().unwrap();
        init_git_repo(tmp.path());
        assert!(
            !detect_multi_worktree(tmp.path()),
            "plain repo must not be detected as multi-worktree"
        );
    }

    /// AC: `detect_multi_worktree` returns `true` when running from a linked
    /// worktree created via `git worktree add`.
    #[test]
    fn detect_returns_true_with_linked_worktree() {
        let main_tmp = TempDir::new().unwrap();
        init_git_repo(main_tmp.path());

        // Add a linked worktree in a sibling tempdir.
        let linked_tmp = TempDir::new().unwrap();
        let status = Command::new("git")
            .args([
                "-C",
                &main_tmp.path().to_string_lossy(),
                "worktree",
                "add",
                &linked_tmp.path().to_string_lossy(),
                "-b",
                "wt-branch",
            ])
            .output()
            .expect("git worktree add");
        if !status.status.success() {
            // Some CI environments restrict worktree creation. Skip gracefully.
            eprintln!(
                "git worktree add failed ({}): {}",
                status.status,
                String::from_utf8_lossy(&status.stderr)
            );
            return;
        }

        // From inside the linked worktree, detection must fire.
        assert!(
            detect_multi_worktree(linked_tmp.path()),
            "linked worktree must be detected as multi-worktree"
        );

        // And from the main worktree, it must still be false.
        assert!(
            !detect_multi_worktree(main_tmp.path()),
            "main worktree must not be detected as multi-worktree"
        );
    }

    /// AC: `detect_multi_worktree` returns `false` (gracefully) when invoked
    /// from a directory that is not inside any git repository.
    #[test]
    fn detect_returns_false_outside_git() {
        let tmp = TempDir::new().unwrap();
        // TempDir is NOT a git repo (no init).
        assert!(
            !detect_multi_worktree(tmp.path()),
            "non-git directory must not be detected as multi-worktree"
        );
    }

    /// AC: `detect_multi_worktree` returns `false` (gracefully) for a
    /// non-existent path — a cheap proxy for "git binary not found" scenarios
    /// where the subprocess also fails.
    #[test]
    fn detect_returns_false_for_nonexistent_path() {
        let nonexistent = PathBuf::from("/this/path/does/not/exist/at/all/12345");
        assert!(
            !detect_multi_worktree(&nonexistent),
            "non-existent path must not cause panic or return true"
        );
    }

    /// ARCH-3 REGRESSION (audit Layer 7): a git SUBMODULE must NOT be detected
    /// as multi-worktree. A submodule's `git-dir` EQUALS its `git-common-dir`
    /// (`<parent>/.git/modules/<name>`), so the git-dir/common-dir comparison
    /// returns single — correctly. The OLD `common-dir-parent != show-toplevel`
    /// heuristic FALSE-POSITIVED here (parent of `.git/modules/<name>` is
    /// `.git/modules`, never the submodule's show-toplevel), erroring a
    /// subagent working inside a submodule. This test pins the fix.
    #[test]
    fn detect_returns_false_in_submodule() {
        // A standalone repo to embed as a submodule.
        let sub_origin = TempDir::new().unwrap();
        init_git_repo(sub_origin.path());

        // The parent repo.
        let parent = TempDir::new().unwrap();
        init_git_repo(parent.path());

        // Add sub_origin as submodule "sub". `protocol.file.allow=always` lets
        // modern git use a local path as the submodule URL.
        let status = Command::new("git")
            .args([
                "-C",
                &parent.path().to_string_lossy(),
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &sub_origin.path().to_string_lossy(),
                "sub",
            ])
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "t@t.t")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "t@t.t")
            .output()
            .expect("git submodule add");
        if !status.status.success() {
            // Restricted CI / old git without file-protocol — skip gracefully.
            eprintln!(
                "SKIP detect_returns_false_in_submodule: git submodule add failed ({}): {}",
                status.status,
                String::from_utf8_lossy(&status.stderr)
            );
            return;
        }

        let sub_path = parent.path().join("sub");
        assert!(
            !detect_multi_worktree(&sub_path),
            "git submodule must NOT be detected as multi-worktree (ARCH-3 false-positive regression)"
        );
        assert!(
            !detect_multi_worktree(parent.path()),
            "parent repo of a submodule must not be detected as multi-worktree"
        );
    }

    /// Edge: a plain repo reached via a SYMLINK must resolve stably (the
    /// canonicalize step handles the indirection) — no spurious multi-worktree.
    #[test]
    fn detect_stable_through_symlinked_path() {
        let main_tmp = TempDir::new().unwrap();
        init_git_repo(main_tmp.path());
        assert!(
            !detect_multi_worktree(main_tmp.path()),
            "plain repo via real path must be single-worktree"
        );

        let link_parent = TempDir::new().unwrap();
        let link = link_parent.path().join("repo-link");
        #[cfg(unix)]
        if std::os::unix::fs::symlink(main_tmp.path(), &link).is_err() {
            eprintln!("SKIP detect_stable_through_symlinked_path: cannot create symlink");
            return;
        }
        #[cfg(not(unix))]
        {
            eprintln!("SKIP detect_stable_through_symlinked_path: non-unix");
            return;
        }
        #[cfg(unix)]
        assert!(
            !detect_multi_worktree(&link),
            "plain repo reached via a symlink must not be detected as multi-worktree"
        );
    }
}
