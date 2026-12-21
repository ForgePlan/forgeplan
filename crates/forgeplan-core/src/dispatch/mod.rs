//! Orchestrator dispatcher — converts a list of artifact candidates into
//! a parallel-safe work plan for N sub-agents (PRD-057 Inc 4).
//!
//! The algorithm is intentionally simple for the 2–5 agent target scale:
//!
//! 1. Filter candidates whose ID is in the active-claim set (another agent
//!    is already working on it).
//! 2. Compute pairwise **file-set Jaccard overlap** — artifacts that reach
//!    `overlap_threshold` are marked as conflicting and deferred to serial
//!    work rather than assigned to another worker's bucket.
//! 3. Greedy least-loaded bucket packing in the candidate order (caller is
//!    expected to pass artifacts in topological / priority order). Defer any
//!    candidate conflicting with already-assigned work, then place disjoint
//!    work in the first skill-compatible bucket.
//! 4. Anything that cannot fit any bucket goes into the serial queue in
//!    the same order — the orchestrator can re-dispatch when a sub-agent
//!    finishes and frees capacity.
//!
//! Every decision is captured in `DispatchPlan::reasoning` so orchestrators
//! can explain "why was X deferred?" without re-running the algorithm
//! (PRD-057 NFR-005).
//!
//! PRD-057 FR-001, FR-002, FR-003, FR-010, FR-011.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Default Jaccard threshold at-or-above which two artifacts are
/// considered conflicting. 0.3 = "touch a third of the same files" —
/// empirically tuned on Forgeplan's own monorepo churn. Orchestrators can
/// override.
pub const DEFAULT_OVERLAP_THRESHOLD: f64 = 0.3;

/// Ceiling on number of dispatch buckets. PRD-057 targets 2–5 agents;
/// this clamp prevents a malformed / hostile MCP payload with e.g.
/// `agents: 4_000_000_000` from allocating a giant `Vec<Vec<String>>`
/// and OOMing the server (R3 audit HIGH — CWE-770).
pub const MAX_AGENTS: usize = 64;

/// Per-agent skill-list length cap. Bounds the `skills.iter().any(...)`
/// string compare per candidate in the bucket loop (R3 audit MED — CWE-770).
pub const MAX_SKILLS_PER_AGENT: usize = 32;

/// Per-artifact affected_files length cap — matches the 64 KB frontmatter
/// size limit downstream and keeps Jaccard's O(N²) set intersection
/// bounded on pathological workspaces (R3 audit LOW — CWE-400).
pub const MAX_AFFECTED_FILES: usize = 512;
/// Max length of a single file path inside `affected_files`.
pub const MAX_AFFECTED_FILE_LEN: usize = 512;

/// Parse the `affected_files:` frontmatter value, accepting either:
/// - YAML sequence: `affected_files: [a.rs, b.rs]` (canonical)
/// - Scalar string: `affected_files: "a.rs, b.rs"` (tolerated; R3 audit
///   rust-pro M-2 — silently emitting "no files declared" on scalar form
///   was a contract bug).
///
/// Each entry is bounded to `MAX_AFFECTED_FILE_LEN` bytes; overall list
/// to `MAX_AFFECTED_FILES` entries (R3 audit security LOW, CWE-400).
pub fn parse_affected_files_from_fm(v: &serde_yaml::Value) -> Vec<String> {
    let mut raw: Vec<String> = match v {
        serde_yaml::Value::Sequence(seq) => seq
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        serde_yaml::Value::String(s) => s
            .split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    raw.retain(|s| s.len() <= MAX_AFFECTED_FILE_LEN);
    raw.truncate(MAX_AFFECTED_FILES);
    raw
}

/// Normalize dispatcher domain values to ASCII `[a-z0-9_-]`. R3 audit
/// security MED (CWE-176): a tampered frontmatter like
/// `domain: "backеnd"` (Cyrillic `е`) must not silently mismatch ASCII
/// agent skills. Returns `None` on invalid charset.
pub fn normalize_dispatch_domain(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if !lower
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    Some(lower)
}

/// One artifact the dispatcher may assign to an agent. The caller
/// (typically the MCP layer) hydrates this from LanceDB + frontmatter.
///
/// `affected_files` comes from the `affected_files:` frontmatter key
/// (a list of glob-or-path strings). When empty, the artifact is treated
/// as "touches everything" — placed into the serial queue by default
/// (bias toward safety per R-2 mitigation).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactCandidate {
    pub id: String,
    pub affected_files: Vec<String>,
    #[serde(default)]
    pub domain: Option<String>,
}

impl ArtifactCandidate {
    /// File set normalized to a BTreeSet for cheap intersection.
    fn file_set(&self) -> BTreeSet<&str> {
        self.affected_files.iter().map(String::as_str).collect()
    }
}

/// One artifact deferred to the serial queue, with a structured explanation
/// of why the dispatcher couldn't place it in a parallel bucket.
///
/// PRD-077 FR-010 — agents on the receiving end of `forgeplan dispatch`
/// previously saw bare IDs (`PRD-042`) and had no way to distinguish "missing
/// frontmatter" from "blocked by dependency" from "file overlap". Carrying
/// the reason inline avoids forcing them to parse the `reasoning[]` audit
/// log to figure out causality.
///
/// CR-H3: marked `#[non_exhaustive]` so adding a third field in a future
/// release is a non-breaking change for downstream Rust callers (they can
/// no longer pattern-match-destructure or struct-literal-construct without
/// going through `SerialEntry::new`). JSON wire format is unaffected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub struct SerialEntry {
    pub id: String,
    /// Machine- and human-readable reason. Stable phrases the CLI/MCP
    /// callers can substring-match:
    ///   - `missing affected_files frontmatter`
    ///   - `file overlap >=<threshold> with bucket <N>`
    ///   - `blocked by dependencies: <PARENT_ID>[, <PARENT_ID>...]`
    ///     (was `blocked by dependency on <PARENT_ID>` pre-CR-H4 — that
    ///     phrasing lied on multi-parent graphs because a `HashMap`
    ///     keyed by source kept only the last-seen target. The new
    ///     phrasing lists every structural parent: `based_on`,
    ///     `refines`, `supersedes`, `contradicts` per
    ///     [`graph::topological::is_structural_relation`].)
    ///   - `blocked by dependencies: unresolved` — fallback when the
    ///     blocked artifact has no resolvable structural parent in the
    ///     relation list (rare; surfaces orphaned blocked entries).
    ///   - `epic boundary mismatch`
    ///   - `no agent with matching skill`
    ///   - `already claimed by another agent`
    pub reason: String,
}

