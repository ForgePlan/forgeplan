use forgeplan_core::artifact::sanitize::sanitize_for_hint;
#[derive(Debug)]
pub enum SemanticUnavailable {
    FeatureDisabled,
    NoEligibleRows {
        eligible_rows: usize,
        expected_rows: usize,
    },
}

impl std::fmt::Display for SemanticUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FeatureDisabled => formatter.write_str(
                "Semantic search requires a binary built with the `semantic-search` feature.\n\
                 Fix: cargo install --git https://github.com/ForgePlan/forgeplan --features semantic-search",
            ),
            Self::NoEligibleRows { eligible_rows, expected_rows } => write!(
                formatter,
                "no eligible semantic vectors ({eligible_rows} of {expected_rows} expected rows)",
            ),
        }
    }
}

impl std::error::Error for SemanticUnavailable {}
use forgeplan_core::constellation::workspace_read::WorkspaceRead;
#[cfg(feature = "semantic-search")]
use forgeplan_core::db::store::ArtifactRecord;
use forgeplan_core::hints::{self, Hint};

use crate::commands::common;
use crate::ui;

/// Search mode determined by CLI flags.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SearchMode {
    /// Default: keyword + semantic + boosters (graceful degradation if no embeddings)
    Smart,
    /// Forced keyword-only (substring grep)
    Keyword,
    /// Forced semantic-only (vector similarity)
    Semantic,
}

#[cfg(feature = "semantic-search")]
struct SettledSearch {
    authorization: forgeplan_core::constellation::authority::AuthorizedWorkspace,
    proof: forgeplan_core::constellation::runtime::SemanticSettle,
    deadline: std::time::Instant,
}

#[cfg(feature = "semantic-search")]
async fn open_settled_search(
    deadline: std::time::Instant,
) -> anyhow::Result<
    Option<(
        WorkspaceRead,
        forgeplan_core::workspace::lock::WorkspaceReadAdmission,
        SettledSearch,
    )>,
