use chrono::{NaiveDate, Utc};

use forgeplan_core::artifact::frontmatter::Frontmatter;
use forgeplan_core::artifact::types::{ArtifactKind, Mode};
use forgeplan_core::hints;
use forgeplan_core::scoring::fgr;
use forgeplan_core::scoring::reff::{self, EvidenceItem};

use crate::commands::common;
use crate::ui;

/// Score all active decision artifacts; persist R_eff when a legacy store exists.
pub async fn run_all(json: bool) -> anyhow::Result<()> {
    use forgeplan_core::artifact::types::DECISION_KINDS_EVIDENCE;

    // Score the rooted canonical capture; persist scores only for matching
    // legacy cache rows while holding the workspace lock.
    let (ws, lock, store) = common::open_store_locked_tolerating_constellation().await?;
    let store = if store.is_some() {
        drop(store);
        common::prepare_store_locked_checked(&ws, &lock, &[]).await?
    } else {
        store
    };

    if store.is_none() {
        common::note_constellation_owns_index();
    }
    let common::ReadSource::Captured(read) = common::read_source_for(&ws, &lock).await?;
    let records = read.list_records(None);

    let decision_records: Vec<_> = records
        .iter()
        .filter(|r| r.status == "active" && DECISION_KINDS_EVIDENCE.contains(&r.kind.as_str()))
        .collect();

    if decision_records.is_empty() {
        if json {
            // The SAME envelope as the populated path below, with empty
            // arrays. Printing a bare `[]` here made `results` and `errors`
            // disappear exactly when a consumer had nothing to score, so
            // `"results" in payload` was false for an empty workspace and
            // true for a populated one — the schema was stable only when
            // there was work to report.
            let payload = serde_json::json!({
                "results": Vec::<serde_json::Value>::new(),
                "errors": Vec::<serde_json::Value>::new(),
            });
            crate::json_envelope::emit_result(&payload)?;
        } else {
            println!("  No active decision artifacts found.");
        }
        return Ok(());
    }

    if !json {
        println!(
            "  Scoring {} active decision artifacts...",
            decision_records.len()
        );
        println!();
    }
    let mut results = Vec::new();
    let mut errors: Vec<serde_json::Value> = Vec::new();
    for record in &decision_records {
        let report = match reff::assurance_report_captured(&record.canonical_key, &read).await {
            Ok(report) => report,
            Err(e) => {
                let msg = e.to_string();
                eprintln!("  Warning: could not score {}: {msg}", record.id);
                let output_message = if crate::json_envelope::selected_version()
                    == Some(crate::json_envelope::JsonVersion::V2)
                {
                    "scoring failed"
                } else {
                    &msg
                };
                errors.push(serde_json::json!({"id": record.id, "error": output_message}));
                continue;
            }
        };
        if let Some(store) = &store {
            let cache_result = match store
                .resolve_canonical_key(&lock, &record.canonical_key)
                .await
            {
                Ok(Some(key)) if key == record.canonical_key => {
                    store
                        .update_r_eff_score(&lock, &record.canonical_key, report.r_eff)
                        .await
                }
                Ok(Some(_)) => Err(anyhow::anyhow!(
                    "legacy index does not match the selected artifact identity"
                )),
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(e) = cache_result {
                let msg = e.to_string();
                eprintln!("  Warning: could not score {}: {msg}", record.id);
                let output_message = if crate::json_envelope::selected_version()
                    == Some(crate::json_envelope::JsonVersion::V2)
                {
                    "scoring failed"
                } else {
                    &msg
                };
                errors.push(serde_json::json!({"id": record.id, "error": output_message}));
                continue;
            }
        }
        let r_eff = report.r_eff;

        if !json {
            let symbol = if r_eff >= 0.5 {
                "+"
            } else if r_eff >= 0.1 {
                "~"
            } else {
                "!"
            };
            println!("  {} {} → R_eff={:.2}", symbol, record.id, r_eff);
        }
        results.push(serde_json::json!({"id": record.id, "r_eff": r_eff}));
    }

    if json {
        // Round 8 audit MED-4: include `errors` so scripted consumers can
        // distinguish partial vs full success. Empty array stays present so
        // the schema is stable.
        let payload = serde_json::json!({
            "results": results,
            "errors": errors,
        });
        crate::json_envelope::emit_result(&payload)?;
    } else {
        let high = results
            .iter()
            .filter(|r| r["r_eff"].as_f64().unwrap_or(0.0) >= 0.5)
            .count();
        let total = results.len();
        println!();
        println!("  {}/{} artifacts with R_eff >= 0.5", high, total);
        if !errors.is_empty() {
            println!("  ! {} artifacts skipped due to errors", errors.len());
        }
    }

    Ok(())
}

pub async fn run(id: Option<&str>, json: bool) -> anyhow::Result<()> {
    let Some(target_id_input) = id else {
        if json
            && crate::json_envelope::selected_version()
                == Some(crate::json_envelope::JsonVersion::V2)
        {
            crate::json_envelope::emit_failure(
                &(),
                "invalid_arguments",
                "command failed",
                &serde_json::Map::new(),
            )?;
            eprintln!("Error: invalid_arguments: command failed");
            std::process::exit(1);
        }
        anyhow::bail!("Usage: forgeplan score <ID>");
    };

    let (ws, lock, store) = common::open_store_locked_tolerating_constellation().await?;
    if store.is_none() {
        common::note_constellation_owns_index();
    }
    let common::ReadSource::Captured(read) = common::read_source_for(&ws, &lock).await?;
    let view = score_from_read(target_id_input, &read).await?;

    // Keep the legacy score cache in step when it already contains this exact
    // canonical row. A newly discovered Markdown document has no legacy row to
    // update, so its score is still computed from the captured source without
    // weakening the reopened-index identity check.
    if let Some(store) = store {
        let key = view.target.canonical_key.as_str();
        match store.resolve_canonical_key(&lock, key).await? {
            Some(stored_key) if stored_key == key => {
                drop(store);
                let prepared = common::prepare_store_locked_checked(&ws, &lock, &[(key, true)])
                    .await?
                    .ok_or_else(|| {
                        anyhow::anyhow!("legacy index ownership changed during scoring")
                    })?;
                if let Err(error) = prepared
                    .update_r_eff_score(&lock, key, view.report.r_eff)
                    .await
                {
                    eprintln!("  Warning: could not persist R_eff score: {error}");
                    eprintln!("Fix: forgeplan score --all");
                }
            }
            Some(_) => anyhow::bail!("legacy index does not match the selected artifact identity"),
            None => {}
        }
    }

    render_score(view, json)
}

/// Everything `score <id>` prints, from whichever projection answered.
///
/// One struct rather than two renderers: a migrated answer that formatted its
/// own numbers is exactly how `weakest_link` starts reading `null` while the
/// same artifact prints a real one on a legacy workspace.
struct ScoreView {
    target: forgeplan_core::db::store::ArtifactRecord,
    target_ref: String,
    report: reff::AssuranceReport,
    evidence_items: Vec<EvidenceItem>,
    fgr_score: fgr::FgrScore,
}

fn not_found(input: &str) -> anyhow::Error {
    anyhow::anyhow!("Artifact '{input}' not found\nFix: forgeplan list")
}

/// Compute the same recursive report from the captured canonical read for
/// either workspace layout. The caller separately persists the score only
/// when a matching legacy cache row already exists.
async fn score_from_read(
    input: &str,
    read: &forgeplan_core::constellation::workspace_read::WorkspaceRead,
) -> anyhow::Result<ScoreView> {
    let resolution = common::resolve_against_capture(read, input);
    let (target_id, _) = common::require_found_identity(input, &resolution)?;
    let target = read
        .get_record(&target_id)
        .cloned()
        .ok_or_else(|| not_found(&target_id))?;
    let target_ref =
        forgeplan_core::artifact::frontmatter::refs_form_from_body(&target.body, &target.id);

    let report = reff::assurance_report_captured(&target_id, read).await?;

    let graph = reff::AssuranceSource::Read(read);
    let evidence_items = reff::linked_evidence_items(&graph, &target_id).await?;
    let link_count = reff::relation_link_count(&graph, &target_id).await?;
    let fgr_score = compute_fgr(&target, report.r_eff, link_count)?;

    Ok(ScoreView {
        target,
        target_ref,
        report,
        evidence_items,
        fgr_score,
    })
}

/// F-G-R over one record. Same inputs on both projections: the body and an
/// EMPTY frontmatter, exactly as the legacy path always passed — the CLI has
/// never scored the frontmatter fields here, and a migrated workspace must not
/// start doing so behind the cutover.
fn compute_fgr(
    target: &forgeplan_core::db::store::ArtifactRecord,
    r_eff: f64,
    link_count: usize,
) -> anyhow::Result<fgr::FgrScore> {
    let kind: ArtifactKind = target.kind.parse().unwrap_or_else(|_| {
        eprintln!(
            "  Warning: unknown kind '{}', defaulting to Note",
            target.kind
        );
        ArtifactKind::Note
    });
    let depth: Mode = target.depth.parse().unwrap_or_else(|_| {
        eprintln!(
            "  Warning: unknown depth '{}', defaulting to Standard",
            target.depth
        );
        Mode::Standard
    });
    let frontmatter: Frontmatter = Frontmatter::new();

    // Determine staleness from valid_until
    let is_stale = target
        .valid_until
        .as_deref()
        .and_then(|s| {
            NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().or_else(|| {
                chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
                    .ok()
                    .map(|dt| dt.date())
            })
        })
        .map(|d| Utc::now().date_naive() > d)
        .unwrap_or(false);

    let fpf_weights = common::config().ok().and_then(|c| c.fpf.map(|f| f.weights));
    Ok(fgr::compute(
        &target.id,
        &target.body,
        &frontmatter,
        &kind,
        &depth,
        r_eff,
        link_count,
        is_stale,
        fpf_weights.as_ref(),
    ))
}

fn render_score(view: ScoreView, json: bool) -> anyhow::Result<()> {
    let ScoreView {
        target,
        target_ref,
        report,
        evidence_items,
        fgr_score,
    } = view;
    // --- R_eff Confidence Interval (PRD-040 FR-002) ---
    // Centre the band on the score this command actually reports (the recursive
    // walk), not on the flat self-score. `r_eff_with_ci` derives its own point
    // from `r_eff()`, which ignores dependencies and the evidence-type
    // modifier — using it here printed a band that did not contain the R_eff
    // shown two lines below it.
    let ci = reff::r_eff_ci_around(report.r_eff, &evidence_items);

    // --- JSON output ---
    if json {
        let evidence_json: Vec<_> = evidence_items
            .iter()
            .map(|item| {
                // ADR-020: terminal-status packs stay visible but marked.
                // `score` is the EFFECTIVE value the weakest-link min consumes;
                // `score_raw` and `type_modifier` expose the own-merit value and
                // the evidence-type deduction, so the R_eff arithmetic is
                // reconstructible from this payload alone.
                let item_score = reff::full_evidence_score(item);
                let item_score_raw = reff::raw_evidence_score(item);
                let type_modifier = reff::evidence_type_to_cl_modifier(&item.evidence_type);
                serde_json::json!({
                    "id": item.id,
                    "verdict": format!("{:?}", item.verdict),
                    "congruence_level": item.congruence_level,
                    "score": item_score,
                    "score_raw": item_score_raw,
                    "type_modifier": type_modifier,
                    "expired": item.valid_until.map(|dt| Utc::now().naive_utc() > dt).unwrap_or(false),
                    "status": item.status,
                    "excluded": !item.is_scoring_eligible(),
                })
            })
            .collect();

        // PRD-071 contract: surface deterministic primary next-action.
        // Reuse score_hints (already exposed in text mode). When all hints
        // are silent, fall back to "activate" (R_eff is healthy).
        // ADR-020: hints reason over the ACTIVE population — a superseded
        // CL0 pack must not trigger "fix CL0" advice, and all-terminal
        // means "no active evidence", not "has evidence".
        let cl0_count_json = evidence_items
            .iter()
            .filter(|e| e.is_scoring_eligible() && e.congruence_level == 0)
            .count();
        let score_hints_json = hints::score_hints(
            &target_ref,
            report.r_eff,
            evidence_items.iter().any(|e| e.is_scoring_eligible()),
            cl0_count_json,
        );
        let next_action_json = hints::primary_action(&score_hints_json).or_else(|| {
            if report.r_eff >= 0.5 && target.status == "draft" {
                Some(format!("forgeplan activate {}", target_ref))
            } else {
                None
            }
        });

        let json_data = serde_json::json!({
            "id": target.id,
            "title": target.title,
            "r_eff": report.r_eff,
            "r_eff_ci": {
                "point": ci.point,
                "low": ci.low,
                "high": ci.high,
                "evidence_count": ci.evidence_count,
                "stale_count": ci.stale_count,
                "insufficient": ci.is_insufficient(),
                "width": ci.width(),
            },
            "weakest_link": report.weakest_link,
            "factors": report.factors,
            "evidence": evidence_json,
            "fgr": {
                "formality": fgr_score.formality,
                "granularity": fgr_score.granularity,
                "reliability": fgr_score.reliability,
                "overall": fgr_score.overall(),
                "grade": fgr_score.grade(),
            },
            "_next_action": next_action_json,
        });
        crate::json_envelope::emit_result(&json_data)?;
        return Ok(());
    }

    // --- Styled display ---
    ui::header(&target.id, &target.title);

    // PRD-086 FR-001. "No evidence linked" is now only half a story for an
    // EvidencePack: it has no child evidence and it is not supposed to, because
    // it IS the evidence. The engine already scores it on its own fields — this
    // branch was announcing `R_eff = 0.0` over a report that said 1.00, which is
    // the same defect class the PRD exists to close, committed by the printer
    // rather than the scorer. Caught by dogfooding on the real graph; the unit
    // and integration tests both passed because neither reads this line.
    let is_evidence = target.kind.eq_ignore_ascii_case("evidence");
    if evidence_items.is_empty() && is_evidence {
        ui::info(&format!(
            "Leaf evidence — scored on its own structured fields. R_eff = {:.2}",
            report.r_eff
        ));
        if report.r_eff <= 0.1 {
            println!();
            ui::error_hint(
                "Structured fields missing or undeclared",
                &format!(
                    "forgeplan get {target_ref} — add `verdict:` and `congruence_level:` under `## Structured Fields`"
                ),
            );
        }
    } else if evidence_items.is_empty() {
        ui::info("No evidence linked. R_eff = 0.0");
        println!();
        ui::error_hint(
            "No evidence found",
            &format!(
                "forgeplan new evidence \"Benchmark for {}\" && forgeplan link EVID-NNN {} --relation informs",
                target_ref, target_ref
            ),
        );
    } else {
        ui::section("Evidence breakdown");
        for item in &evidence_items {
            let expired = item
                .valid_until
                .map(|dt| Utc::now().naive_utc() > dt)
                .unwrap_or(false);
            // Show the EFFECTIVE score — the number that actually reaches the
            // min. When the evidence-type modifier moved it, name the deduction
            // inline, so the gap between this line and the R_eff printed below
            // is explainable without reading the source.
            let item_score = reff::full_evidence_score(item);
            // Annotate the deduction that was ACTUALLY applied, not the nominal
            // one. The score is clamped at 0 and an expired pack decays to 0.1
            // before type is consulted, so the nominal modifier can be larger
            // than the distance between the two numbers — printing it there
            // would recreate, in the explanation, the very mismatch this line
            // exists to explain.
            let applied_deduction = (reff::raw_evidence_score(item) - item_score).max(0.0);
            // ADR-020: terminal packs stay listed, marked as excluded —
            // the history is visible, it just no longer speaks for NOW.
            let mut marks = String::new();
            if applied_deduction > 0.0 {
                marks.push_str(&format!(
                    " ({} −{:.1})",
                    format!("{:?}", item.evidence_type).to_lowercase(),
                    applied_deduction
                ));
            }
            if expired {
                marks.push_str(" (EXPIRED)");
            }
            if !item.is_scoring_eligible() {
                marks.push_str(&format!(" ({} — excluded from min)", item.status));
            }
            println!(
                "    {} [{:?}] CL{} = {:.1}{}",
                item.id, item.verdict, item.congruence_level, item_score, marks
            );
        }
        println!();

        let status = if report.r_eff >= 0.5 {
            "Adequate"
        } else if report.r_eff >= 0.3 {
            "Needs Review"
        } else {
            "AT RISK"
        };

        ui::kv(
            "R_eff",
            &format!("{} -- {}", ui::styled_reff(report.r_eff), status),
        );

        // Confidence interval (PRD-040 FR-002)
        if ci.evidence_count > 0 {
            let ci_label = if ci.is_insufficient() {
                format!("insufficient ({} evidence)", ci.evidence_count)
            } else if ci.stale_count > 0 {
                format!(
                    "[{:.2} — {:.2}] ({} fresh, {} stale)",
                    ci.low,
                    ci.high,
                    ci.evidence_count - ci.stale_count,
                    ci.stale_count
                )
            } else {
                format!(
                    "[{:.2} — {:.2}] ({} evidence)",
                    ci.low, ci.high, ci.evidence_count
                )
            };
            ui::kv("Confidence", &ci_label);
        }
    }

    if let Some(ref wl) = report.weakest_link {
        ui::kv("Weakest link", wl);
    }

    if !report.factors.is_empty() {
        println!();
        for factor in &report.factors {
            println!("  \u{2022} {}", factor);
        }
    }

    ui::section("Quality (F-G-R)");
    println!(
        "    Formality:    {:.2} ({})",
        fgr_score.formality,
        score_grade(fgr_score.formality)
    );
    println!(
        "    Granularity:  {:.2} ({})",
        fgr_score.granularity,
        score_grade(fgr_score.granularity)
    );
    println!(
        "    Reliability:  {:.2} ({})",
        fgr_score.reliability,
        score_grade(fgr_score.reliability)
    );
    println!(
        "    Overall:      {:.2} ({})",
        fgr_score.overall(),
        fgr_score.grade()
    );

    // Hints for low scores
    if fgr_score.formality < 0.4 {
        ui::warning("Fill in required sections to improve formality");
    }
    if fgr_score.granularity < 0.4 {
        ui::warning("Add more FR checkboxes to improve granularity");
    }
    if fgr_score.reliability < 0.3 {
        ui::warning("Add evidence with `forgeplan new evidence`");
    }

    // Contextual hints — same ACTIVE-population rule as the JSON path
    // (ADR-020 audit MAJOR: text and JSON hints must not contradict; a
    // superseded CL0 pack must not trigger fix-CL0 advice, and all-terminal
    // means "no active evidence").
    let has_evidence = evidence_items.iter().any(|e| e.is_scoring_eligible());
    let cl0_count = evidence_items
        .iter()
        .filter(|e| e.is_scoring_eligible() && e.congruence_level == 0)
        .count();
    let score_hints =
        forgeplan_core::hints::score_hints(&target_ref, report.r_eff, has_evidence, cl0_count);
    if !score_hints.is_empty() {
        print!("{}", forgeplan_core::hints::format_hints(&score_hints));
    }

    // PRD-071 contract: surface single primary next-action via Next: line.
    // Falls back to activate when score is healthy and artifact is still draft.
    let next_hints: Vec<forgeplan_core::hints::Hint> =
        if let Some(action) = hints::primary_action(&score_hints) {
            vec![forgeplan_core::hints::Hint::info("score advisory").with_action(action)]
        } else if report.r_eff >= 0.5 && target.status == "draft" {
            vec![
                forgeplan_core::hints::Hint::info("R_eff healthy — ready to activate")
                    .with_action(format!("forgeplan activate {}", target_ref)),
            ]
        } else {
            Vec::new()
        };
    print!(
        "{}",
        forgeplan_core::hints::render_next_action_line(&next_hints)
    );

    println!();

    Ok(())
}

/// Per-dimension grade (same thresholds as FgrScore::grade but for a single value).
fn score_grade(v: f64) -> &'static str {
    if v > 0.8 {
        "A"
    } else if v > 0.6 {
        "B"
    } else if v > 0.4 {
        "C"
    } else if v > 0.2 {
        "D"
    } else {
        "F"
    }
}

// PROB-031 fix: removed local `parse_evidence_from_record` and `extract_field`
// — they duplicated forgeplan_core::scoring::evidence::parse_evidence_from_record
// but with a DIFFERENT default: CL0 (penalty 0.9) vs core's CL3 (no penalty,
// trust-local default).
//
// This caused a visible contradiction: the per-item "breakdown" line used CLI
// parser and showed "EVID-001 [Supports] CL0 = 0.1" while the R_eff rollup
// used core's parser via r_eff_recursive and computed 1.00 (CL3 default).
//
// Also: the core parser implements the PRD-035 Sprint 13.3 H2 security
// precedence (`min(tier_cl, explicit_cl)`) that prevents trust amplification
// via self-signed T1 evidence. The CLI local parser did not implement this,
// opening the same attack surface on the display path.
//
// Fix: use the core parser and delete the local duplicate. Both paths now
// agree on CL and on formula — and since the capture cutover the CLI does not
// even name the parser: `reff::linked_evidence_items` produces the breakdown
// for both projections, so a migrated workspace cannot grow its own reading of
// a pack.