impl SerialEntry {
    /// Public constructor — required since `#[non_exhaustive]` blocks
    /// struct-literal construction across crate boundaries (CR-H3).
    pub fn new(id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for SerialEntry {
    /// Human-friendly one-liner: `<id> (<reason>)`. CR-H3 — gives CLI
    /// callers a uniform render path that survives future field
    /// additions without source edits.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.id, self.reason)
    }
}

/// Borrowed structural prerequisites whose targets are not resolved.
pub struct UnresolvedPrerequisites<'a> {
    parents_by_source: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl<'a> UnresolvedPrerequisites<'a> {
    pub fn new(relations: &'a [(String, String, String)], resolved_ids: &HashSet<&str>) -> Self {
        let mut parents_by_source: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (source, target, relation) in relations {
            if crate::graph::topological::is_structural_relation(relation)
                && !resolved_ids.contains(target.as_str())
            {
                parents_by_source
                    .entry(source.as_str())
                    .or_default()
                    .insert(target.as_str());
            }
        }
        Self { parents_by_source }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.parents_by_source.contains_key(id)
    }

    pub fn serial_entry(&self, id: &str) -> Option<SerialEntry> {
        let parents = self.parents_by_source.get(id)?;
        let mut reason = String::from("blocked by dependencies: ");
        for (index, parent) in parents.iter().enumerate() {
            if index != 0 {
                reason.push_str(", ");
            }
            reason.push_str(parent);
        }
        Some(SerialEntry::new(id, reason))
    }
}

/// CR-H4 — extracted helper. Given a relation list (typically from
/// `LanceStore::get_all_relations`) and the set of artifacts that the
/// dispatcher marked blocked, return a `SerialEntry` for each blocked id
/// with a `blocked by dependencies: <PARENT>[, <PARENT>...]` reason
/// listing **every** unresolved parent (sorted, deduplicated).
///
/// Pre-CR-H4 behaviour (the bug):
///
/// ```text
/// let blocker_lookup: HashMap<&str, &str> = relations
///     .iter()
///     .map(|(src, tgt, _rel)| (src.as_str(), tgt.as_str()))
///     .collect();
/// ```
///
/// Two contract bugs in one expression:
///
/// 1. **`_rel` was dropped** — any edge counted as a blocker, including
///    `informs` and other informational cross-references that have
///    nothing to do with dependency order. Result: artifacts got marked
///    "blocked" by edges that should have been pure cross-references.
///
/// 2. **`HashMap::from_iter` keeps only the last-seen value on key
///    collision** — when an artifact had multiple parents (`A
///    based_on B`, `A based_on C`), the lookup reported one arbitrary
///    parent. Agent fixing the blocker would activate `B`, rerun
///    dispatch, get told "still blocked on B" (now reported as `C`),
///    and have no idea what they missed.
///
/// Post-fix:
///
/// - Filter relations through
///   [`graph::topological::is_structural_relation`] — the canonical
///   list of dependency-gating relation types (`based_on`, `refines`,
///   `supersedes`, `contradicts`). Sharing this predicate with
///   [`kahn_sort`] guarantees the dispatcher's "what counts as a
///   blocker?" answer is consistent across the two code paths
///   (blocked-set computation and reason rendering). Pre-fix code
///   accepted `depends_on` / `blocks` which are NOT in our typed link
///   vocabulary at all — those filters would silently drop every
///   real-world relation and report "unresolved" forever.
/// - Accumulate **all** parents per blocked id into a `BTreeSet`,
///   sort + dedupe for free, deterministic output (so agents can grep
///   the reason and so plan equality holds across reruns).
/// - Render `blocked by dependencies: PRD-001, PRD-002, RFC-003` —
///   plural, comma-separated, every actionable parent listed.
///
/// Returns `Vec<SerialEntry>` (one per blocked id) in the same order as
/// `blocked_ids`. Caller is responsible for splicing these into the
/// dispatch plan's serial queue.
pub fn build_blocker_reasons<I, R>(relations: R, blocked_ids: &[String]) -> Vec<SerialEntry>
where
    I: AsRef<str>,
    R: IntoIterator<Item = (I, I, I)>,
{
    // Build src → sorted/dedup parents map. BTreeMap (BTreeSet) gives
    // us deterministic ordering for free; the cost is O(log N) inserts
    // on the per-source set which is negligible at our scale.
    let mut parents_by_source: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (src, tgt, rel) in relations {
        // CR-H4 fix #1: filter on relation type via the canonical
        // structural-relation predicate. Sharing with `kahn_sort`
        // keeps "what blocks dispatch?" and "what blocks the topo
        // sort?" answers identical.
        if !crate::graph::topological::is_structural_relation(rel.as_ref()) {
            continue;
        }
        parents_by_source
            .entry(src.as_ref().to_string())
            .or_default()
            // CR-H4 fix #2: collect EVERY parent, not just the last
            // seen one. BTreeSet handles dedup automatically.
            .insert(tgt.as_ref().to_string());
    }

    blocked_ids
        .iter()
        .map(|id| {
            let reason = match parents_by_source.get(id) {
                Some(parents) if !parents.is_empty() => {
                    let joined = parents.iter().cloned().collect::<Vec<_>>().join(", ");
                    format!("blocked by dependencies: {joined}")
                }
                _ => "blocked by dependencies: unresolved".to_string(),
            };
            SerialEntry::new(id.clone(), reason)
        })
        .collect()
}

/// CR-H4 variant for callers whose `relations` is borrowed as a slice.
/// Same contract as [`build_blocker_reasons`] but accepts the canonical
/// `&[(String, String, String)]` shape returned by
/// `LanceStore::get_all_relations`.
pub fn build_blocker_reasons_from_slice(
    relations: &[(String, String, String)],
    blocked_ids: &[String],
) -> Vec<SerialEntry> {
    // Same logic as the iterator-based version, but avoids forcing the
    // CLI/MCP call sites to clone or reformat their relation lists.
    let mut parents_by_source: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (src, tgt, rel) in relations {
        if !crate::graph::topological::is_structural_relation(rel) {
            continue;
        }
        parents_by_source
            .entry(src.as_str())
            .or_default()
            .insert(tgt.as_str());
    }

    blocked_ids
        .iter()
        .map(|id| {
            let reason = match parents_by_source.get(id.as_str()) {
                Some(parents) if !parents.is_empty() => {
                    let joined = parents.iter().copied().collect::<Vec<_>>().join(", ");
                    format!("blocked by dependencies: {joined}")
                }
                _ => "blocked by dependencies: unresolved".to_string(),
            };
            SerialEntry::new(id.clone(), reason)
        })
        .collect()
}

/// A plan returned to the orchestrator. `buckets[i]` is the ordered list
/// of artifact IDs agent `i` should work on (typically one, sometimes two
/// when they're truly disjoint). `serial_queue` holds everything that
/// couldn't be parallelized safely and should be processed one-at-a-time,
/// each entry carrying a structured `reason` per PRD-077 FR-010.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchPlan {
    pub buckets: Vec<Vec<String>>,
    pub serial_queue: Vec<SerialEntry>,
    pub reasoning: Vec<String>,
    /// RFC3339 timestamp — orchestrator can detect stale plans and
    /// re-dispatch when the workspace state changes (R-6).
    pub generated_at: String,
    pub agent_count: usize,
    pub overlap_threshold: f64,
}

