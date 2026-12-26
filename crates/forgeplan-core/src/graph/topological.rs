//! Topological sort (Kahn's algorithm) and cycle detection for artifact DAG.

use std::collections::{HashMap, HashSet, VecDeque};

/// Result of topological sort.
#[derive(Debug, Clone)]
pub struct TopologicalResult {
    /// Artifacts in dependency order (do first -> do last).
    pub order: Vec<String>,
    /// Cycle paths if any (e.g., ["A", "B", "C", "A"]).
    pub cycles: Vec<Vec<String>>,
    /// Artifacts with no dependencies (ready to work on).
    pub ready: Vec<String>,
    /// Artifacts that are blocked (have unmet dependencies).
    pub blocked: Vec<(String, Vec<String>)>,
}

/// Structural relation types that imply dependency (blocking).
/// Informational relations like "informs" and "supports" do NOT block.
const STRUCTURAL_RELATIONS: &[&str] = &["based_on", "refines", "supersedes", "contradicts"];

/// Check if a relation type is structural (blocking).
pub fn is_structural_relation(relation: &str) -> bool {
    STRUCTURAL_RELATIONS.contains(&relation.to_lowercase().as_str())
}

/// Run Kahn's algorithm on artifact relations.
///
/// `edges`: (from, to, relation_type) — "from" depends on "to"
/// `resolved_ids`: set of artifact IDs that are considered "resolved" (active, deprecated, or superseded)
///
/// Only structural relations (based_on, refines, supersedes, contradicts) are treated
/// as blocking dependencies. Informational relations (informs, supports) are excluded.
///
/// Returns topological order + cycle detection + ready/blocked classification.
pub fn kahn_sort(
    edges: &[(String, String, String)],
    resolved_ids: &HashSet<String>,
) -> TopologicalResult {
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut prerequisites: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut all_nodes: HashSet<&str> = HashSet::new();

    for (from, to, relation) in edges {
        if !is_structural_relation(relation) {
            continue;
        }
        all_nodes.insert(from);
        all_nodes.insert(to);
        dependents.entry(to).or_default().push(from);
        prerequisites.entry(from).or_default().push(to);
    }
    for neighbors in dependents.values_mut().chain(prerequisites.values_mut()) {
        neighbors.sort_unstable();
        neighbors.dedup();
    }

    let mut in_degree: HashMap<&str, usize> = all_nodes
        .iter()
        .map(|&node| (node, prerequisites.get(node).map_or(0, Vec::len)))
        .collect();
    let mut initial: Vec<&str> = all_nodes
        .iter()
        .copied()
        .filter(|node| in_degree.get(node) == Some(&0))
        .collect();
    initial.sort_unstable();
    let mut queue: VecDeque<&str> = initial.into();

    let mut order = Vec::with_capacity(all_nodes.len());
    let mut emitted = HashSet::with_capacity(all_nodes.len());
    while let Some(node) = queue.pop_front() {
        order.push(node);
        emitted.insert(node);
        if let Some(next) = dependents.get(node) {
            for &dependent in next {
                let degree = in_degree.get_mut(dependent).expect("known node");
                *degree -= 1;
                if *degree == 0 {
                    queue.push_back(dependent);
                }
            }
        }
    }

    let residual: HashSet<&str> = all_nodes.difference(&emitted).copied().collect();
    let cycles = detect_cycle_paths(&prerequisites, &residual);

    let mut ready = Vec::new();
    let mut blocked = Vec::new();
    for &node in &all_nodes {
        let mut unmet: Vec<&str> = prerequisites
            .get(node)
            .into_iter()
            .flatten()
            .copied()
            .filter(|dep| !resolved_ids.contains(*dep))
            .collect();
        unmet.sort_unstable();
        if unmet.is_empty() && emitted.contains(node) {
            ready.push(node.to_owned());
        } else if !unmet.is_empty() {
            blocked.push((
                node.to_owned(),
                unmet.into_iter().map(str::to_owned).collect(),
            ));
        }
    }
    ready.sort();
    blocked.sort_by(|a, b| a.0.cmp(&b.0));

    TopologicalResult {
        order: order.into_iter().map(str::to_owned).collect(),
        cycles,
        ready,
        blocked,
    }
}

