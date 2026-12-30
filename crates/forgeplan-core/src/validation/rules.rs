use crate::artifact::frontmatter::Frontmatter;
use crate::artifact::types::{ArtifactKind, Mode};
use crate::validation::Severity;
use crate::validation::checks;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;
use std::sync::LazyLock;

/// Module-level compiled regex for `{placeholder}` detection in [`check_stub`].
static PLACEHOLDER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:^|[^{])\{([a-zA-Z_][a-zA-Z0-9_ \-]*)\}(?:[^}]|$)")
        .expect("valid placeholder regex")
});

static EVENT_CELL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*\{[A-Za-z_][A-Za-z0-9_]*\}$",
    )
    .expect("valid event signature regex")
});
static SLOT_CELL_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^\{[A-Za-z_][A-Za-z0-9_ \-]*\}$").expect("valid slot regex")
});
static REQUEST_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?:^|[^!#$%&'*+\-.^_`|~A-Za-z0-9])(?:GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS|TRACE)[ \t]+(/[A-Za-z0-9._~!$&'()*+,;=:@%/-]*(?:\{[A-Za-z_][A-Za-z0-9_]*\}[A-Za-z0-9._~!$&'()*+,;=:@%/-]*)*)")
        .expect("valid request regex")
});

// `(literals, inline_paths, scaffold_entries)` — the three span lists one
// Markdown walk yields, in this order.
type MarkdownSpans = (Vec<Range<usize>>, Vec<Range<usize>>, Vec<Range<usize>>);

// One Markdown walk provides visible table cells, inline request spans and
// endpoint boundaries. Scratch buffers are reused across cells and rows.
fn markdown_context(body: &str, request_locations: &mut regex::CaptureLocations) -> MarkdownSpans {
    let mut literals = Vec::new();
    let mut inline_paths = Vec::new();
    let mut scaffold_entries = Vec::new();
    let mut row_spans = Vec::new();
    let mut cell_spans = Vec::new();
    let mut cell_text = String::new();
    let mut paragraph_code = Vec::<Range<usize>>::new();
    let mut in_row = false;
    let mut in_cell = false;
    let mut table_cell: Option<Range<usize>> = None;
    let mut populated = 0;
    let mut scaffold = false;
    let mut endpoint: Option<(usize, usize, bool)> = None;
    let mut paragraph: Option<Range<usize>> = None;

    for (event, range) in Parser::new_ext(body, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                if let Some((start, heading_end, description)) = endpoint.take()
                    && (description || body[heading_end..range.start].trim() == "...")
                {
                    scaffold_entries.push(start..range.start);
                }
                if body[range.clone()]
                    .trim_start()
                    .starts_with("### Endpoint:")
                {
                    endpoint = Some((range.start, range.end, false));
                }
            }
            Event::Start(Tag::Paragraph) if endpoint.is_some() => {
                paragraph = Some(range);
                paragraph_code.clear();
            }
            Event::End(TagEnd::Paragraph) => {
                if let Some(paragraph_range) = paragraph.take() {
                    let mut pos = paragraph_range.start;
                    let mut code_index = 0;
                    for line in body[paragraph_range].split_inclusive('\n') {
                        let end = pos + line.len();
                        while code_index < paragraph_code.len()
                            && paragraph_code[code_index].end <= pos
                        {
                            code_index += 1;
                        }
                        let in_code = paragraph_code
                            .get(code_index)
                            .is_some_and(|code| code.start < end && code.end > pos);
                        if !in_code
                            && line
                                .trim()
                                .strip_prefix("**Description**:")
                                .is_some_and(|value| value.trim() == "...")
                            && let Some((_, _, description)) = endpoint.as_mut()
                        {
                            *description = true;
                        }
                        pos = end;
                    }
                }
            }
            Event::Start(Tag::TableRow) => {
                in_row = true;
                populated = 0;
                scaffold = false;
                row_spans.clear();
            }
            Event::End(TagEnd::TableRow) => {
                if populated >= 2 && !scaffold {
                    literals.extend(row_spans.iter().cloned());
                }
                in_row = false;
            }
            Event::Start(Tag::TableCell) => {
                let raw = &body[range.clone()];
                let trimmed = raw.trim_start();
                let start = range.start + raw.len() - trimmed.len();
                if REQUEST_RE
                    .captures_read_at(request_locations, trimmed, 0)
                    .is_some_and(|found| found.start() == 0)
                    && let Some((path_start, path_end)) = request_locations.get(1)
                {
                    inline_paths.push(start + path_start..start + path_end);
                }
                table_cell = Some(range);
                if in_row {
                    in_cell = true;
                    cell_text.clear();
                    cell_spans.clear();
                }
            }
            Event::End(TagEnd::TableCell) => {
                table_cell = None;
                if in_cell {
                    let value = cell_text.trim();
                    if !value.is_empty() {
                        populated += 1;
                        scaffold |= value == "..." || SLOT_CELL_RE.is_match(value);
                        if EVENT_CELL_RE.is_match(value) {
                            row_spans.extend(cell_spans.iter().cloned());
                        }
                    }
                    in_cell = false;
                }
            }
            Event::Text(text) if in_cell => {
                cell_text.push_str(&text);
                cell_spans.push(range);
            }
            Event::Code(text) => {
                if paragraph.is_some() {
                    paragraph_code.push(range.clone());
                }
                if in_cell {
                    cell_text.push_str(&text);
                    cell_spans.push(range.clone());
                }
                let raw = &body[range.clone()];
                let ticks = raw.bytes().take_while(|b| *b == b'`').count();
                let starts_at_cell = table_cell
                    .as_ref()
                    .is_some_and(|cell| cell.start == range.start);
                let token_prefix = !starts_at_cell
                    && range.start.checked_sub(1).is_some_and(|pos| {
                        let b = body.as_bytes()[pos];
                        b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
                    });
                if !token_prefix
                    && ticks > 0
                    && raw.len() >= 2 * ticks
                    && raw.as_bytes()[raw.len() - ticks..]
                        .iter()
                        .all(|b| *b == b'`')
                {
                    let start = range.start + ticks;
                    let content = &body[start..range.end - ticks];
                    let mut cursor = 0;
                    while let Some(found) =
                        REQUEST_RE.captures_read_at(request_locations, content, cursor)
                    {
                        cursor = found.end();
                        if let Some((path_start, path_end)) = request_locations.get(1) {
                            inline_paths.push(start + path_start..start + path_end);
                        }
                    }
                }
            }
            Event::SoftBreak | Event::HardBreak if in_cell => cell_text.push(' '),
            _ => {}
        }
    }
    if let Some((start, heading_end, description)) = endpoint
        && (description || body[heading_end..].trim() == "...")
    {
        scaffold_entries.push(start..body.len());
    }
    (literals, inline_paths, scaffold_entries)
}

// Advance by the complete old regex match, including its boundary bytes.
fn next_placeholder(
    body: &str,
    locations: &mut regex::CaptureLocations,
    cursor: &mut usize,
) -> Option<(usize, usize)> {
    let whole = PLACEHOLDER_RE.captures_read_at(locations, body, *cursor)?;
    *cursor = whole.end();
    locations.get(1)
}

// Classify only the brace occurrence, not its line, row or fenced block.
fn scaffold_brace_count(body: &str) -> usize {
    let mut placeholder_locations = PLACEHOLDER_RE.capture_locations();
    let mut request_locations = REQUEST_RE.capture_locations();
    let mut cursor = 0;
    let mut next = next_placeholder(body, &mut placeholder_locations, &mut cursor);
    if next.is_none() {
        return 0;
    }
    let (literals, inline_paths, scaffold_entries) = markdown_context(body, &mut request_locations);
    let mut literal_index = 0;
    let mut inline_index = 0;
    let mut entry_index = 0;
    let mut offset = 0;
    let mut count = 0;
    for line_with_end in body.split_inclusive('\n') {
        let line = line_with_end.trim_end_matches('\n');
        let mut request_cursor = 0;
        let mut request = None;
        let mut requests_done = false;
        let end = offset + line_with_end.len();
        while let Some((field_start, field_end)) = next {
            let brace = field_start - 1;
            if brace >= end {
                break;
            }
            let local = brace.saturating_sub(offset);
            while literal_index < literals.len() && literals[literal_index].end <= brace {
                literal_index += 1;
            }
            while inline_index < inline_paths.len() && inline_paths[inline_index].end <= brace {
                inline_index += 1;
            }
            while entry_index < scaffold_entries.len() && scaffold_entries[entry_index].end <= brace
            {
                entry_index += 1;
            }
            while !requests_done && request.is_none_or(|(_, end)| end <= local) {
                if let Some(found) =
                    REQUEST_RE.captures_read_at(&mut request_locations, line, request_cursor)
                {
                    request_cursor = found.end();
                    request = request_locations.get(1);
                } else {
                    requests_done = true;
                    request = None;
                }
            }
            let event_literal = literals
                .get(literal_index)
                .is_some_and(|r| r.contains(&brace));
            let endpoint_scaffold = scaffold_entries
                .get(entry_index)
                .is_some_and(|r| r.contains(&brace));
            let path_literal = !endpoint_scaffold
                && body[field_start..field_end]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
                && (request.is_some_and(|(start, end)| start < local && field_end - offset < end)
                    || inline_paths
                        .get(inline_index)
                        .is_some_and(|r| r.start < brace && field_end < r.end));
            if !event_literal && !path_literal {
                count += 1;
            }
            next = next_placeholder(body, &mut placeholder_locations, &mut cursor);
        }
        offset = end;
    }
    count
}

/// Typed result of a stub detection check.
#[derive(Debug, Clone)]
pub struct StubReport {
    pub count: usize,
    pub message: String,
}

/// A rule entry: (rule_id, severity, description, check_fn).
/// check_fn returns Some(error_message) if the rule fails, None if it passes.
type CheckFn = fn(&str, &Frontmatter) -> Option<String>;
pub type RuleEntry = (&'static str, Severity, &'static str, CheckFn);

/// Get validation rules for a given artifact kind and depth.
pub fn rules_for(kind: &ArtifactKind, depth: &Mode) -> Vec<RuleEntry> {
    let mut rules = base_rules();
    match kind {
        ArtifactKind::Prd => rules.extend(prd_rules(depth)),
        ArtifactKind::Epic => rules.extend(epic_rules(depth)),
        ArtifactKind::Spec => rules.extend(spec_rules(depth)),
        ArtifactKind::Rfc => rules.extend(rfc_rules(depth)),
        ArtifactKind::Adr => rules.extend(adr_rules(depth)),
        // ── Issue #287 Phase B — brownfield extraction kinds ──────────────
        // Each kind gets:
        //   1. per-kind required-section block (stable rule_id
        //      `<kind>-required-sections` so W2 coverage can surface it)
        //   2. tier-level rule (factum-must-have-source OR
        //      intent-must-have-verification-plan) applied via the
        //      `Frontmatter`'s `tier:` field with kind-default fallback.
        // Audit-r7 ARCH-5: every brownfield kind also registers the
        // tier-field consistency rule so operator-visible `tier:` field
        // mismatches surface as Should-level findings.
        ArtifactKind::UseCase => {
            rules.extend(use_case_rules());
            rules.extend(tier_rules_for(kind));
            rules.push(tier_field_consistency_rule());
        }
        ArtifactKind::Glossary => {
            rules.extend(glossary_rules());
            rules.extend(tier_rules_for(kind));
            rules.push(tier_field_consistency_rule());
        }
        ArtifactKind::Invariant => {
            rules.extend(invariant_rules());
            rules.extend(tier_rules_for(kind));
            rules.push(tier_field_consistency_rule());
        }
        ArtifactKind::Scenario => {
            rules.extend(scenario_rules());
            rules.extend(tier_rules_for(kind));
            rules.push(tier_field_consistency_rule());
        }
        ArtifactKind::Hypothesis => {
            rules.extend(hypothesis_rules());
            rules.extend(tier_rules_for(kind));
            rules.push(tier_field_consistency_rule());
        }
        ArtifactKind::DomainModel => {
            rules.extend(domain_model_rules());
            rules.extend(tier_rules_for(kind));
            rules.push(tier_field_consistency_rule());
        }
        _ => {} // Quint-code types (Note, Problem, Solution, Evidence,
                // Refresh, Memory): base rules only.
    }
    rules
}

// ─── Helper: wrap check fn ──────────────────────────────────────────────────

fn rule(id: &'static str, sev: Severity, desc: &'static str, f: CheckFn) -> RuleEntry {
    (id, sev, desc, f)
}

// ─── Base Rules ─────────────────────────────────────────────────────────────

fn base_rules() -> Vec<RuleEntry> {
    vec![
        rule(
            "meta-id",
            Severity::Must,
            "Frontmatter must have 'id'",
            check_meta_id,
        ),
        rule(
            "meta-status",
            Severity::Must,
            "Frontmatter must have 'status'",
            check_meta_status,
        ),
        rule(
            "no-placeholders",
            Severity::Should,
            "No {{placeholder}} or TODO",
            check_no_placeholders,
        ),
        rule(
            "no-stub-content",
            Severity::Should,
            "Body must not be unfilled template",
            check_stub,
        ),
        // PROB-059 closure — flag body↔links drift across all artifact kinds.
        // SHOULD-level (not MUST) so existing artifacts с incidental drift
        // pass validation but get visible warning. Promote к --strict mode
        // в follow-up if user wants CI-fail behavior.
        rule(
            "body-links-drift",
            Severity::Should,
            "Body's `## Related Artifacts` table consistent с frontmatter `links:`",
            check_body_links_drift,
        ),
    ]
}

/// Detect template-only artifact bodies (PRD-043 FR-003).
///
/// Returns `Some(message)` when 3 or more template markers are found in `body`.
/// Markers include known Russian template phrases, generic placeholder syntax,
/// `[Actor] can [capability]` form, and 3+ consecutive section bodies that are
/// just `...`.
pub fn check_stub(body: &str, fm: &Frontmatter) -> Option<String> {
    check_stub_detailed(body, fm).map(|r| r.message)
}

/// Same as [`check_stub`] but returns a typed [`StubReport`] with marker count.
pub fn check_stub_detailed(body: &str, _fm: &Frontmatter) -> Option<StubReport> {
    const PHRASE_MARKERS: &[&str] = &[
        // Russian
        "Что мы строим и почему это важно",
        "Как проблема влияет на пользователей",
        "Что входит в минимально жизнеспособный продукт",
        "Чем наше решение отличается",
        // English
        "What we are building and why",
        "How the problem affects users",
        "What's in the MVP",
        "How our solution is different",
        "What we're building",
        "Vision: What we're building",
        // Universal
        "[Actor] can [capability]",
        "<Actor> can <capability>",
    ];

    let mut count = 0usize;

    for marker in PHRASE_MARKERS {
        if body.contains(marker) {
            count += 1;
        }
    }

    // {placeholder} markers — single-brace curly placeholders like {name}.
    // Avoid false-positives on `{{var}}` (already covered by no-placeholders)
    // and on JSON/code by requiring word characters only inside the braces.
    //
    // PROB-105. This used to be a single +1 no matter how many placeholders a
    // body carried, and that cap is why the gate could not see a SPEC. Its
    // twelve phrase markers are all PRD prose ("Что мы строим и почему это
    // важно", "[Actor] can [capability]"), none of which appears in the SPEC
    // template — so an untouched SPEC scored exactly 1 against a threshold of
    // 3, validated with zero findings, and activated at R_eff 1.00 while its
    // body still read `{METHOD} /v1/{resource}`.
    //
    // A document that is mostly unfilled slots is a stub whatever kind it is,
    // so the count scales. The second threshold is set from the corpus rather
    // than taste:
    //
    //   SPEC template, untouched   15 placeholders
    //   PRD template, untouched     5
    //   SPEC-001 … SPEC-006 (real)  0–3
    //
    // MANY_PLACEHOLDERS = 8 sits in the gap with room on both sides. A busy
    // real spec would have to more than double its placeholder use before this
    // fires, and a template cannot avoid it.
    //
    // Deliberately kind-agnostic: the question is "is this still a form to fill
    // in", not "is this Gherkin or an API contract". A line-count test was
    // measured and rejected — the untouched template has 25 non-empty lines
    // under `## API Contracts`, because placeholder JSON is still lines.
    const MANY_PLACEHOLDERS: usize = 8;
    let placeholder_count = scaffold_brace_count(body);
    if placeholder_count > 0 {
        count += 1;
    }
    if placeholder_count >= MANY_PLACEHOLDERS {
        count += 2;
    }

    // 3+ consecutive section bodies that are just "..."
    // A section body is the content between two `## ` headings (or end of file).
    let mut consecutive_dots = 0usize;
    let mut max_consecutive_dots = 0usize;
    let mut current_section: Vec<&str> = Vec::new();

    let flush = |section: &[&str], consecutive: &mut usize, max: &mut usize| {
        let content: String = section
            .iter()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if content == "..." {
            *consecutive += 1;
            if *consecutive > *max {
                *max = *consecutive;
            }
        } else if !content.is_empty() {
            *consecutive = 0;
        }
    };

    for line in body.lines() {
        if line.starts_with("## ") {
            flush(
                &current_section,
                &mut consecutive_dots,
                &mut max_consecutive_dots,
            );
            current_section.clear();
        } else {
            current_section.push(line);
        }
    }
    flush(
        &current_section,
        &mut consecutive_dots,
        &mut max_consecutive_dots,
    );

    if max_consecutive_dots >= 3 {
        count += 1;
    }

    if count >= 3 {
        Some(StubReport {
            count,
            message: format!("Body appears to be unfilled template ({count} markers found)"),
        })
    } else {
        None
    }
}