> {
    use forgeplan_core::constellation::{
        authority::Operation,
        capture,
        facade::MaintainCapability,
        read_selection,
        runtime::{self, MaintenanceSupervisor},
        source_root::OpenedSourceRoot,
    };
    use forgeplan_core::workspace::lock::WorkspaceReadAdmission;
    use std::sync::Arc;
    let workspace = common::find_workspace_path()?.canonicalize()?;
    let mut budget = capture::CaptureBudget::until(deadline);
    let opened_root = OpenedSourceRoot::open_registered(&workspace, &mut budget)?;
    let initial_capability = MaintainCapability::from_opened_root(&workspace, opened_root)?;
    let home = runtime::semantic_user_home()?;
    let Some(authorization) = runtime::load_optional_semantic_authority_for(
        initial_capability,
        &home,
        Operation::CachedMaintenance,
        deadline,
    )
    .await?
    else {
        return Ok(None);
    };
    let capability = authorization.maintenance_capability();
    let root = capability.opened_root()?;
    let mut target_capture = capture::capture_canonical_census_at_with_budget(
        &capture::CaptureRequest::new(capability.workspace()),
        capture::CaptureLimits::default(),
        &mut budget,
        root,
    )
    .await?;
    let proof = loop {
        if !target_capture.is_complete()
            || forgeplan_core::constellation::authority::ModelPolicy::from_capture(&target_capture)?
                != *authorization.model_policy()
        {
            anyhow::bail!("semantic readiness target does not match the authorized capture");
        }
        let capture_paused_at = std::time::Instant::now();
        let proof =
            if let Some(supervisor) = MaintenanceSupervisor::registered(capability.workspace()) {
                let target =
                    runtime::semantic_readiness_target(&authorization, &target_capture, deadline)
                        .await?;
                match supervisor.request_ready(authorization.clone(), target, deadline) {
                    Ok(ticket) => ticket.wait().await?,
                    Err(forgeplan_core::constellation::ConstellationError::IndexBusy {
                        ..
                    }) => runtime::settle_semantics(&authorization, deadline).await?,
                    Err(error) => return Err(error.into()),
                }
            } else {
                runtime::settle_semantics(&authorization, deadline).await?
            };
        budget.resume_after_non_capture(capture_paused_at, deadline);
        target_capture = capture::capture_canonical_census_at_with_budget(
            &capture::CaptureRequest::new(capability.workspace()),
            capture::CaptureLimits::default(),
            &mut budget,
            root,
        )
        .await?;
        if !target_capture.is_complete() {
            anyhow::bail!("canonical corpus is incomplete");
        }
        if proof.matches_capture(&authorization, &target_capture)? {
            break proof;
        }
    };
    let capture = Arc::new(target_capture);
    let basis = Arc::new(read_selection::select_source_basis_at(root, capture, &mut budget).await?);
    let read = WorkspaceRead::from_rooted_basis(basis.clone())?;
    Ok(Some((
        read,
        WorkspaceReadAdmission::Rooted(basis),
        SettledSearch {
            authorization,
            proof,
            deadline,
        },
    )))
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    query: &str,
    kind: Option<&str>,
    status: Option<&str>,
    depth: Option<&str>,
    with_evidence: bool,
    no_evidence: bool,
    since: Option<&str>,
    no_expand: bool,
    mode: SearchMode,
    limit: usize,
    json: bool,
) -> anyhow::Result<()> {
    if query.trim().is_empty() {
        anyhow::bail!("Search query cannot be empty.");
    }

    // Parse --since (YYYY-MM-DD) once, fail fast on bad input.
    let since_dt = if let Some(s) = since {
        match chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
            Ok(d) => Some(d.and_hms_opt(0, 0, 0).unwrap()),
            Err(e) => anyhow::bail!("Invalid --since date '{}' (expected YYYY-MM-DD): {}", s, e),
        }
    } else {
        None
    };

    #[cfg(feature = "semantic-search")]
    let (read, permit, settled) = if mode != SearchMode::Keyword {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        match open_settled_search(deadline).await? {
            Some((read, permit, settled)) => (read, permit, Some(settled)),
            None if mode == SearchMode::Semantic => {
                anyhow::bail!("semantic authorization required; run `forgeplan setup --semantic`")
            }
            None => {
                let (_, common::ReadSource::Captured(read), permit) =
                    common::open_read_source(&[]).await?;
                (read, permit, None)
            }
        }
    } else {
        let (_, common::ReadSource::Captured(read), permit) = common::open_read_source(&[]).await?;
        (read, permit, None)
    };
    // Keep the read admission alive until the query finishes.
    #[cfg(not(feature = "semantic-search"))]
    let (_, common::ReadSource::Captured(read), _permit) = common::open_read_source(&[]).await?;

    // Build composite filter from CLI flags.
    let filter = build_filter(kind, status, depth, with_evidence, no_evidence, since_dt);

    match mode {
        SearchMode::Keyword => run_keyword(query, kind, filter.as_ref(), limit, json, &read).await,
        SearchMode::Semantic => {
            run_constellation(
                &read,
                query,
                filter.as_ref(),
                limit,
                json,
                #[cfg(feature = "semantic-search")]
                &permit,
                #[cfg(feature = "semantic-search")]
                settled.as_ref().expect("semantic authorization"),
            )
            .await
        }
        SearchMode::Smart => {
            run_smart(
                query,
                filter,
                no_expand,
                limit,
                json,
                &read,
                #[cfg(feature = "semantic-search")]
                settled.as_ref().map(|settled| (settled, &permit)),
            )
            .await
        }
    }
}

