//! Git integration — detect changed .forgeplan/ files from git operations.

/// Author attribution from git config (issue #411). Submodule rather than
/// inline because this file is already 1000+ lines and scoped to change
/// detection; attribution is a separate concern with separate callers.
pub mod author;

use std::path::Path;
use std::process::Command;

use anyhow::Context;

/// PROB-060 Phase 0b Round 2 [SEC-5 CWE-200]: bound the visible portion
/// of a user-supplied git ref in error messages. Refs longer than 40
/// chars are truncated to first 37 + `...`. Avoids splattering full SHAs
/// or pathological long branch names into CI logs verbatim.
fn redact_ref(s: &str) -> String {
    const MAX: usize = 40;
    if s.len() <= MAX {
        s.to_string()
    } else {
        format!("{}...", &s[..MAX.saturating_sub(3)])
    }
}

/// Workspace-relative path or basename-only for paths outside the
/// workspace. Mirrors the same helper in `forgeplan-cli`. Currently
/// unused at file-level (paths from `git ls-tree` are already
/// workspace-relative), kept `pub(crate)` for future call sites that
/// may surface absolute filesystem paths in error messages.
#[allow(dead_code)]
pub(crate) fn redact_path(workspace: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace) {
        return rel.display().to_string();
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| "<unknown>".to_string())
}

use crate::artifact::frontmatter::{
    Frontmatter, MAX_ARTIFACT_NUMBER, assigned_number_from_frontmatter, parse_frontmatter,
};
use crate::artifact::types::ArtifactKind;

/// Validate that `s` is safe to pass as a git ref/object argument.
///
/// PROB-060 Phase 0b SEC-1 [CWE-88 — Argument Injection]: `git ls-tree`,
/// `git show`, и friends parse arguments starting с `-` as flags. Even
/// though `Command::args` neutralizes shell metacharacters, a ref like
/// `--upload-pack=…` или `-q` still affects git's own argv parsing —
/// confirmed exploit: `--base="--output=/tmp/x"` redirected ls-tree
/// output. We restrict accepted values to a conservative subset that
/// covers the vast majority of legitimate refs (branches, tags,
/// `origin/dev`, full SHAs) while rejecting anything that could double
/// as a git option, contain control characters, или smuggle revision
/// modifiers like `@{1}` / `..`.
///
/// # Accepted shape
/// Pattern: `^[A-Za-z0-9][A-Za-z0-9_/.-]*$` and additionally must not
/// contain `..`, и does not start с `-`.
///
/// # Rejected examples
/// - `""` (empty)
/// - `-x`, `--flag` (looks like option)
/// - `dev@{1}` (reflog), `HEAD^{tree}` (peel)
/// - `dev..main` (range)
/// - whitespace, control chars, `:`, `?`, `*`, `[`, `\\`, `~`, `^`
///
/// # Errors
/// Returns `Err` с the offending value embedded для debug ergonomics.
/// Phase 0b boundary: caller (`ci-assign-id::run`) maps to exit code 3
/// (config/git error per CD-1).
pub fn validate_git_ref(s: &str) -> anyhow::Result<()> {
    if s.is_empty() {
        anyhow::bail!("validate_git_ref: empty ref is not allowed");
    }
    if s.starts_with('-') {
        anyhow::bail!(
            "validate_git_ref: ref must not start with '-' (got {s:?}) — \
             leading-dash refs would be parsed as git CLI options [CWE-88]"
        );
    }
    if s.contains("..") {
        anyhow::bail!("validate_git_ref: ref must not contain '..' (got {s:?})");
    }
    // First char must be alphanumeric (no . _ / etc).
    let first = s.chars().next().expect("non-empty checked above");
    if !first.is_ascii_alphanumeric() {
        anyhow::bail!("validate_git_ref: ref must start with an alphanumeric (got {s:?})");
    }
    for c in s.chars() {
        // Reject any non-ASCII или control char. The allowed subset is
        // [A-Za-z0-9] + `_`, `/`, `.`, `-`. Everything else (spaces,
        // `@{`, `:`, `?`, `*`, `[`, `\\`, `~`, `^`, `'`, `"`, etc.) is
        // rejected. This is intentionally stricter than git's own
        // `check-ref-format` because we are guarding our own attack
        // surface, not git's; false rejections (e.g. exotic refs in
        // user repos) are acceptable.
        let allowed = c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '-');
        if !allowed {
            anyhow::bail!("validate_git_ref: ref contains forbidden char {c:?} (got {s:?})");
        }
        // Belt-and-suspenders control char check (the `allowed` set
        // above already excludes them, but keep an explicit message
        // since it's the more dangerous class).
        if (c as u32) < 0x20 || (c as u32) == 0x7F {
            anyhow::bail!("validate_git_ref: ref contains control character (got {s:?})");
        }
    }
    Ok(())
}

/// Files changed in .forgeplan/ between two git refs.
#[derive(Debug, Clone)]
pub struct GitChangedFile {
    /// Relative path from repo root (e.g., ".forgeplan/prds/PRD-001-auth.md")
    pub path: String,
    /// Git change status: A (added), M (modified), D (deleted)
    pub status: char,
}