fn check_meta_id(_body: &str, fm: &Frontmatter) -> Option<String> {
    if !checks::frontmatter_has(fm, "id") {
        Some("Missing 'id' field in frontmatter".into())
    } else {
        None
    }
}

/// PROB-059 — body↔links drift detection.
///
/// Compares IDs mentioned в `## Related Artifacts` table rows against
/// frontmatter `links:` array. If body table mentions an ID that has no
/// corresponding `links:` entry → SHOULD-level warning. Self-references
/// и table-row IDs that are the artifact's own id are ignored.
///
/// Implementation strategy (Option A from PROB-059): strict parser
/// targeting only the `## Related Artifacts` section. Free-text "see
/// also PRD-005" mentions elsewhere в body are intentionally NOT
/// flagged — incidental mentions shouldn't trigger drift warnings.
fn check_body_links_drift(body: &str, fm: &Frontmatter) -> Option<String> {
    let body_ids = checks::extract_related_artifacts_table_ids(body);
    if body_ids.is_empty() {
        return None;
    }
    let link_targets: std::collections::BTreeSet<String> =
        checks::extract_frontmatter_link_targets(fm)
            .into_iter()
            .map(|target| target.to_uppercase())
            .collect();
    let self_id = fm
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::to_uppercase)
        .unwrap_or_default();
    let missing: Vec<String> = body_ids
        .into_iter()
        .filter(|id| !id.eq_ignore_ascii_case(&self_id))
        .filter(|id| !link_targets.contains(&id.to_uppercase()))
        .collect();
    body_links_drift_message(&missing, &[], &[], &[], None, true)
}

pub(crate) fn check_body_links_drift_captured(
    body: &str,
    fm: &Frontmatter,
    read: &crate::constellation::workspace_read::WorkspaceRead,
    source_key: &str,
) -> Option<String> {
    let body_ids = checks::extract_related_artifacts_table_ids(body);
    if body_ids.is_empty() {
        return None;
    }
    let complete_capture = read.is_complete_capture();
    let linked_keys: std::collections::BTreeSet<&str> =
        read.resolved_outgoing_keys_by_key(source_key).collect();
    let declared_links = checks::extract_frontmatter_link_targets(fm);
    let mut missing = Vec::new();
    let mut unknown = Vec::new();
    let mut ambiguous = Vec::new();
    let mut unverifiable = Vec::new();

    for id in &body_ids {
        match read.resolve_artifact(id) {
            Ok(Some(resolved)) => {
                let key = resolved.identity.canonical_key;
                if key == source_key || linked_keys.contains(key.as_str()) {
                    continue;
                }
                missing.push(id.clone());
            }
            Ok(None) => {
                if declared_links
                    .iter()
                    .any(|target| target.eq_ignore_ascii_case(id))
                {
                    continue;
                }
                unknown.push(id.clone());
            }
            Err(crate::artifact::canonical_key::ResolveError::Ambiguous { .. })
            | Err(crate::artifact::canonical_key::ResolveError::ConflictingCanonicalKey {
                ..
            }) => {
                ambiguous.push(id.clone());
            }
            Err(crate::artifact::canonical_key::ResolveError::IncompleteCapture { .. }) => {
                unverifiable.push(id.clone());
            }
            Err(_) => unverifiable.push(id.clone()),
        }
    }

    let source_is_uniquely_mutable = complete_capture
        && matches!(
            read.resolve_artifact(source_key),
            Ok(Some(source)) if source.identity.canonical_key == source_key
        )
        && read
            .get_record_by_key(source_key)
            .is_some_and(|record| !crate::lifecycle::transitions::is_terminal(&record.status));
    let suggestion = if source_is_uniquely_mutable {
        missing.first().map(|target| (source_key, target.as_str()))
    } else {
        None
    };

    body_links_drift_message(
        &missing,
        &unknown,
        &ambiguous,
        &unverifiable,
        suggestion,
        complete_capture,
    )
}

fn body_links_drift_message(
    missing: &[String],
    unknown: &[String],
    ambiguous: &[String],
    unverifiable: &[String],
    suggestion: Option<(&str, &str)>,
    read_is_complete: bool,
) -> Option<String> {
    if missing.is_empty() && unknown.is_empty() && ambiguous.is_empty() && unverifiable.is_empty() {
        return None;
    }
    let mut message = String::new();
    if !missing.is_empty() {
        message.push_str(&format!(
            "Body's `## Related Artifacts` table mentions {} without a corresponding outgoing link.",
            missing.join(", "),
        ));
    }
    if !unknown.is_empty() {
        if !message.is_empty() {
            message.push(' ');
        }
        let qualifier = if read_is_complete {
            "the complete capture"
        } else {
            "the captured documents (identity conflicts are present)"
        };
        message.push_str(&format!(
            "Artifact ID(s) {} do not resolve in {qualifier}; no link command is suggested.",
            unknown.join(", "),
        ));
    }
    if !ambiguous.is_empty() {
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(&format!(
            "Cannot verify link identity for ambiguous artifact ID(s): {}. Resolve the duplicate IDs before changing links.",
            ambiguous.join(", "),
        ));
    }
    if !unverifiable.is_empty() {
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(&format!(
            "Cannot verify artifact identity for ID(s) {} because the capture is incomplete or the selector is invalid; no link command is suggested.",
            unverifiable.join(", "),
        ));
    }
    if let Some((source, target)) = suggestion {
        message.push_str(&format!(
            " Suggested command: `forgeplan link {source} {target} --relation <informs|based_on|refines>`; choose the relation or remove the table row if incidental."
        ));
    }
    Some(message)
}

fn check_meta_status(_body: &str, fm: &Frontmatter) -> Option<String> {
    if !checks::frontmatter_has(fm, "status") {
        Some("Missing 'status' field in frontmatter".into())
    } else {
        None
    }
}

fn check_no_placeholders(body: &str, _fm: &Frontmatter) -> Option<String> {
    let placeholders = checks::find_placeholders(body);
    if placeholders.is_empty() {
        None
    } else {
        let details: Vec<String> = placeholders
            .iter()
            .take(3)
            .map(|(line, text)| format!("line {}: {}", line, text))
            .collect();
        Some(format!(
            "Found {} placeholder(s): {}",
            placeholders.len(),
            details.join(", ")
        ))
    }
}

// ─── PRD Rules ──────────────────────────────────────────────────────────────

fn prd_rules(depth: &Mode) -> Vec<RuleEntry> {
    let mut rules = vec![
        rule(
            "prd-problem-exists",
            Severity::Must,
            "Problem Statement",
            check_prd_problem,
        ),
        rule(
            "prd-goals-exist",
            Severity::Must,
            "Goals section",
            check_prd_goals,
        ),
        rule(
            "prd-non-goals",
            Severity::Must,
            "Non-Goals section",
            check_prd_non_goals,
        ),
        rule(
            "prd-fr-exist",
            Severity::Must,
            "Functional Requirements",
            check_prd_fr,
        ),
        rule(
            "prd-related",
            Severity::Must,
            "Related Artifacts",
            check_prd_related,
        ),
    ];

    if matches!(depth, Mode::Standard | Mode::Deep) {
        let density_sev = if matches!(depth, Mode::Deep) {
            Severity::Must
        } else {
            Severity::Should
        };
        let leakage_sev = if matches!(depth, Mode::Deep) {
            Severity::Must
        } else {
            Severity::Should
        };
        rules.push(rule(
            "prd-problem-density",
            density_sev,
            "Problem density >= 50 words",
            check_prd_density,
        ));
        rules.push(rule(
            "prd-target-audience",
            Severity::Must,
            "Target Audience",
            check_prd_audience,
        ));
        rules.push(rule(
            "prd-no-impl-leakage",
            leakage_sev,
            "No tech in FR",
            check_prd_leakage,
        ));
    }

    if matches!(depth, Mode::Deep) {
        rules.push(rule(
            "prd-timeline",
            Severity::Must,
            "Timeline section",
            check_prd_timeline,
        ));
        rules.push(rule(
            "prd-stakeholders",
            Severity::Must,
            "Stakeholders",
            check_prd_stakeholders,
        ));
        rules.push(rule(
            "prd-acceptance",
            Severity::Must,
            "Acceptance Criteria",
            check_prd_acceptance,
        ));
        rules.push(rule(
            "prd-risk-assessment",
            Severity::Must,
            "Risk Assessment",
            check_prd_risk,
        ));
        rules.push(rule(
            "prd-rollback",
            Severity::Should,
            "Rollback Plan",
            check_prd_rollback,
        ));
        rules.push(rule(
            "prd-success-metrics",
            Severity::Must,
            "Success Metrics",
            check_prd_success_metrics,
        ));
        rules.push(rule(
            "prd-dependencies",
            Severity::Should,
            "Dependencies",
            check_prd_dependencies,
        ));
    }

    // FR format check — [Actor] can [capability]
    rules.push(rule(
        "prd-fr-format",
        Severity::Could,
        "FR format: [Actor] can [capability]",
        check_prd_fr_format,
    ));

    // Issue #449. PRD carried 24 validator rules and none for non-functional
    // requirements. `extract_nfr_section` already existed — called from exactly
    // one place, the tech-leakage check — so the validator could find the
    // section and asked nothing about its contents.
    //
    // Should, not Must: 30 of the 69 PRDs here have no NFR section, and turning
    // them all red at once is how a rule gets ignored rather than obeyed.
    rules.push(rule(
        "prd-nfr-exist",
        Severity::Should,
        "Non-Functional Requirements section",
        check_prd_nfr_exists,
    ));
    rules.push(rule(
        "prd-nfr-measurable",
        Severity::Should,
        "NFRs state numbers, not adjectives",
        check_prd_nfr_measurable,
    ));

    // BMAD Step 5: Measurability checks
    rules.push(rule(
        "prd-measurability-adjectives",
        Severity::Should,
        "FR should not contain subjective adjectives without metrics",
        check_prd_measurability_adjectives,
    ));
    rules.push(rule(
        "prd-vague-quantifiers",
        Severity::Should,
        "FR should not contain vague quantifiers",
        check_prd_vague_quantifiers,
    ));

    // BMAD Step 3: Filler phrase detection
    rules.push(rule(
        "prd-filler-phrases",
        Severity::Should,
        "Body should not contain filler phrases",
        check_prd_filler_phrases,
    ));
    rules.push(rule(
        "prd-density-score",
        Severity::Could,
        "Information density should be high (filler < 5% of words)",
        check_prd_density_score,
    ));

    // BMAD Step 6: Traceability validation
    rules.push(rule(
        "prd-orphan-frs",
        Severity::Should,
        "All FRs should be referenced outside FR section",
        check_prd_orphan_frs,
    ));
    rules.push(rule(
        "prd-orphan-goals",
        Severity::Should,
        "All Goals should be supported by FRs",
        check_prd_orphan_goals,
    ));

    // BMAD Step 8: Domain classification
    rules.push(rule(
        "prd-domain-sections",
        Severity::Must,
        "Domain-specific required sections",
        check_prd_domain_sections,
    ));

    // BMAD Step 9: Project-type classification
    rules.push(rule(
        "prd-project-type-sections",
        Severity::Should,
        "Project-type recommended sections",
        check_prd_project_type_sections,
    ));

    rules
}

fn check_prd_problem(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Problem") {
        Some("Missing '## Problem' or '## Problem Statement' section".into())
    } else {
        None
    }
}

fn check_prd_goals(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Goals") && !checks::section_exists(body, "Success Criteria") {
        Some("Missing '## Goals' or '## Success Criteria' section".into())
    } else {
        None
    }
}

fn check_prd_non_goals(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Non-Goals") && !checks::section_exists(body, "Out of Scope") {
        Some("Missing '## Non-Goals' or '## Out of Scope' section".into())
    } else {
        None
    }
}

fn check_prd_fr(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Functional Requirements")
        && !checks::section_exists(body, "Requirements")
    {
        Some("Missing '## Functional Requirements' section".into())
    } else {
        None
    }
}

fn check_prd_related(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Related Artifacts")
        && !checks::section_exists(body, "Related")
    {
        Some("Missing '## Related Artifacts' section".into())
    } else {
        None
    }
}

fn check_prd_density(body: &str, _fm: &Frontmatter) -> Option<String> {
    let wc = checks::section_word_count(body, "Problem");
    if wc < 50 {
        Some(format!("Problem section has {} words (expected >= 50)", wc))
    } else {
        None
    }
}

fn check_prd_audience(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Target")
        && !checks::section_exists(body, "Audience")
        && !checks::section_exists(body, "Users")
    {
        Some("Missing target audience/users section (standard+ depth)".into())
    } else {
        None
    }
}

fn check_prd_leakage(body: &str, _fm: &Frontmatter) -> Option<String> {
    let mut all_leaks: Vec<String> = Vec::new();

    // Check FR section
    if let Some(fr_section) = checks::extract_fr_section(body) {
        for (_, name) in checks::find_tech_leakage(&fr_section) {
            all_leaks.push(name);
        }
    }

    // Check NFR section
    if let Some(nfr_section) = checks::extract_nfr_section(body) {
        for (_, name) in checks::find_tech_leakage(&nfr_section) {
            all_leaks.push(name);
        }
    }

    if all_leaks.is_empty() {
        None
    } else {
        all_leaks.sort();
        all_leaks.dedup();
        Some(format!(
            "Tech names in FR/NFR sections: {}",
            all_leaks.join(", ")
        ))
    }
}

fn check_prd_timeline(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Timeline") {
        Some("Missing '## Timeline' section (required for deep depth)".into())
    } else {
        None
    }
}

fn check_prd_stakeholders(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Stakeholders") {
        Some("Missing '## Stakeholders' section (required for deep depth)".into())
    } else {
        None
    }
}

fn check_prd_acceptance(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Acceptance Criteria") {
        Some("Missing '## Acceptance Criteria' section (required for deep depth)".into())
    } else {
        None
    }
}

// ─── Extended PRD Validation Rules ──────────────────────────────────────────

fn check_prd_risk(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Risk") {
        Some("Missing '## Risk Assessment' or '## Risks' section (deep depth)".into())
    } else {
        None
    }
}