async fn run_constellation(
    read: &WorkspaceRead,
    query: &str,
    filter: Option<&forgeplan_core::search::filter::ArtifactFilter>,
    limit: usize,
    json: bool,
    #[cfg(feature = "semantic-search")]
    permit: &forgeplan_core::workspace::lock::WorkspaceReadAdmission,
    #[cfg(feature = "semantic-search")] settled: &SettledSearch,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "semantic-search"))]
    {
        let _ = (read, query, filter, limit, json);
        Err(anyhow::Error::new(SemanticUnavailable::FeatureDisabled))
    }
    #[cfg(feature = "semantic-search")]
    {
        use forgeplan_core::search::semantic::SettledSemanticOutcome;
        let row_limit = read
            .records()
            .len()
            .saturating_add(
                read.rooted_basis()
                    .and_then(|basis| basis.manifest())
                    .map_or(0, |manifest| manifest.section_bindings.len()),
            )
            .max(1);
        let outcome = forgeplan_core::search::semantic::query_settled_semantic(
            read,
            permit,
            &settled.authorization,
            &settled.proof,
            query,
            row_limit,
            settled.deadline,
        )
        .await?;
        let expected_keys: std::collections::HashSet<_> = read
            .records()
            .iter()
            .filter(|record| semantic_matches(filter, record))
            .map(|record| record.canonical_key.as_str())
            .collect();
        let expected_rows = match &outcome {
            SettledSemanticOutcome::Managed(_) => expected_rows_for_capture(read, &expected_keys)?,
            SettledSemanticOutcome::LegacyV5 { .. } => expected_keys.len(),
        };
        let mut scores = std::collections::HashMap::<&str, f64>::new();
        let mut eligible_rows = 0;
        let (index, semantic_scope, available) = match &outcome {
            SettledSemanticOutcome::Managed(result) => {
                for hit in &result.hits {
                    let key = hit.parent_key.as_deref().unwrap_or(&hit.canonical_key);
                    let record = read
                        .get_record_by_key(key)
                        .ok_or_else(|| anyhow::anyhow!("semantic hit has no captured artifact"))?;
                    if !semantic_matches(filter, record) || !hit.similarity.is_finite() {
                        continue;
                    }
                    eligible_rows += 1;
                    scores
                        .entry(key)
                        .and_modify(|score| *score = score.max(hit.similarity))
                        .or_insert(hit.similarity);
                }
                (
                    "constellation",
                    result.semantic_scope,
                    result.eligible_rows > 0,
                )
            }
            SettledSemanticOutcome::LegacyV5 {
                hits,
                eligible_rows: total,
                ..
            } => {
                for hit in hits {
                    let key = hit.record.canonical_key.as_str();
                    let record = read
                        .get_record_by_key(key)
                        .ok_or_else(|| anyhow::anyhow!("semantic hit has no captured artifact"))?;
                    let similarity = hit.similarity();
                    if !semantic_matches(filter, record) || !similarity.is_finite() {
                        continue;
                    }
                    eligible_rows += 1;
                    scores
                        .entry(key)
                        .and_modify(|score| *score = score.max(similarity))
                        .or_insert(similarity);
                }
                ("identity-v5", "prefix", *total > 0)
            }
        };
        if !available {
            return Err(anyhow::Error::new(SemanticUnavailable::NoEligibleRows {
                eligible_rows: 0,
                expected_rows,
            }));
        }
        let mut ranked: Vec<_> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        ranked.truncate(limit);
        let count = ranked.len();
        let records = ranked.into_iter().map(|(key, similarity)| {
            read.get_record_by_key(key)
                .map(|record| (record, key, similarity))
                .ok_or_else(|| anyhow::anyhow!("Search hit {key} has no captured artifact"))
        });
        if json {
            let mut rows = Vec::with_capacity(count);
            for hit in records {
                let (record, key, similarity) = hit?;
                rows.push(semantic_json_row(record, key, similarity));
            }
            let mut payload = serde_json::json!({
                "results": rows, "index": index, "mode": "semantic",
                "semantic_available": available,
                "eligible_rows": eligible_rows, "expected_rows": expected_rows,
                "semantic_scope": semantic_scope, "snapshot_id": read.snapshot_id(),
                "persisted": matches!(&outcome, SettledSemanticOutcome::LegacyV5 { .. }) || read.is_persisted(),
                "source_set_digest": read.source_set_digest(),
            });
            if crate::json_envelope::selected_version()
                == Some(crate::json_envelope::JsonVersion::V2)
                && let (
                    forgeplan_core::constellation::runtime::SemanticSettle::LegacyV5(proof),
                    SettledSemanticOutcome::LegacyV5 {
                        artifacts_version,
                        relations_version,
                        evidence_version,
                        ..
                    },
                ) = (&settled.proof, &outcome)
            {
                let object = payload.as_object_mut().expect("semantic report");
                object.insert(
                    "profile_digest".into(),
                    serde_json::json!(proof.profile_digest()),
                );
                object.insert(
                    "model_snapshot_digest".into(),
                    serde_json::json!(proof.snapshot_digest()),
                );
                object.insert(
                    "legacy_source_digest".into(),
                    serde_json::json!(proof.source_digest()),
                );
                object.insert(
                    "pinned_artifacts_version".into(),
                    serde_json::json!(artifacts_version),
                );
                object.insert(
                    "pinned_relations_version".into(),
                    serde_json::json!(relations_version),
                );
                object.insert(
                    "pinned_evidence_version".into(),
                    serde_json::json!(evidence_version),
                );
            }
            crate::json_envelope::emit_result(&payload)?;
        } else {
            {
                let mut out = std::io::stdout().lock();
                for hit in records {
                    let (record, _, similarity) = hit?;
                    write_semantic_row(&mut out, record, similarity)?;
                }
            }
            ui::info(&format!("{count} semantic results"));
            if eligible_rows < expected_rows {
                ui::info(&format!(
                    "Semantic coverage: {}/{} current input rows are eligible",
                    eligible_rows, expected_rows
                ));
            }
        }
        Ok(())
    }
}