impl DispatchPlan {
    /// Total number of artifacts the plan addresses (parallel + serial).
    pub fn total_assigned(&self) -> usize {
        self.buckets.iter().map(|b| b.len()).sum::<usize>() + self.serial_queue.len()
    }
}

/// Jaccard similarity = |A ∩ B| / |A ∪ B|. Returns 1.0 when both sets are
/// empty (they "overlap completely" in the trivial sense) — callers are
/// expected to treat empty-files artifacts as conflicting-by-default (see
/// `compute_dispatch_plan`).
pub fn jaccard(a: &BTreeSet<&str>, b: &BTreeSet<&str>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let intersection = a.intersection(b).count() as f64;
    let union = a.union(b).count() as f64;
    if union == 0.0 {
        0.0
    } else {
        intersection / union
    }
}

/// True when either set is empty OR their overlap is at or above the
/// threshold. The empty-set branch is the R-2 mitigation: if an artifact
/// declares no affected files, we assume it touches shared ground and
/// refuse to parallelize it — safer than optimistically assuming no
/// conflict.
///
/// Boundary is inclusive (`>=`) so the MCP tool description "overlap >=
/// threshold" matches behaviour (R3 audit rust-pro M-1 — contract bug).
///
/// A conflict with work already assigned to any bucket is deferred to serial;
/// it is not safe to place the candidate with a different worker.
fn conflicts(a: &ArtifactCandidate, b: &ArtifactCandidate, threshold: f64) -> bool {
    let sa = a.file_set();
    let sb = b.file_set();
    if sa.is_empty() || sb.is_empty() {
        return true;
    }
    jaccard(&sa, &sb) >= threshold
}

/// True when `agent_skills` intersects `artifact_domain`. Empty agent
/// skills (orchestrator didn't specify) → every artifact matches, so
/// skill matching is opt-in. Missing domain on an artifact → conservative
/// no-match unless skills are empty.
fn skill_match(agent_skills: &[String], artifact_domain: Option<&str>) -> bool {
    if agent_skills.is_empty() {
        return true;
    }
    match artifact_domain {
        None => false,
        Some(d) => agent_skills.iter().any(|s| s.eq_ignore_ascii_case(d)),
    }
}