fn check_prd_rollback(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Rollback") && !checks::section_exists(body, "Revert") {
        Some("Missing rollback/revert plan (deep depth)".into())
    } else {
        None
    }
}

fn check_prd_success_metrics(body: &str, _fm: &Frontmatter) -> Option<String> {
    // Use extract_section for proper heading detection (fixes audit C1)
    let section_text = checks::extract_section(body, "Success Metrics")
        .or_else(|| checks::extract_section(body, "Success Criteria"));

    match section_text {
        None => Some("Missing '## Success Metrics' or '## Success Criteria' section".into()),
        Some(text) => {
            let has_measurable = text.contains('%')
                || text.contains("< ")
                || text.contains("> ")
                || text.chars().any(|c| c.is_ascii_digit());
            if !has_measurable {
                Some(
                    "Success metrics section has no measurable values (numbers, percentages)"
                        .into(),
                )
            } else {
                None
            }
        }
    }
}

fn check_prd_dependencies(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Dependencies") && !checks::section_exists(body, "Depends") {
        Some("Missing '## Dependencies' section (deep depth)".into())
    } else {
        None
    }
}

/// FR format check — [Actor] can [capability] (or - [ ] FR-NNN: ...)
fn check_prd_fr_format(body: &str, _fm: &Frontmatter) -> Option<String> {
    // First check: FR section has items at all
    if let Some(fr_content) = checks::extract_fr_section(body) {
        let fr_lines: Vec<&str> = fr_content
            .lines()
            .filter(|l| {
                let t = l.trim();
                t.starts_with("- [") || t.starts_with("* [") || t.starts_with("- FR-")
            })
            .collect();

        if fr_lines.is_empty() {
            return Some("Functional Requirements section has no FR items (use checkboxes: - [ ] FR-001: ...)".into());
        }

        // Second check: FR items follow [Actor] can [capability] format
        let bad_lines = checks::check_fr_format(body);
        if !bad_lines.is_empty() {
            let details: Vec<String> = bad_lines
                .iter()
                .take(3)
                .map(|(text, line)| format!("line {}: '{}'", line, text))
                .collect();
            return Some(format!(
                "FR items not in '[Actor] can [capability]' format: {}",
                details.join("; ")
            ));
        }

        None
    } else {
        None // No FR section — caught by check_prd_fr
    }
}

fn check_prd_nfr_exists(body: &str, _fm: &Frontmatter) -> Option<String> {
    if checks::extract_nfr_section(body).is_some() {
        return None;
    }
    Some(
        "No '## Non-Functional Requirements' section. Performance, reliability and security \
         budgets that are never written down are never verified — state them, or say \
         explicitly that this change has none (aliases: 'NFR', 'Quality Attributes')"
            .into(),
    )
}

fn check_prd_nfr_measurable(body: &str, _fm: &Frontmatter) -> Option<String> {
    let findings = checks::check_nfr_measurability(body);
    if findings.is_empty() {
        return None;
    }
    let details: Vec<String> = findings
        .iter()
        .take(5)
        .map(|(word, line)| format!("'{word}' at line {line}"))
        .collect();
    Some(format!(
        "Subjective adjectives in NFR: {}. An NFR without a number cannot be verified — give \
         each one a threshold and how it is measured (e.g. 'p95 < 200ms under 50 rps'), or \
         mark it TBD so the gap stays visible",
        details.join(", ")
    ))
}

fn check_prd_measurability_adjectives(body: &str, _fm: &Frontmatter) -> Option<String> {
    let findings = checks::check_measurability_adjectives(body);
    if findings.is_empty() {
        None
    } else {
        let details: Vec<String> = findings
            .iter()
            .take(5)
            .map(|(word, line)| format!("'{}' at line {}", word, line))
            .collect();
        Some(format!(
            "Subjective adjectives in FR: {}",
            details.join(", ")
        ))
    }
}

fn check_prd_vague_quantifiers(body: &str, _fm: &Frontmatter) -> Option<String> {
    let findings = checks::check_vague_quantifiers(body);
    if findings.is_empty() {
        None
    } else {
        let details: Vec<String> = findings
            .iter()
            .take(5)
            .map(|(word, line)| format!("'{}' at line {}", word, line))
            .collect();
        Some(format!("Vague quantifiers in FR: {}", details.join(", ")))
    }
}

fn check_prd_filler_phrases(body: &str, _fm: &Frontmatter) -> Option<String> {
    let findings = checks::check_filler_phrases(body);
    if findings.is_empty() {
        None
    } else {
        let details: Vec<String> = findings
            .iter()
            .take(5)
            .map(|(phrase, replacement, line)| {
                if replacement.is_empty() {
                    format!("line {}: remove '{}'", line, phrase)
                } else {
                    format!("line {}: '{}' -> '{}'", line, phrase, replacement)
                }
            })
            .collect();
        Some(format!(
            "{} filler phrase(s): {}",
            findings.len(),
            details.join("; ")
        ))
    }
}

fn check_prd_density_score(body: &str, _fm: &Frontmatter) -> Option<String> {
    let score = checks::density_score(body);
    if score > 0.05 {
        Some(format!(
            "Density score: {:.1}% filler (threshold: 5%)",
            score * 100.0
        ))
    } else {
        None
    }
}

// ─── BMAD Step 6: Traceability ──────────────────────────────────────────────

fn check_prd_orphan_frs(body: &str, _fm: &Frontmatter) -> Option<String> {
    let orphans = checks::find_orphan_frs(body);
    if orphans.is_empty() {
        None
    } else {
        Some(format!(
            "Orphan FRs (not referenced outside FR section): {}",
            orphans.join(", ")
        ))
    }
}

fn check_prd_orphan_goals(body: &str, _fm: &Frontmatter) -> Option<String> {
    let orphans = checks::find_orphan_goals(body);
    if orphans.is_empty() {
        None
    } else {
        let details: Vec<String> = orphans.iter().take(3).map(|g| format!("'{}'", g)).collect();
        Some(format!(
            "Goals not supported by any FR: {}",
            details.join(", ")
        ))
    }
}

// ─── BMAD Step 8: Domain Classification ─────────────────────────────────────

fn check_prd_domain_sections(body: &str, fm: &Frontmatter) -> Option<String> {
    let domain = match fm.get("domain") {
        Some(serde_yaml::Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return None, // No domain set — skip check
    };

    let required = checks::domain_required_sections(&domain);
    if required.is_empty() {
        return None;
    }

    let missing: Vec<String> = required
        .iter()
        .filter(|(heading, _)| !checks::section_exists(body, heading))
        .map(|(_, desc)| desc.to_string())
        .collect();

    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "Domain '{}' requires: {}",
            domain,
            missing.join(", ")
        ))
    }
}

// ─── BMAD Step 9: Project-Type Classification ───────────────────────────────

fn check_prd_project_type_sections(body: &str, fm: &Frontmatter) -> Option<String> {
    let project_type = match fm.get("project_type") {
        Some(serde_yaml::Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return None, // No project_type set — skip check
    };

    let recommended = checks::project_type_recommended_sections(&project_type);
    if recommended.is_empty() {
        return None;
    }

    let missing: Vec<String> = recommended
        .iter()
        .filter(|(heading, _)| !checks::section_exists(body, heading))
        .map(|(_, desc)| desc.to_string())
        .collect();

    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "Project type '{}' recommends: {}",
            project_type,
            missing.join(", ")
        ))
    }
}

// ─── Epic Rules ─────────────────────────────────────────────────────────────

fn epic_rules(_depth: &Mode) -> Vec<RuleEntry> {
    vec![
        rule(
            "epic-vision",
            Severity::Must,
            "Vision section",
            check_epic_vision,
        ),
        rule(
            "epic-outcomes",
            Severity::Must,
            "Outcomes section",
            check_epic_outcomes,
        ),
        rule(
            "epic-children",
            Severity::Must,
            "Children table",
            check_epic_children,
        ),
        rule(
            "epic-phases",
            Severity::Must,
            "Phases section",
            check_epic_phases,
        ),
        rule(
            "epic-progress",
            Severity::Must,
            "Progress bars",
            check_epic_progress,
        ),
    ]
}

fn check_epic_vision(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Vision") {
        Some("Missing '## Vision' section".into())
    } else {
        None
    }
}

fn check_epic_outcomes(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Outcomes") {
        Some("Missing '## Outcomes' section".into())
    } else {
        None
    }
}

fn check_epic_children(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Children") && !checks::section_exists(body, "Artifacts") {
        Some("Missing children/artifacts table section".into())
    } else {
        None
    }
}

fn check_epic_phases(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Phases") && !checks::section_exists(body, "Phase") {
        Some("Missing '## Phases' section".into())
    } else {
        None
    }
}

fn check_epic_progress(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Progress") {
        Some("Missing '## Progress' section with aggregated bars".into())
    } else {
        None
    }
}

// ─── Spec Rules ─────────────────────────────────────────────────────────────

fn spec_rules(_depth: &Mode) -> Vec<RuleEntry> {
    vec![
        rule(
            "spec-summary",
            Severity::Must,
            "Summary section",
            check_spec_summary,
        ),
        rule(
            "spec-contracts",
            Severity::Must,
            "API/Data Model",
            check_spec_contracts,
        ),
        rule(
            "spec-related",
            Severity::Must,
            "Related Artifacts",
            check_spec_related,
        ),
        // Issue #450, narrowed to internal consistency — see
        // `checks::requirements_without_scenarios` for why the blanket form was
        // rejected. Should, not Must: a half-authored spec is worth flagging,
        // not worth blocking mid-draft.
        rule(
            "spec-requirement-has-scenario",
            Severity::Should,
            "Each `### Requirement` carries a `#### Scenario`",
            check_spec_requirement_scenarios,
        ),
    ]
}

fn check_spec_requirement_scenarios(body: &str, _fm: &Frontmatter) -> Option<String> {
    let missing = checks::requirements_without_scenarios(body);
    if missing.is_empty() {
        return None;
    }
    let shown: Vec<String> = missing.iter().take(3).map(|t| format!("`{t}`")).collect();
    let more = missing.len().saturating_sub(shown.len());
    let tail = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    Some(format!(
        "{} requirement(s) have no `#### Scenario`: {}{tail}. A requirement without a scenario \
         is a promise with no oracle — add a `#### Scenario` with GIVEN / WHEN / THEN beneath \
         each, or move the requirement out until it can be stated as observable behaviour",
        missing.len(),
        shown.join(", ")
    ))
}

fn check_spec_summary(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Summary") {
        Some("Missing '## Summary' section".into())
    } else {
        None
    }
}

fn check_spec_contracts(body: &str, _fm: &Frontmatter) -> Option<String> {
    // A SPEC must carry a contract someone can check an implementation against.
    // The rule does NOT get to decide what form that takes.
    //
    // PROB-105. Until this fix the accepted headings were `API`, `Data Model`
    // and `Contracts` — all structural. A behavioural spec built from
    // `## Requirements` / `### Requirement` / `#### Scenario` with GIVEN/WHEN/THEN
    // failed this MUST and could not be activated, while an untouched template
    // full of `{METHOD} /v1/{resource}` passed it. The kernel was mandating one
    // methodology's shape and rejecting the other, which is the reverse of what
    // issue #450 reports.
    //
    // `section_exists` matches by prefix, so "Contracts" never matched a
    // singular `## Contract`, and "Behavioral Contract" matched nothing at all
    // because the prefix is "behavioral".
    //
    // Both oracles are legitimate: an API contract tells an implementer what to
    // build, a scenario tells a test what to assert. Either satisfies the rule;
    // neither is privileged.
    let structural = checks::section_exists(body, "API")
        || checks::section_exists(body, "Data Model")
        || checks::section_exists(body, "Contract");
    let behavioural = checks::section_exists(body, "Requirements")
        || checks::section_exists(body, "Behavioral Contract")
        || checks::section_exists(body, "Behavioural Contract");

    if structural || behavioural {
        None
    } else {
        Some(
            "Missing a contract section — a SPEC needs something an implementation can be \
             checked against: `## API Contracts` / `## Data Models` / `## Contract` for a \
             structural spec, or `## Requirements` with `#### Scenario` blocks for a \
             behavioural one"
                .into(),
        )
    }
}

fn check_spec_related(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Related") {
        Some("Missing '## Related Artifacts' section".into())
    } else {
        None
    }
}

// ─── RFC Rules ──────────────────────────────────────────────────────────────

fn rfc_rules(depth: &Mode) -> Vec<RuleEntry> {
    let mut rules = vec![
        rule(
            "rfc-summary",
            Severity::Must,
            "Summary section",
            check_rfc_summary,
        ),
        rule(
            "rfc-motivation",
            Severity::Must,
            "Motivation section",
            check_rfc_motivation,
        ),
        rule(
            "rfc-options",
            Severity::Should,
            "Options Considered",
            check_rfc_options,
        ),
        rule(
            "rfc-proposed",
            Severity::Must,
            "Proposed Direction",
            check_rfc_proposed,
        ),
        rule(
            "rfc-phases",
            Severity::Should,
            "Implementation Phases",
            check_rfc_phases,
        ),
    ];

    if matches!(depth, Mode::Deep) {
        rules.push(rule(
            "rfc-risks",
            Severity::Must,
            "Risks section",
            check_rfc_risks,
        ));
    }

    // Decision Contract rules for RFC (Could — RFC is a proposal, not a decision)
    rules.push(rule(
        "rfc-invariants",
        Severity::Could,
        "RFC could define invariants",
        check_adr_invariants,
    ));
    rules.push(rule(
        "rfc-rollback",
        Severity::Could,
        "RFC could define rollback plan",
        check_adr_rollback,
    ));

    rules
}

fn check_rfc_summary(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Summary") {
        Some("Missing '## Summary' section".into())
    } else {
        None
    }
}

fn check_rfc_motivation(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Motivation") {
        Some("Missing '## Motivation' section".into())
    } else {
        None
    }
}

fn check_rfc_options(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Options") && !checks::section_exists(body, "Alternatives") {
        Some("Missing '## Options Considered' section".into())
    } else {
        None
    }
}

fn check_rfc_proposed(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Proposed")
        && !checks::section_exists(body, "Direction")
        && !checks::section_exists(body, "Architecture")
    {
        Some("Missing '## Proposed Direction' or '## Architecture' section".into())
    } else {
        None
    }
}

fn check_rfc_phases(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Implementation") && !checks::section_exists(body, "Phases") {
        Some("Missing '## Implementation Phases' section".into())
    } else {
        None
    }
}

fn check_rfc_risks(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Risks") {
        Some("Missing '## Risks' section (required for deep depth)".into())
    } else {
        None
    }
}

// ─── ADR Rules ──────────────────────────────────────────────────────────────

fn adr_rules(depth: &Mode) -> Vec<RuleEntry> {
    let mut rules = vec![
        rule(
            "adr-context",
            Severity::Must,
            "Context section",
            check_adr_context,
        ),
        rule(
            "adr-decision",
            Severity::Must,
            "Decision section",
            check_adr_decision,
        ),
        rule(
            "adr-consequences",
            Severity::Must,
            "Consequences",
            check_adr_consequences,
        ),
    ];

    // Decision Contract rules — severity scales with depth
    let (inv_sev, roll_sev) = match depth {
        Mode::Deep => (Severity::Must, Severity::Must),
        _ => (Severity::Should, Severity::Should),
    };

    rules.push(rule(
        "adr-invariants",
        inv_sev,
        "Invariants — what must never be violated",
        check_adr_invariants,
    ));
    rules.push(rule(
        "adr-rollback",
        roll_sev,
        "Rollback plan — what to do if decision fails",
        check_adr_rollback,
    ));
    rules.push(rule(
        "adr-preconditions",
        Severity::Could,
        "Preconditions — what must be true before implementing",
        check_adr_preconditions,
    ));
    rules.push(rule(
        "adr-postconditions",
        Severity::Could,
        "Postconditions — what must be true after implementing",
        check_adr_postconditions,
    ));
    rules.push(rule(
        "adr-affected-files",
        Severity::Should,
        "Affected files/modules — scope of the decision",
        check_adr_affected_files,
    ));

    rules
}