#[cfg(feature = "semantic-search")]
fn semantic_json_row(record: &ArtifactRecord, key: &str, similarity: f64) -> serde_json::Value {
    serde_json::json!({
        "id": record.id, "title": record.title, "kind": record.kind,
        "status": record.status, "similarity": similarity,
        "score": similarity, "distance": 1.0 - similarity,
        "canonical_key": record.canonical_key, "document_key": key,
        "mode": "semantic",
    })
}

#[cfg(feature = "semantic-search")]
fn write_semantic_row(
    out: &mut impl std::io::Write,
    record: &ArtifactRecord,
    similarity: f64,
) -> std::io::Result<()> {
    writeln!(
        out,
        "{}  {:.3}  {}",
        record.id,
        similarity,
        sanitize_for_hint(&record.title)
    )
}

/// How many semantic rows the current source set is expected to hold under the
/// filter: one per artifact, plus one per section the capture actually holds
/// for those artifacts.
///
/// This counts section MEMBERSHIP, not the presence of a pinned sections table.
/// Three tables are always pinned, so "a sections version exists" says nothing
/// about whether any section was ever published — and a
/// `semantic_unavailable` capture pins the table with zero members. Counting
/// those would claim coverage that does not exist and make
/// `eligible_rows < expected_rows` print a permanent, meaningless gap. A
/// capture with no sections contributes zero, which is exactly what
/// `semantic_scope: prefix` says alongside it.
#[cfg(feature = "semantic-search")]
fn expected_rows_for_capture(
    read: &WorkspaceRead,
    expected_keys: &std::collections::HashSet<&str>,
) -> anyhow::Result<usize> {
    if let Some(basis) = read.rooted_basis() {
        Ok(
            forgeplan_core::constellation::facade::rooted_expected_semantic_rows(
                basis,
                expected_keys,
            )?,
        )
    } else {
        let capture = read
            .captured()
            .ok_or_else(|| anyhow::anyhow!("semantic capture is unavailable"))?;
        Ok(expected_rows(capture.sections.as_slice(), expected_keys))
    }
}

/// The membership count itself, over the section slice — separated from the
/// view plumbing so it can be exercised without a capture on disk.
#[cfg(feature = "semantic-search")]
fn expected_rows(
    sections: &[forgeplan_core::constellation::capture::CapturedSection],
    expected_keys: &std::collections::HashSet<&str>,
) -> usize {
    let section_rows = sections
        .iter()
        .filter(|section| expected_keys.contains(section.parent_key.as_str()))
        .count();
    expected_keys.len() + section_rows
}