/// Build the dispatch plan. See module-level docs for the algorithm.
///
/// `candidates` MUST already be in the order the caller prefers
/// (typically topological / priority); the algorithm preserves the order
/// when placing into buckets and the serial queue, which makes the
/// resulting plan deterministic and greppable.
///
/// `claimed_ids` carries the live-claim set from `ClaimStore::list_active`
/// (Inc 3). Any candidate whose ID is already claimed is skipped from the
/// plan entirely — the orchestrator shouldn't hand work to a new agent
/// when someone is already on it.
///
/// `agent_skills` is `[skills_for_agent_0, skills_for_agent_1, …]`. When
/// its length is less than `agent_count`, missing entries default to
/// "no skills declared" (matches everything). When empty, skill matching
/// is disabled entirely.
#[must_use = "the plan is the whole point — don't drop it"]
pub fn compute_dispatch_plan(
    candidates: &[ArtifactCandidate],
    agent_count: usize,
    agent_skills: &[Vec<String>],
    claimed_ids: &HashSet<String>,
    overlap_threshold: f64,
) -> DispatchPlan {
    let mut reasoning = Vec::new();
    // Clamp agent_count to [1, MAX_AGENTS] — R3 audit HIGH (security):
    // unbounded caller input would otherwise allocate proportional Vec.
    let agent_count = agent_count.clamp(1, MAX_AGENTS);
    let mut buckets: Vec<Vec<ArtifactCandidate>> = vec![Vec::new(); agent_count];
    // PRD-077 FR-010: serial entries carry (id, structured reason). The
    // reason value is stable enough that downstream CLI/MCP can render
    // it verbatim and tests can substring-match on the canonical phrases.
    let mut serial_entries: Vec<SerialEntry> = Vec::new();

    // R3 audit L-2 (rust-pro): normalize claimed IDs to uppercase so a
    // lowercase-imported artifact ID still matches the claim key (claims
    // uppercase on disk; `claimed_ids` may have been built from mixed
    // sources).
    let claimed_upper: HashSet<String> = claimed_ids.iter().map(|s| s.to_uppercase()).collect();

    'outer: for cand in candidates {
        if claimed_upper.contains(&cand.id.to_uppercase()) {
            reasoning.push(format!(
                "{}: skipped (already claimed by another agent)",
                cand.id
            ));
            continue;
        }

        // R-2 mitigation (file-overlap safety bias): an artifact with no
        // declared affected_files is treated as "touches unknown ground"
        // and goes straight to the serial queue, never to a bucket.
        // This also keeps bucket placement order-independent of the
        // coincidence that bucket-0 happens to be empty on first pass.
        if cand.affected_files.is_empty() {
            reasoning.push(format!(
                "{}: serialized (no affected_files declared — treated as shared-ground, \
                 deferred for safety)",
                cand.id
            ));
            serial_entries.push(SerialEntry::new(
                cand.id.clone(),
                "missing affected_files frontmatter",
            ));
            continue;
        }

        // Any conflict with already-assigned work is cross-worker contention,
        // so defer it rather than placing it in a different worker's bucket.
        // Keep the first bucket in load order for the established reason text.
        let mut order: Vec<usize> = (0..buckets.len()).collect();
        order.sort_by_key(|&i| (buckets[i].len(), i));
        let mut compatible_order = Vec::with_capacity(order.len());
        let mut conflict_with = None;
        for i in order {
            let skills = agent_skills.get(i).map(Vec::as_slice).unwrap_or(&[]);
            if skill_match(skills, cand.domain.as_deref()) {
                compatible_order.push(i);
            }
            if conflict_with.is_none()
                && buckets[i]
                    .iter()
                    .any(|existing| conflicts(existing, cand, overlap_threshold))
            {
                conflict_with = Some(i);
            }
        }

        if compatible_order.is_empty() {
            let reason = "no agent with matching skill";
            reasoning.push(format!("{}: serialized ({reason})", cand.id));
            serial_entries.push(SerialEntry::new(cand.id.clone(), reason));
            continue;
        }
        if let Some(b) = conflict_with {
            let reason = format!("file overlap >={overlap_threshold:.2} with bucket {b}");
            reasoning.push(format!("{}: serialized ({reason})", cand.id));
            serial_entries.push(SerialEntry::new(cand.id.clone(), reason));
            continue;
        }

        // Least-loaded first distributes disjoint work across skill-compatible agents.
        for i in compatible_order {
            let skills = agent_skills.get(i).map(Vec::as_slice).unwrap_or(&[]);
            reasoning.push(format!(
                "{}: assigned to agent {} (no file conflict{})",
                cand.id,
                i,
                if skills.is_empty() {
                    ""
                } else {
                    ", skill match"
                }
            ));
            buckets[i].push(cand.clone());
            continue 'outer;
        }
    }

    DispatchPlan {
        buckets: buckets
            .into_iter()
            .map(|b| b.into_iter().map(|c| c.id).collect())
            .collect(),
        serial_queue: serial_entries,
        reasoning,
        generated_at: Utc::now().to_rfc3339(),
        agent_count,
        overlap_threshold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: &str, files: &[&str]) -> ArtifactCandidate {
        ArtifactCandidate {
            id: id.to_string(),
            affected_files: files.iter().map(|s| s.to_string()).collect(),
            domain: None,
        }
    }

    fn cand_domain(id: &str, files: &[&str], domain: &str) -> ArtifactCandidate {
        ArtifactCandidate {
            id: id.to_string(),
            affected_files: files.iter().map(|s| s.to_string()).collect(),
            domain: Some(domain.to_string()),
        }
    }

    #[test]
    fn jaccard_identical_sets_is_one() {
        let a: BTreeSet<&str> = ["a", "b", "c"].iter().copied().collect();
        assert_eq!(jaccard(&a, &a), 1.0);
    }

    #[test]
    fn jaccard_disjoint_sets_is_zero() {
        let a: BTreeSet<&str> = ["a"].iter().copied().collect();
        let b: BTreeSet<&str> = ["b"].iter().copied().collect();
        assert_eq!(jaccard(&a, &b), 0.0);
    }

    #[test]
    fn jaccard_half_overlap() {
        let a: BTreeSet<&str> = ["a", "b"].iter().copied().collect();
        let b: BTreeSet<&str> = ["b", "c"].iter().copied().collect();
        // |{b}| / |{a,b,c}| = 1/3
        let v = jaccard(&a, &b);
        assert!((v - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn jaccard_two_empty_sets_is_one() {
        let empty: BTreeSet<&str> = BTreeSet::new();
        assert_eq!(jaccard(&empty, &empty), 1.0);
    }

    #[test]
    fn disjoint_artifacts_go_to_separate_buckets() {
        // AC-1: disjoint file sets → parallel buckets.
        let candidates = vec![
            cand("PRD-A", &["crates/cli/src/main.rs"]),
            cand("PRD-B", &["apps/website/index.html"]),
        ];
        let plan = compute_dispatch_plan(
            &candidates,
            2,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan.buckets[0], vec!["PRD-A"]);
        assert_eq!(plan.buckets[1], vec!["PRD-B"]);
        assert!(plan.serial_queue.is_empty());
    }

    #[test]
    fn overlap_is_deferred_across_workers_at_inclusive_boundary() {
        let candidates = vec![
            cand("PRD-A", &["shared.rs", "a.rs"]),
            cand("PRD-B", &["unrelated.rs"]),
            cand("PRD-C", &["shared.rs", "c.rs"]),
        ];
        let plan = compute_dispatch_plan(&candidates, 2, &[], &HashSet::new(), 1.0 / 3.0);

        assert_eq!(plan.buckets, vec![vec!["PRD-A"], vec!["PRD-B"]]);
        assert_eq!(plan.serial_queue.len(), 1);
        assert_eq!(plan.serial_queue[0].id, "PRD-C");
        assert_eq!(
            plan.serial_queue[0].reason,
            "file overlap >=0.33 with bucket 0"
        );
    }

    #[test]
    fn overlap_reason_respects_skill_eligibility() {
        let mut first = cand("PRD-A", &["shared.rs"]);
        first.domain = Some("backend".to_string());
        let mut second = cand("PRD-B", &["shared.rs"]);
        second.domain = Some("frontend".to_string());
        let skills = vec![vec!["backend".to_string()], vec!["frontend".to_string()]];

        let plan = compute_dispatch_plan(
            &[first.clone(), second.clone()],
            2,
            &skills,
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan.buckets, vec![vec!["PRD-A".to_string()], Vec::new()]);
        assert_eq!(plan.serial_queue[0].id, "PRD-B");
        assert_eq!(
            plan.serial_queue[0].reason,
            "file overlap >=0.30 with bucket 0"
        );

        second.domain = Some("mobile".to_string());
        let no_matching_skill = compute_dispatch_plan(
            &[first, second],
            2,
            &skills,
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(
            no_matching_skill.serial_queue[0].reason,
            "no agent with matching skill"
        );
    }

    #[test]
    fn overlapping_artifacts_force_one_to_serial() {
        // Two artifacts touching same files → only first fits; second to serial.
        let candidates = vec![
            cand("PRD-A", &["crates/core/src/lib.rs", "crates/core/src/x.rs"]),
            cand("PRD-B", &["crates/core/src/lib.rs", "crates/core/src/y.rs"]),
        ];
        let plan = compute_dispatch_plan(
            &candidates,
            2,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan.buckets[0], vec!["PRD-A"]);
        // Even with a free second worker, overlapping work is deferred.
        assert_eq!(plan.serial_queue.len(), 1);
        assert_eq!(plan.serial_queue[0].id, "PRD-B");
        assert_eq!(
            plan.serial_queue[0].reason,
            "file overlap >=0.30 with bucket 0"
        );
        let plan1 = compute_dispatch_plan(
            &candidates,
            1,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan1.buckets[0], vec!["PRD-A"]);
        assert_eq!(plan1.serial_queue.len(), 1);
        assert_eq!(plan1.serial_queue[0].id, "PRD-B");
        assert!(
            plan1.serial_queue[0].reason.contains("file overlap"),
            "PRD-077 FR-010: serial reason must classify overlap (got: {})",
            plan1.serial_queue[0].reason
        );
        assert!(
            plan1
                .reasoning
                .iter()
                .any(|r| r.contains("PRD-B: serialized"))
        );
    }

    #[test]
    fn empty_affected_files_goes_to_serial() {
        // R-2 mitigation: artifacts with no declared files → treat as
        // shared-ground, bias to serial.
        let candidates = vec![cand("PRD-NO-FILES", &[])];
        let plan = compute_dispatch_plan(
            &candidates,
            2,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert!(plan.buckets[0].is_empty());
        assert_eq!(plan.serial_queue.len(), 1);
        assert_eq!(plan.serial_queue[0].id, "PRD-NO-FILES");
        assert_eq!(
            plan.serial_queue[0].reason, "missing affected_files frontmatter",
            "PRD-077 FR-010: empty affected_files must produce canonical reason"
        );
        assert!(
            plan.reasoning
                .iter()
                .any(|r| r.contains("no affected_files declared"))
        );
    }

    #[test]
    fn claimed_artifacts_are_skipped_entirely() {
        let candidates = vec![
            cand("PRD-A", &["crates/a.rs"]),
            cand("PRD-B", &["crates/b.rs"]),
        ];
        let mut claimed = HashSet::new();
        claimed.insert("PRD-A".to_string());
        let plan = compute_dispatch_plan(&candidates, 2, &[], &claimed, DEFAULT_OVERLAP_THRESHOLD);
        assert_eq!(plan.total_assigned(), 1);
        assert_eq!(plan.buckets[0], vec!["PRD-B"]);
        assert!(
            plan.reasoning
                .iter()
                .any(|r| r.contains("PRD-A: skipped (already claimed"))
        );
    }

    #[test]
    fn skill_match_routes_to_right_agent() {
        // agent 0 = backend, agent 1 = frontend. Artifacts matched by domain.
        let candidates = vec![
            cand_domain("PRD-API", &["crates/api/src/lib.rs"], "backend"),
            cand_domain("PRD-UI", &["apps/website/app.tsx"], "frontend"),
        ];
        let skills = vec![vec!["backend".to_string()], vec!["frontend".to_string()]];
        let plan = compute_dispatch_plan(
            &candidates,
            2,
            &skills,
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan.buckets[0], vec!["PRD-API"]);
        assert_eq!(plan.buckets[1], vec!["PRD-UI"]);
    }

    #[test]
    fn skill_mismatch_defers_to_serial() {
        // Only agent 0 (backend), but a frontend artifact → must serial.
        let candidates = vec![cand_domain("PRD-UI", &["apps/website/app.tsx"], "frontend")];
        let skills = vec![vec!["backend".to_string()]];
        let plan = compute_dispatch_plan(
            &candidates,
            1,
            &skills,
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert!(plan.buckets[0].is_empty());
        assert_eq!(plan.serial_queue.len(), 1);
        assert_eq!(plan.serial_queue[0].id, "PRD-UI");
        assert_eq!(
            plan.serial_queue[0].reason, "no agent with matching skill",
            "PRD-077 FR-010: skill mismatch must produce canonical reason"
        );
    }

    #[test]
    fn agent_count_zero_treated_as_one() {
        // Defense against caller passing 0 — don't panic, fall back to serial.
        let candidates = vec![cand("PRD-A", &["x.rs"])];
        let plan = compute_dispatch_plan(
            &candidates,
            0,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan.agent_count, 1);
        assert_eq!(plan.buckets.len(), 1);
        assert_eq!(plan.buckets[0], vec!["PRD-A"]);
    }

    #[test]
    fn agent_count_clamped_to_max_agents() {
        // R3 audit HIGH (security): unbounded agent_count would OOM.
        let candidates = vec![cand("PRD-A", &["x.rs"])];
        let plan = compute_dispatch_plan(
            &candidates,
            usize::MAX,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(plan.agent_count, MAX_AGENTS);
        assert_eq!(plan.buckets.len(), MAX_AGENTS);
    }

    #[test]
    fn claimed_id_case_insensitive_match() {
        // R3 audit L-2 (rust-pro): ID casing coupling — a lowercase
        // imported id must still match an uppercase claim key.
        let candidates = vec![cand("prd-010", &["x.rs"])];
        let mut claimed = HashSet::new();
        claimed.insert("PRD-010".to_string());
        let plan = compute_dispatch_plan(&candidates, 2, &[], &claimed, DEFAULT_OVERLAP_THRESHOLD);
        assert_eq!(plan.total_assigned(), 0);
    }

    fn prerequisite_relations(edges: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        edges
            .iter()
            .map(|(source, target, relation)| {
                (source.to_string(), target.to_string(), relation.to_string())
            })
            .collect()
    }

    #[test]
    fn unresolved_prerequisites_sort_deduplicate_and_filter_resolved_targets() {
        let relations = prerequisite_relations(&[
            ("RFC-A", "PRD-003", "based_on"),
            ("RFC-A", "PRD-001", "refines"),
            ("RFC-A", "PRD-003", "based_on"),
            ("RFC-A", "PRD-002", "supersedes"),
            ("RFC-A", "PRD-DONE", "contradicts"),
            ("RFC-A", "PRD-INFO", "informs"),
        ]);
        let resolved = ["PRD-DONE"].into_iter().collect();
        let index = UnresolvedPrerequisites::new(&relations, &resolved);
        assert!(index.contains("RFC-A"));
        assert_eq!(
            index.serial_entry("RFC-A").unwrap().reason,
            "blocked by dependencies: PRD-001, PRD-002, PRD-003"
        );
        assert!(!index.contains("RFC-CONTROL"));
        assert_eq!(index.serial_entry("RFC-CONTROL"), None);
    }

    #[test]
    fn unresolved_prerequisites_block_cycles_and_self_loops() {
        let relations = prerequisite_relations(&[
            ("RFC-A", "RFC-B", "based_on"),
            ("RFC-B", "RFC-A", "based_on"),
            ("RFC-SELF", "RFC-SELF", "refines"),
        ]);
        let index = UnresolvedPrerequisites::new(&relations, &HashSet::new());
        for (id, parent) in [
            ("RFC-A", "RFC-B"),
            ("RFC-B", "RFC-A"),
            ("RFC-SELF", "RFC-SELF"),
        ] {
            assert!(index.contains(id));
            assert_eq!(
                index.serial_entry(id).unwrap().reason,
                format!("blocked by dependencies: {parent}")
            );
        }
    }

    #[test]
    fn unresolved_prerequisites_include_every_structural_relation() {
        for relation in ["based_on", "refines", "supersedes", "contradicts"] {
            let relations = prerequisite_relations(&[("RFC-A", "PRD-1", relation)]);
            let index = UnresolvedPrerequisites::new(&relations, &HashSet::new());
            assert!(index.contains("RFC-A"));
            assert_eq!(
                index.serial_entry("RFC-A").unwrap().reason,
                "blocked by dependencies: PRD-1"
            );
        }
    }

    #[test]
    fn unresolved_prerequisites_preserve_caller_order() {
        let relations = prerequisite_relations(&[
            ("RFC-A", "PRD-Z", "based_on"),
            ("RFC-B", "PRD-Y", "based_on"),
        ]);
        let index = UnresolvedPrerequisites::new(&relations, &HashSet::new());
        let entries: Vec<_> = ["RFC-B", "ABSENT", "RFC-A"]
            .into_iter()
            .filter_map(|id| index.serial_entry(id))
            .collect();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["RFC-B", "RFC-A"]
        );
    }

    #[test]
    fn parse_affected_files_from_fm_accepts_sequence() {
        let v: serde_yaml::Value = serde_yaml::from_str("[a.rs, b.rs]").unwrap();
        assert_eq!(parse_affected_files_from_fm(&v), vec!["a.rs", "b.rs"]);
    }

    #[test]
    fn parse_affected_files_from_fm_accepts_scalar_csv() {
        // R3 audit M-2 (rust-pro): scalar form must not silently drop.
        let v: serde_yaml::Value = serde_yaml::from_str("\"a.rs, b.rs\"").unwrap();
        assert_eq!(parse_affected_files_from_fm(&v), vec!["a.rs", "b.rs"]);
    }

    #[test]
    fn parse_affected_files_from_fm_accepts_single_scalar() {
        let v: serde_yaml::Value = serde_yaml::from_str("\"crates/core/src/lib.rs\"").unwrap();
        assert_eq!(
            parse_affected_files_from_fm(&v),
            vec!["crates/core/src/lib.rs"]
        );
    }

    #[test]
    fn parse_affected_files_from_fm_caps_length() {
        let long = "x".repeat(MAX_AFFECTED_FILE_LEN + 1);
        let v = serde_yaml::Value::Sequence(vec![serde_yaml::Value::String(long)]);
        assert!(parse_affected_files_from_fm(&v).is_empty());
    }

    #[test]
    fn parse_affected_files_from_fm_caps_count() {
        let items: Vec<serde_yaml::Value> = (0..MAX_AFFECTED_FILES + 5)
            .map(|i| serde_yaml::Value::String(format!("f{i}.rs")))
            .collect();
        let v = serde_yaml::Value::Sequence(items);
        assert_eq!(parse_affected_files_from_fm(&v).len(), MAX_AFFECTED_FILES);
    }

    #[test]
    fn normalize_dispatch_domain_accepts_ascii() {
        assert_eq!(normalize_dispatch_domain("backend"), Some("backend".into()));
        assert_eq!(
            normalize_dispatch_domain(" Backend "),
            Some("backend".into())
        );
        assert_eq!(normalize_dispatch_domain("api-v2"), Some("api-v2".into()));
        assert_eq!(
            normalize_dispatch_domain("cli_tool"),
            Some("cli_tool".into())
        );
    }

    #[test]
    fn normalize_dispatch_domain_rejects_unicode_homograph() {
        // R3 audit security MED (CWE-176): Cyrillic 'е' (U+0435) looks
        // identical to ASCII 'e' but never matches.
        assert!(normalize_dispatch_domain("back\u{0435}nd").is_none());
        assert!(normalize_dispatch_domain("front-\u{202E}end").is_none());
        assert!(normalize_dispatch_domain("").is_none());
        assert!(normalize_dispatch_domain("   ").is_none());
    }

    #[test]
    fn jaccard_boundary_at_threshold_is_conflict() {
        // R3 audit M-1 (rust-pro): `>= threshold` per MCP docstring.
        // Two artifacts with exactly 0.5 overlap must conflict at
        // threshold=0.5 (was > so parallelized before).
        let a = cand("PRD-A", &["x.rs", "y.rs"]);
        let b = cand("PRD-B", &["x.rs", "z.rs"]);
        // Jaccard({x,y}, {x,z}) = 1/3 ≈ 0.333
        let plan = compute_dispatch_plan(&[a, b], 1, &[], &HashSet::new(), 1.0 / 3.0);
        // Only first fits; second must serialize because overlap >= threshold.
        assert_eq!(plan.buckets[0], vec!["PRD-A"]);
        assert_eq!(plan.serial_queue.len(), 1);
        assert_eq!(plan.serial_queue[0].id, "PRD-B");
    }

    #[test]
    fn deterministic_ordering_of_buckets() {
        // Same input → same output. Critical so orchestrators don't churn.
        let candidates = vec![
            cand("PRD-A", &["a.rs"]),
            cand("PRD-B", &["b.rs"]),
            cand("PRD-C", &["c.rs"]),
        ];
        let p1 = compute_dispatch_plan(
            &candidates,
            3,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        let p2 = compute_dispatch_plan(
            &candidates,
            3,
            &[],
            &HashSet::new(),
            DEFAULT_OVERLAP_THRESHOLD,
        );
        assert_eq!(p1.buckets, p2.buckets);
        assert_eq!(p1.serial_queue, p2.serial_queue);
    }

    #[test]
    fn generated_at_is_rfc3339() {
        let plan = compute_dispatch_plan(&[], 2, &[], &HashSet::new(), DEFAULT_OVERLAP_THRESHOLD);
        assert!(chrono::DateTime::parse_from_rfc3339(&plan.generated_at).is_ok());
    }

    // ────────────────────────────────────────────────────────────────────
    // CR-H3 — SerialEntry Display + non_exhaustive contract
    // ────────────────────────────────────────────────────────────────────

    #[test]
    fn serial_entry_display_format_is_id_then_reason_in_parens() {
        // Stable format: `<id> (<reason>)`. CLI callers may render
        // serial entries via `{e}` without writing custom format code.
        let e = SerialEntry::new("PRD-042", "file overlap >=0.30 with bucket 0");
        assert_eq!(
            format!("{e}"),
            "PRD-042 (file overlap >=0.30 with bucket 0)"
        );
    }

    #[test]
    fn serial_entry_new_accepts_string_and_str() {
        // Just a type-system sanity check that `new` takes
        // `impl Into<String>` for both ergonomic call sites.
        let from_str = SerialEntry::new("a", "b");
        let from_string = SerialEntry::new(String::from("a"), String::from("b"));
        assert_eq!(from_str, from_string);
    }

    // ────────────────────────────────────────────────────────────────────
    // CR-H4 — build_blocker_reasons{_from_slice} multi-parent + relation filter
    // ────────────────────────────────────────────────────────────────────

    // CR-H4 test fixtures use `based_on` and `refines` — those are
    // the actual structural relation types in our typed link
    // vocabulary, see `crate::graph::topological::STRUCTURAL_RELATIONS`.
    // An earlier draft of this test suite used `depends_on` / `blocks`
    // which do NOT exist in the vocabulary — the test would have
    // passed against a buggy helper that filtered for `depends_on`
    // while the real CLI/MCP path filters for `based_on`. The fix
    // shares `is_structural_relation` between the helper and
    // `kahn_sort`, so the two surfaces can no longer drift.
    #[test]
    fn build_blocker_reasons_single_parent_renders_singular_form() {
        // Backward-compat readability: when there's exactly one parent
        // the message is `blocked by dependencies: PRD-001` (still the
        // plural noun, but only one id listed — no special-case branch
        // for "dependency" vs "dependencies" since the test fixtures
        // and downstream agents only need to grep "blocked by dep").
        let relations = vec![(
            "PRD-002".to_string(),
            "PRD-001".to_string(),
            "based_on".to_string(),
        )];
        let blocked = vec!["PRD-002".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "PRD-002");
        assert_eq!(entries[0].reason, "blocked by dependencies: PRD-001");
    }

    #[test]
    fn build_blocker_reasons_multi_parent_lists_all_parents_sorted() {
        // CR-H4 core fix: with multiple parents, every one must be
        // listed (sorted for determinism). Pre-fix, HashMap::from_iter
        // collapsed to one arbitrary parent — agent saw "blocked on B"
        // and missed A and C entirely.
        let relations = vec![
            (
                "PRD-010".to_string(),
                "PRD-001".to_string(),
                "based_on".to_string(),
            ),
            (
                "PRD-010".to_string(),
                "PRD-002".to_string(),
                "based_on".to_string(),
            ),
            (
                "PRD-010".to_string(),
                "RFC-003".to_string(),
                "refines".to_string(),
            ),
        ];
        let blocked = vec!["PRD-010".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(
            entries[0].reason, "blocked by dependencies: PRD-001, PRD-002, RFC-003",
            "CR-H4: every parent must be listed alphabetically"
        );
    }

    #[test]
    fn build_blocker_reasons_filters_non_structural_relation_types() {
        // CR-H4 core fix: only structural relations (based_on, refines,
        // supersedes, contradicts) gate parallelism. Pre-fix, `_rel`
        // was discarded — `informs` counted as a blocker, producing
        // false "blocked by" entries for purely informational
        // cross-references.
        let relations = vec![(
            "PRD-100".to_string(),
            "PRD-077".to_string(),
            "informs".to_string(), // informational, NOT a blocker
        )];
        let blocked = vec!["PRD-100".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(
            entries[0].reason, "blocked by dependencies: unresolved",
            "CR-H4: `informs` is informational; must NOT count as blocker"
        );
    }

    #[test]
    fn build_blocker_reasons_accepts_all_structural_variants() {
        // All four members of `STRUCTURAL_RELATIONS` must be honoured:
        // `based_on`, `refines`, `supersedes`, `contradicts`. Sharing
        // `is_structural_relation` with `kahn_sort` keeps this list
        // synchronized — if a future change adds a fifth structural
        // type, both surfaces pick it up at once.
        let relations = vec![
            (
                "PRD-A".to_string(),
                "PRD-B".to_string(),
                "based_on".to_string(),
            ),
            (
                "PRD-A".to_string(),
                "PRD-C".to_string(),
                "refines".to_string(),
            ),
            (
                "PRD-A".to_string(),
                "PRD-D".to_string(),
                "supersedes".to_string(),
            ),
            (
                "PRD-A".to_string(),
                "PRD-E".to_string(),
                "contradicts".to_string(),
            ),
        ];
        let blocked = vec!["PRD-A".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(
            entries[0].reason, "blocked by dependencies: PRD-B, PRD-C, PRD-D, PRD-E",
            "CR-H4: all 4 structural relation types must produce blockers"
        );
    }

    #[test]
    fn build_blocker_reasons_deduplicates_repeated_parents() {
        // Defensive: if the relations list happens to have duplicates
        // (e.g. an export merge or a re-import roundtrip), they MUST
        // dedupe in the rendered reason.
        let relations = vec![
            (
                "PRD-X".to_string(),
                "PRD-1".to_string(),
                "based_on".to_string(),
            ),
            (
                "PRD-X".to_string(),
                "PRD-1".to_string(),
                "based_on".to_string(),
            ),
        ];
        let blocked = vec!["PRD-X".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(entries[0].reason, "blocked by dependencies: PRD-1");
    }

    #[test]
    fn build_blocker_reasons_unresolved_when_no_matching_parent() {
        // No relation at all touches the blocked id → fallback "unresolved".
        // Pre-CR-H4 this was `blocked by dependency on unresolved`;
        // the new phrasing is `blocked by dependencies: unresolved`
        // for consistency with the multi-parent path.
        let relations: Vec<(String, String, String)> = vec![];
        let blocked = vec!["PRD-LONELY".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(entries[0].reason, "blocked by dependencies: unresolved");
    }

    #[test]
    fn build_blocker_reasons_iterator_form_equivalent_to_slice_form() {
        // Both surfaces of the helper must produce identical output —
        // they exist so call sites can pass `&[...]` (canonical) or any
        // owned iterator (e.g. `into_iter()` of an owned Vec).
        let owned = vec![
            (
                String::from("PRD-2"),
                String::from("PRD-1"),
                String::from("based_on"),
            ),
            (
                String::from("PRD-2"),
                String::from("PRD-3"),
                String::from("informs"),
            ),
        ];
        let blocked = vec!["PRD-2".to_string()];
        let via_iter: Vec<SerialEntry> = build_blocker_reasons(owned.clone(), &blocked);
        let via_slice = build_blocker_reasons_from_slice(&owned, &blocked);
        assert_eq!(via_iter, via_slice);
    }

    #[test]
    fn build_blocker_reasons_preserves_blocked_ids_order() {
        // The blocked_ids slice is the caller's preferred render order
        // (typically topological / priority). The helper must NOT
        // re-sort — sorting only applies to parents within a single
        // reason string.
        let relations = vec![
            (
                "PRD-A".to_string(),
                "PRD-Z".to_string(),
                "based_on".to_string(),
            ),
            (
                "PRD-B".to_string(),
                "PRD-Y".to_string(),
                "based_on".to_string(),
            ),
        ];
        let blocked = vec!["PRD-B".to_string(), "PRD-A".to_string()];
        let entries = build_blocker_reasons_from_slice(&relations, &blocked);
        assert_eq!(entries[0].id, "PRD-B"); // caller-supplied order
        assert_eq!(entries[1].id, "PRD-A");
    }
}