fn check_adr_context(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Context") {
        Some("Missing '## Context' section".into())
    } else {
        None
    }
}

fn check_adr_decision(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Decision") {
        Some("Missing '## Decision' section".into())
    } else {
        None
    }
}

fn check_adr_consequences(body: &str, _fm: &Frontmatter) -> Option<String> {
    if !checks::section_exists(body, "Consequences") {
        Some("Missing '## Consequences' section".into())
    } else {
        None
    }
}

fn check_adr_invariants(body: &str, _fm: &Frontmatter) -> Option<String> {
    if checks::section_exists(body, "Invariants") {
        None
    } else {
        Some(
            "Missing '## Invariants' section — what must NEVER be violated by this decision".into(),
        )
    }
}

fn check_adr_rollback(body: &str, _fm: &Frontmatter) -> Option<String> {
    if checks::section_exists(body, "Rollback")
        || checks::section_exists(body, "Rollback Plan")
        || checks::section_exists(body, "Mitigation")
    {
        None
    } else {
        Some("Missing '## Rollback Plan' section — what to do if this decision fails".into())
    }
}

fn check_adr_preconditions(body: &str, _fm: &Frontmatter) -> Option<String> {
    if checks::section_exists(body, "Preconditions")
        || checks::section_exists(body, "Pre-conditions")
        || checks::section_exists(body, "Prerequisites")
    {
        None
    } else {
        Some("Missing '## Preconditions' section".into())
    }
}

fn check_adr_postconditions(body: &str, _fm: &Frontmatter) -> Option<String> {
    if checks::section_exists(body, "Postconditions")
        || checks::section_exists(body, "Post-conditions")
        || checks::section_exists(body, "Expected Outcome")
    {
        None
    } else {
        Some("Missing '## Postconditions' section".into())
    }
}

fn check_adr_affected_files(body: &str, _fm: &Frontmatter) -> Option<String> {
    if checks::section_exists(body, "Affected Files")
        || checks::section_exists(body, "Affected Scope")
        || checks::section_exists(body, "Scope")
    {
        None
    } else {
        Some(
            "Missing '## Affected Files' section — which files/modules does this decision affect"
                .into(),
        )
    }
}

// ─── Issue #287 Phase B — Brownfield validation ─────────────────────────────
//
// Two-tier discipline:
//   • Factum tier (UseCase, Glossary, Invariant, Scenario, DomainModel)
//     MUST cite its `## Source` so the artifact remains traceable to
//     the codebase it was extracted from. Stable rule_id:
//     `factum-must-have-source`.
//   • Intent tier (Hypothesis) MUST publish a falsifiability plan —
//     `## How To Verify`, `## Evidence For`, `## Evidence Against` all
//     present. Stable rule_id: `intent-must-have-verification-plan`.
//
// Per-kind required-section lists (public constants below) double as
// W2's source of truth for "expected_sections" in coverage reporting.
// Mutation of these lists is a breaking contract change — update W2 too.
//
// FPF: chose public `&'static [&'static str]` over a method on
// `ArtifactKind` to keep the validation module the single owner of
// section policy and avoid pulling `ArtifactKind` into a circular
// dependency for downstream consumers that want the metadata without
// importing the entire validation surface.

/// Required `##` headings for a UseCase factum artifact.
///
/// W2 imports this to compute `expected_sections` totals in coverage.
pub const REQUIRED_SECTIONS_USE_CASE: &[&str] = &[
    "Problem",
    "Actor",
    "Main Flow",
    "Acceptance Criteria",
    "Source",
];

/// Required `##` headings for a Glossary factum artifact.
pub const REQUIRED_SECTIONS_GLOSSARY: &[&str] = &["Canonical Term", "Definition", "Source"];

/// Required `##` headings for an Invariant factum artifact.
pub const REQUIRED_SECTIONS_INVARIANT: &[&str] =
    &["Statement", "Scope", "Rationale", "Verification", "Source"];

/// Required `##` headings for a Scenario factum artifact.
pub const REQUIRED_SECTIONS_SCENARIO: &[&str] =
    &["Given", "When", "Then", "Demonstrates", "Source"];

/// Required `##` headings for a Hypothesis intent artifact.
pub const REQUIRED_SECTIONS_HYPOTHESIS: &[&str] = &[
    "Hypothesis",
    "Lifecycle State",
    "Evidence For",
    "Evidence Against",
    "How To Verify",
    "Source",
];

/// Required `##` headings for a DomainModel factum artifact.
pub const REQUIRED_SECTIONS_DOMAIN_MODEL: &[&str] = &["Domain", "Composition", "Source"];

/// Minimum word count for a Factum's `## Source` section. Below this
/// the citation is treated as a stub (cannot legitimately point at
/// codebase / docs in <10 words).
const FACTUM_SOURCE_MIN_WORDS: usize = 10;

/// Default tier per artifact kind when frontmatter's `tier:` field is
/// missing or unrecognised.
///
/// Phase A templates pre-set `tier: factum` for UseCase, Glossary,
/// Invariant, Scenario, DomainModel and `tier: intent` for Hypothesis.
/// This helper exists so downstream callers (W2 coverage) can infer
/// the tier without re-parsing every template.
///
/// Returns `"factum"` for non-brownfield kinds — conservative default,
/// downstream consumers should check `ArtifactKind::is_brownfield()`
/// first if they care.
pub fn tier_for_kind(kind: &ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Hypothesis => "intent",
        // All other brownfield kinds + non-brownfield kinds default to
        // factum (the more conservative "must cite source" interpretation).
        _ => "factum",
    }
}

// Audit-r7 F5: `extract_tier` removed. After r4 SEC-C1 + r5 ARCH-H2
// it had zero call sites and a deceptive signature (looked like it
// read frontmatter when it was a thin alias for `tier_for_kind`).
// A future tier-aware tool can re-introduce a properly named helper.

/// Audit-r7 ARCH-5 closure: surface mismatched frontmatter `tier:`
/// as a SHOULD-level finding so operators don't get a silent decoration.
/// Validator enforcement is kind-derived (SEC-C1), but if the operator
/// hand-edits `tier:` to something inconsistent with the kind default,
/// surface a warning so the human-readable contract stays visible.
///
/// Missing `tier:` field → no check (templates carry the canonical
/// default for new artifacts; legacy artifacts without the field are OK).
fn check_tier_field_matches_kind(_body: &str, fm: &Frontmatter) -> Option<String> {
    let raw_tier = fm
        .get("tier")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_lowercase())?;
    let kind_str = fm.get("kind").and_then(|v| v.as_str())?;
    let kind: ArtifactKind = kind_str.parse().ok()?;
    let expected = tier_for_kind(&kind);
    if raw_tier != expected {
        return Some(format!(
            "frontmatter `tier: {raw_tier}` does not match kind-derived value `{expected}`. \
             The validator enforces tier from `kind` only (audit-r4 SEC-C1) — this field is \
             informational. Update `tier: {expected}` to match the kind, or remove the field."
        ));
    }
    None
}

fn tier_field_consistency_rule() -> RuleEntry {
    rule(
        "tier-field-matches-kind",
        Severity::Should,
        "Frontmatter tier: field must match kind-derived value",
        check_tier_field_matches_kind,
    )
}

/// Tier-level rules for a brownfield artifact. After audit-r4 SEC-C1
/// closure, tier is kind-derived (the frontmatter `tier:` field is
/// informational, never enforcement) — so we can resolve dispatch at
/// registration time and ship only the one rule that applies.
///
/// Audit-r5 ARCH-H2: previously this returned BOTH rules and each
/// check fn re-parsed frontmatter to short-circuit on the wrong tier.
/// That was an O(N) overhead per validation pass plus a misleading
/// `rules_for()` API (the rule list at registration time didn't match
/// the rules that actually fire). Now `rules_for()` and the resulting
/// rule list are honest — every entry will trigger its check.
fn tier_rules_for(kind: &ArtifactKind) -> Vec<RuleEntry> {
    match tier_for_kind(kind) {
        "factum" => vec![rule(
            "factum-must-have-source",
            Severity::Must,
            "Factum: '## Source' citation",
            check_factum_source,
        )],
        "intent" => vec![rule(
            "intent-must-have-verification-plan",
            Severity::Must,
            "Intent: '## How To Verify' + Evidence For/Against",
            check_intent_verification_plan,
        )],
        // Defensive: future tier strings fall back to "register both"
        // semantics — same as pre-r5 dispatch. Won't happen unless
        // tier_for_kind grows.
        _ => vec![
            rule(
                "factum-must-have-source",
                Severity::Must,
                "Factum: '## Source' citation",
                check_factum_source,
            ),
            rule(
                "intent-must-have-verification-plan",
                Severity::Must,
                "Intent: '## How To Verify' + Evidence For/Against",
                check_intent_verification_plan,
            ),
        ],
    }
}

// Audit-r7 F5: `fm_kind_or_factum_default` removed alongside `extract_tier`.
// No call sites after r5 ARCH-H2; future tier-aware helpers can be added
// with cleaner signatures when actually needed.

/// Factum tier MUST cite its `## Source`.
///
/// Audit-r5 ARCH-H2: tier dispatch resolved at registration time, so
/// this check fn no longer needs to short-circuit on tier — if it's
/// registered for a kind, that kind is factum. The `fm_kind_or_…`
/// short-circuit and reparse are gone.
///
/// Empty / placeholder citations (< [`FACTUM_SOURCE_MIN_WORDS`] words)
/// are flagged as if the section were missing — a one-word stub like
/// "TBD" does not fulfil the contract.
fn check_factum_source(body: &str, fm: &Frontmatter) -> Option<String> {
    let _ = fm; // tier dispatch handled by registration; fm reserved for future use
    if !checks::section_exists(body, "Source") {
        return Some(
            "Factum artifact must have a '## Source' section citing the codebase or document \
             where this fact was extracted from."
                .into(),
        );
    }
    let wc = checks::section_word_count(body, "Source");
    if wc < FACTUM_SOURCE_MIN_WORDS {
        return Some(format!(
            "Factum '## Source' citation is too short ({} words, expected >= {}). \
             Cite the codebase path, doc URL, or interview reference.",
            wc, FACTUM_SOURCE_MIN_WORDS
        ));
    }
    None
}