#[cfg(any(test, feature = "semantic-search"))]
fn semantic_matches(
    filter: Option<&forgeplan_core::search::filter::ArtifactFilter>,
    record: &forgeplan_core::db::store::ArtifactRecord,
) -> bool {
    filter.is_none_or(|filter| filter.matches(record))
}

fn build_filter(
    kind: Option<&str>,
    status: Option<&str>,
    depth: Option<&str>,
    with_evidence: bool,
    no_evidence: bool,
    since: Option<chrono::NaiveDateTime>,
) -> Option<forgeplan_core::search::filter::ArtifactFilter> {
    use forgeplan_core::search::filter::ArtifactFilter;
    let mut filters: Vec<ArtifactFilter> = Vec::new();
    if let Some(k) = kind {
        filters.push(ArtifactFilter::Kind(k.to_string()));
    }
    if let Some(s) = status {
        filters.push(ArtifactFilter::Status(s.to_string()));
    }
    if let Some(d) = depth {
        filters.push(ArtifactFilter::Depth(d.to_string()));
    }
    if with_evidence {
        filters.push(ArtifactFilter::HasEvidence);
    }
    if no_evidence {
        filters.push(ArtifactFilter::NoEvidence);
    }
    if let Some(dt) = since {
        filters.push(ArtifactFilter::CreatedAfter(dt));
    }
    if filters.is_empty() {
        None
    } else if filters.len() == 1 {
        Some(filters.into_iter().next().unwrap())
    } else {
        Some(ArtifactFilter::And(filters))
    }
}

/// Keyword-only search (substring grep on title + body).
async fn run_keyword(
    query: &str,
    kind: Option<&str>,
    filter: Option<&forgeplan_core::search::filter::ArtifactFilter>,
    limit: usize,
    json: bool,
    read: &WorkspaceRead,
) -> anyhow::Result<()> {
    let mut hits = read.search_body(query, kind);
    hits.retain(|record| filter.is_none_or(|filter| filter.matches(record)));
    hits.truncate(limit);

    if hits.is_empty() {
        // PRD-071: empty-result hints from search_hints are advisory; pick
        // primary action and surface it as Next:/_next_action.
        let advisory = forgeplan_core::hints::search_hints(query, 0);
        if json {
            let payload = serde_json::json!({
                "results": [],
                "_next_action": hints::primary_action(&advisory),
            });
            crate::json_envelope::emit_result(&payload)?;
        } else {
            ui::info(&format!("No results for \"{}\"", query));
            print!("{}", forgeplan_core::hints::format_hints(&advisory));
            print!("{}", hints::render_next_action_line(&advisory));
        }
        return Ok(());
    }

    let next_hints: Vec<Hint> = vec![
        Hint::info("Top result").with_action(format!("forgeplan get {}", hits[0].canonical_key)),
    ];

    if json {
        let json_data: Vec<_> = hits
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "canonical_key": r.canonical_key,
                    "kind": r.kind,
                    "status": r.status,
                    "title": r.title,
                    "mode": "keyword",
                })
            })
            .collect();
        let payload = serde_json::json!({
            "results": json_data,
            "_next_action": hints::primary_action(&next_hints),
        });
        crate::json_envelope::emit_result(&payload)?;
        return Ok(());
    }

    println!("Found {} artifact(s) matching \"{}\":\n", hits.len(), query);

    for record in &hits {
        // SEC-H1 (CWE-117 / CWE-150): titles are attacker-controllable via
        // frontmatter / CSV import; sanitize before TTY emission to
        // neutralise ANSI/bidi/control bytes.
        println!(
            "  {} [{}] \"{}\"",
            record.id,
            record.kind,
            sanitize_for_hint(&record.title)
        );

        let query_lower = query.to_lowercase();
        let mut match_count = 0;
        for (i, line) in record.body.lines().enumerate() {
            if line.to_lowercase().contains(&query_lower) {
                let display = if line.chars().count() > 100 {
                    format!("{}...", line.chars().take(100).collect::<String>())
                } else {
                    line.to_string()
                };
                println!("    L{}: {}", i + 1, display.trim());
                match_count += 1;
                if match_count >= 3 {
                    let remaining: usize = record
                        .body
                        .lines()
                        .skip(i + 1)
                        .filter(|l| l.to_lowercase().contains(&query_lower))
                        .count();
                    if remaining > 0 {
                        println!("    ... and {} more match(es)", remaining);
                    }
                    break;
                }
            }
        }
        println!();
    }

    print!("{}", hints::render_next_action_line(&next_hints));

    Ok(())
}