/// Get the current HEAD commit hash (short, 7 chars).
pub fn head_commit_hash(repo_root: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .current_dir(repo_root)
        .output()
        .ok()?;

    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

/// Get the merge base (common ancestor) between HEAD and a ref.
pub fn merge_base(repo_root: &Path, ref_name: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["merge-base", "HEAD", ref_name])
        .current_dir(repo_root)
        .output()
        .ok()?;

    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

/// Detect changed Markdown paths between pinned Git commits. Paths are read
/// from NUL-delimited output and are never inferred from quoted filenames.
pub fn changed_artifact_files(
    repo_root: &Path,
    since_ref: &str,
) -> anyhow::Result<Vec<GitChangedFile>> {
    fn commit(repo: &Path, reference: &str) -> anyhow::Result<String> {
        // Git parses the expression after `--end-of-options`; reject options,
        // ranges and control bytes while retaining valid revision operators.
        if reference.is_empty()
            || reference.starts_with('-')
            || reference.contains("..")
            || reference.bytes().any(|byte| byte.is_ascii_control())
        {
            anyhow::bail!("invalid Git revision");
        }
        let expression = format!("{reference}^{{commit}}");
        let result = Command::new("git")
            .args(["rev-parse", "--verify", "--end-of-options", &expression])
            .current_dir(repo)
            .output()?;
        if !result.status.success() {
            anyhow::bail!(
                "git rev-parse failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let mut lines = std::str::from_utf8(&result.stdout)?.lines();
        let output = lines
            .next()
            .ok_or_else(|| anyhow::anyhow!("git returned no commit object id"))?;
        if lines.next().is_some()
            || !matches!(output.len(), 40 | 64)
            || !output.bytes().all(|b| b.is_ascii_hexdigit())
        {
            anyhow::bail!("git returned an invalid commit object id");
        }
        Ok(output.to_owned())
    }
    let base = commit(repo_root, since_ref)?;
    let head = commit(repo_root, "HEAD")?;
    let output = Command::new("git")
        .args([
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            &base,
            &head,
            "--",
            ".forgeplan/",
        ])
        .current_dir(repo_root)
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to run git (is git installed?): {}", e))?;
    if !output.status.success() {
        anyhow::bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    if !output.stdout.is_empty() && output.stdout.last() != Some(&0) {
        anyhow::bail!("git diff output is truncated");
    }
    let mut tokens = output.stdout.split(|b| *b == 0);
    let mut files = Vec::new();
    while let Some(status) = tokens.next() {
        if status.is_empty() {
            if tokens.next().is_some() {
                anyhow::bail!("git diff contains an empty record");
            }
            break;
        }
        let path = std::str::from_utf8(
            tokens
                .next()
                .ok_or_else(|| anyhow::anyhow!("git diff path is missing"))?,
        )?;
        let relative = Path::new(path);
        if !path.starts_with(".forgeplan/")
            || relative.is_absolute()
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            anyhow::bail!("git diff contains an invalid artifact path");
        }
        if path.ends_with(".md") {
            let status = match status {
                b"A" => 'A',
                b"M" => 'M',
                b"D" => 'D',
                _ => anyhow::bail!("git diff contains an unsupported artifact change status"),
            };
            files.push(GitChangedFile {
                path: path.to_owned(),
                status,
            });
        }
    }
    Ok(files)
}

/// Re-derive the set of paths that actually changed between two commits.
///
/// This is the ground-truth half of the #360 provenance gate: an EvidencePack
/// may *claim* it changed certain files, but only git can say whether it did.
/// The caller compares the claim against what this returns — see
/// `scoring::provenance`.
///
/// Semantics: paths that **`result` introduced since it diverged from `base`**,
/// computed with `git diff --merge-base base result`. This is NOT the symmetric
/// two-endpoint `git diff base result`, and the distinction is load-bearing for
/// a provenance gate. When `base` is not an ancestor of `result` — the common
/// case where the recorded `base_sha` was a moving ref (e.g. `origin/dev` at
/// task start) that advanced while the branch was cut from an earlier commit —
/// the two-endpoint diff also reports files that changed only on *base's* own
/// history, which the gate would then credit to `result` as satisfied claims.
/// `--merge-base` diffs from the fork point, so only `result`'s real work
/// counts. For an ancestor `base` the fork point is `base` itself, so this is
/// identical to the linear case.
///
/// `--no-renames` pins the verdict against ambient `diff.renames` config (a
/// `git mv` otherwise reports differently depending on the runner's git config,
/// making the gate non-deterministic). `-z` emits NUL-separated, **unquoted**
/// paths, so non-ASCII names (this repo's docs and notes are Russian) survive
/// verbatim instead of being C-octal-escaped and failing an exact-string
/// compare downstream.
///
/// Both refs go through [`validate_git_ref`], so a SHA that looks like a CLI
/// option (`--output=…`) or smuggles a revision range (`a..b`) is rejected
/// before it reaches the git process [CWE-88]. The `--*` flags are hardcoded,
/// not user input.
///
/// Returns paths relative to the repository root. An empty vector is a
/// legitimate answer: `result` introduced nothing over the fork point. For a
/// code-claiming EvidencePack that is precisely the failure #360 describes —
/// green tests over an empty delta are a NULL result, not a pass — but this
/// function only reports; it does not judge.
///
/// # Errors
/// - either ref fails [`validate_git_ref`]
/// - git cannot be spawned (not installed / not on PATH)
/// - git exits non-zero (unknown ref, not a repository, shallow clone missing
///   the base commit, or `base` and `result` share no merge base) — stderr is
///   surfaced so the caller can tell an unknown SHA from a broken repo. Never
///   folded into an empty delta: an unresolvable base must not read as
///   "nothing changed".
pub fn changed_paths_between(
    repo_root: &Path,
    base: &str,
    result: &str,
) -> anyhow::Result<Vec<String>> {
    validate_git_ref(base)
        .map_err(|e| anyhow::anyhow!("changed_paths_between: invalid base ref: {e}"))?;
    validate_git_ref(result)
        .map_err(|e| anyhow::anyhow!("changed_paths_between: invalid result ref: {e}"))?;

    let output = Command::new("git")
        .args([
            "diff",
            "--merge-base",
            "--name-only",
            "--no-renames",
            "-z",
            base,
            result,
        ])
        .current_dir(repo_root)
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to run git (is git installed?): {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git diff {base} {result} failed: {}", stderr.trim());
    }

    // `-z` output is NUL-separated with a trailing NUL; paths are raw (unquoted).
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

/// List artifact filenames present in `origin/dev` for a given kind directory.
///
/// Used by `forgeplan new` (PROB-060 / SPEC-005 Phase 1.3) to warn when a
/// candidate slug already exists upstream — an **advisory** pre-flight check
/// catching slug-collision *before* it becomes a merge-time problem.
///
/// # Behavior
/// 1. Best-effort `git fetch origin dev` with low-speed timeout
///    (`-c http.lowSpeedLimit=1000 -c http.lowSpeedTime=5`) to bound network
///    hangs at ≈5 s rather than the default 75 s TCP timeout (audit H2).
/// 2. `git ls-tree --name-only origin/dev .forgeplan/<kind_dir>/` to list
///    filenames in the upstream branch.
///
/// # TOCTOU window (advisory, not authoritative)
/// Between the fetch and the eventual artifact create, a teammate can push a
/// colliding slug — the result of this function is a snapshot, not a lock.
/// True atomic guarantee arrives only with the Phase 2 CI bot. Callers must
/// phrase warnings accordingly.
///
/// # Soft-failure contract
/// Returns an empty `Vec` for any of:
/// - `git` not installed
/// - Workspace not in a git repo
/// - No `origin` remote (or remote configured under a different name —
///   audit H1 limitation; future enhancement to read `.forgeplan/config.yaml`)
/// - `dev` branch doesn't exist on origin (or the integration branch is
///   `main`/`master`/`trunk` — same H1 limitation)
/// - Locally no remote-tracking ref `origin/dev`
/// - Non-zero exit from `ls-tree` for any other reason
///
/// In the latter case (non-zero exit), `git`'s stderr is printed to the
/// caller's stderr so a corrupt index, missing pack, or permission error
/// is at least *visible* — audit M1 fix. The function still returns
/// `Vec::new()` because the contract is "advisory only".
///
/// # Returns
/// Vector of basenames (no path component) for `.md` files only.
/// Example: `["PRD-074-auth-system.md", "prd-rate-limit.md"]`
///
/// # Path traversal guard (cross-phase audit security L1)
/// Returns empty `Vec` immediately if `kind_dir` contains `/`, `..`, or is
/// empty — defense-in-depth against future callers passing user input.
/// Replaces previous `debug_assert!` which was stripped from release
/// builds (CWE-22 path traversal — strict deny over assert).
pub fn artifact_filenames_in_origin_dev(repo_root: &Path, kind_dir: &str) -> Vec<String> {
    if kind_dir.is_empty() || kind_dir.contains('/') || kind_dir.contains("..") {
        // Reject path-traversal attempts at runtime, not just debug builds.
        return Vec::new();
    }

    // Bound network hangs — abort if average bandwidth drops below 1000 B/s
    // for 5 seconds. Best-effort fetch; output and exit code ignored.
    let _ = Command::new("git")
        .args([
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=5",
            "fetch",
            "origin",
            "dev",
            "--quiet",
            "--no-tags",
        ])
        .current_dir(repo_root)
        .output();

    let trimmed = kind_dir.trim_end_matches('/');
    let path_arg = format!(".forgeplan/{trimmed}/");
    let output = match Command::new("git")
        .args(["ls-tree", "--name-only", "origin/dev", &path_arg])
        .current_dir(repo_root)
        .output()
    {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            // Non-zero exit. Distinguish "expected absence" (e.g.,
            // `Not a valid object name origin/dev`) from real corruption
            // by surfacing stderr — audit M1.
            let stderr = String::from_utf8_lossy(&o.stderr);
            let stderr = stderr.trim();
            // Don't spam for the common "no origin/dev" case which is
            // expected on fresh clones. Match the verbatim git wording.
            if !stderr.is_empty()
                && !stderr.contains("Not a valid object name")
                && !stderr.contains("unknown revision")
                && !stderr.contains("does not exist")
            {
                eprintln!("git ls-tree (slug check skipped): {stderr}");
            }
            return Vec::new();
        }
        Err(_) => return Vec::new(), // git not installed; silent.
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter_map(|line| {
            std::path::Path::new(line.trim())
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
        })
        .filter(|name| name.ends_with(".md"))
        .collect()
}

/// Resolve a user-selected base ref to one local commit without allowing a
/// preview Git subprocess to lazy-fetch missing objects.
pub fn resolve_local_commit(repo_root: &Path, ref_name: &str) -> anyhow::Result<String> {
    validate_git_ref(ref_name).context("invalid base ref")?;
    if matches!(ref_name, "origin/dev" | "refs/remotes/origin/dev") {
        return resolve_local_origin_dev_commit(repo_root)?
            .ok_or_else(|| anyhow::anyhow!("local origin/dev tracking ref is absent"));
    }
    let expression = format!("{ref_name}^{{commit}}");
    let output = local_preview_git_command(repo_root)
        .args(["rev-parse", "--verify", "--end-of-options", &expression])
        .output()
        .context("resolve local base commit")?;
    if !output.status.success() {
        anyhow::bail!(
            "base ref does not resolve to a local commit: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    validate_commit_id(&commit)?;
    Ok(commit)
}

/// Resolve the exact local tracking ref used for collision checks, if present.
pub fn resolve_local_origin_dev_commit(repo_root: &Path) -> anyhow::Result<Option<String>> {
    const TRACKING_REF: &str = "refs/remotes/origin/dev";
    let resolved = local_preview_git_command(repo_root)
        .args(["show-ref", "--verify", "--hash", TRACKING_REF])
        .output()
        .context("read exact local origin/dev tracking ref (git show-ref --verify --hash)")?;
    if resolved.status.success() && resolved.stderr.is_empty() {
        let oid = String::from_utf8(resolved.stdout)
            .context("local origin/dev object id is not UTF-8")?;
        let oid = oid.trim();
        validate_commit_id(oid).context("local origin/dev has an invalid full object id")?;
        return peel_local_commit_oid(repo_root, oid).map(Some);
    }

    let exists = local_preview_git_command(repo_root)
        .args(["show-ref", "--exists", TRACKING_REF])
        .output()
        .context("check local origin/dev after exact lookup failed")?;
    match exists.status.code() {
        Some(2) => Ok(None),
        Some(0) => anyhow::bail!(
            "local origin/dev exists but its exact object id cannot be resolved (git show-ref --verify --hash): {}; repair the tracking ref",
            String::from_utf8_lossy(&resolved.stderr).trim()
        ),
        status => anyhow::bail!(
            "cannot resolve local origin/dev (git show-ref --verify --hash returned {:?}, then --exists returned {status:?}): {}; this preview requires Git with `show-ref --exists` support; upgrade Git or repair the tracking ref",
            resolved.status.code(),
            String::from_utf8_lossy(&exists.stderr).trim()
        ),
    }
}

fn peel_local_commit_oid(repo_root: &Path, oid: &str) -> anyhow::Result<String> {
    validate_commit_id(oid)?;
    let expression = format!("{oid}^{{commit}}");
    let output = local_preview_git_command(repo_root)
        .args(["rev-parse", "--verify", "--end-of-options", &expression])
        .output()
        .context("peel local ref object to commit")?;
    if !output.status.success() {
        anyhow::bail!(
            "local ref does not resolve to a commit: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    validate_commit_id(&commit)?;
    Ok(commit)
}

/// List artifact filenames from one exact local commit. Missing objects are
/// errors; this read never fetches, updates refs, or follows replacement refs.
pub fn artifact_filenames_in_commit(
    repo_root: &Path,
    commit: &str,
    kind_dir: &str,
) -> anyhow::Result<Vec<String>> {
    validate_commit_id(commit)?;
    if kind_dir.is_empty() || kind_dir.contains('/') || kind_dir.contains("..") {
        anyhow::bail!("invalid artifact kind directory");
    }

    let path_arg = format!(".forgeplan/{}/", kind_dir.trim_end_matches('/'));
    let output = local_preview_git_command(repo_root)
        .args([
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--name-only",
            commit,
            "--",
            &path_arg,
        ])
        .output()
        .context("list artifacts in local base commit")?;
    if !output.status.success() {
        anyhow::bail!(
            "git ls-tree local base commit failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let names = String::from_utf8(output.stdout)
        .context("local base artifact filenames are not valid UTF-8")?;
    let filenames = names
        .split('\0')
        .filter(|name| !name.is_empty())
        .filter_map(|name| name.rsplit('/').next().map(str::to_owned))
        .filter(|name| name.ends_with(".md"))
        .collect();
    Ok(filenames)
}

fn local_preview_git_command(repo_root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(repo_root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        );
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_LITERAL_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(variable);
    }
    for (key, _) in std::env::vars_os() {
        if key == "GIT_CONFIG_COUNT"
            || key == "GIT_CONFIG_PARAMETERS"
            || key.to_string_lossy().starts_with("GIT_CONFIG_KEY_")
            || key.to_string_lossy().starts_with("GIT_CONFIG_VALUE_")
        {
            command.env_remove(key);
        }
    }
    command
}

fn validate_commit_id(commit: &str) -> anyhow::Result<()> {
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        anyhow::bail!("base commit must be a full 40- or 64-character object ID");
    }
    Ok(())
}

/// Pure check: does any filename in `filenames` correspond to the given slug?
///
/// Used by Phase 1.3 to detect upstream slug collisions before file creation.
///
/// # Match rules (per SPEC-005 filename contracts)
/// A slug `prd-auth-system` matches a filename in either form:
/// 1. **Pre-merge** (slug-only): exact filename `prd-auth-system.md`
/// 2. **Post-merge** (with display number): pattern `<kind>-<digits>-<suffix>.md`
///    where `<kind>` is the kind prefix and `<suffix>` is the slug minus the
///    kind prefix. Example: slug `prd-auth-system` matches `PRD-074-auth-system.md`.
///
/// # Case sensitivity (audit M2/H3 — fixed; perf-optimized in cross-phase audit)
/// Both pre-merge and post-merge matches are case-**insensitive** via
/// `eq_ignore_ascii_case` — no per-iteration allocation. Slugs are
/// ASCII-only by SPEC-005, so ASCII case-folding has full coverage.
///
/// # Edge cases
/// Returns `false` if the slug has no `-` separator or has empty kind/suffix
/// (these are invalid slugs by SPEC-005, but we don't panic — the caller
/// has already validated; this is defense in depth).
///
/// # Limitations
/// This does **not** parse frontmatter — only filename pattern. A future
/// refinement may compare actual `slug:` field via `git show`, at the
/// cost of one extra git call per file.
pub fn slug_exists_in_filenames(slug: &str, filenames: &[String]) -> bool {
    let slug_lower = slug.to_lowercase();
    let (kind, suffix) = match slug_lower.split_once('-') {
        Some((k, s)) if !k.is_empty() && !s.is_empty() => (k, s),
        _ => return false,
    };

    let pre_merge_basename = format!("{slug_lower}.md");
    let post_prefix_lower = format!("{kind}-");
    let post_suffix_lower = format!("-{suffix}.md");

    filenames.iter().any(|filename| {
        // Pre-merge form: full filename eq_ignore_ascii_case.
        if filename.eq_ignore_ascii_case(&pre_merge_basename) {
            return true;
        }
        // Post-merge form: <kind>-<digits>-<suffix>.md
        // Cross-phase audit code-analyzer #5: avoid per-call allocation
        // by using ASCII-aware substring case-insensitive compare.
        let bytes = filename.as_bytes();
        let pfx = post_prefix_lower.as_bytes();
        let sfx = post_suffix_lower.as_bytes();
        if bytes.len() < pfx.len() + sfx.len() {
            return false;
        }
        let starts_ok = bytes[..pfx.len()].eq_ignore_ascii_case(pfx);
        let ends_ok = bytes[bytes.len() - sfx.len()..].eq_ignore_ascii_case(sfx);
        if !starts_ok || !ends_ok {
            return false;
        }
        let middle = &bytes[pfx.len()..bytes.len() - sfx.len()];
        !middle.is_empty() && middle.iter().all(|c| c.is_ascii_digit())
    })
}

/// Find the maximum `assigned_number` for a kind in a base git ref.
///
/// PROB-060 / SPEC-005 Phase 0b — used by `forgeplan ci-assign-id` to compute
/// `next = max(assigned_number) + 1` when minting a new display number for a
/// candidate artifact in a PR.
///
/// # Why git-native (not LanceDB)
/// ADR-003 invariant: markdown is source of truth; LanceDB is a derived,
/// gitignored cache. Reading directly from the git ref keeps the assignment
/// logic deterministic and correct on a fresh CI checkout (no warm cache),
/// and avoids the PROB-061 change_log corruption class altogether.
///
/// # Approach
/// 1. `git ls-tree -r --name-only <base_ref> .forgeplan/<kind_dir>/` enumerates
///    `.md` files in the kind directory at the base.
/// 2. For each file, `git show <base_ref>:<path>` reads the blob content.
/// 3. Parse YAML frontmatter; extract `assigned_number` if present.
/// 4. Return the maximum, or `None` if the kind directory is empty / no
///    artifact has a numeric `assigned_number`.
///
/// Files without a parseable `assigned_number` (legacy artifacts that have
/// not yet been migrated, or artifacts mid-PR with `null`) are silently
/// skipped — they do not affect the max.
///
/// # Path traversal guard (defense in depth)
/// `kind_dir` comes from [`ArtifactKind::dir_name`], a const string controlled
/// by the binary. We still reject `/`, `..`, or empty values at runtime to
/// mirror [`artifact_filenames_in_origin_dev`]'s posture.
///
/// # Errors
/// - Returns `Err` if `git ls-tree` fails for any reason other than
///   "ref does not exist" / "not a valid object name" — those are folded
///   into `Ok(None)` because an empty base is a valid no-artifacts state.
/// - Returns `Err` if `git show` fails on a file that `ls-tree` already
///   reported (real corruption — surface loudly).
/// - Frontmatter parse failures on individual files are logged to stderr
///   and skipped (one bad file should not block CI).
pub fn max_assigned_number_in_base(
    repo_root: &Path,
    base_ref: &str,
    kind: &ArtifactKind,
) -> anyhow::Result<Option<u32>> {
    max_assigned_number_in_base_inner(repo_root, base_ref, kind, false)
}

/// Find the maximum assigned number at an exact commit without lazy-fetching.
pub fn max_assigned_number_in_commit(
    repo_root: &Path,
    commit: &str,
    kind: &ArtifactKind,
) -> anyhow::Result<Option<u32>> {
    validate_commit_id(commit)?;
    max_assigned_number_in_commit_inner(repo_root, commit, kind)
}

fn max_assigned_number_in_commit_inner(
    repo_root: &Path,
    commit: &str,
    kind: &ArtifactKind,
) -> anyhow::Result<Option<u32>> {
    let kind_dir = kind.dir_name();
    if kind_dir.is_empty() || kind_dir.contains('/') || kind_dir.contains("..") {
        anyhow::bail!("max_assigned_number_in_commit: invalid kind_dir {kind_dir:?}");
    }
    let path_arg = format!(".forgeplan/{kind_dir}/");
    let output = local_preview_git_command(repo_root)
        .args([
            "--literal-pathspecs",
            "ls-tree",
            "-r",
            "-z",
            commit,
            "--",
            &path_arg,
        ])
        .output()
        .map_err(|error| anyhow::anyhow!("git ls-tree spawn failed: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("git ls-tree failed: {}", stderr.trim());
    }

    let mut max = None;
    for entry in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            anyhow::bail!("git ls-tree returned a malformed entry");
        };
        let (header, path) = entry.split_at(tab);
        let mut fields = header.split(|byte| byte.is_ascii_whitespace());
        let Some(mode) = fields.next() else {
            anyhow::bail!("git ls-tree returned a malformed mode");
        };
        let Some(object_type) = fields.next() else {
            anyhow::bail!("git ls-tree returned a malformed object type");
        };
        let Some(oid) = fields.next() else {
            anyhow::bail!("git ls-tree returned a malformed object id");
        };
        if fields.next().is_some() || !path[1..].ends_with(b".md") {
            continue;
        }
        if object_type != b"blob" || !matches!(mode, b"100644" | b"100755") {
            continue;
        }
        if !(oid.len() == 40 || oid.len() == 64) || !oid.iter().all(u8::is_ascii_hexdigit) {
            anyhow::bail!("git ls-tree returned an invalid object id");
        }
        let oid = std::str::from_utf8(oid)?;
        let blob = local_preview_git_command(repo_root)
            .args(["cat-file", "blob", oid])
            .output()
            .map_err(|error| anyhow::anyhow!("git cat-file spawn failed: {error}"))?;
        if !blob.status.success() {
            let stderr = String::from_utf8_lossy(&blob.stderr);
            anyhow::bail!("git cat-file {oid} failed: {}", stderr.trim());
        }
        let content = String::from_utf8_lossy(&blob.stdout);
        let Some((_, _, assigned_number)) =
            parse_preview_frontmatter(&content).map_err(|error| {
                let path = String::from_utf8_lossy(&path[1..]);
                anyhow::anyhow!(
                    "max_assigned_number_in_commit: malformed declared frontmatter in {path}: {error}"
                )
            })?
        else {
            continue;
        };
        if let Some(number) = assigned_number {
            max = Some(max.map_or(number, |current: u32| current.max(number)));
        }
    }

    Ok(max)
}

/// Parses preview frontmatter canonically, skipping ordinary Markdown and
/// rejecting damaged artifact metadata or invalid assigned numbers.
pub fn parse_preview_frontmatter(
    content: &str,
) -> anyhow::Result<Option<(Frontmatter, String, Option<u32>)>> {
    let (frontmatter, body) = match parse_frontmatter(content) {
        Ok(parsed) => parsed,
        Err(original_error) => {
            if let Some(normalized) = normalize_preview_frontmatter_delimiter(content) {
                if let Ok(parsed) = parse_frontmatter(&normalized) {
                    parsed
                } else if has_declared_preview_frontmatter(content) {
                    return Err(original_error);
                } else {
                    return Ok(None);
                }
            } else if has_declared_preview_frontmatter(content) {
                return Err(original_error);
            } else {
                return Ok(None);
            }
        }
    };
    let assigned_number = match frontmatter.get("assigned_number") {
        None => None,
        Some(value) if value.is_null() => None,
        Some(_) => Some(
            assigned_number_from_frontmatter(&frontmatter).ok_or_else(|| {
                anyhow::anyhow!(
                    "assigned_number must be null or an integer in 0..={MAX_ARTIFACT_NUMBER}"
                )
            })?,
        ),
    };
    Ok(Some((frontmatter, body, assigned_number)))
}

const MAX_PREVIEW_FRONTMATTER_BYTES: usize = 64 * 1024;

fn normalize_preview_frontmatter_delimiter(content: &str) -> Option<String> {
    let content = content.trim_start();
    let line_end = content.find(['\r', '\n'])?;
    let opening = &content[..line_end];
    let after_delimiter = opening.strip_prefix("---")?;
    let comment = after_delimiter.trim_start_matches([' ', '\t']);
    let opening_is_valid = after_delimiter.trim_matches([' ', '\t']).is_empty()
        || (comment.len() < after_delimiter.len() && comment.starts_with('#'));
    if !opening_is_valid {
        return None;
    }

    let normalized_comment = if comment.starts_with('#') {
        format!(" {comment}")
    } else {
        String::new()
    };
    let normalized_opening = format!("---{normalized_comment}");
    if normalized_opening == opening {
        return None;
    }

    let mut rest = line_end + 1;
    if content.as_bytes().get(line_end) == Some(&b'\r')
        && content.as_bytes().get(rest) == Some(&b'\n')
    {
        rest += 1;
    }
    let mut normalized =
        String::with_capacity(content.len() - opening.len() + normalized_opening.len());
    normalized.push_str(&normalized_opening);
    normalized.push_str(&content[line_end..rest]);
    normalized.push_str(&content[rest..]);
    Some(normalized)
}

fn has_declared_preview_frontmatter(content: &str) -> bool {
    let content = content.trim_start();
    let (opening, remaining) = match content.find(['\r', '\n']) {
        Some(end) => {
            let opening = content[..end].strip_suffix('\r').unwrap_or(&content[..end]);
            let mut rest = end + 1;
            if content.as_bytes().get(end) == Some(&b'\r')
                && content.as_bytes().get(rest) == Some(&b'\n')
            {
                rest += 1;
            }
            (opening, &content[rest..])
        }
        None => (content, ""),
    };
    let Some(after_delimiter) = opening.strip_prefix("---") else {
        return false;
    };
    let comment = after_delimiter.trim_start_matches([' ', '\t']);
    let opening_is_valid = after_delimiter.trim_matches([' ', '\t']).is_empty()
        || (comment.len() < after_delimiter.len() && comment.starts_with('#'));
    if !opening_is_valid {
        return false;
    }

    let mut prefix = String::new();
    for line in remaining.split_inclusive('\n') {
        let marker = line.trim_matches(['\r', '\n']).trim_start();
        if marker.starts_with("---")
            || marker.starts_with("```")
            || marker.starts_with("~~~")
            || marker == "..."
        {
            break;
        }
        let available = MAX_PREVIEW_FRONTMATTER_BYTES - prefix.len();
        if line.len() > available {
            let mut end = available;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            prefix.push_str(&line[..end]);
            break;
        }
        prefix.push_str(line);
    }
    if serde_yaml::from_str::<Frontmatter>(&prefix).is_ok_and(|frontmatter| {
        frontmatter
            .keys()
            .any(|key| is_preview_artifact_metadata_key(key))
    }) {
        return true;
    }

    let mut in_flow_map = false;
    for line in remaining.split_inclusive('\n') {
        let marker = line.trim_start();
        if marker.starts_with("---")
            || marker.starts_with("```")
            || marker.starts_with("~~~")
            || marker.trim_end_matches(['\r', '\n']) == "..."
        {
            break;
        }
        let opens_flow_map = marker.starts_with('{');
        if in_flow_map || opens_flow_map {
            if line.split(',').any(has_preview_mapping_key) {
                return true;
            }
            if opens_flow_map {
                in_flow_map = !line.contains('}');
            } else if line.contains('}') {
                in_flow_map = false;
            }
        } else if has_preview_mapping_key(line) {
            return true;
        }
    }
    false
}

fn has_preview_mapping_key(entry: &str) -> bool {
    let Some((key, _)) = entry.split_once(':') else {
        return false;
    };
    let key = key
        .trim()
        .trim_start_matches('{')
        .trim()
        .trim_matches(['"', '\'']);
    is_preview_artifact_metadata_key(key)
}

fn is_preview_artifact_metadata_key(key: &str) -> bool {
    matches!(
        key,
        "id" | "slug" | "kind" | "assigned_number" | "predicted_number"
    )
}

fn max_assigned_number_in_base_inner(
    repo_root: &Path,
    base_ref: &str,
    kind: &ArtifactKind,
    no_lazy_fetch: bool,
) -> anyhow::Result<Option<u32>> {
    // PROB-060 Phase 0b SEC-1 [CWE-88]: harden ref input. `base_ref` flows
    // verbatim to `git ls-tree <ref> ...` and `git show <ref>:<path>` —
    // a leading-dash ref would be parsed as a git option.
    validate_git_ref(base_ref).with_context(|| {
        format!(
            "max_assigned_number_in_base: invalid base_ref {:?}",
            redact_ref(base_ref)
        )
    })?;
    let kind_dir = kind.dir_name();
    if kind_dir.is_empty() || kind_dir.contains('/') || kind_dir.contains("..") {
        anyhow::bail!("max_assigned_number_in_base: invalid kind_dir {kind_dir:?}");
    }
    let path_arg = format!(".forgeplan/{kind_dir}/");

    let mut ls_command = Command::new("git");
    ls_command
        .args(["ls-tree", "-r", "--name-only", base_ref, &path_arg])
        .current_dir(repo_root);
    if no_lazy_fetch {
        ls_command
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_REPLACE_OBJECTS", "1");
    }
    let ls_output = ls_command
        .output()
        .map_err(|e| anyhow::anyhow!("git ls-tree spawn failed: {e}"))?;

    if !ls_output.status.success() {
        let stderr = String::from_utf8_lossy(&ls_output.stderr);
        let stderr = stderr.trim();
        // "ref does not exist on this clone" is a valid empty-base state.
        if stderr.contains("Not a valid object name")
            || stderr.contains("unknown revision")
            || stderr.contains("does not exist")
        {
            return Ok(None);
        }
        anyhow::bail!("git ls-tree failed: {stderr}");
    }

    let stdout = String::from_utf8_lossy(&ls_output.stdout);
    let mut max: Option<u32> = None;

    for line in stdout.lines() {
        let path = line.trim();
        if path.is_empty() || !path.ends_with(".md") {
            continue;
        }

        // Read blob from base.
        let mut show_command = Command::new("git");
        show_command
            .args(["show", &format!("{base_ref}:{path}")])
            .current_dir(repo_root);
        if no_lazy_fetch {
            show_command
                .env("GIT_NO_LAZY_FETCH", "1")
                .env("GIT_ALLOW_PROTOCOL", "")
                .env("GIT_NO_REPLACE_OBJECTS", "1");
        }
        let show_output = show_command
            .output()
            .map_err(|e| anyhow::anyhow!("git show {path} spawn failed: {e}"))?;

        if !show_output.status.success() {
            // ls-tree said it exists; show failed = real corruption.
            let stderr = String::from_utf8_lossy(&show_output.stderr);
            anyhow::bail!(
                "git show {}:{path} failed: {}",
                redact_ref(base_ref),
                stderr.trim()
            );
        }

        let content = String::from_utf8_lossy(&show_output.stdout);
        let (fm, _body) = match parse_frontmatter(&content) {
            Ok(parts) => parts,
            Err(e) => {
                // Don't block CI on one bad file. Surface it but skip.
                eprintln!(
                    "max_assigned_number_in_base: skipping {path}: frontmatter parse failed: {e}"
                );
                continue;
            }
        };

        if let Some(n) = assigned_number_from_frontmatter(&fm) {
            max = Some(max.map_or(n, |cur| cur.max(n)));
        }
    }

    Ok(max)
}

/// Get the ORIG_HEAD ref (set after git pull/merge/rebase).
/// Returns None if ORIG_HEAD doesn't exist (no recent merge).
pub fn orig_head(repo_root: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--verify", "ORIG_HEAD"])
        .current_dir(repo_root)
        .output()
        .ok()?;

    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A throwaway repo — environment-independent: these tests must pass
    /// from a vendored source tree or a scratch dir, not only inside the
    /// ForgePlan checkout (the old `Path::new(".")` form flaked when the
    /// build ran outside a repo).
    fn fixture_git() -> Command {
        let mut command = Command::new("git");
        command.env("GIT_CONFIG_NOSYSTEM", "1").env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        );
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG",
        ] {
            command.env_remove(variable);
        }
        for (key, _) in std::env::vars_os() {
            if key == "GIT_CONFIG_COUNT"
                || key == "GIT_CONFIG_PARAMETERS"
                || key.to_string_lossy().starts_with("GIT_CONFIG_KEY_")
                || key.to_string_lossy().starts_with("GIT_CONFIG_VALUE_")
            {
                command.env_remove(key);
            }
        }
        command
    }

    fn temp_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let out = fixture_git()
                .args(args)
                .current_dir(tmp.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        // Persist the identity locally: subsequent run_git calls do not pass
        // `-c`, so a bare CI runner without a global user.name would fail on
        // the second commit.
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        run(&["commit", "-qm", "init", "--allow-empty"]);
        tmp
    }

    #[test]
    fn head_commit_hash_returns_7_chars() {
        let repo = temp_repo();
        let hash = head_commit_hash(repo.path());
        assert!(hash.is_some(), "should find HEAD in git repo");
        let h = hash.unwrap();
        assert!(
            h.len() >= 7 && h.len() <= 12,
            "short hash should be 7-12 chars, got {}",
            h.len()
        );
    }

    #[test]
    fn head_commit_hash_returns_none_for_non_repo() {
        let tmp = TempDir::new().unwrap();
        let hash = head_commit_hash(tmp.path());
        assert!(hash.is_none());
    }

    #[test]
    fn changed_artifact_files_no_diff() {
        // HEAD..HEAD = no changes
        let repo = temp_repo();
        let files = changed_artifact_files(repo.path(), "HEAD");
        assert!(files.is_ok());
        assert!(files.unwrap().is_empty());
    }

    #[test]
    fn changed_artifact_files_reports_both_paths_of_a_rename() {
        let old_path = ".forgeplan/notes/NOTE-001-before.md";
        let new_path = ".forgeplan/notes/NOTE-001-after.md";
        let repo = init_repo_with_files(&[(old_path, "---\nid: NOTE-001\n---\nSame body.\n")]);
        run_git(repo.path(), &["config", "diff.renames", "true"]);
        std::fs::rename(repo.path().join(old_path), repo.path().join(new_path)).unwrap();
        run_git(repo.path(), &["add", "-A"]);
        run_git(repo.path(), &["commit", "-q", "-m", "move source"]);

        let files = changed_artifact_files(repo.path(), "HEAD~1").unwrap();
        let mut paths = files
            .iter()
            .map(|file| (file.status, file.path.as_str()))
            .collect::<Vec<_>>();
        paths.sort_unstable();
        assert_eq!(paths, vec![('A', new_path), ('D', old_path)]);
    }

    #[test]
    fn changed_artifact_files_preserves_unicode_and_tab_paths() {
        let old = ".forgeplan/notes/старый\tfile.md";
        let new = ".forgeplan/notes/новый\tfile.md";
        let repo = init_repo_with_files(&[(old, "---\nid: NOTE-001\n---\nbody\n")]);
        std::fs::rename(repo.path().join(old), repo.path().join(new)).unwrap();
        run_git(repo.path(), &["add", "-A"]);
        run_git(repo.path(), &["commit", "-q", "-m", "rename"]);
        let files = changed_artifact_files(repo.path(), "HEAD~1").unwrap();
        assert!(
            files
                .iter()
                .any(|file| file.status == 'D' && file.path == old)
        );
        assert!(
            files
                .iter()
                .any(|file| file.status == 'A' && file.path == new)
        );
    }

    #[test]
    fn changed_artifact_files_accepts_standard_git_revision_expressions() {
        let path = ".forgeplan/notes/note.md";
        let repo = init_repo_with_files(&[(path, "initial")]);
        for body in ["one", "two", "three"] {
            std::fs::write(repo.path().join(path), body).unwrap();
            run_git(repo.path(), &["add", path]);
            run_git(repo.path(), &["commit", "-q", "-m", body]);
        }
        run_git(repo.path(), &["tag", "stable"]);
        for revision in ["HEAD^", "stable^0", "dev~2^"] {
            let files = changed_artifact_files(repo.path(), revision).unwrap();
            if revision == "stable^0" {
                assert!(files.is_empty());
            } else {
                assert!(
                    files
                        .iter()
                        .any(|file| file.status == 'M' && file.path == path)
                );
            }
        }
    }

    #[test]
    fn changed_artifact_files_refuses_revision_options_and_ranges() {
        let repo = temp_repo();
        assert!(changed_artifact_files(repo.path(), "--output=/tmp/unsafe").is_err());
        assert!(changed_artifact_files(repo.path(), "HEAD~1..HEAD").is_err());
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "APFS rejects non-UTF-8 filenames with EILSEQ"
    )]
    fn changed_artifact_files_refuses_non_utf8_paths() {
        use std::os::unix::ffi::OsStrExt;
        let repo = temp_repo();
        let dir = repo.path().join(".forgeplan/notes");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(std::ffi::OsStr::from_bytes(b"bad-\xff.md"));
        std::fs::write(&path, b"body").unwrap();
        run_git(repo.path(), &["add", "-A"]);
        run_git(repo.path(), &["commit", "-q", "-m", "non utf8"]);
        assert!(changed_artifact_files(repo.path(), "HEAD~1").is_err());
    }

    // PROB-060 / SPEC-005 Phase 1.3 — slug_exists_in_filenames pure function.

    #[test]
    fn slug_exists_post_merge_form() {
        let files = vec![
            "PRD-074-auth-system.md".to_string(),
            "PRD-001-something-else.md".to_string(),
        ];
        assert!(slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn slug_exists_pre_merge_form() {
        let files = vec!["prd-auth-system.md".to_string()];
        assert!(slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn slug_exists_case_insensitive() {
        let files = vec!["PRD-AUTH-SYSTEM.md".to_string()];
        assert!(slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn slug_does_not_exist_substring_only() {
        // Slug "prd-auth" should NOT match "PRD-074-auth-system.md"
        // (suffix "auth" is prefix of "auth-system", but our matcher
        // requires exact suffix match).
        let files = vec!["PRD-074-auth-system.md".to_string()];
        assert!(!slug_exists_in_filenames("prd-auth", &files));
    }

    #[test]
    fn slug_does_not_exist_different_kind() {
        // Slug "prd-auth-system" should NOT match "RFC-001-auth-system.md"
        let files = vec!["RFC-001-auth-system.md".to_string()];
        assert!(!slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn slug_does_not_exist_empty_list() {
        assert!(!slug_exists_in_filenames("prd-auth-system", &[]));
    }

    #[test]
    fn slug_does_not_exist_no_match() {
        let files = vec!["PRD-074-rate-limit.md".to_string()];
        assert!(!slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn slug_with_invalid_form_returns_false() {
        // No dash → invalid, returns false (no panic).
        assert!(!slug_exists_in_filenames("invalid", &["x.md".to_string()]));
        // Empty kind → invalid
        assert!(!slug_exists_in_filenames("-suffix", &["x.md".to_string()]));
        // Empty suffix → invalid
        assert!(!slug_exists_in_filenames("prd-", &["x.md".to_string()]));
    }

    #[test]
    fn slug_post_merge_does_not_match_when_middle_not_digits() {
        // "PRD-FOO-auth-system.md" — middle "FOO" not digits → no match.
        let files = vec!["PRD-FOO-auth-system.md".to_string()];
        assert!(!slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn slug_post_merge_handles_multi_digit_numbers() {
        let files = vec![
            "PRD-1-x.md".to_string(),
            "PRD-9999-x.md".to_string(),
            "PRD-12345-x.md".to_string(),
        ];
        // Each individually matches "prd-x".
        assert!(slug_exists_in_filenames("prd-x", &files));
    }

    #[test]
    fn slug_exists_with_multi_segment_suffix() {
        // Multi-hyphen suffix: "prd-auth-system-v2-rollout"
        let files = vec!["PRD-074-auth-system-v2-rollout.md".to_string()];
        assert!(slug_exists_in_filenames(
            "prd-auth-system-v2-rollout",
            &files
        ));
        // And doesn't match a shorter slug that's a prefix of the suffix.
        assert!(!slug_exists_in_filenames("prd-auth-system", &files));
    }

    #[test]
    fn artifact_filenames_in_origin_dev_soft_fails_on_non_git_dir() {
        let tmp = TempDir::new().unwrap();
        // Soft fail: empty Vec (the function no longer returns Result).
        let files = artifact_filenames_in_origin_dev(tmp.path(), "prds");
        assert!(files.is_empty());
    }

    #[test]
    fn artifact_filenames_in_origin_dev_returns_filenames_from_real_fixture() {
        use std::process::Command;

        let stage = std::env::var("FORGEPLAN_GIT_FIXTURE_STAGE").ok();
        if stage.as_deref() == Some("clean") {
            // The final test process runs only after a preceding child with
            // deliberately contaminated Git variables has explicitly
            // removed them from its Command environment.
        } else if stage.as_deref() == Some("contaminated") {
            let output = Command::new(std::env::current_exe().expect("current test executable"))
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", std::env::var_os("HOME").unwrap_or_default())
                .env("TMPDIR", std::env::var_os("TMPDIR").unwrap_or_default())
                .args([
                    "--exact",
                    "git::tests::artifact_filenames_in_origin_dev_returns_filenames_from_real_fixture",
                    "--nocapture",
                ])
                .env("FORGEPLAN_GIT_FIXTURE_STAGE", "clean")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ALLOW_PROTOCOL", "file")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .output()
                .expect("run clean isolated fixture test");
            assert!(
                output.status.success(),
                "clean fixture child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "clean fixture child did not run exactly one test: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        } else {
            let tmp = TempDir::new().unwrap();
            let decoy_dir = tmp.path().join("decoy.git");
            let decoy_work = tmp.path().join("decoy-work");
            let global_config = tmp.path().join("global.gitconfig");
            let st = fixture_git()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
                .args(["init", "--bare", "--quiet"])
                .arg(&decoy_dir)
                .status()
                .expect("initialize decoy git repository");
            assert!(st.success(), "initialize decoy git repository");
            std::fs::create_dir(&decoy_work).unwrap();
            std::fs::write(&global_config, "[core]\n\tquotePath = true\n").unwrap();

            let output = Command::new(std::env::current_exe().expect("current test executable"))
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", std::env::var_os("HOME").unwrap_or_default())
                .env("TMPDIR", std::env::var_os("TMPDIR").unwrap_or_default())
                .args([
                    "--exact",
                    "git::tests::artifact_filenames_in_origin_dev_returns_filenames_from_real_fixture",
                    "--nocapture",
                ])
                .env("FORGEPLAN_GIT_FIXTURE_STAGE", "contaminated")
                .env("FORGEPLAN_GIT_FIXTURE_DECOY_DIR", &decoy_dir)
                .env("FORGEPLAN_GIT_FIXTURE_DECOY_WORK", &decoy_work)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ALLOW_PROTOCOL", "file")
                .env("GIT_DIR", &decoy_dir)
                .env("GIT_WORK_TREE", &decoy_work)
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "core.quotePath")
                .env("GIT_CONFIG_VALUE_0", "true")
                .env("GIT_CONFIG_KEY_1", "core.bare")
                .env("GIT_CONFIG_VALUE_1", "true")

                .env("GIT_CONFIG_PARAMETERS", "'core.filemode=false'")
                .env("GIT_CONFIG_GLOBAL", &global_config)
                .output()
                .expect("run isolated git fixture test");
            assert!(
                output.status.success(),
                "isolated git fixture child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "contaminated child did not run exactly one test: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let tmp = TempDir::new().unwrap();
        let origin_dir = tmp.path().join("origin.git");
        let work_dir = tmp.path().join("work");

        // Bare origin. Fixture setup and the clean child test process each
        // receive explicit Git environment rather than mutating this process.
        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["init", "--bare", "--quiet", "--initial-branch=dev"])
            .arg(&origin_dir)
            .status()
            .expect("git init bare");
        assert!(st.success(), "init bare");

        // Working clone.
        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["clone", "--quiet"])
            .arg(&origin_dir)
            .arg(&work_dir)
            .status()
            .expect("git clone");
        assert!(st.success(), "clone");

        // Configure user and permit only the local file transport needed by
        // this fixture.
        for (k, v) in [
            ("user.email", "test@test.local"),
            ("user.name", "Test"),
            ("protocol.file.allow", "always"),
        ] {
            fixture_git()
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
                .args(["config", k, v])
                .current_dir(&work_dir)
                .status()
                .ok();
        }

        // Create the fixture artifact and commit.
        let prds_dir = work_dir.join(".forgeplan/prds");
        std::fs::create_dir_all(&prds_dir).unwrap();
        std::fs::write(
            prds_dir.join("PRD-074-auth-system.md"),
            "---\nid: PRD-074\n---\n",
        )
        .unwrap();
        std::fs::write(prds_dir.join("prd-rate-limit.md"), "---\nid: x\n---\n").unwrap();

        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["add", "."])
            .current_dir(&work_dir)
            .status()
            .unwrap();
        assert!(st.success(), "git add");

        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["commit", "--quiet", "-m", "fixture"])
            .current_dir(&work_dir)
            .status()
            .unwrap();
        assert!(st.success(), "git commit");

        // Push to dev (origin's HEAD is dev since we set initial-branch).
        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["push", "--quiet", "origin", "dev"])
            .current_dir(&work_dir)
            .status()
            .unwrap();
        assert!(st.success(), "git push");

        // `git push` updates origin/dev locally through the fetch refspec, so
        // delete that tracking ref and prove the tested call must fetch it.
        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["update-ref", "-d", "refs/remotes/origin/dev"])
            .current_dir(&work_dir)
            .status()
            .unwrap();
        assert!(st.success(), "delete origin/dev after the fixture push");

        let st = fixture_git()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .args(["show-ref", "--verify", "--quiet", "refs/remotes/origin/dev"])
            .current_dir(&work_dir)
            .status()
            .unwrap();
        assert_eq!(
            st.code(),
            Some(1),
            "origin/dev must be absent before the tested call fetches it"
        );

        // Exercise the function under test. Its fetch is necessary to resolve
        // origin/dev and produce these two filenames.
        let files = artifact_filenames_in_origin_dev(&work_dir, "prds");
        assert!(
            files.iter().any(|f| f == "PRD-074-auth-system.md"),
            "expected PRD-074 in result, got {files:?}"
        );
        assert!(
            files.iter().any(|f| f == "prd-rate-limit.md"),
            "expected prd-rate-limit in result, got {files:?}"
        );

        assert_eq!(files.len(), 2, "expected exactly 2 files, got {files:?}");

        // And the slug check works on this real result.
        assert!(slug_exists_in_filenames("prd-auth-system", &files));
        assert!(slug_exists_in_filenames("prd-rate-limit", &files));
        assert!(!slug_exists_in_filenames("prd-other-thing", &files));
    }

    #[test]
    fn slug_exists_post_merge_case_insensitive() {
        // Audit M2/H3 fix: post-merge match must also be case-insensitive.
        // Pre-fix: filename "prd-074-auth-system.md" (all lowercase) wouldn't
        // match against post_prefix "PRD-".
        let files = vec!["prd-074-auth-system.md".to_string()];
        assert!(slug_exists_in_filenames("prd-auth-system", &files));
    }

    // Cross-phase security audit L1 — runtime path-traversal guard
    // (replacing previous debug_assert! which was stripped from release).

    #[test]
    fn audit_l1_kind_dir_with_slash_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let result = artifact_filenames_in_origin_dev(tmp.path(), "../etc");
        assert!(result.is_empty(), "path-traversal must be rejected");
    }

    #[test]
    fn audit_l1_kind_dir_with_dotdot_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let result = artifact_filenames_in_origin_dev(tmp.path(), "..");
        assert!(result.is_empty());
        let result = artifact_filenames_in_origin_dev(tmp.path(), "prds/..");
        assert!(result.is_empty());
    }

    #[test]
    fn audit_l1_kind_dir_empty_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let result = artifact_filenames_in_origin_dev(tmp.path(), "");
        assert!(result.is_empty());
    }

    // PROB-060 Phase 0b — max_assigned_number_in_base tests.

    /// Helper: init a git repo with one commit on `dev` containing the
    /// given (path, content) pairs. Always seeds at least a placeholder
    /// file so the initial commit succeeds even when `files` is empty.
    fn init_repo_with_files(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = TempDir::new().unwrap();
        let work = tmp.path();
        run_git(work, &["init", "--quiet", "--initial-branch=dev"]);
        run_git(work, &["config", "user.email", "test@local"]);
        run_git(work, &["config", "user.name", "Test"]);
        std::fs::write(work.join(".gitkeep"), "").unwrap();
        for (rel, content) in files {
            let path = work.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        run_git(work, &["add", "."]);
        run_git(work, &["commit", "--quiet", "-m", "fixture"]);
        tmp
    }

    #[test]
    fn preview_commit_numbering_reads_nested_workspace_blobs_from_selected_tree() {
        let nested = ".forgeplan/prds/Проба With Space.md";
        let repo = init_repo_with_files(&[
            (".forgeplan/prds/root.md", "---\nassigned_number: 91\n---\n"),
            (
                "nested/.forgeplan/prds/Проба With Space.md",
                "---\nassigned_number: 7\n---\n",
            ),
            (
                "sibling/.forgeplan/prds/sibling.md",
                "---\nassigned_number: 43\n---\n",
            ),
        ]);
        let selected_base = String::from_utf8_lossy(
            &local_preview_git_command(repo.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .trim()
        .to_owned();

        assert_eq!(
            max_assigned_number_in_commit(repo.path(), &selected_base, &ArtifactKind::Prd).unwrap(),
            Some(91),
            "repository root numbering must remain unchanged"
        );

        let nested_root = repo.path().join("nested");
        std::fs::write(nested_root.join(nested), "---\nassigned_number: 99\n---\n").unwrap();
        assert_eq!(
            max_assigned_number_in_commit(&nested_root, &selected_base, &ArtifactKind::Prd)
                .unwrap(),
            Some(7),
            "preview must read the selected commit, not the live nested file"
        );
        let sibling_root = repo.path().join("sibling");
        assert_eq!(
            max_assigned_number_in_commit(&sibling_root, &selected_base, &ArtifactKind::Prd)
                .unwrap(),
            Some(43),
            "sibling workspace numbering must not leak into the nested floor"
        );
    }

    #[cfg(unix)]
    #[test]
    fn committed_git_filenames_preserve_literal_backslashes() {
        let repo = init_repo_with_files(&[(
            ".forgeplan/prds/odd\\prd-new.md",
            "---\nassigned_number: 1\n---\n",
        )]);
        let commit =
            String::from_utf8_lossy(&fixture_git_output(repo.path(), &["rev-parse", "HEAD"]))
                .trim()
                .to_owned();

        assert_eq!(
            artifact_filenames_in_commit(repo.path(), &commit, "prds").unwrap(),
            vec!["odd\\prd-new.md"]
        );
    }

    #[test]
    fn local_origin_dev_requires_exact_tracking_ref_and_commit_object() {
        let repo =
            init_repo_with_files(&[(".forgeplan/prds/base.md", "---\nassigned_number: 1\n---\n")]);
        let work = repo.path();
        let initial_commit =
            String::from_utf8_lossy(&fixture_git_output(work, &["rev-parse", "HEAD"]))
                .trim()
                .to_owned();

        run_git(work, &["tag", "refs/remotes/origin/dev", &initial_commit]);
        assert_eq!(
            resolve_local_origin_dev_commit(work).unwrap(),
            None,
            "a same-named tag cannot stand in for an absent tracking ref"
        );
        assert!(
            resolve_local_commit(work, "origin/dev").is_err(),
            "the default shorthand must not DWIM to a tag"
        );

        let tracking_commit = commit_files(
            work,
            &[(".forgeplan/prds/next.md", "---\nassigned_number: 2\n---\n")],
            "tracking target",
        );
        run_git(
            work,
            &["update-ref", "refs/remotes/origin/dev", &tracking_commit],
        );
        assert_eq!(
            resolve_local_origin_dev_commit(work).unwrap(),
            Some(tracking_commit.clone()),
            "the exact tracking ref OID must be peeled and selected over the tag"
        );
        assert_eq!(
            resolve_local_commit(work, "origin/dev").unwrap(),
            tracking_commit
        );

        run_git(work, &["update-ref", "-d", "refs/remotes/origin/dev"]);
        run_git(
            work,
            &[
                "symbolic-ref",
                "refs/remotes/origin/dev",
                "refs/remotes/origin/missing",
            ],
        );
        assert!(
            resolve_local_origin_dev_commit(work).is_err(),
            "a dangling exact symbolic ref is broken, not absent"
        );
        run_git(
            work,
            &["symbolic-ref", "--delete", "refs/remotes/origin/dev"],
        );
        let blob_oid =
            String::from_utf8_lossy(&fixture_git_output(work, &["rev-parse", "HEAD:.gitkeep"]))
                .trim()
                .to_owned();
        run_git(work, &["update-ref", "refs/remotes/origin/dev", &blob_oid]);
        assert!(
            resolve_local_origin_dev_commit(work).is_err(),
            "an exact tracking ref to a non-commit object is broken, not absent"
        );
    }

    // ── #360 / PRD-082 FR-001: ground-truth delta between two commits ────

    /// Helper: run a git subcommand in `work`, asserting success.
    fn run_git(work: &Path, args: &[&str]) {
        let output = local_preview_git_command(work)
            .env("HOME", work.join(".fixture-home"))
            .env("GIT_CONFIG_GLOBAL", work.join(".fixture-home/config"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn fixture_git_output(work: &Path, args: &[&str]) -> Vec<u8> {
        let output = local_preview_git_command(work)
            .env("HOME", work.join(".fixture-home"))
            .env("GIT_CONFIG_GLOBAL", work.join(".fixture-home/config"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    /// Helper: write `files` and commit them, returning the new HEAD sha.
    fn commit_files(work: &Path, files: &[(&str, &str)], msg: &str) -> String {
        for (rel, content) in files {
            let p = work.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, content).unwrap();
        }
        run_git(work, &["add", "."]);
        run_git(work, &["commit", "--quiet", "-m", msg]);
        String::from_utf8_lossy(&fixture_git_output(work, &["rev-parse", "HEAD"]))
            .trim()
            .to_owned()
    }

    #[test]
    fn changed_paths_between_lists_files_changed_in_a_commit() {
        let tmp = init_repo_with_files(&[("src/a.rs", "fn a() {}\n")]);
        let work = tmp.path();
        let base = head_commit_hash(work).expect("base HEAD");
        let result = commit_files(
            work,
            &[("src/b.rs", "fn b() {}\n"), ("src/a.rs", "fn a2() {}\n")],
            "second",
        );

        let mut paths = changed_paths_between(work, &base, &result).expect("diff must succeed");
        paths.sort();
        assert_eq!(paths, vec!["src/a.rs".to_string(), "src/b.rs".to_string()]);
    }

    #[test]
    fn changed_paths_between_returns_empty_for_identical_commits() {
        // The #360 case: an EvidencePack claims code work, tests are green,
        // and the delta is empty. This function must report that honestly —
        // an empty vector, not an error and not a silent pass.
        let tmp = init_repo_with_files(&[("src/a.rs", "fn a() {}\n")]);
        let work = tmp.path();
        let sha = head_commit_hash(work).expect("HEAD");

        let paths = changed_paths_between(work, &sha, &sha).expect("same-sha diff must succeed");
        assert!(
            paths.is_empty(),
            "identical commits must yield an empty delta, got {paths:?}"
        );
    }

    #[test]
    fn changed_paths_between_uses_merge_base_for_a_non_ancestor_base() {
        // Audit F1 (MAJOR): base is NOT an ancestor of result (dev advanced
        // during the task). The two-endpoint 'git diff base result' would also
        // report shared.rs (changed only on base's own line) and the gate would
        // credit it as satisfied. --merge-base must report ONLY result's work.
        let tmp = init_repo_with_files(&[("shared.rs", "v1\n"), ("keep.rs", "k\n")]);
        let work = tmp.path();

        // result branch off the initial commit: touches only worker.rs.
        run_git(work, &["checkout", "--quiet", "-b", "feat"]);
        let result = commit_files(work, &[("worker.rs", "w\n")], "work on feat");

        // base line advances independently, changing shared.rs.
        run_git(work, &["checkout", "--quiet", "dev"]);
        let base = commit_files(work, &[("shared.rs", "v2\n")], "dev moves ahead");

        // base is not an ancestor of result.
        assert!(
            !std::process::Command::new("git")
                .args(["merge-base", "--is-ancestor", &base, &result])
                .current_dir(work)
                .status()
                .unwrap()
                .success(),
            "precondition: base must not be an ancestor of result"
        );

        let paths = changed_paths_between(work, &base, &result).expect("diff must succeed");
        assert_eq!(
            paths,
            vec!["worker.rs".to_string()],
            "only result's work since the fork must count, not base-side changes; got {paths:?}"
        );
    }

    #[test]
    fn changed_paths_between_returns_non_ascii_paths_verbatim() {
        // Audit F2: without -z / quotepath handling a Cyrillic filename comes
        // back C-octal-escaped and quoted, breaking the exact-string compare
        // downstream. This repo's docs/notes are Russian, so the trigger is real.
        let tmp = init_repo_with_files(&[("keep.rs", "k\n")]);
        let work = tmp.path();
        let base = head_commit_hash(work).expect("base");
        let result = commit_files(work, &[("docs-Разбор.md", "x\n")], "cyrillic path");

        let paths = changed_paths_between(work, &base, &result).expect("diff must succeed");
        assert_eq!(
            paths,
            vec!["docs-Разбор.md".to_string()],
            "a non-ASCII path must come back raw (not octal-escaped/quoted); got {paths:?}"
        );
    }

    #[test]
    fn changed_paths_between_rejects_option_like_ref() {
        // CWE-88: a ref starting with '-' would be parsed by git as a CLI
        // option. Must be refused before the process is spawned.
        let tmp = init_repo_with_files(&[]);
        let err = changed_paths_between(tmp.path(), "--output=/tmp/pwn", "HEAD")
            .expect_err("option-like base ref must be rejected");
        assert!(
            format!("{err}").contains("invalid base ref"),
            "error must name which ref was bad, got: {err}"
        );
    }

    #[test]
    fn changed_paths_between_rejects_range_ref() {
        // `a..b` would smuggle a second revision past the argument boundary.
        let tmp = init_repo_with_files(&[]);
        let err = changed_paths_between(tmp.path(), "HEAD", "dev..main")
            .expect_err("range-shaped result ref must be rejected");
        assert!(
            format!("{err}").contains("invalid result ref"),
            "error must name which ref was bad, got: {err}"
        );
    }

    #[test]
    fn changed_paths_between_errors_on_unknown_ref() {
        // A well-formed but nonexistent sha must surface git's own complaint,
        // not be swallowed into an empty delta — otherwise a typo'd base_sha
        // would read as "nothing changed" and pass the gate.
        let tmp = init_repo_with_files(&[("src/a.rs", "fn a() {}\n")]);
        let sha = head_commit_hash(tmp.path()).expect("HEAD");
        let err =
            changed_paths_between(tmp.path(), "deadbeefdeadbeefdeadbeefdeadbeef12345678", &sha)
                .expect_err("unknown base sha must error, never read as an empty delta");
        let msg = format!("{err}");
        assert!(
            msg.contains("git diff") && msg.contains("failed"),
            "error must surface git's stderr, got: {msg}"
        );
    }

    #[test]
    fn max_assigned_number_empty_repo_returns_none() {
        let tmp = init_repo_with_files(&[]);
        let max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Prd).unwrap();
        assert_eq!(max, None);
    }

    #[test]
    fn max_assigned_number_single_artifact() {
        let tmp = init_repo_with_files(&[(
            ".forgeplan/prds/prd-auth-system.md",
            "---\nslug: prd-auth-system\nassigned_number: 73\n---\n\nBody.\n",
        )]);
        let max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Prd).unwrap();
        assert_eq!(max, Some(73));
    }

    #[test]
    fn max_assigned_number_multiple_takes_max() {
        let tmp = init_repo_with_files(&[
            (
                ".forgeplan/prds/prd-a.md",
                "---\nslug: prd-a\nassigned_number: 70\n---\n\n",
            ),
            (
                ".forgeplan/prds/prd-b.md",
                "---\nslug: prd-b\nassigned_number: 73\n---\n\n",
            ),
            (
                ".forgeplan/prds/prd-c.md",
                "---\nslug: prd-c\nassigned_number: 71\n---\n\n",
            ),
        ]);
        let max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Prd).unwrap();
        assert_eq!(max, Some(73));
    }

    #[test]
    fn max_assigned_number_skips_null_assigned() {
        let tmp = init_repo_with_files(&[
            (
                ".forgeplan/prds/prd-a.md",
                "---\nslug: prd-a\nassigned_number: 73\n---\n\n",
            ),
            (
                ".forgeplan/prds/prd-b.md",
                "---\nslug: prd-b\nassigned_number: null\n---\n\n",
            ),
        ]);
        let max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Prd).unwrap();
        assert_eq!(max, Some(73));
    }

    #[test]
    fn max_assigned_number_unknown_ref_returns_none() {
        let tmp = init_repo_with_files(&[]);
        let max =
            max_assigned_number_in_base(tmp.path(), "this-ref-does-not-exist", &ArtifactKind::Prd)
                .unwrap();
        assert_eq!(max, None);
    }

    #[test]
    fn max_assigned_number_per_kind_isolation() {
        let tmp = init_repo_with_files(&[
            (
                ".forgeplan/prds/prd-x.md",
                "---\nslug: prd-x\nassigned_number: 73\n---\n\n",
            ),
            (
                ".forgeplan/rfcs/rfc-y.md",
                "---\nslug: rfc-y\nassigned_number: 8\n---\n\n",
            ),
        ]);
        let prd_max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Prd).unwrap();
        let rfc_max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Rfc).unwrap();
        assert_eq!(prd_max, Some(73));
        assert_eq!(rfc_max, Some(8));
    }

    // PROB-060 Phase 0b SEC-1 [CWE-88] — validate_git_ref tests.

    #[test]
    fn validate_git_ref_rejects_empty() {
        assert!(validate_git_ref("").is_err());
    }

    #[test]
    fn validate_git_ref_rejects_leading_dash() {
        assert!(validate_git_ref("-x").is_err());
        assert!(validate_git_ref("--flag").is_err());
        assert!(validate_git_ref("--upload-pack=evil").is_err());
        assert!(validate_git_ref("--output=/tmp/x").is_err());
    }

    #[test]
    fn validate_git_ref_accepts_common_refs() {
        assert!(validate_git_ref("dev").is_ok());
        assert!(validate_git_ref("main").is_ok());
        assert!(validate_git_ref("HEAD").is_ok());
        assert!(validate_git_ref("origin/dev").is_ok());
        assert!(validate_git_ref("origin/main").is_ok());
        assert!(validate_git_ref("feat/foo-bar").is_ok());
        assert!(validate_git_ref("release/v1.2.3").is_ok());
        assert!(validate_git_ref("v0.29.0").is_ok());
        // Full SHA.
        assert!(validate_git_ref("e11d3fc1234567890abcdef1234567890abcdef1").is_ok());
    }

    #[test]
    fn validate_git_ref_rejects_double_dot() {
        assert!(validate_git_ref("dev..main").is_err());
        assert!(validate_git_ref("..").is_err());
    }

    #[test]
    fn validate_git_ref_rejects_revision_modifiers() {
        assert!(validate_git_ref("dev@{1}").is_err());
        assert!(validate_git_ref("HEAD^{tree}").is_err());
        assert!(validate_git_ref("HEAD~1").is_err());
        assert!(validate_git_ref("HEAD^").is_err());
    }

    #[test]
    fn validate_git_ref_rejects_special_chars() {
        assert!(validate_git_ref("dev:path").is_err());
        assert!(validate_git_ref("foo bar").is_err());
        assert!(validate_git_ref("foo*").is_err());
        assert!(validate_git_ref("foo?").is_err());
        assert!(validate_git_ref("foo[1]").is_err());
        assert!(validate_git_ref("foo\\bar").is_err());
        assert!(validate_git_ref("foo'evil").is_err());
        assert!(validate_git_ref("foo\"evil").is_err());
    }

    #[test]
    fn validate_git_ref_rejects_control_chars() {
        assert!(validate_git_ref("foo\nbar").is_err());
        assert!(validate_git_ref("foo\tbar").is_err());
        assert!(validate_git_ref("foo\rbar").is_err());
        assert!(validate_git_ref("foo\x00bar").is_err());
        assert!(validate_git_ref("foo\x7Fbar").is_err());
    }

    #[test]
    fn validate_git_ref_rejects_leading_non_alnum() {
        assert!(validate_git_ref("/dev").is_err());
        assert!(validate_git_ref(".dev").is_err());
        assert!(validate_git_ref("_dev").is_err());
    }

    #[test]
    fn max_assigned_number_in_base_rejects_malicious_ref() {
        // CWE-88: ensure validation kicks in before the binary spawns git.
        let tmp = init_repo_with_files(&[]);
        let err = max_assigned_number_in_base(tmp.path(), "--upload-pack=evil", &ArtifactKind::Prd);
        assert!(err.is_err(), "leading-dash ref must be rejected");
        let err = max_assigned_number_in_base(tmp.path(), "dev..main", &ArtifactKind::Prd);
        assert!(err.is_err(), "range refs must be rejected");
    }

    // PROB-060 Phase 0b Round 2 [SEC-5 CWE-200] — path/ref redaction.

    #[test]
    fn redact_path_returns_relative_for_workspace_subpath() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        let nested = workspace.join(".forgeplan/prds/PRD-001-x.md");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, "---\n---\n").unwrap();
        let red = redact_path(workspace, &nested);
        assert_eq!(red, ".forgeplan/prds/PRD-001-x.md");
    }

    #[test]
    fn redact_path_returns_filename_only_for_outside() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path();
        // A path that is NOT a child of `workspace`.
        let outside = std::path::Path::new("/etc/passwd");
        let red = redact_path(workspace, outside);
        assert_eq!(red, "passwd");
    }

    #[test]
    fn redact_ref_short_passes_through() {
        assert_eq!(redact_ref("dev"), "dev");
        assert_eq!(redact_ref("origin/dev"), "origin/dev");
    }

    #[test]
    fn redact_ref_long_truncates() {
        let long = "a".repeat(80);
        let red = redact_ref(&long);
        assert!(red.ends_with("..."));
        assert_eq!(red.len(), 40);
    }

    #[test]
    fn max_assigned_number_skips_unparseable_frontmatter() {
        let tmp = init_repo_with_files(&[
            (
                ".forgeplan/prds/prd-good.md",
                "---\nslug: prd-good\nassigned_number: 50\n---\n\n",
            ),
            (".forgeplan/prds/prd-bad.md", "no frontmatter here\n"),
        ]);
        let max = max_assigned_number_in_base(tmp.path(), "dev", &ArtifactKind::Prd).unwrap();
        assert_eq!(max, Some(50));
    }
}