/// Intent tier MUST publish a falsifiability plan.
///
/// Audit-r5 ARCH-H2: tier dispatch resolved at registration time, so
/// this fn fires only for `Hypothesis` (the only intent-tier kind).
/// All three sections must be present — a hypothesis without a
/// verification plan is indistinguishable from a guess.
fn check_intent_verification_plan(body: &str, fm: &Frontmatter) -> Option<String> {
    let _ = fm; // tier dispatch handled by registration; fm reserved for future use
    let mut missing: Vec<&str> = Vec::new();
    if !checks::section_exists(body, "How To Verify") {
        missing.push("How To Verify");
    }
    if !checks::section_exists(body, "Evidence For") {
        missing.push("Evidence For");
    }
    if !checks::section_exists(body, "Evidence Against") {
        missing.push("Evidence Against");
    }
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "Intent (hypothesis) must publish a falsifiability plan. Missing: {}.",
            missing
                .iter()
                .map(|s| format!("'## {s}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

// ─── Per-kind required-section rules ────────────────────────────────────────
//
// FPF: chose ONE rule_id per kind (e.g. `use-case-required-sections`) over
// one-rule-per-section. Reason — for coverage reporting (W2) it's the
// kind-level pass/fail that matters; granular rule_ids would multiply
// without giving the reader more actionable info than the per-finding
// message (which already lists exactly which headings are missing).

fn use_case_rules() -> Vec<RuleEntry> {
    vec![rule(
        "use-case-required-sections",
        Severity::Must,
        "UseCase required sections",
        check_use_case_sections,
    )]
}

fn check_use_case_sections(body: &str, _fm: &Frontmatter) -> Option<String> {
    check_required_sections(body, REQUIRED_SECTIONS_USE_CASE, "UseCase")
}

fn glossary_rules() -> Vec<RuleEntry> {
    vec![rule(
        "glossary-required-sections",
        Severity::Must,
        "Glossary required sections",
        check_glossary_sections,
    )]
}

fn check_glossary_sections(body: &str, _fm: &Frontmatter) -> Option<String> {
    check_required_sections(body, REQUIRED_SECTIONS_GLOSSARY, "Glossary")
}

fn invariant_rules() -> Vec<RuleEntry> {
    vec![rule(
        "invariant-required-sections",
        Severity::Must,
        "Invariant required sections",
        check_invariant_sections,
    )]
}

fn check_invariant_sections(body: &str, _fm: &Frontmatter) -> Option<String> {
    check_required_sections(body, REQUIRED_SECTIONS_INVARIANT, "Invariant")
}

fn scenario_rules() -> Vec<RuleEntry> {
    vec![rule(
        "scenario-required-sections",
        Severity::Must,
        "Scenario required sections",
        check_scenario_sections,
    )]
}

fn check_scenario_sections(body: &str, _fm: &Frontmatter) -> Option<String> {
    check_required_sections(body, REQUIRED_SECTIONS_SCENARIO, "Scenario")
}

fn hypothesis_rules() -> Vec<RuleEntry> {
    vec![
        rule(
            "hypothesis-required-sections",
            Severity::Must,
            "Hypothesis required sections",
            check_hypothesis_sections,
        ),
        // Audit-r7 ARCH-C1 follow-up: pin `hypothesis_state` ↔ `status`
        // consistency. If an operator hand-edits `hypothesis_state:
        // verified` in the frontmatter without going through
        // `forgeplan_hypothesis_promote`, the `status:` field stays
        // stale (draft) and the score / health pipelines see the
        // wrong state. Surface the divergence as a SHOULD-level
        // finding so it's visible but not blocking (existing
        // workspaces with legacy hypotheses can validate while a
        // migration backlog grows). The canonical fix is
        // `forgeplan_hypothesis_promote` (which derives status).
        rule(
            "hypothesis-state-status-consistent",
            Severity::Should,
            "Hypothesis hypothesis_state must match derived status",
            check_hypothesis_state_status_consistent,
        ),
    ]
}

fn check_hypothesis_sections(body: &str, _fm: &Frontmatter) -> Option<String> {
    check_required_sections(body, REQUIRED_SECTIONS_HYPOTHESIS, "Hypothesis")
}

/// Audit-r7 ARCH-C1 follow-up: check that `status` derives from
/// `hypothesis_state` per the same mapping used by
/// [`crate::hypothesis::apply_transition_to_body`]:
///
/// | hypothesis_state           | derived status |
/// |---------------------------|----------------|
/// | verified                  | active         |
/// | refuted                   | deprecated     |
/// | parked / inferred / strong-inferred | draft  |
///
/// Missing `hypothesis_state` field → no check (legacy artifact).
/// Missing or unparseable `status` → no check (covered by base rules).
fn check_hypothesis_state_status_consistent(_body: &str, fm: &Frontmatter) -> Option<String> {
    let raw_state = fm.get("hypothesis_state").and_then(|v| v.as_str())?;
    let state = crate::hypothesis::HypothesisState::parse(raw_state)?;
    let expected_status = match state {
        crate::hypothesis::HypothesisState::Verified => "active",
        crate::hypothesis::HypothesisState::Refuted => "deprecated",
        crate::hypothesis::HypothesisState::Parked
        | crate::hypothesis::HypothesisState::Inferred
        | crate::hypothesis::HypothesisState::StrongInferred => "draft",
    };
    let actual_status = fm.get("status").and_then(|v| v.as_str())?;
    if !actual_status.eq_ignore_ascii_case(expected_status) {
        return Some(format!(
            "hypothesis_state=`{}` requires status=`{}`, found status=`{}`. \
             Fix: run `forgeplan_hypothesis_promote {} {}` to re-derive status, \
             or update status manually to match.",
            raw_state,
            expected_status,
            actual_status,
            fm.get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("<missing-id>"),
            raw_state
        ));
    }
    None
}

fn domain_model_rules() -> Vec<RuleEntry> {
    vec![rule(
        "domain-model-required-sections",
        Severity::Must,
        "DomainModel required sections",
        check_domain_model_sections,
    )]
}

fn check_domain_model_sections(body: &str, _fm: &Frontmatter) -> Option<String> {
    check_required_sections(body, REQUIRED_SECTIONS_DOMAIN_MODEL, "DomainModel")
}

/// Generic helper — reports all missing required sections at once so
/// the author sees a single actionable finding instead of N nags.
fn check_required_sections(
    body: &str,
    required: &[&'static str],
    kind_label: &str,
) -> Option<String> {
    let missing: Vec<&'static str> = required
        .iter()
        .copied()
        .filter(|heading| !checks::section_exists(body, heading))
        .collect();
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "{kind_label} is missing required section(s): {}.",
            missing
                .iter()
                .map(|h| format!("'## {h}'"))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validation::{Severity, validate};

    fn make_fm(id: &str, status: &str) -> Frontmatter {
        let mut fm = Frontmatter::new();
        fm.insert("id".into(), serde_yaml::Value::String(id.into()));
        fm.insert("status".into(), serde_yaml::Value::String(status.into()));
        fm
    }

    // ─── 1. rules_for returns correct count per kind ────────────────────────

    #[test]
    fn rules_for_prd_tactical_returns_base_only() {
        let rules = rules_for(&ArtifactKind::Prd, &Mode::Tactical);
        let base_count = base_rules().len();
        let prd_base = 5; // problem, goals, non-goals, fr, related
        let fr_format = 1; // fr-format check (all depths)
        let measurability = 2; // adjectives + vague quantifiers (all depths)
        let nfr = 2; // #449: nfr-exist + nfr-measurable (all depths)
        let density_detection = 2; // filler-phrases + density-score (all depths)
        let traceability = 2; // orphan-frs + orphan-goals (all depths)
        let classification = 2; // domain-sections + project-type-sections (all depths)
        assert_eq!(
            rules.len(),
            base_count
                + prd_base
                + fr_format
                + measurability
                + nfr
                + density_detection
                + traceability
                + classification
        );
    }

    #[test]
    fn rules_for_prd_standard_includes_audience_density_leakage() {
        let rules = rules_for(&ArtifactKind::Prd, &Mode::Standard);
        let base_count = base_rules().len();
        let prd_base = 5;
        let standard_extra = 3; // density, audience, leakage
        let fr_format = 1;
        let measurability = 2; // adjectives + vague quantifiers
        let nfr = 2; // #449: nfr-exist + nfr-measurable (all depths)
        let density_detection = 2; // filler-phrases + density-score
        let traceability = 2; // orphan-frs + orphan-goals
        let classification = 2; // domain-sections + project-type-sections
        assert_eq!(
            rules.len(),
            base_count
                + prd_base
                + standard_extra
                + fr_format
                + measurability
                + nfr
                + density_detection
                + traceability
                + classification
        );

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"prd-problem-density"));
        assert!(ids.contains(&"prd-target-audience"));
        assert!(ids.contains(&"prd-no-impl-leakage"));
    }

    #[test]
    fn rules_for_prd_deep_includes_timeline_stakeholders_acceptance() {
        let rules = rules_for(&ArtifactKind::Prd, &Mode::Deep);
        let base_count = base_rules().len();
        let prd_base = 5;
        let standard_extra = 3;
        let deep_extra = 7; // timeline, stakeholders, acceptance, risk, rollback, success_metrics, dependencies
        let fr_format = 1;
        let measurability = 2; // adjectives + vague quantifiers
        let nfr = 2; // #449: nfr-exist + nfr-measurable (all depths)
        let density_detection = 2; // filler-phrases + density-score
        let traceability = 2; // orphan-frs + orphan-goals
        let classification = 2; // domain-sections + project-type-sections
        assert_eq!(
            rules.len(),
            base_count
                + prd_base
                + standard_extra
                + deep_extra
                + fr_format
                + measurability
                + nfr
                + density_detection
                + traceability
                + classification
        );

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"prd-timeline"));
        assert!(ids.contains(&"prd-stakeholders"));
        assert!(ids.contains(&"prd-acceptance"));
    }

    #[test]
    fn rules_for_epic_returns_base_plus_5() {
        let rules = rules_for(&ArtifactKind::Epic, &Mode::Standard);
        let base_count = base_rules().len();
        assert_eq!(rules.len(), base_count + 5);

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"epic-vision"));
        assert!(ids.contains(&"epic-outcomes"));
        assert!(ids.contains(&"epic-children"));
        assert!(ids.contains(&"epic-phases"));
        assert!(ids.contains(&"epic-progress"));
    }

    #[test]
    fn rules_for_spec_returns_base_plus_4() {
        let rules = rules_for(&ArtifactKind::Spec, &Mode::Standard);
        let base_count = base_rules().len();
        // #450 added spec-requirement-has-scenario. Renamed rather than edited
        // in place, so a stale reference to "plus_3" cannot resolve and be
        // trusted.
        assert_eq!(rules.len(), base_count + 4);

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"spec-summary"));
        assert!(ids.contains(&"spec-contracts"));
        assert!(ids.contains(&"spec-related"));
        assert!(ids.contains(&"spec-requirement-has-scenario"));
    }

    #[test]
    fn rules_for_rfc_standard_returns_base_plus_7_with_contracts() {
        let rules = rules_for(&ArtifactKind::Rfc, &Mode::Standard);
        let base_count = base_rules().len();
        // 5 base RFC + 2 contract rules (invariants, rollback)
        assert_eq!(rules.len(), base_count + 7);

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(!ids.contains(&"rfc-risks"));
        assert!(ids.contains(&"rfc-invariants"));
        assert!(ids.contains(&"rfc-rollback"));

        // RFC contract rules are Could severity
        let inv = rules
            .iter()
            .find(|(id, _, _, _)| *id == "rfc-invariants")
            .unwrap();
        assert_eq!(inv.1, Severity::Could);
    }

    #[test]
    fn rules_for_rfc_deep_returns_base_plus_8_with_risks_and_contracts() {
        let rules = rules_for(&ArtifactKind::Rfc, &Mode::Deep);
        let base_count = base_rules().len();
        // 5 base RFC + 1 risks + 2 contract rules
        assert_eq!(rules.len(), base_count + 8);

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"rfc-risks"));
        assert!(ids.contains(&"rfc-invariants"));
        assert!(ids.contains(&"rfc-rollback"));
    }

    #[test]
    fn rules_for_adr_standard_returns_base_plus_8_with_contracts() {
        let rules = rules_for(&ArtifactKind::Adr, &Mode::Standard);
        let base_count = base_rules().len();
        // 3 base ADR + 5 contract rules (invariants, rollback, preconditions, postconditions, affected-files)
        assert_eq!(rules.len(), base_count + 8);

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"adr-invariants"));
        assert!(ids.contains(&"adr-rollback"));
        assert!(ids.contains(&"adr-preconditions"));
        assert!(ids.contains(&"adr-postconditions"));
        assert!(ids.contains(&"adr-affected-files"));

        // At standard depth, invariants and rollback are Should (not Must)
        let inv = rules
            .iter()
            .find(|(id, _, _, _)| *id == "adr-invariants")
            .unwrap();
        assert_eq!(inv.1, Severity::Should);
    }

    #[test]
    fn rules_for_adr_deep_returns_base_plus_8_with_must_contracts() {
        let rules = rules_for(&ArtifactKind::Adr, &Mode::Deep);
        let base_count = base_rules().len();
        assert_eq!(rules.len(), base_count + 8);

        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"adr-invariants"));
        assert!(ids.contains(&"adr-rollback"));

        // At deep depth, invariants and rollback are Must
        let inv = rules
            .iter()
            .find(|(id, _, _, _)| *id == "adr-invariants")
            .unwrap();
        assert_eq!(inv.1, Severity::Must);
        let roll = rules
            .iter()
            .find(|(id, _, _, _)| *id == "adr-rollback")
            .unwrap();
        assert_eq!(roll.1, Severity::Must);
    }

    #[test]
    fn rules_for_note_returns_base_only() {
        let rules = rules_for(&ArtifactKind::Note, &Mode::Tactical);
        let base_count = base_rules().len();
        assert_eq!(rules.len(), base_count);
    }

    // ─── 2. PRD validation on complete document ─────────────────────────────

    #[test]
    fn prd_complete_document_passes_deep_validation() {
        let fm = make_fm("prd-001", "draft");

        // Problem section with >= 50 words
        let problem_text = "This is a significant problem that affects many users \
            across the platform. The current workflow is inefficient and error-prone, \
            leading to frequent mistakes and wasted time. Users have reported frustration \
            with the existing process, and our metrics show a decline in engagement. \
            We need a comprehensive solution that addresses the root causes and provides \
            a streamlined experience for all user segments.";

        let body = format!(
            "## Problem\n\n{problem_text}\n\n\
             ## Goals\n\nImprove user satisfaction by 20%.\n\n\
             ## Non-Goals\n\nWe will not rebuild the entire platform.\n\n\
             ## Functional Requirements\n\n- [Actor] can [capability]\n\n\
             ## Related Artifacts\n\n- RFC-001\n\n\
             ## Target Users\n\nDevelopers and project managers.\n\n\
             ## Timeline\n\nQ1 2026.\n\n\
             ## Stakeholders\n\n- Engineering lead\n- Product manager\n\n\
             ## Acceptance Criteria\n\n- All FR implemented\n- Tests pass\n\n\
             ## Risk Assessment\n\n- Migration may break existing integrations\n\n\
             ## Dependencies\n\n- Auth service must be deployed first\n\n\
             ## Success Metrics\n\n- 20% improvement in task completion rate\n"
        );

        let result = validate("prd-001", &body, &fm, &ArtifactKind::Prd, &Mode::Deep);
        let must_findings: Vec<_> = result
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Must)
            .collect();
        assert!(
            must_findings.is_empty(),
            "Expected 0 Must findings on complete PRD, got {}: {:?}",
            must_findings.len(),
            must_findings.iter().map(|f| &f.rule_id).collect::<Vec<_>>()
        );
        assert!(result.passed());
    }

    // ─── 3. PRD validation on incomplete document ───────────────────────────

    #[test]
    fn prd_incomplete_document_has_multiple_must_findings() {
        let fm = make_fm("prd-002", "draft");
        let body = "## Problem\n\nShort.";

        let result = validate("prd-002", body, &fm, &ArtifactKind::Prd, &Mode::Deep);
        let must_count = result.error_count();

        // Missing: Goals, Non-Goals, FR, Related, Audience, Timeline, Stakeholders,
        //          Acceptance, density < 50
        assert!(
            must_count >= 5,
            "Expected at least 5 Must findings on incomplete PRD, got {}",
            must_count
        );
        assert!(!result.passed());
    }

    // ─── 4. Density check fires on missing/short section ────────────────────

    #[test]
    fn density_check_fires_when_no_problem_section() {
        let fm = make_fm("prd-003", "draft");
        let body = "## Goals\n\nSome goals here.\n";

        let result = check_prd_density(body, &fm);
        assert!(
            result.is_some(),
            "Density check should fire when Problem section is missing"
        );
        let msg = result.unwrap();
        assert!(msg.contains("0 words") || msg.contains("words"));
    }

    #[test]
    fn density_check_fires_when_problem_section_too_short() {
        let fm = make_fm("prd-004", "draft");
        let body = "## Problem\n\nToo short.\n\n## Goals\n\nGoals here.\n";

        let result = check_prd_density(body, &fm);
        assert!(
            result.is_some(),
            "Density check should fire when Problem < 50 words"
        );
    }

    #[test]
    fn density_check_passes_when_problem_section_long_enough() {
        let fm = make_fm("prd-005", "draft");
        let long_problem = (0..60)
            .map(|i| format!("word{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!("## Problem\n\n{long_problem}\n\n## Goals\n\nGoals.\n");

        let result = check_prd_density(&body, &fm);
        assert!(
            result.is_none(),
            "Density check should pass when Problem >= 50 words"
        );
    }

    // ─── 5. ADR deep rules include DDR fields ───────────────────────────────

    #[test]
    fn adr_standard_passes_with_context_decision_consequences() {
        let fm = make_fm("adr-001", "active");
        let body = "## Context\n\nWe need to choose a database.\n\n\
                     ## Decision\n\nUse LanceDB for embedded vector storage.\n\n\
                     ## Consequences\n\nSimplifies deployment, limits horizontal scaling.\n";

        let result = validate("adr-001", body, &fm, &ArtifactKind::Adr, &Mode::Standard);
        assert!(
            result.passed(),
            "ADR with Context+Decision+Consequences should pass at Standard depth, findings: {:?}",
            result
                .findings
                .iter()
                .map(|f| &f.rule_id)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn adr_deep_has_must_findings_for_invariants_and_rollback() {
        let fm = make_fm("adr-002", "active");
        let body = "## Context\n\nWe need to choose a database.\n\n\
                     ## Decision\n\nUse LanceDB for embedded vector storage.\n\n\
                     ## Consequences\n\nSimplifies deployment, limits horizontal scaling.\n";

        let result = validate("adr-002", body, &fm, &ArtifactKind::Adr, &Mode::Deep);

        // Should NOT pass — invariants and rollback are Must at Deep depth
        assert!(
            !result.passed(),
            "ADR should fail at Deep depth without Invariants/Rollback"
        );

        let must_ids: Vec<&str> = result
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Must)
            .map(|f| f.rule_id.as_str())
            .collect();
        assert!(
            must_ids.contains(&"adr-invariants"),
            "Expected Must finding for adr-invariants at Deep depth"
        );
        assert!(
            must_ids.contains(&"adr-rollback"),
            "Expected Must finding for adr-rollback at Deep depth"
        );
    }

    #[test]
    fn adr_deep_passes_with_full_contract() {
        let fm = make_fm("adr-003", "active");
        let body = "## Context\n\nWe need to choose a database.\n\n\
                     ## Decision\n\nUse LanceDB for embedded vector storage.\n\n\
                     ## Consequences\n\nSimplifies deployment, limits horizontal scaling.\n\n\
                     ## Invariants\n\n- Single-file deployment must be preserved.\n\n\
                     ## Rollback Plan\n\n- Revert to SQLite.\n\n\
                     ## Affected Files\n\n- crates/forgeplan-core/src/db/\n";

        let result = validate("adr-003", body, &fm, &ArtifactKind::Adr, &Mode::Deep);
        assert!(
            result.passed(),
            "ADR with full contract should pass at Deep depth, findings: {:?}",
            result
                .findings
                .iter()
                .map(|f| (&f.rule_id, &f.severity))
                .collect::<Vec<_>>()
        );
    }

    // ─── 6. Base rules - no-placeholders ────────────────────────────────────

    #[test]
    fn no_placeholders_fires_on_mustache_placeholder() {
        let fm = make_fm("test-001", "draft");
        let body = "## Summary\n\nThis has a {{placeholder}} in it.\n";

        let result = check_no_placeholders(body, &fm);
        assert!(result.is_some(), "Should detect {{placeholder}}");
    }

    #[test]
    fn no_placeholders_fires_on_todo() {
        let fm = make_fm("test-002", "draft");
        let body = "## Summary\n\nTODO fill this section.\n";

        let result = check_no_placeholders(body, &fm);
        assert!(result.is_some(), "Should detect TODO");
    }

    #[test]
    fn no_placeholders_ignores_todo_inside_code_fence() {
        let fm = make_fm("test-003", "draft");
        let body =
            "## Summary\n\nSome text.\n\n```rust\n// TODO: implement later\n```\n\nMore text.\n";

        let result = check_no_placeholders(body, &fm);
        assert!(result.is_none(), "Should NOT detect TODO inside code fence");
    }

    #[test]
    fn no_placeholders_passes_on_clean_body() {
        let fm = make_fm("test-004", "draft");
        let body = "## Summary\n\nThis is a clean document with no issues.\n";

        let result = check_no_placeholders(body, &fm);
        assert!(
            result.is_none(),
            "Clean body should pass no-placeholders check"
        );
    }

    // ─── no-stub-content (PRD-043 FR-003) ──────────────────────────────────
    #[test]
    fn contract_event_cells_and_request_paths_are_literals() {
        let events = [
            ("run_terminal", "exit_code"),
            ("patch_generated", "diff_ref"),
            ("snapshot_created", "ref"),
            ("job_queued", "job_id"),
            ("job_started", "started_at"),
            ("job_cancelled", "reason"),
            ("log_flushed", "byte_count"),
            ("result.published", "result_url"),
        ];
        for ticks in ["", "`", "``"] {
            for (left, right) in [("| ", " |"), ("", "")] {
                let mut body = format!(
                    "{left}Signature | Type | Condition{right}\n{left}--- | --- | ---{right}\n"
                );
                for (event, field) in events {
                    body.push_str(&format!("{left}{ticks}{event}{{{field}}}{ticks} | string | Emitted on transition.{right}\n"));
                }
                assert_eq!(scaffold_brace_count(&body), 0, "{body}");
                assert!(check_stub(&body, &Frontmatter::new()).is_none());
            }
        }
        for wrapper in ["plain", "inline", "fenced"] {
            let mut body = String::new();
            for method in [
                "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE",
            ] {
                let request = format!("{method} /v1/jobs/{{job_id}}");
                match wrapper {
                    "inline" => body.push_str(&format!("`{request}`\n")),
                    "fenced" => body.push_str(&format!("```http\n{request}\n```\n")),
                    _ => body.push_str(&format!("{request}\n")),
                }
            }
            assert_eq!(scaffold_brace_count(&body), 0, "{wrapper}: {body}");
        }
        for ticks in ["`", "``"] {
            let routes = (0..8)
                .map(|i| format!("{ticks}GET /v1/jobs/{{job_id{i}}}{ticks}\n"))
                .collect::<String>();
            assert_eq!(scaffold_brace_count(&routes), 0, "{ticks}");
            assert!(check_stub(&routes, &Frontmatter::new()).is_none());
        }
        for ticks in ["", "`", "``"] {
            for spacing in ["", " "] {
                let mut table = String::from("| Route | Meaning |\n| --- | --- |\n");
                for i in 0..8 {
                    table.push_str(&format!("|{spacing}{ticks}GET /v1/jobs/{{job_id{i}}}{ticks}{spacing}|Read the selected job.|\n"));
                }
                assert_eq!(scaffold_brace_count(&table), 0, "{ticks:?} {spacing:?}");
                assert!(check_stub(&table, &Frontmatter::new()).is_none());
            }
        }
        let mixed_paths = (0..8)
            .map(|i| format!("GET /v1/reports/report-{{report_id{i}}}.json\n"))
            .collect::<String>();
        assert_eq!(scaffold_brace_count(&mixed_paths), 0);
        assert!(check_stub(&mixed_paths, &Frontmatter::new()).is_none());
        for separator in [
            "-", ".", "+", "!", "#", "$", "%", "&", "'", "*", "^", "_", "`", "|", "~",
        ] {
            let fake_methods = (0..8)
                .map(|i| format!("DRAFT{separator}GET /v1/{{resource{i}}}\n"))
                .collect::<String>();
            assert_eq!(scaffold_brace_count(&fake_methods), 8, "{separator}");
            assert!(check_stub(&fake_methods, &Frontmatter::new()).is_some());
        }
        let mut gfm =
            String::from("| Signature | Type | Condition |\n| :-: | - | -: |\n| short |\n");
        for i in 0..8 {
            gfm.push_str(&format!(
                "| event{i}{{field}} | string | escaped \\| pipe | ignored |\n"
            ));
        }
        assert_eq!(scaffold_brace_count(&gfm), 0);
        assert!(check_stub(&gfm, &Frontmatter::new()).is_none());
        let mut truncated = String::from("| Signature | Type |\n| - | - |\n");
        for i in 0..8 {
            truncated.push_str(&format!(
                "| event{i}{{field}} | string | {{unfilled{i}}} |\n"
            ));
        }
        assert_eq!(scaffold_brace_count(&truncated), 8);
        assert!(check_stub(&truncated, &Frontmatter::new()).is_some());
        for header in [
            "",
            "| Signature | Type | Condition |\n| --- | --- | --- |\n",
        ] {
            let rows = (0..8)
                .map(|i| format!("| event{i}{{field}} | string | unfinished |\n"))
                .collect::<String>();
            let fenced = format!("```text\n{header}{rows}```\n");
            assert_eq!(scaffold_brace_count(&fenced), 8);
            assert!(check_stub(&fenced, &Frontmatter::new()).is_some());
        }
        let no_table = (0..8)
            .map(|i| format!("| event{i}{{field}} | string | unfinished |\n"))
            .collect::<String>();
        assert!(check_stub(&no_table, &Frontmatter::new()).is_some());
        assert_eq!(scaffold_brace_count("GET /v1/{parent}/{child}\n"), 0);
        assert_eq!(scaffold_brace_count("FORGET /v1/{resource}\n"), 1);
        assert_eq!(scaffold_brace_count("{METHOD} /v1/{resource}\n"), 2);
    }

    #[test]
    fn scaffold_slots_remain_local_and_keep_thresholds() {
        let literals = "| Signature | Type | Condition |\n| --- | --- | --- |\n| `job_started{started_at}` | timestamp | Worker acquired a lease. |\nGET /v1/jobs/{job_id} — {operation_description}\n";
        assert_eq!(scaffold_brace_count(literals), 1);
        let mixed = format!("[Actor] can [capability]\n<Actor> can <capability>\n{literals}");
        assert!(check_stub(&mixed, &Frontmatter::new()).is_some());
        let clean = mixed.replace(" — {operation_description}", "");
        assert!(check_stub(&clean, &Frontmatter::new()).is_none());

        let seven = (0..7)
            .map(|i| format!("slot {{slot{i}}}\n"))
            .collect::<String>();
        assert_eq!(scaffold_brace_count(&seven), 7);
        assert!(check_stub(&seven, &Frontmatter::new()).is_none());
        let eight = format!("{seven}slot {{slot7}}\n");
        assert_eq!(scaffold_brace_count(&eight), 8);
        assert!(check_stub(&eight, &Frontmatter::new()).is_some());

        let nonstock = "## Summary\nA complete description of the contract and its intended consumers.\n\
## API Contracts\n```typescript\ninterface {EntityName}\ntype {ResponseType}\nlet x: {ModelType};\nlet y: {PayloadType};\n```\n\
{METHOD} /v1/{resource}\nowner {owner}\nrevision `{revision}`\n";
        assert!(check_stub(nonstock, &Frontmatter::new()).is_some());
        let partial_events = format!(
            "| Signature | Type | Condition |\n| --- | --- | --- |\n{}",
            (0..8)
                .map(|i| format!("| event{i}{{field}} | {{payload_type}} | ... |\n"))
                .collect::<String>()
        );
        assert_eq!(scaffold_brace_count(&partial_events), 16);
        assert!(check_stub(&partial_events, &Frontmatter::new()).is_some());
        let emphasized = format!(
            "| Signature | Type | Condition |\n| --- | --- | --- |\n{}",
            (0..4)
                .map(|i| format!("| event{i}{{field}} | **{{payload_type}}** | **...** |\n"))
                .collect::<String>()
        );
        assert_eq!(scaffold_brace_count(&emphasized), 8);
        assert!(check_stub(&emphasized, &Frontmatter::new()).is_some());
        let partial_endpoints = (0..8)
            .map(|i| format!("### Endpoint: `GET /v1/jobs/{{id{i}}}`\n\n**Description**: ...\n"))
            .collect::<String>();
        assert!(check_stub(&partial_endpoints, &Frontmatter::new()).is_some());
        let fenced_comments = (0..8).map(|i| format!("### Endpoint: `GET /v1/jobs/{{id{i}}}`\n\n```sh\n# sample request\n```\n\n**Description**: ...\n\n")).collect::<String>();
        assert_eq!(scaffold_brace_count(&fenced_comments), 8);
        assert!(check_stub(&fenced_comments, &Frontmatter::new()).is_some());
        let fenced_descriptions = (0..8).map(|i| format!("### Endpoint: `GET /v1/jobs/{{id{i}}}`\n\n```text\n**Description**: ...\nGET /v1/jobs/{{example{i}}}\n```\n\n**Description**: Retrieves the selected job.\n\n")).collect::<String>();
        assert_eq!(scaffold_brace_count(&fenced_descriptions), 0);
        assert!(check_stub(&fenced_descriptions, &Frontmatter::new()).is_none());
        let inline_descriptions = (0..8).map(|i| format!("### Endpoint: `GET /v1/jobs/{{id{i}}}`\n\n**Description**: Retrieves the selected job.\n\nExample: ``sample\n**Description**: ...\nend``\n\n")).collect::<String>();
        assert_eq!(scaffold_brace_count(&inline_descriptions), 0);
        assert!(check_stub(&inline_descriptions, &Frontmatter::new()).is_none());
        let inline_then_unfilled = (0..8).map(|i| format!("### Endpoint: `GET /v1/jobs/{{id{i}}}`\n\nExample: ``sample\n**Description**: ...\nend``\n\n**Description**: ...\n\n")).collect::<String>();
        assert_eq!(scaffold_brace_count(&inline_then_unfilled), 8);
        assert!(check_stub(&inline_then_unfilled, &Frontmatter::new()).is_some());
        let mixed_warning = format!("{eight}\nTODO complete the documentation.\n");
        let fm = make_fm("SPEC-001", "draft");
        let result = validate(
            "SPEC-001",
            &mixed_warning,
            &fm,
            &ArtifactKind::Spec,
            &Mode::Standard,
        );
        assert!(
            result
                .findings
                .iter()
                .any(|f| f.rule_id == "no-placeholders")
        );
        assert!(
            result
                .findings
                .iter()
                .any(|f| f.rule_id == "no-stub-content")
        );
        assert!(check_stub("TODO complete the documentation.", &fm).is_none());
    }

    /// PROB-105. An untouched SPEC template used to score exactly 1 against a
    /// threshold of 3 and validate with zero findings — the twelve phrase
    /// markers are PRD prose, and the placeholder signal was capped at +1 no
    /// matter how many slots were unfilled.
    ///
    /// Verified by mutation: removing the scaling puts this template back to
    /// `PASS -- 0 error(s), 0 warning(s)`.
    #[test]
    fn an_untouched_spec_template_is_detected_as_a_stub() {
        let body = "\
# SPEC-{NNN}: {Specification Title}

## Summary

Что специфицируется. Одно предложение.

## API Contracts

### Endpoint: `{METHOD} /v1/{resource}`

**Request**:
```json
{ \"field1\": \"string (required)\" }
```

### Endpoint: `{METHOD} /v1/{resource}/{id}`

## Data Models

### Entity: {EntityName}

| Field | Type |
|---|---|
| {field} | {type} |

### Entity: {OtherEntity}

## Errors

| {status} | {code} |
";
        assert!(
            check_stub(body, &Frontmatter::new()).is_some(),
            "a body that is still mostly unfilled slots must read as a stub"
        );
    }

    /// The test above pins a hand-abridged copy of the template, so it cannot
    /// notice the real file changing. This one reads the file the binary
    /// actually ships (`include_str!`, same path as `template::engine`) and
    /// asserts two things about it:
    ///
    /// 1. it still reads as a stub — an author who runs `forgeplan new spec`
    ///    and stops must not be able to activate the result;
    /// 2. the guidance comment added for PROB-105 does not register as a
    ///    heading. It names `## Requirements` and `### Requirement` inside
    ///    backticks; if `section_exists` ever started matching those, an empty
    ///    template would satisfy `spec-contracts` through its own comment.
    #[test]
    fn the_shipped_spec_template_is_a_stub_and_declares_no_sections() {
        let raw = include_str!("../../../../templates/spec/_TEMPLATE.md");
        let body = raw
            .strip_prefix("---")
            .and_then(|rest| rest.split_once("\n---"))
            .map(|(_, after)| after)
            .unwrap_or(raw);

        assert!(
            check_stub(body, &Frontmatter::new()).is_some(),
            "the shipped SPEC template must read as a stub -- \
             it is entirely unfilled slots"
        );
        assert!(
            !checks::section_exists(body, "Requirements"),
            "the guidance comment must not register as a Requirements heading"
        );
    }

    /// The other side of the same threshold: a real spec uses a handful of
    /// placeholders in examples and must stay silent. Measured across the six
    /// real SPECs in this repository: 0-3 placeholders each.
    #[test]
    fn a_real_spec_with_a_few_placeholders_is_not_a_stub() {
        let body = "\
# SPEC-003: Playbook YAML schema

## Summary

The on-disk contract for a playbook file.

## Contract

Every playbook declares `schema_version`, `name` and a non-empty `steps` list.
A step names the agent it dispatches to and the artifact kind it may write.
Unknown keys are rejected rather than ignored, so a typo fails loudly.

## Data Models

```rust
pub struct Playbook {
    pub schema_version: SchemaVersion,
    pub name: String,
    pub steps: Vec<Step>,
}
```

Paths are written as `{workspace}/playbooks/<name>.yaml` where the brace is a
literal placeholder in prose, not an unfilled slot.

## Errors

| Code | Meaning |
|---|---|
| E_SCHEMA | schema_version is absent or unsupported |
| E_EMPTY | steps is present but empty |
";
        assert!(
            check_stub(body, &Frontmatter::new()).is_none(),
            "a filled spec with an incidental placeholder must not read as a stub"
        );
    }

    #[test]
    fn test_check_stub_detailed_returns_count() {
        let body = r#"## Problem
Что мы строим и почему это важно
Как проблема влияет на пользователей

## Goals
Что входит в минимально жизнеспособный продукт
"#;
        let fm = make_fm("PRD-001", "draft");
        let report = check_stub_detailed(body, &fm).expect("should be flagged as stub");
        assert!(
            report.count >= 3,
            "count should be >= 3, got {}",
            report.count
        );
        assert!(report.message.contains("unfilled template"));
        assert!(report.message.contains(&report.count.to_string()));
    }

    #[test]
    fn test_check_stub_detects_template() {
        let body = r#"## Problem
Что мы строим и почему это важно
Как проблема влияет на пользователей

## Goals
Что входит в минимально жизнеспособный продукт
Чем наше решение отличается

## FR
- FR-001: [Actor] can [capability]
- FR-002: {placeholder}
"#;
        let fm = make_fm("PRD-001", "draft");
        let result = check_stub(body, &fm);
        assert!(
            result.is_some(),
            "Template-only body must be flagged as stub"
        );
        let msg = result.unwrap();
        assert!(msg.contains("unfilled template"), "msg: {}", msg);
    }

    #[test]
    fn test_check_stub_passes_filled_artifact() {
        let body = r#"## Problem
Users cannot validate artifact bodies for stub content. This causes
methodology drift: empty PRDs leak into the active set without resistance.

## Goals
Detect template-only bodies in the validation pipeline so reviewers see a
SHOULD finding before activation.

## FR
- FR-001: Validator emits a warning when 3+ template markers present.
- FR-002: Threshold is configurable per project.
"#;
        let fm = make_fm("PRD-001", "draft");
        let result = check_stub(body, &fm);
        assert!(
            result.is_none(),
            "Filled artifact body must not be flagged: {:?}",
            result
        );
    }

    #[test]
    fn test_check_stub_at_threshold() {
        let three = r#"## A
Что мы строим и почему это важно
Как проблема влияет на пользователей
Чем наше решение отличается
"#;
        let fm = make_fm("PRD-001", "draft");
        assert!(
            check_stub(three, &fm).is_some(),
            "3 markers must trigger stub detection"
        );

        let two = r#"## A
Что мы строим и почему это важно
Как проблема влияет на пользователей

Real content describing the rest of the story in detail.
"#;
        assert!(
            check_stub(two, &fm).is_none(),
            "2 markers must not trigger stub detection"
        );
    }

    #[test]
    fn test_check_stub_detects_english_template() {
        let body = r#"## Problem
What we are building and why
How the problem affects users

## Goals
What's in the MVP
How our solution is different

## FR
- FR-001: [Actor] can [capability]
"#;
        let fm = make_fm("PRD-001", "draft");
        let result = check_stub(body, &fm);
        assert!(
            result.is_some(),
            "English template body must be flagged as stub"
        );
        let msg = result.unwrap();
        assert!(msg.contains("unfilled template"), "msg: {}", msg);
    }

    #[test]
    fn test_check_stub_consecutive_dots_count_as_marker() {
        let body = r#"## A
Что мы строим и почему это важно

## B
...

## C
...

## D
...

## E
Чем наше решение отличается
"#;
        let fm = make_fm("PRD-001", "draft");
        assert!(
            check_stub(body, &fm).is_some(),
            "3 consecutive '...' sections + 2 phrases must trigger"
        );
    }

    #[tokio::test]
    async fn body_link_drift_distinguishes_absence_from_incomplete_capture() {
        use crate::constellation::capture::{CaptureLimits, CaptureRequest, capture_source};
        use crate::constellation::view::ReadView;
        use crate::constellation::workspace_read::WorkspaceRead;
        use crate::workspace::ARTIFACT_DIRS;
        use std::path::Path;
        use std::sync::Arc;
        use tempfile::TempDir;

        async fn read_of(root: &Path) -> WorkspaceRead {
            let captured = Arc::new(
                capture_source(
                    &CaptureRequest::new(root),
                    CaptureLimits {
                        budget: std::time::Duration::from_secs(60),
                        ..CaptureLimits::default()
                    },
                )
                .await
                .unwrap(),
            );
            WorkspaceRead::from_parts(
                root,
                ReadView::from_capture(Arc::clone(&captured)),
                captured,
            )
        }

        let collision = TempDir::new().unwrap();
        for directory in ARTIFACT_DIRS {
            std::fs::create_dir_all(collision.path().join(directory)).unwrap();
        }
        for (name, title) in [("alpha", "Alpha"), ("beta", "Beta")] {
            std::fs::write(
                collision.path().join(format!("prds/PRD-001-{name}.md")),
                format!(
                    "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: {title}\nslug: prd-shared\n---\n\n{title}\n"
                ),
            )
            .unwrap();
        }
        std::fs::write(
            collision.path().join("prds/PRD-010-source.md"),
            "---\nid: PRD-010\nkind: prd\nstatus: draft\ntitle: Source\nslug: prd-source\n---\n\nSource.\n",
        )
        .unwrap();
        std::fs::write(
            collision.path().join("notes/NOTE-999-existing.md"),
            "---\nid: NOTE-999\nkind: note\nstatus: draft\ntitle: Existing target\nslug: note-existing\n---\n\nExisting.\n",
        )
        .unwrap();
        let read = read_of(collision.path()).await;
        let fm = make_fm("PRD-010", "draft");
        let body = "## Related Artifacts\n\n| Artifact | Relation |\n| --- | --- |\n| NOTE-999 | based_on |\n| NOTE-998 | based_on |\n";
        let message = check_body_links_drift_captured(body, &fm, &read, "prd-source")
            .expect("linked mentions should be diagnosed with unrelated identity collisions");
        assert!(
            message.contains("NOTE-999 without a corresponding outgoing link"),
            "{message}"
        );
        assert!(
            message.contains(
                "NOTE-998 do not resolve in the captured documents (identity conflicts are present)"
            ),
            "{message}"
        );
        assert!(
            !message.contains("Suggested command: `forgeplan link"),
            "{message}"
        );

        let incomplete = TempDir::new().unwrap();
        for directory in ARTIFACT_DIRS {
            std::fs::create_dir_all(incomplete.path().join(directory)).unwrap();
        }
        std::fs::write(
            incomplete.path().join("prds/PRD-001-auth.md"),
            "---\nid: PRD-001\nkind: prd\nstatus: draft\ntitle: Auth\nslug: prd-auth\n---\n\nAuth\n",
        )
        .unwrap();
        std::fs::write(
            incomplete.path().join("prds/PRD-002-broken.md"),
            "---\nid: [unclosed\n",
        )
        .unwrap();
        let read = read_of(incomplete.path()).await;
        let incomplete_fm = make_fm("PRD-001", "draft");
        let incomplete_body = "## Related Artifacts\n\n| Artifact | Relation |\n| --- | --- |\n| NOTE-999 | based_on |\n";
        let message =
            check_body_links_drift_captured(incomplete_body, &incomplete_fm, &read, "prd-auth")
                .expect("incomplete capture should retain a diagnostic");
        assert!(
            message.contains("Cannot verify artifact identity for ID(s) NOTE-999"),
            "{message}"
        );
        assert!(!message.contains("NOTE-999 do not resolve"), "{message}");
        assert!(
            !message.contains("Suggested command: `forgeplan link"),
            "{message}"
        );
    }
}

// ─── Issue #287 Phase B — brownfield validation tests ───────────────────────
//
// Two-tier discipline + per-kind required-sections.
//
// Coverage matrix (14 tests minimum):
//   • 6 kinds × {positive, negative} = 12 required-section tests
//   • 1 factum-tier-missing-source test (UseCase as representative)
//   • 1 intent-tier-missing-verification-plan test (Hypothesis)
//
// Additional tests cover the `extract_tier` fallback, the `tier_for_kind`
// helper, the `Source`-too-short edge case, and the `tier_rules_for`
// dispatch arms (one per kind).
#[cfg(test)]
mod tests_brownfield {
    use super::*;
    use crate::validation::{Severity, validate};

    fn fm_with_kind_and_tier(id: &str, kind: &str, tier: Option<&str>) -> Frontmatter {
        let mut fm = Frontmatter::new();
        fm.insert("id".into(), serde_yaml::Value::String(id.into()));
        fm.insert("status".into(), serde_yaml::Value::String("draft".into()));
        fm.insert("kind".into(), serde_yaml::Value::String(kind.into()));
        if let Some(t) = tier {
            fm.insert("tier".into(), serde_yaml::Value::String(t.into()));
        }
        fm
    }

    fn must_finding<'a>(
        result: &'a crate::validation::ValidationResult,
        rule_id: &str,
    ) -> Option<&'a crate::validation::Finding> {
        result
            .findings
            .iter()
            .find(|f| f.rule_id == rule_id && f.severity == Severity::Must)
    }

    // ─── 1. tier_for_kind helper ────────────────────────────────────────────

    #[test]
    fn tier_for_kind_hypothesis_is_intent() {
        assert_eq!(tier_for_kind(&ArtifactKind::Hypothesis), "intent");
    }

    #[test]
    fn tier_for_kind_other_brownfield_kinds_are_factum() {
        assert_eq!(tier_for_kind(&ArtifactKind::UseCase), "factum");
        assert_eq!(tier_for_kind(&ArtifactKind::Glossary), "factum");
        assert_eq!(tier_for_kind(&ArtifactKind::Invariant), "factum");
        assert_eq!(tier_for_kind(&ArtifactKind::Scenario), "factum");
        assert_eq!(tier_for_kind(&ArtifactKind::DomainModel), "factum");
    }

    // ─── 2. UseCase positive + negative ────────────────────────────────────

    #[test]
    fn use_case_complete_body_passes_required_sections() {
        let fm = fm_with_kind_and_tier("uc-001", "use_case", Some("factum"));
        let body = "\
## Problem\nCustomer needs refund flow.\n\n\
## Actor\nSupport agent.\n\n\
## Main Flow\n1. Open ticket\n2. Issue refund\n\n\
## Acceptance Criteria\n- [ ] Refund completes\n\n\
## Source\nExtracted from `src/refund.rs:42` during 2026-05 audit pass.\n";

        let result = validate("uc-001", body, &fm, &ArtifactKind::UseCase, &Mode::Tactical);
        assert!(
            must_finding(&result, "use-case-required-sections").is_none(),
            "complete UseCase should have no required-sections finding: {:?}",
            result
                .findings
                .iter()
                .map(|f| &f.rule_id)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn use_case_missing_actor_fires_required_sections_finding() {
        let fm = fm_with_kind_and_tier("uc-002", "use_case", Some("factum"));
        // Drop the `## Actor` heading.
        let body = "\
## Problem\nCustomer needs refund flow.\n\n\
## Main Flow\n1. Open ticket\n2. Issue refund\n\n\
## Acceptance Criteria\n- [ ] Refund completes\n\n\
## Source\nExtracted from `src/refund.rs:42` during 2026-05 audit pass.\n";

        let result = validate("uc-002", body, &fm, &ArtifactKind::UseCase, &Mode::Tactical);
        let finding = must_finding(&result, "use-case-required-sections")
            .expect("missing Actor must produce use-case-required-sections finding");
        assert!(finding.message.contains("'## Actor'"));
    }

    // ─── 3. Glossary positive + negative ───────────────────────────────────

    #[test]
    fn glossary_complete_body_passes_required_sections() {
        let fm = fm_with_kind_and_tier("glos-001", "glossary", Some("factum"));
        let body = "\
## Canonical Term\nTenant\n\n\
## Definition\nA single billing account.\n\n\
## Source\nDiscovered in `src/auth/tenant.rs` and onboarding wiki.\n";

        let result = validate(
            "glos-001",
            body,
            &fm,
            &ArtifactKind::Glossary,
            &Mode::Tactical,
        );
        assert!(must_finding(&result, "glossary-required-sections").is_none());
    }

    #[test]
    fn glossary_missing_definition_fires_required_sections_finding() {
        let fm = fm_with_kind_and_tier("glos-002", "glossary", Some("factum"));
        let body = "\
## Canonical Term\nTenant\n\n\
## Source\nDiscovered in `src/auth/tenant.rs` and onboarding wiki.\n";

        let result = validate(
            "glos-002",
            body,
            &fm,
            &ArtifactKind::Glossary,
            &Mode::Tactical,
        );
        let finding = must_finding(&result, "glossary-required-sections")
            .expect("missing Definition must produce glossary-required-sections finding");
        assert!(finding.message.contains("'## Definition'"));
    }

    // ─── 4. Invariant positive + negative ──────────────────────────────────

    #[test]
    fn invariant_complete_body_passes_required_sections() {
        let fm = fm_with_kind_and_tier("inv-001", "invariant", Some("factum"));
        let body = "\
## Statement\nA refund cannot exceed the original payment.\n\n\
## Scope\nPayments domain.\n\n\
## Rationale\nPrevents double-spend.\n\n\
## Verification\nUnit test in `tests/refund_bounds.rs`.\n\n\
## Source\nExtracted from `src/payments/refund.rs` audit 2026-05.\n";

        let result = validate(
            "inv-001",
            body,
            &fm,
            &ArtifactKind::Invariant,
            &Mode::Tactical,
        );
        assert!(must_finding(&result, "invariant-required-sections").is_none());
    }

    #[test]
    fn invariant_missing_rationale_fires_required_sections_finding() {
        let fm = fm_with_kind_and_tier("inv-002", "invariant", Some("factum"));
        let body = "\
## Statement\nA refund cannot exceed the original payment.\n\n\
## Scope\nPayments domain.\n\n\
## Verification\nUnit test in `tests/refund_bounds.rs`.\n\n\
## Source\nExtracted from `src/payments/refund.rs` audit 2026-05.\n";

        let result = validate(
            "inv-002",
            body,
            &fm,
            &ArtifactKind::Invariant,
            &Mode::Tactical,
        );
        let finding = must_finding(&result, "invariant-required-sections")
            .expect("missing Rationale must produce invariant-required-sections finding");
        assert!(finding.message.contains("'## Rationale'"));
    }

    // ─── 5. Scenario positive + negative ───────────────────────────────────

    #[test]
    fn scenario_complete_body_passes_required_sections() {
        let fm = fm_with_kind_and_tier("scen-001", "scenario", Some("factum"));
        let body = "\
## Given\nA payment of $100.\n\n\
## When\nAgent issues refund of $150.\n\n\
## Then\nSystem rejects the refund with code REFUND_EXCEEDS_PAYMENT.\n\n\
## Demonstrates\n- INV-001 (refund ceiling)\n\n\
## Source\nExtracted from incident-2026-04-12 postmortem and `tests/refund_bounds.rs`.\n";

        let result = validate(
            "scen-001",
            body,
            &fm,
            &ArtifactKind::Scenario,
            &Mode::Tactical,
        );
        assert!(must_finding(&result, "scenario-required-sections").is_none());
    }

    #[test]
    fn scenario_missing_then_fires_required_sections_finding() {
        let fm = fm_with_kind_and_tier("scen-002", "scenario", Some("factum"));
        let body = "\
## Given\nA payment of $100.\n\n\
## When\nAgent issues refund of $150.\n\n\
## Demonstrates\n- INV-001 (refund ceiling)\n\n\
## Source\nExtracted from incident-2026-04-12 postmortem and `tests/refund_bounds.rs`.\n";

        let result = validate(
            "scen-002",
            body,
            &fm,
            &ArtifactKind::Scenario,
            &Mode::Tactical,
        );
        let finding = must_finding(&result, "scenario-required-sections")
            .expect("missing Then must produce scenario-required-sections finding");
        assert!(finding.message.contains("'## Then'"));
    }

    // ─── 6. Hypothesis positive + negative ─────────────────────────────────

    #[test]
    fn hypothesis_complete_body_passes_required_sections() {
        let fm = fm_with_kind_and_tier("hyp-001", "hypothesis", Some("intent"));
        let body = "\
## Hypothesis\nRefunds over $1000 require manager approval.\n\n\
## Lifecycle State\n**Current**: inferred\n\n\
## Evidence For\n- `src/refund_policy.rs:88` references `requires_approval` flag.\n\n\
## Evidence Against\n- No unit test covers the path; could be dead code.\n\n\
## How To Verify\nRun a $1500 refund in staging and observe approval queue.\n\n\
## Source\nObserved during code walk on 2026-05-14.\n";

        let result = validate(
            "hyp-001",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        assert!(must_finding(&result, "hypothesis-required-sections").is_none());
    }

    #[test]
    fn hypothesis_missing_lifecycle_state_fires_required_sections_finding() {
        let fm = fm_with_kind_and_tier("hyp-002", "hypothesis", Some("intent"));
        let body = "\
## Hypothesis\nRefunds over $1000 require manager approval.\n\n\
## Evidence For\n- `src/refund_policy.rs:88` references `requires_approval` flag.\n\n\
## Evidence Against\n- No unit test covers the path; could be dead code.\n\n\
## How To Verify\nRun a $1500 refund in staging and observe approval queue.\n\n\
## Source\nObserved during code walk on 2026-05-14.\n";

        let result = validate(
            "hyp-002",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        let finding = must_finding(&result, "hypothesis-required-sections")
            .expect("missing Lifecycle State must produce hypothesis-required-sections finding");
        assert!(finding.message.contains("'## Lifecycle State'"));
    }

    // ─── 7. DomainModel positive + negative ────────────────────────────────

    #[test]
    fn domain_model_complete_body_passes_required_sections() {
        let fm = fm_with_kind_and_tier("dm-001", "domain_model", Some("factum"));
        let body = "\
## Domain\nPayments subdomain.\n\n\
## Composition\n- GLOS-001 (Tenant)\n- INV-001 (Refund ceiling)\n\n\
## Source\nAggregated from Discover Agent v3.2 pass on 2026-05-14.\n";

        let result = validate(
            "dm-001",
            body,
            &fm,
            &ArtifactKind::DomainModel,
            &Mode::Tactical,
        );
        assert!(must_finding(&result, "domain-model-required-sections").is_none());
    }

    #[test]
    fn domain_model_missing_composition_fires_required_sections_finding() {
        let fm = fm_with_kind_and_tier("dm-002", "domain_model", Some("factum"));
        let body = "\
## Domain\nPayments subdomain.\n\n\
## Source\nAggregated from Discover Agent v3.2 pass on 2026-05-14.\n";

        let result = validate(
            "dm-002",
            body,
            &fm,
            &ArtifactKind::DomainModel,
            &Mode::Tactical,
        );
        let finding = must_finding(&result, "domain-model-required-sections")
            .expect("missing Composition must produce domain-model-required-sections finding");
        assert!(finding.message.contains("'## Composition'"));
    }

    // ─── 8. Tier-level rules ───────────────────────────────────────────────

    #[test]
    fn factum_without_source_section_fires_factum_must_have_source() {
        // UseCase body with all other required sections except Source.
        let fm = fm_with_kind_and_tier("uc-003", "use_case", Some("factum"));
        let body = "\
## Problem\nCustomer needs refund flow.\n\n\
## Actor\nSupport agent.\n\n\
## Main Flow\n1. Open ticket\n2. Issue refund\n\n\
## Acceptance Criteria\n- [ ] Refund completes\n";

        let result = validate("uc-003", body, &fm, &ArtifactKind::UseCase, &Mode::Tactical);
        // Both the per-kind required-sections rule and the tier rule
        // should fire — Source is in BOTH lists by design (factum-tier
        // = source citation; per-kind required-sections enumerates it
        // explicitly).
        let tier_finding = must_finding(&result, "factum-must-have-source")
            .expect("factum without Source must trigger factum-must-have-source");
        assert!(tier_finding.message.contains("Source"));
    }

    #[test]
    fn factum_with_short_source_section_fires_factum_must_have_source() {
        // `## Source\nTBD\n` — 1 word, below FACTUM_SOURCE_MIN_WORDS.
        let fm = fm_with_kind_and_tier("uc-004", "use_case", Some("factum"));
        let body = "\
## Problem\nCustomer needs refund flow.\n\n\
## Actor\nSupport agent.\n\n\
## Main Flow\n1. Open ticket\n2. Issue refund\n\n\
## Acceptance Criteria\n- [ ] Refund completes\n\n\
## Source\nTBD\n";

        let result = validate("uc-004", body, &fm, &ArtifactKind::UseCase, &Mode::Tactical);
        let finding = must_finding(&result, "factum-must-have-source")
            .expect("Source with <10 words must trigger factum-must-have-source");
        assert!(
            finding.message.contains("too short"),
            "expected 'too short' in: {}",
            finding.message
        );
    }

    #[test]
    fn intent_hypothesis_without_how_to_verify_fires_intent_rule() {
        let fm = fm_with_kind_and_tier("hyp-003", "hypothesis", Some("intent"));
        // Has Hypothesis + Evidence For + Evidence Against + Source, no `## How To Verify`.
        let body = "\
## Hypothesis\nRefunds over $1000 require manager approval.\n\n\
## Lifecycle State\n**Current**: inferred\n\n\
## Evidence For\n- `src/refund_policy.rs:88` references `requires_approval`.\n\n\
## Evidence Against\n- No unit test covers the path.\n\n\
## Source\nObserved during code walk on 2026-05-14.\n";

        let result = validate(
            "hyp-003",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        let finding = must_finding(&result, "intent-must-have-verification-plan")
            .expect("missing How To Verify must trigger intent-must-have-verification-plan");
        assert!(finding.message.contains("How To Verify"));
    }

    // ─── 9. Tier inference fallback ────────────────────────────────────────

    #[test]
    fn missing_tier_frontmatter_falls_back_to_kind_default_factum() {
        // No `tier:` field — UseCase defaults to factum, so the factum
        // rule must still apply and (correctly) fire when Source is empty.
        let mut fm = Frontmatter::new();
        fm.insert("id".into(), serde_yaml::Value::String("uc-005".into()));
        fm.insert("status".into(), serde_yaml::Value::String("draft".into()));
        fm.insert("kind".into(), serde_yaml::Value::String("use_case".into()));

        let body = "\
## Problem\nCustomer needs refund flow.\n\n\
## Actor\nSupport agent.\n\n\
## Main Flow\n1. Open ticket\n\n\
## Acceptance Criteria\n- [ ] Refund completes\n";
        // No `## Source` heading at all.

        let result = validate("uc-005", body, &fm, &ArtifactKind::UseCase, &Mode::Tactical);
        assert!(
            must_finding(&result, "factum-must-have-source").is_some(),
            "UseCase without tier: in fm should still default to factum and require Source"
        );
    }

    #[test]
    fn missing_tier_frontmatter_falls_back_to_kind_default_intent() {
        // No `tier:` field on a Hypothesis — defaults to intent, so the
        // intent verification plan rule must fire when the plan is missing.
        let mut fm = Frontmatter::new();
        fm.insert("id".into(), serde_yaml::Value::String("hyp-004".into()));
        fm.insert("status".into(), serde_yaml::Value::String("draft".into()));
        fm.insert(
            "kind".into(),
            serde_yaml::Value::String("hypothesis".into()),
        );

        let body = "\
## Hypothesis\nRefunds over $1000 require manager approval.\n\n\
## Lifecycle State\n**Current**: inferred\n\n\
## Source\nObserved during code walk.\n";
        // No `## How To Verify`, no `## Evidence For/Against`.

        let result = validate(
            "hyp-004",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        assert!(
            must_finding(&result, "intent-must-have-verification-plan").is_some(),
            "Hypothesis without tier: should still default to intent and require verification plan"
        );
    }

    // ─── 9b. SEC-C1 (audit-r4) — frontmatter tier override is ignored ──────

    #[test]
    fn sec_c1_hypothesis_with_factum_override_still_requires_verification_plan() {
        // Audit-r4 SEC-C1: an operator MUST NOT be able to disable the
        // intent-tier falsifiability gate by writing `tier: factum` in a
        // Hypothesis frontmatter. The gate is kind-derived.
        let fm = fm_with_kind_and_tier("hyp-secc1", "hypothesis", Some("factum"));

        let body = "\
## Hypothesis\nRefunds over $1000 require manager approval.\n\n\
## Lifecycle State\n**Current**: inferred\n\n\
## Source\nCode walk in commands/refund.rs.\n";
        // No `## How To Verify` — should still trigger intent rule
        // because Hypothesis is intent regardless of frontmatter override.

        let result = validate(
            "hyp-secc1",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        assert!(
            must_finding(&result, "intent-must-have-verification-plan").is_some(),
            "tier: factum in frontmatter must NOT bypass intent-tier enforcement on Hypothesis"
        );
    }

    #[test]
    fn sec_c1_invariant_with_intent_override_still_requires_source() {
        // Audit-r4 SEC-C1: same direction the other way — an operator
        // MUST NOT be able to flip an Invariant to intent and skip the
        // mandatory Source citation.
        let fm = fm_with_kind_and_tier("inv-secc1", "invariant", Some("intent"));

        let body = "\
## Invariant\nUser email must be unique per organisation.\n\n\
## Scope\nOrganisations table.\n\n\
## Enforcement\nDatabase unique constraint.\n\n\
## Violation Detection\nMigration test.\n";
        // No `## Source` — should still trigger factum rule
        // because Invariant is factum regardless of frontmatter override.

        let result = validate(
            "inv-secc1",
            body,
            &fm,
            &ArtifactKind::Invariant,
            &Mode::Tactical,
        );
        assert!(
            must_finding(&result, "factum-must-have-source").is_some(),
            "tier: intent in frontmatter must NOT bypass factum-tier enforcement on Invariant"
        );
    }

    // ─── 10. Required-section constants size contract ──────────────────────

    #[test]
    fn required_sections_constants_match_spec_size() {
        // W2 imports these. A future refactor that resizes any of them
        // is a contract change — bump the expectation here to make the
        // breakage visible and intentional.
        assert_eq!(REQUIRED_SECTIONS_USE_CASE.len(), 5);
        assert_eq!(REQUIRED_SECTIONS_GLOSSARY.len(), 3);
        assert_eq!(REQUIRED_SECTIONS_INVARIANT.len(), 5);
        assert_eq!(REQUIRED_SECTIONS_SCENARIO.len(), 5);
        assert_eq!(REQUIRED_SECTIONS_HYPOTHESIS.len(), 6);
        assert_eq!(REQUIRED_SECTIONS_DOMAIN_MODEL.len(), 3);
    }

    #[test]
    fn factum_required_sections_all_include_source() {
        // Source citation is the defining factum-tier requirement.
        // Every factum kind's required-sections list MUST include it.
        for (label, list) in [
            ("UseCase", REQUIRED_SECTIONS_USE_CASE),
            ("Glossary", REQUIRED_SECTIONS_GLOSSARY),
            ("Invariant", REQUIRED_SECTIONS_INVARIANT),
            ("Scenario", REQUIRED_SECTIONS_SCENARIO),
            ("DomainModel", REQUIRED_SECTIONS_DOMAIN_MODEL),
        ] {
            assert!(
                list.contains(&"Source"),
                "factum kind {label}'s required-sections list omits 'Source'"
            );
        }
    }

    #[test]
    fn hypothesis_required_sections_include_intent_plan() {
        // The intent tier plan is verification-focused; the kind's
        // required-sections must enumerate the plan headings too so a
        // single finding can point at all of them.
        for needed in ["How To Verify", "Evidence For", "Evidence Against"] {
            assert!(
                REQUIRED_SECTIONS_HYPOTHESIS.contains(&needed),
                "Hypothesis required-sections missing intent-plan heading {needed:?}"
            );
        }
    }

    // ─── 11. rules_for dispatch covers all brownfield kinds ────────────────

    /// Audit-r5 ARCH-H2: `rules_for` now resolves tier dispatch at
    /// registration time. For a factum-tier kind (UseCase), only the
    /// factum rule is registered — the intent rule no longer ships in
    /// the rule list. Mirrors the honest dispatch shape.
    #[test]
    fn rules_for_use_case_includes_required_and_factum_tier_rule_only() {
        let rules = rules_for(&ArtifactKind::UseCase, &Mode::Tactical);
        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"use-case-required-sections"));
        assert!(ids.contains(&"factum-must-have-source"));
        assert!(
            !ids.contains(&"intent-must-have-verification-plan"),
            "ARCH-H2: factum-tier kind must NOT register the intent rule"
        );
    }

    /// Audit-r5 ARCH-H2: Hypothesis is the only intent-tier kind, so
    /// only the intent rule is registered. The factum rule is absent.
    #[test]
    fn rules_for_hypothesis_includes_required_and_intent_tier_rule_only() {
        let rules = rules_for(&ArtifactKind::Hypothesis, &Mode::Tactical);
        let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
        assert!(ids.contains(&"hypothesis-required-sections"));
        assert!(ids.contains(&"intent-must-have-verification-plan"));
        assert!(
            !ids.contains(&"factum-must-have-source"),
            "ARCH-H2: intent-tier kind must NOT register the factum rule"
        );
    }

    #[test]
    fn rules_for_glossary_invariant_scenario_domain_model_dispatch() {
        for kind in [
            ArtifactKind::Glossary,
            ArtifactKind::Invariant,
            ArtifactKind::Scenario,
            ArtifactKind::DomainModel,
        ] {
            let rules = rules_for(&kind, &Mode::Tactical);
            let ids: Vec<&str> = rules.iter().map(|(id, _, _, _)| *id).collect();
            assert!(
                ids.iter().any(|id| id.ends_with("-required-sections")),
                "kind {kind:?} dispatch missing required-sections rule"
            );
            assert!(
                ids.contains(&"factum-must-have-source"),
                "kind {kind:?} dispatch missing factum-must-have-source"
            );
        }
    }

    // ─── 12. Audit-r7 ARCH-C1 follow-up: state ↔ status consistency ───────

    /// hypothesis_state=verified MUST imply status=active. Stale status
    /// after a hand-edit surfaces as a SHOULD-level finding.
    #[test]
    fn hypothesis_state_verified_without_active_status_triggers_consistency_finding() {
        let mut fm = fm_with_kind_and_tier("hyp-r7-1", "hypothesis", Some("intent"));
        fm.insert(
            "hypothesis_state".into(),
            serde_yaml::Value::String("verified".into()),
        );
        // status: draft (stale — was draft, hypothesis_state was hand-edited to verified)
        let body = "\
## Hypothesis\nA claim.\n\n\
## How To Verify\nMeasurement plan.\n\n\
## Evidence For\nEVID-001.\n\n\
## Evidence Against\nNone observed.\n\n\
## Lifecycle State\n**Current**: verified\n";
        let result = validate(
            "hyp-r7-1",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        let finding = result
            .findings
            .iter()
            .find(|f| f.rule_id == "hypothesis-state-status-consistent")
            .expect("consistency rule must fire when status is stale");
        assert!(finding.message.contains("status=`active`"));
    }

    /// hypothesis_state=refuted MUST imply status=deprecated.
    #[test]
    fn hypothesis_state_refuted_without_deprecated_status_triggers_consistency_finding() {
        let mut fm = fm_with_kind_and_tier("hyp-r7-2", "hypothesis", Some("intent"));
        fm.insert(
            "hypothesis_state".into(),
            serde_yaml::Value::String("refuted".into()),
        );
        let body = "\
## Hypothesis\nA claim.\n\n\
## How To Verify\nMeasurement plan.\n\n\
## Evidence For\nEVID-001.\n\n\
## Evidence Against\nEVID-002 contradicts.\n\n\
## Lifecycle State\n**Current**: refuted\n";
        let result = validate(
            "hyp-r7-2",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        assert!(
            result
                .findings
                .iter()
                .any(|f| f.rule_id == "hypothesis-state-status-consistent"),
            "refuted hypothesis with status=draft must trigger consistency rule"
        );
    }

    /// Consistent state/status pair passes — no finding emitted.
    #[test]
    fn hypothesis_consistent_state_status_passes_check() {
        let mut fm = fm_with_kind_and_tier("hyp-r7-3", "hypothesis", Some("intent"));
        fm.insert(
            "hypothesis_state".into(),
            serde_yaml::Value::String("inferred".into()),
        );
        // status=draft matches inferred (default landing state)
        let body = "\
## Hypothesis\nA claim.\n\n\
## How To Verify\nMeasurement plan.\n\n\
## Evidence For\nEVID-001.\n\n\
## Evidence Against\nNone.\n\n\
## Lifecycle State\n**Current**: inferred\n";
        let result = validate(
            "hyp-r7-3",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        assert!(
            !result
                .findings
                .iter()
                .any(|f| f.rule_id == "hypothesis-state-status-consistent"),
            "consistent inferred/draft pair must NOT trigger consistency rule"
        );
    }

    /// Legacy hypothesis without `hypothesis_state` field — rule is silent.
    #[test]
    fn hypothesis_without_state_field_skips_consistency_check() {
        let fm = fm_with_kind_and_tier("hyp-r7-legacy", "hypothesis", Some("intent"));
        // No hypothesis_state field at all (legacy pre-Phase-D artifact).
        let body = "\
## Hypothesis\nA claim.\n\n\
## How To Verify\nMeasurement plan.\n\n\
## Evidence For\nEVID-001.\n\n\
## Evidence Against\nNone.\n\n\
## Lifecycle State\n**Current**: legacy\n";
        let result = validate(
            "hyp-r7-legacy",
            body,
            &fm,
            &ArtifactKind::Hypothesis,
            &Mode::Tactical,
        );
        assert!(
            !result
                .findings
                .iter()
                .any(|f| f.rule_id == "hypothesis-state-status-consistent"),
            "legacy hypothesis (no hypothesis_state) must NOT trigger consistency rule"
        );
    }
}