/// Smart search: keyword + semantic + graph boosters.
/// Graceful degradation: if embeddings unavailable, uses keyword only + hint.
async fn run_smart(
    query: &str,
    filter: Option<forgeplan_core::search::filter::ArtifactFilter>,
    no_expand: bool,
    limit: usize,
    json: bool,
    read: &WorkspaceRead,
    #[cfg(feature = "semantic-search")] semantic: Option<(
        &SettledSearch,
        &forgeplan_core::workspace::lock::WorkspaceReadAdmission,
    )>,
) -> anyhow::Result<()> {
    use forgeplan_core::search::smart;

    let records = read.records();
    if records.is_empty() {
        // PRD-071: empty workspace — primary action is to create something.
        let next_hints: Vec<Hint> = vec![
            Hint::info("No artifacts in workspace")
                .with_action("forgeplan new prd \"<title>\"".to_string()),
        ];
        if json {
            let payload = serde_json::json!({
                "results": [],
                "_next_action": hints::primary_action(&next_hints),
            });
            crate::json_envelope::emit_result(&payload)?;
        } else {
            ui::info("No artifacts found.");
            let advisory = forgeplan_core::hints::search_hints(query, 0);
            print!("{}", forgeplan_core::hints::format_hints(&advisory));
            print!("{}", hints::render_next_action_line(&next_hints));
        }
        return Ok(());
    }

    #[cfg(feature = "semantic-search")]
    let (semantic_scores, has_embeddings) = if let Some((settled, permit)) = semantic {
        forgeplan_core::search::semantic::workspace_semantic_scores_settled(
            read,
            permit,
            &settled.authorization,
            &settled.proof,
            query,
            read.records()
                .len()
                .saturating_add(
                    read.rooted_basis()
                        .and_then(|basis| basis.manifest())
                        .map_or(0, |manifest| manifest.section_bindings.len()),
                )
                .max(1),
            settled.deadline,
        )
        .await?
    } else {
        (None, false)
    };
    #[cfg(not(feature = "semantic-search"))]
    let (semantic_scores, has_embeddings) = (None, false);

    // Build knowledge graph for centrality booster + neighbor expansion.
    // --no-expand disables expansion (graph passed as None) AND drops the
    // centrality booster — acceptable trade-off for "strict matches only".
    let graph = if no_expand {
        None
    } else {
        Some(read.knowledge_graph())
    };

    let results = smart::smart_search(
        records,
        query,
        graph.as_ref(),
        semantic_scores.as_ref(),
        filter.as_ref(),
        limit,
    );

    if results.is_empty() {
        let advisory = forgeplan_core::hints::search_hints(query, 0);
        if json {
            let payload = serde_json::json!({
                "results": [],
                "_next_action": hints::primary_action(&advisory),
            });
            crate::json_envelope::emit_result(&payload)?;
        } else {
            ui::info(&format!("No results for \"{}\"", query));
            print!("{}", forgeplan_core::hints::format_hints(&advisory));
            print!("{}", hints::render_next_action_line(&advisory));
        }
        return Ok(());
    }

    let top_key = results[0].canonical_key.clone();
    let next_hints: Vec<Hint> = if !has_embeddings {
        vec![
            Hint::info("Smart search ran without embeddings")
                .with_action("forgeplan embed".to_string()),
        ]
    } else {
        vec![Hint::info("Top result").with_action(format!("forgeplan get {}", top_key))]
    };

    if json {
        let json_data: Vec<_> = results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "id": r.id,
                    "canonical_key": r.canonical_key,
                    "kind": r.kind,
                    "status": r.status,
                    "title": r.title,
                    "score": (r.score * 100.0).round() / 100.0,
                    "keyword_score": (r.keyword_score * 100.0).round() / 100.0,
                    "bm25_score": (r.bm25_score * 100.0).round() / 100.0,
                    "semantic_score": (r.semantic_score * 100.0).round() / 100.0,
                    "r_eff": (r.r_eff * 100.0).round() / 100.0,
                    "graph_centrality": (r.graph_centrality * 100.0).round() / 100.0,
                    "expanded_from": r.expanded_from,
                    "mode": "smart",
                    "semantic_available": has_embeddings,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "results": json_data,
            "semantic_available": has_embeddings,
            "_next_action": hints::primary_action(&next_hints),
        });
        crate::json_envelope::emit_result(&payload)?;
    } else {
        println!(
            "Found {} result(s) for \"{}\" (smart search):\n",
            results.len(),
            query
        );
        for r in &results {
            // PROB-032 fix: pre-fix displayed `r.keyword_score` (substring
            // match) but `combined_score` actually uses
            // `max(bm25_score, keyword_score)`. When a query matched via BM25
            // tokenization but had no substring presence (e.g. "auth" matches
            // "authentication" via stemming but not substring), `kw=0.0` was
            // shown despite the keyword channel contributing the entire base
            // score — total > 0 with all displayed components 0.0. Display
            // the MAX of both channels so the breakdown reflects the actual
            // contributor. Precision bumped к {:.2} so small contributions
            // (0.02–0.09) no longer round-down к 0.0.
            let kw_channel = r.bm25_score.max(r.keyword_score);
            let signals = format!(
                "kw={:.2} sem={:.2} r={:.2} g={:.2}",
                kw_channel, r.semantic_score, r.r_eff, r.graph_centrality
            );
            println!(
                "  {:.2}  {} [{}|{}] \"{}\"",
                r.score,
                r.id,
                r.kind,
                r.status,
                sanitize_for_hint(&r.title)
            );
            if let Some(parent) = &r.expanded_from {
                println!("        via {} (expanded neighbor)", parent);
            }
            println!("        {}", signals);
        }

        if !has_embeddings {
            println!();
            println!("  Tip: run `forgeplan embed` to enable semantic search for better results.");
        }
        print!("{}", hints::render_next_action_line(&next_hints));
    }

    Ok(())
}