/// Find cycle paths using an iterative, authored-direction DFS.
fn detect_cycle_paths(
    adj: &HashMap<&str, Vec<&str>>,
    residual: &HashSet<&str>,
) -> Vec<Vec<String>> {
    let mut state: HashMap<&str, u8> = HashMap::new();
    let mut active_positions: HashMap<&str, usize> = HashMap::new();
    let mut starts: Vec<&str> = residual.iter().copied().collect();
    starts.sort_unstable();
    let mut cycles = Vec::new();

    for start in starts {
        if state.get(start) == Some(&2) {
            continue;
        }
        let mut path = vec![start];
        let mut frames = vec![(start, 0usize)];
        state.insert(start, 1);
        active_positions.insert(start, 0);

        while let Some((node, next_index)) = frames.last_mut() {
            let next = adj
                .get(node)
                .and_then(|items| items.get(*next_index))
                .copied();
            if let Some(next) = next {
                *next_index += 1;
                if !residual.contains(next) {
                    continue;
                }
                match state.get(next).copied().unwrap_or(0) {
                    0 => {
                        let position = path.len();
                        path.push(next);
                        frames.push((next, 0));
                        state.insert(next, 1);
                        active_positions.insert(next, position);
                    }
                    1 => {
                        let position = active_positions[next];
                        cycles.push(
                            path[position..]
                                .iter()
                                .map(|id| (*id).to_owned())
                                .chain(std::iter::once(next.to_owned()))
                                .collect(),
                        );
                    }
                    _ => {}
                }
            } else {
                let (finished, _) = frames.pop().expect("frame exists");
                state.insert(finished, 2);
                active_positions.remove(finished);
                path.pop();
            }
        }
    }

    cycles
}

