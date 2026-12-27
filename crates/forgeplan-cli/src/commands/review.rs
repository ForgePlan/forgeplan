use std::borrow::Cow;

use console::style;
use forgeplan_core::hints::{self, Hint};
use forgeplan_core::lifecycle;

use crate::commands::common;

pub async fn run(id: &str) -> anyhow::Result<()> {
    let (_ws, source, _guard) = common::open_read_source(&[id]).await?;
    let common::ReadSource::Captured(read) = source;
    let resolution = common::resolve_against_capture(&read, id);
    let (canonical, _) = common::require_found_identity(id, &resolution)?;
    let result = forgeplan_core::lifecycle::canonical::review_captured(&read, &canonical)?;
    let record = read.get_record(&canonical);
    let status = record
        .map(|record| record.status.as_str())
        .unwrap_or("unknown");
    let kind = record
        .and_then(|record| {
            record
                .kind
                .parse::<forgeplan_core::artifact::types::ArtifactKind>()
                .ok()
        })
        .unwrap_or(forgeplan_core::artifact::types::ArtifactKind::Note);
    let ref_form = canonical;

    render(&result, kind, status, &ref_form)
}

/// Render a review verdict.
///
/// One renderer for both read sources: the finding list, the gate warnings and
/// the hint chain are identical for a store-backed review and a captured one,
/// so a divergence here would be a printing bug the operator reads as a
/// methodology difference.
fn render(
    result: &lifecycle::ReviewResult,
    kind: forgeplan_core::artifact::types::ArtifactKind,
    status: &str,
    ref_form: &str,
) -> anyhow::Result<()> {
    let activation_available = result.can_activate
        && status == "draft"
        && kind != forgeplan_core::artifact::types::ArtifactKind::Hypothesis;

    // Styled output — distinguish current status from an available transition.
    if status != "draft" {
        println!(
            "  {}",
            style(format!("Artifact status: {status}")).green().bold()
        );
        if !result.can_activate {
            println!(
                "  {}",
                style("Current review gates are not met; see findings above.").yellow()
            );
        }
    } else if activation_available {
        println!("  {}", style("Review PASSED").green().bold());
        println!("  {}", style("Ready to activate").green());
    } else if result.can_activate {
        println!("  {}", style("Review PASSED").green().bold());
        println!(
            "  {}",
            style("This artifact kind uses a different lifecycle action.").green()
        );
    } else if !result.must_findings.is_empty() {
        println!("  {}", style("Review FAILED").red().bold());
        println!("  {}", style("Fix MUST validation errors first").red());
    } else {
        // Gates failed but no MUST errors — methodology gates (evidence, body length)
        println!("  {}", style("Review BLOCKED").yellow().bold());
        println!(
            "  {}",
            style("Methodology gates not met (see warnings below)").yellow()
        );
    }

    if !result.must_findings.is_empty() {
        println!();
        for finding in &result.must_findings {
            println!(
                "  {} [{}] {}",
                style("x").red().bold(),
                style("MUST").red().bold(),
                finding
            );
        }
    }

    if !result.should_findings.is_empty() {
        println!();
        for finding in &result.should_findings {
            println!(
                "  {} [{}] {}",
                style("!").yellow(),
                style("SHOULD").yellow(),
                finding
            );
        }
    }

    if !result.warnings.is_empty() {
        println!();
        for warning in &result.warnings {
            let display_warning = if status != "draft" && warning.contains(" before activating") {
                Cow::Owned(warning.replace(" before activating", ""))
            } else {
                Cow::Borrowed(warning.as_str())
            };
            println!(
                "  {} {}",
                style("!").yellow().bold(),
                style(display_warning.as_ref()).yellow()
            );
        }
    }

    // Contextual hints
    let has_evidence = !result
        .warnings
        .iter()
        .any(|w| w.contains("No evidence linked"));
    // The stub is recognised by the validation's stub marker. The lifecycle
    // review carries its findings as strings, so the marker is matched rather
    // than the whole sentence around it.
    let is_stub = result
        .warnings
        .iter()
        .any(|warning| warning.contains("unfilled template") || warning.contains("Body too short"));
    let has_must_errors = !result.must_findings.is_empty();
    let review_hints = if status == "draft"
        && kind != forgeplan_core::artifact::types::ArtifactKind::Hypothesis
    {
        forgeplan_core::hints::review_hints(ref_form, has_evidence, is_stub, has_must_errors, &kind)
    } else {
        Vec::new()
    };
    // Avoid suggesting placeholder evidence IDs from advisory hints; the
    // primary lifecycle action below uses only the resolved artifact reference.
    let actionable_review_hints: Vec<_> = review_hints
        .into_iter()
        .map(|mut hint| {
            if hint
                .action
                .as_deref()
                .is_some_and(|action| action.contains("EVID-NNN"))
            {
                hint.action = None;
            }
            hint
        })
        .collect();
    if !actionable_review_hints.is_empty() {
        print!(
            "{}",
            forgeplan_core::hints::format_hints(&actionable_review_hints)
        );
    }

    // PRD-071 contract: emit single primary next-action.
    // - MUST errors → Fix path (validate to see specifics)
    // - clean draft review → Next path (activate)
    // - non-drafts and blocked drafts → inspect the resolved artifact
    let next_hints: Vec<Hint> = if status != "draft" {
        vec![
            Hint::info("Inspect current artifact status")
                .with_action(format!("forgeplan get {ref_form}")),
        ]
    } else if has_must_errors {
        vec![
            Hint::warning("Validation has MUST errors")
                .with_action(format!("forgeplan validate {ref_form}")),
        ]
    } else if activation_available {
        vec![Hint::info("Review passed").with_action(format!("forgeplan activate {ref_form}"))]
    } else {
        vec![Hint::info("Review blocked").with_action(format!("forgeplan get {ref_form}"))]
    };
    print!("{}", hints::render_next_action_line(&next_hints));

    Ok(())
}