#[cfg(all(test, feature = "semantic-search"))]
mod tests {
    use super::expected_rows;

    use forgeplan_core::constellation::capture::CapturedSection;
    use std::collections::HashSet;

    #[tokio::test]
    async fn semantic_rows_sanitize_only_terminal_titles() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace =
            forgeplan_core::workspace::init_workspace(tmp.path(), "Semantic title fixture")
                .unwrap();
        let title = "Safe \u{200B}to\u{202E} read\nnow";
        std::fs::write(
            workspace.join("prds/prd-title-safety.md"),
            format!(
                "---\nid: PRD-001\nslug: prd-title-safety\nkind: prd\nstatus: draft\n\
                 title: {}\n---\n\nBody.\n",
                serde_json::to_string(title).unwrap(),
            ),
        )
        .unwrap();
        let read = crate::commands::common::workspace_read(&workspace)
            .await
            .unwrap();
        let key = "prd-title-safety";
        let record = read.get_record_by_key(key).unwrap();

        let mut output = Vec::new();
        super::write_semantic_row(&mut output, record, 0.75).unwrap();
        assert_eq!(output, b"PRD-001  0.750  Safe to readnow\n");
        assert_eq!(
            super::semantic_json_row(record, key, 0.75),
            serde_json::json!({
                "id": "PRD-001", "title": title, "kind": "prd", "status": "draft",
                "similarity": 0.75, "score": 0.75, "distance": 0.25,
                "canonical_key": key, "document_key": key, "mode": "semantic",
            }),
        );
    }

    fn section(parent: &str, ordinal: u32) -> CapturedSection {
        let start = ordinal as usize * 10;
        CapturedSection {
            canonical_key: format!("{parent}#s{ordinal}"),
            parent_key: parent.to_string(),
            ordinal,
            byte_start: start,
            byte_end: start + 10,
            heading: None,
            level: None,
            content: forgeplan_core::constellation::capture::CapturedText::try_copy_from("body")
                .unwrap(),
            input_digest: String::new(),
            parent_input_digest: String::new(),
        }
    }

    fn keys<'a>(ids: &[&'a str]) -> HashSet<&'a str> {
        ids.iter().copied().collect()
    }

    /// The whole point of the change: artifacts with NO published sections must
    /// not have section rows counted for them. A `semantic_unavailable`
    /// capture is exactly this shape, and the old table-version check counted
    /// nothing extra only by luck.
    #[test]
    fn a_capture_with_no_sections_yields_one_row_per_artifact() {
        assert_eq!(expected_rows(&[], &keys(&["prd-auth", "rfc-wire"])), 2);
    }

    /// Sections under the filter are counted: two artifacts, two sections
    /// each.
    #[test]
    fn sections_of_filtered_artifacts_are_counted() {
        let sections = vec![
            section("prd-auth", 0),
            section("prd-auth", 1),
            section("rfc-wire", 0),
            section("rfc-wire", 1),
        ];
        assert_eq!(
            expected_rows(&sections, &keys(&["prd-auth", "rfc-wire"])),
            6
        );
    }

    /// Sections of an artifact OUTSIDE the filter are not counted — the
    /// denominator has to describe the filter, not the corpus.
    #[test]
    fn sections_outside_the_filter_are_not_counted() {
        let sections = vec![
            section("prd-auth", 0),
            section("prd-auth", 1),
            section("prd-other", 0),
            section("prd-other", 1),
        ];
        assert_eq!(expected_rows(&sections, &keys(&["prd-auth"])), 3);
    }

    /// An empty filter matches no artifact, so nothing is expected — including
    /// no section rows, even for artifacts that have them.
    #[test]
    fn an_empty_key_set_expects_nothing() {
        let sections = vec![section("prd-auth", 0), section("prd-auth", 1)];
        assert_eq!(expected_rows(&sections, &keys(&[])), 0);
    }
}