/// Get blocked status for a specific artifact.
/// Only structural relations are considered blocking.
pub fn get_blocked_by(
    artifact_id: &str,
    edges: &[(String, String, String)],
    resolved_ids: &HashSet<String>,
) -> Vec<String> {
    edges
        .iter()
        .filter(|(from, _, rel)| from == artifact_id && is_structural_relation(rel))
        .map(|(_, to, _)| to.clone())
        .filter(|dep| !resolved_ids.contains(dep))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_chain_sorted_correctly() {
        let edges = vec![
            ("A".into(), "B".into(), "based_on".into()),
            ("B".into(), "C".into(), "based_on".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        // Prerequisites are emitted before their dependents.
        assert_eq!(result.order, vec!["C", "B", "A"]);
        assert!(result.cycles.is_empty());
    }

    #[test]
    fn diamond_dependency() {
        let edges = vec![
            ("D".into(), "B".into(), "based_on".into()),
            ("D".into(), "C".into(), "based_on".into()),
            ("B".into(), "A".into(), "based_on".into()),
            ("C".into(), "A".into(), "based_on".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        // A is the prerequisite and D is the final dependent.
        assert_eq!(*result.order.first().unwrap(), "A");
        assert_eq!(*result.order.last().unwrap(), "D");
        assert!(result.cycles.is_empty());
    }

    #[test]
    fn cycle_detected() {
        let edges = vec![
            ("A".into(), "B".into(), "based_on".into()),
            ("B".into(), "A".into(), "based_on".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        assert!(!result.cycles.is_empty());
        assert!(result.order.is_empty());
    }

    #[test]
    fn ready_vs_blocked() {
        let edges = vec![("RFC-001".into(), "PRD-001".into(), "based_on".into())];
        let mut active = HashSet::new();
        active.insert("PRD-001".to_string());

        let result = kahn_sort(&edges, &active);
        assert!(result.ready.contains(&"RFC-001".to_string()));
        assert!(result.ready.contains(&"PRD-001".to_string()));
        assert!(result.blocked.is_empty());
    }

    #[test]
    fn blocked_when_dep_not_active() {
        let edges = vec![("RFC-001".into(), "PRD-001".into(), "based_on".into())];
        let result = kahn_sort(&edges, &HashSet::new());
        assert!(result.blocked.iter().any(|(id, _)| id == "RFC-001"));
    }

    #[test]
    fn no_edges_all_ready() {
        let result = kahn_sort(&[], &HashSet::new());
        assert!(result.order.is_empty());
        assert!(result.cycles.is_empty());
        assert!(result.ready.is_empty());
    }

    #[test]
    fn get_blocked_by_returns_unmet_deps() {
        let edges = vec![
            ("RFC-001".into(), "PRD-001".into(), "based_on".into()),
            ("RFC-001".into(), "PRD-002".into(), "based_on".into()),
        ];
        let mut active = HashSet::new();
        active.insert("PRD-001".to_string());

        let blocked = get_blocked_by("RFC-001", &edges, &active);
        assert_eq!(blocked, vec!["PRD-002".to_string()]);
    }

    #[test]
    fn informational_relations_do_not_block() {
        // EVID-001 --informs--> PRD-001: should NOT make PRD-001 blocked
        let edges = vec![
            ("EVID-001".into(), "PRD-001".into(), "informs".into()),
            ("EVID-002".into(), "PRD-001".into(), "supports".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        // Informational relations are excluded, so no edges => no nodes in graph
        assert!(
            result.blocked.is_empty(),
            "informational relations should not block"
        );
        assert!(
            result.order.is_empty(),
            "no structural edges => empty graph"
        );

        // get_blocked_by should also ignore informational relations
        let blocked = get_blocked_by("EVID-001", &edges, &HashSet::new());
        assert!(blocked.is_empty(), "informs should not count as blocking");
    }

    #[test]
    fn structural_relations_do_block() {
        let edges = vec![
            ("RFC-001".into(), "PRD-001".into(), "based_on".into()),
            ("EVID-001".into(), "PRD-001".into(), "informs".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        // Only based_on edge should be in the graph
        assert_eq!(result.order.len(), 2, "should have RFC-001 and PRD-001");
        assert!(
            result.blocked.iter().any(|(id, _)| id == "RFC-001"),
            "RFC-001 should be blocked by PRD-001 via based_on"
        );
        // EVID-001 should NOT appear at all (its only relation is informational)
        assert!(
            !result.order.contains(&"EVID-001".to_string()),
            "EVID-001 should not be in the graph (only has informational relation)"
        );
    }

    #[test]
    fn deprecated_does_not_block() {
        // PROB-010 (deprecated) should NOT block PRD-014
        let edges = vec![("PRD-014".into(), "PROB-010".into(), "based_on".into())];
        // resolved_ids includes deprecated artifacts
        let mut resolved = HashSet::new();
        resolved.insert("PROB-010".to_string()); // deprecated but resolved

        let result = kahn_sort(&edges, &resolved);
        // PRD-014 should NOT be blocked
        assert!(
            result.blocked.is_empty(),
            "deprecated artifact should not block: {:?}",
            result.blocked
        );
        assert!(result.ready.contains(&"PRD-014".to_string()));
    }

    #[test]
    fn superseded_does_not_block() {
        // PRD-002 (superseded) should NOT block RFC-001
        let edges = vec![("RFC-001".into(), "PRD-002".into(), "based_on".into())];
        let mut resolved = HashSet::new();
        resolved.insert("PRD-002".to_string()); // superseded but resolved

        let result = kahn_sort(&edges, &resolved);
        assert!(
            result.blocked.is_empty(),
            "superseded artifact should not block: {:?}",
            result.blocked
        );
    }

    #[test]
    fn draft_still_blocks() {
        // Draft artifacts should still block
        let edges = vec![("RFC-001".into(), "NOTE-015".into(), "based_on".into())];
        // NOTE-015 is draft, NOT in resolved set
        let resolved = HashSet::new();
        let result = kahn_sort(&edges, &resolved);
        assert!(
            result.blocked.iter().any(|(id, _)| id == "RFC-001"),
            "draft artifact should block"
        );
    }

    #[test]
    fn mixed_draft_and_deprecated_deps() {
        // RFC-001 depends on: PRD-001 (draft) + ADR-001 (deprecated=resolved)
        // Only PRD-001 should block
        let edges = vec![
            ("RFC-001".into(), "PRD-001".into(), "based_on".into()),
            ("RFC-001".into(), "ADR-001".into(), "based_on".into()),
        ];
        let mut resolved = HashSet::new();
        resolved.insert("ADR-001".to_string()); // deprecated = resolved
        let result = kahn_sort(&edges, &resolved);
        let blocked_entry = result.blocked.iter().find(|(id, _)| id == "RFC-001");
        assert!(
            blocked_entry.is_some(),
            "RFC-001 should be blocked by draft PRD-001"
        );
        let blockers = &blocked_entry.unwrap().1;
        assert_eq!(blockers, &vec!["PRD-001".to_string()]);
        assert!(
            !blockers.contains(&"ADR-001".to_string()),
            "deprecated ADR-001 should NOT block"
        );
    }

    #[test]
    fn stale_blocks_by_design() {
        // Stale artifacts are NOT in resolved_ids — they should block.
        // This is intentional: stale = expired valid_until, needs renewal before it can unblock.
        let edges = vec![("RFC-001".into(), "ADR-001".into(), "based_on".into())];
        // ADR-001 is stale — NOT in resolved set
        let resolved = HashSet::new();
        let result = kahn_sort(&edges, &resolved);
        assert!(
            result.blocked.iter().any(|(id, _)| id == "RFC-001"),
            "stale artifact should block (by design — needs renew first)"
        );
    }

    #[test]
    fn three_node_cycle() {
        let edges = vec![
            ("A".into(), "B".into(), "based_on".into()),
            ("B".into(), "C".into(), "based_on".into()),
            ("C".into(), "A".into(), "based_on".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        assert!(result.order.is_empty());
        assert!(!result.cycles.is_empty());
        // The cycle should contain all three nodes
        let cycle = &result.cycles[0];
        assert!(cycle.contains(&"A".to_string()));
        assert!(cycle.contains(&"B".to_string()));
        assert!(cycle.contains(&"C".to_string()));
    }

    #[test]
    fn mixed_cycle_classifies_all_unresolved_structural_endpoints() {
        let edges = [
            ("TAIL".into(), "A".into(), "based_on".into()),
            ("A".into(), "P".into(), "based_on".into()),
            ("A".into(), "B".into(), "refines".into()),
            ("B".into(), "A".into(), "contradicts".into()),
            ("P".into(), "Q".into(), "supersedes".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        assert_eq!(result.order, vec!["Q", "P"]);
        assert_eq!(result.ready, vec!["Q"]);
        assert_eq!(
            result.blocked,
            vec![
                ("A".into(), vec!["B".into(), "P".into()]),
                ("B".into(), vec!["A".into()]),
                ("P".into(), vec!["Q".into()]),
                ("TAIL".into(), vec!["A".into()]),
            ]
        );
        assert_eq!(
            result.cycles,
            vec![vec!["A".to_string(), "B".to_string(), "A".to_string()]]
        );
    }

    #[test]
    fn sibling_cycles_and_duplicate_edges_are_deterministic() {
        let edges = vec![
            ("A".into(), "B".into(), "based_on".into()),
            ("B".into(), "A".into(), "based_on".into()),
            ("A".into(), "C".into(), "refines".into()),
            ("C".into(), "A".into(), "contradicts".into()),
            ("B".into(), "A".into(), "supersedes".into()),
        ];
        let expected = vec![
            vec!["A".to_string(), "B".to_string(), "A".to_string()],
            vec!["A".to_string(), "C".to_string(), "A".to_string()],
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        assert_eq!(result.cycles, expected);

        let mut with_acyclic = edges;
        with_acyclic.push(("Y".into(), "X".into(), "based_on".into()));
        let resolved = HashSet::new();
        let result = kahn_sort(&with_acyclic, &resolved);
        assert_eq!(result.cycles, expected);

        let reversed: Vec<_> = with_acyclic.into_iter().rev().collect();
        let reversed_result = kahn_sort(&reversed, &resolved);
        assert_eq!(reversed_result.order, result.order);
        assert_eq!(reversed_result.cycles, result.cycles);
        assert_eq!(reversed_result.ready, result.ready);
        assert_eq!(reversed_result.blocked, result.blocked);
    }
    #[test]
    fn duplicate_typed_edges_count_one_prerequisite() {
        let edges = [
            ("P".into(), "Q".into(), "based_on".into()),
            ("P".into(), "Q".into(), "refines".into()),
        ];
        let result = kahn_sort(&edges, &HashSet::new());
        assert_eq!(result.order, vec!["Q", "P"]);
        assert_eq!(result.blocked, vec![("P".into(), vec!["Q".into()])]);
    }

    #[test]
    fn self_loop_is_reported_once_and_blocks_endpoint() {
        let edges = [("A".into(), "A".into(), "based_on".into())];
        let result = kahn_sort(&edges, &HashSet::new());
        assert!(result.order.is_empty());
        assert_eq!(result.cycles, vec![vec!["A".to_string(), "A".to_string()]]);
        assert_eq!(result.blocked, vec![("A".into(), vec!["A".into()])]);
    }

    #[test]
    fn resolved_cycle_has_no_ready_nodes() {
        let edges = [
            ("A".into(), "B".into(), "based_on".into()),
            ("B".into(), "A".into(), "based_on".into()),
        ];
        let resolved = HashSet::from(["A".to_string(), "B".to_string()]);
        let result = kahn_sort(&edges, &resolved);
        assert!(result.order.is_empty());
        assert!(result.ready.is_empty());
        assert_eq!(result.blocked.len(), 0);
        assert_eq!(
            result.cycles,
            vec![vec!["A".to_string(), "B".to_string(), "A".to_string()]]
        );
    }

    #[test]
    fn deep_tail_cycle_detection_is_iterative() {
        let mut edges = Vec::new();
        for index in 0..10_000 {
            edges.push((
                format!("N{index:05}"),
                format!("N{:05}", index + 1),
                "based_on".into(),
            ));
        }
        edges.push(("N10000".into(), "N10000".into(), "based_on".into()));
        let result = kahn_sort(&edges, &HashSet::new());
        assert_eq!(
            result.cycles,
            vec![vec!["N10000".to_string(), "N10000".to_string()]]
        );
    }
}