#[cfg(test)]
mod semantic_filter_tests {
    use super::{build_filter, semantic_matches};
    use forgeplan_core::db::store::ArtifactRecord;

    fn record() -> ArtifactRecord {
        ArtifactRecord {
            canonical_key: "prd-alpha".into(),
            id: "PRD-001".into(),
            kind: "prd".into(),
            status: "active".into(),
            title: "Alpha".into(),
            body: String::new(),
            depth: "deep".into(),
            author: None,
            parent_epic: None,
            r_eff_score: 0.5,
            valid_until: None,
            created_at: "2026-02-01T00:00:00Z".into(),
            updated_at: "2026-02-01T00:00:00Z".into(),
            tags: Vec::new(),
            body_hash: None,
            embedding: None,
        }
    }

    #[test]
    fn semantic_composite_filters_apply_all_predicates() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let filter = build_filter(
            Some("PRD"),
            Some("ACTIVE"),
            Some("deep"),
            true,
            false,
            Some(date),
        );
        let mut hit = record();
        assert!(semantic_matches(filter.as_ref(), &hit));
        hit.kind = "rfc".into();
        assert!(!semantic_matches(filter.as_ref(), &hit));
        hit.kind = "prd".into();
        hit.status = "draft".into();
        assert!(!semantic_matches(filter.as_ref(), &hit));
        hit.status = "active".into();
        hit.depth = "standard".into();
        assert!(!semantic_matches(filter.as_ref(), &hit));
        hit.depth = "deep".into();
        hit.r_eff_score = 0.0;
        assert!(!semantic_matches(filter.as_ref(), &hit));
        hit.r_eff_score = 0.5;
        hit.created_at = "2025-01-01T00:00:00Z".into();
        assert!(!semantic_matches(filter.as_ref(), &hit));
        assert!(!semantic_matches(
            build_filter(None, None, None, false, true, None).as_ref(),
            &record()
        ));
    }
}
