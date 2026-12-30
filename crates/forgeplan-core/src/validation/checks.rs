use crate::artifact::frontmatter::Frontmatter;
use regex::Regex;
use std::sync::LazyLock;

/// PROB-059 — extract artifact IDs (`PRD-NNN`, `EVID-NNN`, etc.) mentioned
/// inside a `## Related Artifacts` table в the body. Returns the set of
/// IDs that appear в table rows. Other body mentions (free-text "see also
/// PRD-005") are intentionally NOT collected — only formal table rows count
/// as a "this artifact claims a relation here" signal.
///
/// Strict parser by design: looks for `^##+\s+Related Artifacts$` heading,
/// then collects table rows (`| ID-NNN | ... |`) until next heading. Code
/// blocks и HTML comments are stripped via `strip_non_prose_for_leakage`
/// (same helper PROB-038 introduced) so example tables в template guidance
/// don't false-flag.
pub fn extract_related_artifacts_table_ids(body: &str) -> Vec<String> {
    use std::collections::BTreeSet;
    let stripped = strip_non_prose_for_leakage(body);
    let lines: Vec<&str> = stripped.lines().collect();
    let mut start_idx: Option<usize> = None;
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let after = trimmed.trim_start_matches('#').trim();
            let lower = after.to_lowercase();
            if lower == "related artifacts" || lower == "related" {
                start_idx = Some(i + 1);
                break;
            }
        }
    }
    let Some(start) = start_idx else {
        return Vec::new();
    };
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(start) {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            end = i;
            break;
        }
    }
    static ID_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\b([A-Z]+-[0-9]+)\b").expect("valid ID regex"));
    let mut found: BTreeSet<String> = BTreeSet::new();
    for line in &lines[start..end] {
        let trimmed = line.trim();
        // Only consider table rows (start с `|` and contain at least 2 pipes)
        if !trimmed.starts_with('|') {
            continue;
        }
        // Skip separator rows (`|---|---|`)
        if trimmed
            .chars()
            .all(|c| c == '|' || c == '-' || c == ' ' || c == ':')
        {
            continue;
        }
        for m in ID_RE.find_iter(line) {
            let token = m.as_str();
            // #446 — the regex matches any `<UPPER>-<digits>` token, so it
            // swept up requirement ids (`FR-1`), invariant numbers (`I-3`) and
            // anything else shaped that way. Those can never be link targets,
            // so the warning naming them was unclosable by construction, and
            // its `Run: forgeplan link <this-id> FR-1` remediation could not
            // be executed — a PRD-071 violation of the same shape as #348 and
            // #351. Keep only tokens whose prefix maps to a real artifact kind.
            let Some((prefix, _)) = token.split_once('-') else {
                continue;
            };
            if crate::artifact::types::ArtifactKind::from_slug_prefix(&prefix.to_lowercase())
                .is_none()
            {
                continue;
            }
            found.insert(token.to_string());
        }
    }
    found.into_iter().collect()
}

/// Requirement headings in a SPEC body that carry no `#### Scenario` beneath
/// them — issue #450, narrowed to internal consistency.
///
/// The issue asked for "every `### Requirement` has a `#### Scenario`" as a
/// blanket rule. Measured against this repository first: none of the six SPECs
/// uses either heading — they are API-contract shaped (`## Contract`,
/// `## Data Models`, `## Errors`), which the template prescribes. A blanket
/// rule would have fired on 6 of 6, none of them defective. That is the shape
/// of warning PRD-086 spent a week removing.
///
/// So the question is asked conditionally instead: a spec that *opens* a
/// Requirement has committed to the behavioural form, and a Requirement with no
/// scenario is a promise with no oracle — the half-authored state that leaves
/// the downstream TDD flow with nothing to plan against. On a spec that never
/// uses the heading this returns empty and the rule is silent.
///
/// Returns the requirement titles that lack a scenario, in document order.
pub fn requirements_without_scenarios(body: &str) -> Vec<String> {
    /// `### Requirement…` — the heading that opens a behavioural requirement.
    fn requirement_title(line: &str) -> Option<String> {
        let rest = line.strip_prefix("### ")?;
        let rest = rest.trim();
        rest.to_lowercase()
            .starts_with("requirement")
            .then(|| rest.to_string())
    }

    /// `#### Scenario…` — deeper than the requirement, so it belongs to it.
    fn is_scenario(line: &str) -> bool {
        line.strip_prefix("#### ")
            .map(|rest| rest.trim().to_lowercase().starts_with("scenario"))
            .unwrap_or(false)
    }

    /// Any heading at `###` or shallower closes the requirement being read.
    fn closes_requirement(line: &str) -> bool {
        line.starts_with("# ") || line.starts_with("## ") || line.starts_with("### ")
    }

    let stripped = strip_non_prose_for_leakage(body);
    let mut missing = Vec::new();
    let mut open: Option<String> = None;
    let mut saw_scenario = false;

    let close = |open: &mut Option<String>, saw: &mut bool, out: &mut Vec<String>| {
        if let Some(title) = open.take()
            && !*saw
        {
            out.push(title);
        }
        *saw = false;
    };

    for line in stripped.lines() {
        let trimmed = line.trim();

        if let Some(title) = requirement_title(trimmed) {
            close(&mut open, &mut saw_scenario, &mut missing);
            open = Some(title);
            continue;
        }
        if is_scenario(trimmed) {
            saw_scenario = true;
            continue;
        }
        if closes_requirement(trimmed) {
            close(&mut open, &mut saw_scenario, &mut missing);
        }
    }
    close(&mut open, &mut saw_scenario, &mut missing);

    missing
}

/// PROB-059 — extract `target` IDs от frontmatter `links:` array.
pub fn extract_frontmatter_link_targets(fm: &Frontmatter) -> Vec<String> {
    let Some(links_val) = fm.get("links") else {
        return Vec::new();
    };
    let Some(seq) = links_val.as_sequence() else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for entry in seq {
        if let Some(target) = entry.get("target").and_then(|v| v.as_str()) {
            out.push(target.to_string());
        }
    }
    out
}

/// Check that a frontmatter key exists and is non-empty.
pub fn frontmatter_has(fm: &Frontmatter, key: &str) -> bool {
    fm.get(key)
        .map(|v| match v {
            serde_yaml::Value::Null => false,
            serde_yaml::Value::String(s) => !s.trim().is_empty(),
            _ => true,
        })
        .unwrap_or(false)
}

/// Check that a markdown section with given heading text exists (any heading level).
/// Also checks known aliases (e.g. "Problem" matches "Motivation", "Problem Statement").
/// Uses string matching (no regex compilation per call).
pub fn section_exists(body: &str, heading: &str) -> bool {
    let headings_to_check = expand_aliases(heading);
    for h in headings_to_check {
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                // Strip leading '#' and check if remaining text starts with the heading
                let after_hashes = trimmed.trim_start_matches('#').trim_start();
                if after_hashes.eq_ignore_ascii_case(&h)
                    || after_hashes.to_lowercase().starts_with(&h.to_lowercase())
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Expand a heading name to include known aliases.
fn expand_aliases(heading: &str) -> Vec<String> {
    let mut result = vec![heading.to_string()];
    match heading {
        "Problem" => {
            result.push("Motivation".into());
            result.push("Problem Statement".into());
            result.push("Background".into());
        }
        "Goals" => {
            result.push("Success Criteria".into());
            result.push("Objectives".into());
        }
        "Non-Goals" => {
            result.push("Out of Scope".into());
            result.push("Product Scope".into()); // contains "Out of Scope" subsection
        }
        "Target" | "Audience" | "Users" => {
            result.push("Target Users".into());
            result.push("Target Audience".into());
            result.push("Users".into());
            result.push("Audience".into());
            result.push("Target".into());
        }
        "Related" => {
            result.push("Related Artifacts".into());
            result.push("Dependencies".into());
        }
        "Summary" => {
            result.push("Executive Summary".into());
            result.push("Overview".into());
        }
        "Vision" => {
            result.push("Goals".into());
            result.push("Executive Summary".into());
        }
        "Outcomes" => {
            result.push("Success Criteria".into());
            result.push("Goals".into());
        }
        "Children" => {
            result.push("Artifacts".into());
            result.push("PRDs".into());
            result.push("Components".into());
        }
        "Phases" => {
            result.push("Phase".into());
            result.push("Implementation Phases".into());
            result.push("Timeline".into());
        }
        "Progress" => {
            result.push("Status".into());
        }
        "Proposed" | "Direction" | "Architecture" => {
            result.push("Proposed".into());
            result.push("Proposed Direction".into());
            result.push("Architecture".into());
            result.push("Design".into());
        }
        "Motivation" => {
            result.push("Problem".into());
            result.push("Background".into());
            result.push("Why".into());
        }
        "Options" | "Alternatives" => {
            result.push("Options".into());
            result.push("Options Considered".into());
            result.push("Alternatives".into());
        }
        "Implementation" => {
            result.push("Implementation Phases".into());
            result.push("Phases".into());
            result.push("Plan".into());
        }
        _ => {}
    }
    result
}

/// Count words in a section (from heading to next heading of same or higher level).
/// Checks aliases if the primary heading is not found.
pub fn section_word_count(body: &str, heading: &str) -> usize {
    for h in expand_aliases(heading) {
        if let Some(content) = extract_section(body, &h) {
            let count = content.split_whitespace().count();
            if count > 0 {
                return count;
            }
        }
    }
    0
}

/// Count list items (lines starting with - or *) or table rows (lines with |) in a section.
pub fn section_item_count(body: &str, heading: &str) -> usize {
    if let Some(content) = extract_section(body, heading) {
        content
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                trimmed.starts_with("- ")
                    || trimmed.starts_with("* ")
                    || (trimmed.starts_with("| ")
                        && !trimmed.starts_with("|---")
                        && !trimmed.contains("| --- |")
                        && !trimmed
                            .chars()
                            .skip(1)
                            .all(|c| c == '-' || c == '|' || c == ' '))
            })
            .count()
    } else {
        0
    }
}

/// Check for template placeholders like {{...}} or TODO/FIXME markers.
pub fn find_placeholders(body: &str) -> Vec<(usize, String)> {
    static PLACEHOLDER_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\{\{[^}]+\}\}").unwrap());
    static TODO_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bTODO\b|\bFIXME\b|\bXXX\b").unwrap());

    let mut results = Vec::new();
    let mut in_code_fence = false;
    let mut in_comment = false;
    for (i, line) in body.lines().enumerate() {
        let trimmed = line.trim();
        // Track fenced code blocks
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence {
            continue;
        }
        // Track HTML comments
        if trimmed.starts_with("<!--") {
            in_comment = true;
        }
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        for m in PLACEHOLDER_RE.find_iter(line) {
            results.push((i + 1, m.as_str().to_string()));
        }
        // Flag TODO outside of comments
        if !trimmed.starts_with("//") {
            for m in TODO_RE.find_iter(line) {
                results.push((i + 1, m.as_str().to_string()));
            }
        }
    }
    results
}

/// BMAD Step 3: Filler phrases that reduce information density.
/// Each entry: (pattern_to_find, suggested_replacement)
const FILLER_CONVERSATIONAL: &[(&str, &str)] = &[
    ("the system will allow users to", "users can"),
    ("it is important to note that", ""),
    ("in order to", "to"),
    ("for the purpose of", "for"),
    ("with regard to", "regarding"),
    ("at this point in time", "now"),
    ("it should be noted that", ""),
    ("the system shall allow", "users can"),
    ("the application will provide", "provides"),
    ("users will be able to", "users can"),
    ("the platform should support", "supports"),
];

const FILLER_WORDY: &[(&str, &str)] = &[
    ("due to the fact that", "because"),
    ("in the event of", "if"),
    ("in a manner that", "how"),
    ("on a regular basis", "regularly"),
    ("in close proximity to", "near"),
];

const FILLER_REDUNDANT: &[(&str, &str)] = &[
    ("future plans", "plans"),
    ("past history", "history"),
    ("absolutely essential", "essential"),
    ("completely finish", "finish"),
    ("basic fundamentals", "fundamentals"),
    ("end result", "result"),
    ("final outcome", "outcome"),
];

/// Check for filler phrases in body text. Returns vec of (found_phrase, replacement, line_number).
pub fn check_filler_phrases(body: &str) -> Vec<(String, String, usize)> {
    let mut findings = Vec::new();

    for (line_num, line) in body.lines().enumerate() {
        let line_lower = line.to_lowercase();
        for (phrase, replacement) in FILLER_CONVERSATIONAL
            .iter()
            .chain(FILLER_WORDY.iter())
            .chain(FILLER_REDUNDANT.iter())
        {
            if line_lower.contains(phrase) {
                findings.push((phrase.to_string(), replacement.to_string(), line_num + 1));
            }
        }
    }
    findings
}

/// Compute density score: filler_count / total_words.
pub fn density_score(body: &str) -> f64 {
    let total_words = body.split_whitespace().count();
    if total_words == 0 {
        return 0.0;
    }
    let filler_count = check_filler_phrases(body).len();
    filler_count as f64 / total_words as f64
}

/// BMAD Step 7: Implementation technology keywords by category.
/// These should NOT appear in Functional Requirements.
const TECH_KEYWORDS_FRONTEND: &[&str] = &[
    "react",
    "vue",
    "angular",
    "svelte",
    "next.js",
    "nuxt",
    "gatsby",
    "webpack",
    "vite",
    "tailwind",
    "bootstrap",
    "material-ui",
];

const TECH_KEYWORDS_BACKEND: &[&str] = &[
    "express", "django", "rails", "spring", "laravel", "fastapi", "nestjs", "flask", "gin",
    "actix", "axum", "rocket",
];

const TECH_KEYWORDS_DATABASE: &[&str] = &[
    "postgresql",
    "mysql",
    "mongodb",
    "redis",
    "dynamodb",
    "cassandra",
    "sqlite",
    "elasticsearch",
    "neo4j",
    "cockroachdb",
    "lancedb",
];

const TECH_KEYWORDS_CLOUD: &[&str] = &[
    "aws",
    "gcp",
    "azure",
    "cloudflare",
    "vercel",
    "netlify",
    "heroku",
    "digitalocean",
    "fly.io",
];

const TECH_KEYWORDS_INFRA: &[&str] = &[
    "docker",
    "kubernetes",
    "terraform",
    "ansible",
    "helm",
    "nginx",
    "apache",
    "caddy",
    "traefik",
];

const TECH_KEYWORDS_AUTH: &[&str] = &[
    "jwt",
    "oauth",
    "oauth2",
    "saml",
    "ldap",
    "keycloak",
    "auth0",
    "cognito",
    "firebase auth",
];

const TECH_KEYWORDS_PROTOCOL: &[&str] = &[
    "rest",
    "graphql",
    "grpc",
    "websocket",
    "mqtt",
    "amqp",
    "kafka",
    "rabbitmq",
    "nats",
];

/// Collect all tech keywords into a single list for matching.
pub fn all_tech_keywords() -> Vec<&'static str> {
    let mut all = Vec::new();
    all.extend_from_slice(TECH_KEYWORDS_FRONTEND);
    all.extend_from_slice(TECH_KEYWORDS_BACKEND);
    all.extend_from_slice(TECH_KEYWORDS_DATABASE);
    all.extend_from_slice(TECH_KEYWORDS_CLOUD);
    all.extend_from_slice(TECH_KEYWORDS_INFRA);
    all.extend_from_slice(TECH_KEYWORDS_AUTH);
    all.extend_from_slice(TECH_KEYWORDS_PROTOCOL);
    all
}

/// Build compiled regexes for all tech keywords (lazy, one-time cost).
static TECH_KEYWORD_REGEXES: LazyLock<Vec<(String, Regex)>> = LazyLock::new(|| {
    all_tech_keywords()
        .into_iter()
        .filter_map(|kw| {
            let pattern = format!(r"(?i)\b{}\b", regex::escape(kw));
            Regex::new(&pattern).ok().map(|re| (kw.to_string(), re))
        })
        .collect()
});

/// Check for technology names in text (implementation leakage).
/// Returns list of (line_number, tech_name) using case-insensitive word boundary matching.
///
/// PROB-038 closure — pre-fix this function read raw lines including HTML
/// comments (`<!-- ... -->`) и markdown code fences (\`\`\`). Template
/// guidance comments в new PRDs contain phrases like "DON'T leak React,
/// Django, AWS into FR" which legitimately mention tech names — those
/// were false-flagged. Code fences и quoted strings can also legitimately
/// reference tech names в documentation context.
///
/// Now we strip both before scanning:
/// - `<!-- ... -->` HTML comments (single-line OR multi-line)
/// - \`\`\`...\`\`\` fenced code blocks
/// - inline backtick code (e.g. \`PostgreSQL\`)
///
/// Real leakage в FR/NFR text body still triggers — only template
/// guidance и code/quote contexts are immune.
pub fn find_tech_leakage(text: &str) -> Vec<(usize, String)> {
    let stripped = strip_non_prose_for_leakage(text);
    let mut results = Vec::new();
    for (i, line) in stripped.lines().enumerate() {
        for (keyword, re) in TECH_KEYWORD_REGEXES.iter() {
            // Issue #384: the security idiom "encrypted at-rest" / "data-at-rest"
            // must NOT be flagged as the REST protocol. `-` is a word boundary, so
            // `\bREST\b` matches the `rest` inside `at-rest`. Narrowly special-case
            // ONLY the `rest` keyword: walk its match positions and suppress any
            // occurrence that is the "at-rest" idiom, while standalone "REST" /
            // "REST API" still flags. All other keywords keep the cheap is_match path.
            if keyword == "rest" {
                let has_real_rest = re
                    .find_iter(line)
                    .any(|m| !is_at_rest_idiom(line, m.start()));
                if has_real_rest {
                    results.push((i + 1, keyword.clone()));
                }
            } else if re.is_match(line) {
                results.push((i + 1, keyword.clone()));
            }
        }
    }
    results
}

/// Issue #384 helper — decide whether a `rest` match at byte offset `match_start`
/// is part of the "at-rest" security idiom (e.g. "encrypted at-rest",
/// "data-at-rest") rather than the REST protocol.
///
/// True only when the match is immediately preceded by a standalone word `at`
/// plus a single separator (`-` or space): `at-rest` / `at rest`. The leading
/// word boundary guard prevents false suppression of tokens that merely end in
/// `at` (e.g. "format-rest" → preceded by "format-", not the word "at").
fn is_at_rest_idiom(line: &str, match_start: usize) -> bool {
    let before = &line[..match_start];
    // Strip exactly one separator immediately before the match (`at-rest` / `at rest`).
    let Some(stem) = before
        .strip_suffix('-')
        .or_else(|| before.strip_suffix(' '))
    else {
        return false;
    };
    // The remaining text must end with the word `at` (case-insensitive).
    let Some(tail_start) = stem.len().checked_sub(2) else {
        return false;
    };
    if !stem.is_char_boundary(tail_start) || !stem[tail_start..].eq_ignore_ascii_case("at") {
        return false;
    }
    // Guard: the `at` must itself be word-initial — the char before it (if any)
    // must be a non-alphanumeric word boundary. Without this, "format-rest"
    // (stem "format" ends in "at") would be wrongly suppressed.
    match stem[..tail_start].chars().next_back() {
        None => true,
        Some(c) => !c.is_alphanumeric() && c != '_',
    }
}

/// PROB-038 helper — remove HTML comments, fenced code blocks, и inline
/// backtick code от `text` so that downstream checks (tech-name leakage,
/// numeric-target detection, etc.) only scan **prose**.
///
/// Replaces stripped regions с whitespace of equivalent line count so line
/// numbers in the returned diagnostic match the input. Order of operations:
///
/// 1. HTML comments first (multiline `<!-- ... -->`) — they can wrap
///    other markup, including code fences in template files.
/// 2. Fenced code blocks (\`\`\` opening to \`\`\` closing) — wraps inline
///    code samples that might mention tech names в documentation.
/// 3. Inline backtick code — single-line, narrowest scope, applied last.
fn strip_non_prose_for_leakage(text: &str) -> String {
    // Step 1: strip HTML comments. Replace each comment с newlines so line
    // numbers stay aligned (the linter reports "tech in FR section line N",
    // и we don't want N к shift after comment removal).
    let no_html = strip_html_comments(text);
    // Step 2: strip fenced code blocks.
    let no_fenced = strip_fenced_code(&no_html);
    // Step 3: strip inline backtick spans.
    strip_inline_code(&no_fenced)
}

fn strip_html_comments(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 4 <= bytes.len() && &bytes[i..i + 4] == b"<!--" {
            // Find closing `-->`. Preserve newlines в the stripped region
            // so line numbers downstream match the input.
            if let Some(rel_end) = s[i + 4..].find("-->") {
                let comment_end = i + 4 + rel_end + 3;
                let stripped_region = &s[i..comment_end];
                for ch in stripped_region.chars() {
                    if ch == '\n' {
                        out.push('\n');
                    }
                }
                i = comment_end;
                continue;
            } else {
                // Unclosed comment — treat the rest as comment, preserve newlines.
                for ch in s[i..].chars() {
                    if ch == '\n' {
                        out.push('\n');
                    }
                }
                break;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_fenced_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_fence = false;
    for line in s.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn strip_inline_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_code = false;
    for ch in s.chars() {
        if ch == '`' {
            in_code = !in_code;
            // keep the backtick replaced by space so word-boundary regex
            // doesn't merge adjacent tokens
            out.push(' ');
            continue;
        }
        if in_code {
            // preserve newlines but blank out content
            if ch == '\n' {
                out.push('\n');
                in_code = false; // inline code never crosses lines
            } else {
                out.push(' ');
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Check if text contains numeric targets (numbers with units or comparison).
pub fn has_numeric_targets(text: &str) -> bool {
    static NUMERIC_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[<>≤≥=]\s*\d+|(\d+[%ms]|\d+\.\d+)").unwrap());
    NUMERIC_RE.is_match(text)
}

/// Extract section content between a heading and the next heading of same/higher level.
/// Extract section content between a heading and the next heading of same or higher level.
/// Uses string matching (no regex per call). Includes sub-headings in extracted text.
pub fn extract_section(body: &str, heading: &str) -> Option<String> {
    let heading_lower = heading.to_lowercase();
    let mut found_level = 0usize;
    let mut start_line = 0usize;
    let mut found = false;

    let lines: Vec<&str> = body.lines().collect();

    // Find the heading line
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let level = trimmed.chars().take_while(|c| *c == '#').count();
            let text = trimmed.trim_start_matches('#').trim_start();
            if text.to_lowercase().starts_with(&heading_lower) {
                found_level = level;
                start_line = i + 1;
                found = true;
                break;
            }
        }
    }

    if !found {
        return None;
    }

    // Find next heading of SAME or HIGHER level (lower number = higher level)
    let mut end_line = lines.len();
    for (i, line) in lines.iter().enumerate().skip(start_line) {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let level = trimmed.chars().take_while(|c| *c == '#').count();
            if level <= found_level {
                end_line = i;
                break;
            }
            // Sub-headings (level > found_level) are INCLUDED
        }
    }

    let section: String = lines[start_line..end_line].join("\n");
    Some(section)
}

/// Extract the FR/Requirements section text, checking known heading aliases.
pub fn extract_fr_section(body: &str) -> Option<String> {
    for heading in &["Functional Requirements", "Requirements", "FR"] {
        if let Some(content) = extract_section(body, heading) {
            return Some(content);
        }
    }
    // Also try alias expansion for each
    for heading in &["Functional Requirements", "Requirements", "FR"] {
        for alias in expand_aliases(heading) {
            if let Some(content) = extract_section(body, &alias) {
                return Some(content);
            }
        }
    }
    None
}

/// Extract the NFR/Non-Functional Requirements section text.
pub fn extract_nfr_section(body: &str) -> Option<String> {
    for heading in &["Non-Functional Requirements", "NFR", "Quality Attributes"] {
        if let Some(content) = extract_section(body, heading) {
            return Some(content);
        }
    }
    None
}

/// Extract affected_files from body — lines that look like file paths or glob patterns.
pub fn extract_affected_files(body: &str) -> Vec<String> {
    let section = extract_section(body, "Affected Files")
        .or_else(|| extract_section(body, "Affected Scope"))
        .or_else(|| extract_section(body, "affected_files"));

    match section {
        None => vec![],
        Some(text) => text
            .lines()
            .filter_map(extract_path_from_line)
            .filter(|p| looks_like_file_path(p))
            .collect(),
    }
}

/// Extract a path candidate from a single body line.
///
/// Issue #293: prior implementation handled only bullet-list / single-pipe
/// forms and missed markdown-table rows with backtick-quoted paths
/// (`` | `path/to/file.md` | description | ``). That caused
/// `forgeplan_drift` to silently return `changed_files: []` for artifacts
/// whose `## Affected Files` section was a markdown table — a classic
/// false-negative because the path still contained `/` so the legacy
/// length-only filter accepted the garbled string, but `git log` rejected
/// it as a pattern (no such file).
///
/// New logic:
/// 1. Strip leading bullet markers (`- `, `* `, `| `).
/// 2. If line still contains `|` (markdown table row): take the FIRST
///    non-empty pipe-delimited column as the path candidate. Header rows
///    (`| File | Status |`) and separator rows (`|------|`) are filtered
///    out by the downstream `looks_like_file_path` check.
/// 3. Strip surrounding backticks (\` … \`).
/// 4. Strip a trailing parenthetical annotation (` (planned)`, `(done)`,
///    `(in progress)` etc.) — operators frequently use these to mark
///    file status without polluting the path.
/// 5. Trim whitespace.
///
/// Returns `None` if the line, after trimming, is empty or has nothing
/// resembling a path.
fn extract_path_from_line(line: &str) -> Option<String> {
    let mut s = line
        .trim()
        .trim_start_matches("- ")
        .trim_start_matches("* ")
        .trim_start_matches("| ")
        .trim()
        .to_string();

    // Markdown table row — keep only first non-empty column.
    if s.contains('|') {
        s = s
            .split('|')
            .map(str::trim)
            .find(|col| !col.is_empty())
            .unwrap_or("")
            .to_string();
    }

    // Strip surrounding backticks (`path/to/file.md`).
    s = s
        .trim_start_matches('`')
        .trim_end_matches('`')
        .trim()
        .to_string();

    // Strip trailing parenthetical annotation: "path/to/file (planned)".
    if let Some(open) = s.rfind(" (")
        && s.ends_with(')')
    {
        s.truncate(open);
        s = s.trim().to_string();
    }

    // Re-strip backticks in case the annotation was inside them:
    // `` `path` (planned) `` → after annotation strip: `` `path` `` → strip ``.
    s = s
        .trim_start_matches('`')
        .trim_end_matches('`')
        .trim()
        .to_string();

    if s.is_empty() { None } else { Some(s) }
}

/// Heuristic: does this string look like a file path (vs table header,
/// separator, or unrelated body text)?
///
/// Audit-dogfood SEC-3 hardening: also reject control characters / ANSI
/// escape sequences. Without this, a malicious PRD body with table-cell
/// content like `` `legit/file.rs\x1b[31mEVIL` `` would survive parser
/// extraction (still contains `/`, ends with `.rs`) and land in MCP
/// `DriftedFile.path` — terminal renderers display the ANSI overlay and
/// the operator sees fabricated content (log spoofing / agent confusion).
fn looks_like_file_path(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // SEC-3: reject control chars (covers `\n`/`\r`/`\t`/`\x1b` and C1
    // controls) plus Unicode line separators U+0085/2028/2029.
    if s.chars()
        .any(|c| c.is_control() || matches!(c, '\u{0085}' | '\u{2028}' | '\u{2029}'))
    {
        return false;
    }
    // Markdown table separator: `------`, `---|---`, etc.
    if s.chars().all(|c| c == '-' || c == ':' || c == ' ') {
        return false;
    }
    s.contains('/')
        || s.contains('*')
        || s.ends_with(".rs")
        || s.ends_with(".ts")
        || s.ends_with(".md")
}

/// BMAD Step 5: Subjective adjectives that need metrics.
const SUBJECTIVE_ADJECTIVES: &[&str] = &[
    "easy",
    "fast",
    "simple",
    "intuitive",
    "user-friendly",
    "responsive",
    "quick",
    "efficient",
    "robust",
    "scalable",
    "seamless",
    "smooth",
];

/// BMAD Step 5: Vague quantifiers without specifics.
const VAGUE_QUANTIFIERS: &[&str] = &[
    "multiple",
    "several",
    "some",
    "many",
    "few",
    "various",
    "number of",
    "a lot",
    "numerous",
];

/// Subjective adjectives inside the NFR section — issue #449.
///
/// The blacklist this shares with [`check_measurability_adjectives`] reads like
/// a list of non-functional requirements: `scalable`, `robust`, `efficient`,
/// `responsive`, `fast`, `seamless`. It was only ever applied to the FR section.
/// Measured across the 69 PRDs in this repository: 2 hits in FR (checked), 15 in
/// NFR (unchecked).
///
/// Those 15 are the reason this strips non-prose first. Every one of them sits
/// inside the PRD template's own HTML comment demonstrating what NOT to write —
/// `<!-- BAD: "System should be fast and responsive" -->`. A rule that flagged
/// them would be unclosable: the only way to silence it is to delete the
/// template's guidance. [`check_measurability_adjectives`] does not strip, and
/// carries the same latent bug; it has simply never fired because the template's
/// BAD examples happen to live under the NFR heading.
///
/// Returns (word, line number relative to body start).
pub fn check_nfr_measurability(body: &str) -> Vec<(String, usize)> {
    static ADJECTIVE_REGEXES: LazyLock<Vec<(String, Regex)>> = LazyLock::new(|| {
        SUBJECTIVE_ADJECTIVES
            .iter()
            .filter_map(|word| {
                let pattern = format!(r"(?i)\b{}\b", regex::escape(word));
                Regex::new(&pattern).ok().map(|re| (word.to_string(), re))
            })
            .collect()
    });

    let nfr_section = match extract_nfr_section(body) {
        Some(s) => s,
        None => return Vec::new(),
    };
    // Line numbers survive the strip — comments are replaced with newlines.
    let prose = strip_non_prose_for_leakage(&nfr_section);

    let nfr_start_offset = body.find(&nfr_section).unwrap_or(0);
    let line_offset = body[..nfr_start_offset].lines().count();

    let mut results = Vec::new();
    for (i, line) in prose.lines().enumerate() {
        for (word, re) in ADJECTIVE_REGEXES.iter() {
            if re.is_match(line) {
                results.push((word.clone(), line_offset + i + 1));
            }
        }
    }
    results
}

/// Check for subjective adjectives in FR/requirements sections.
/// Returns vec of (found_word, line_number) — line numbers are relative to body start.
pub fn check_measurability_adjectives(body: &str) -> Vec<(String, usize)> {
    static ADJECTIVE_REGEXES: LazyLock<Vec<(String, Regex)>> = LazyLock::new(|| {
        SUBJECTIVE_ADJECTIVES
            .iter()
            .filter_map(|word| {
                let pattern = format!(r"(?i)\b{}\b", regex::escape(word));
                Regex::new(&pattern).ok().map(|re| (word.to_string(), re))
            })
            .collect()
    });

    let spans = crate::artifact::sections::list_section_spans(body);
    let headings = ["Functional Requirements", "Requirements", "FR"];
    let mut fr_index = None;
    for heading in headings {
        let heading = heading.to_lowercase();
        if let Some((index, _)) = spans
            .iter()
            .enumerate()
            .find(|(_, span)| span.heading.to_lowercase().starts_with(&heading))
        {
            fr_index = Some(index);
            break;
        }
    }
    let Some(fr_index) = fr_index else {
        return Vec::new();
    };

    let fr_span = &spans[fr_index];
    let section_end = spans
        .iter()
        .skip(fr_index + 1)
        .find(|span| span.level <= fr_span.level)
        .map_or(body.len(), |span| span.raw_range.start);
    let heading_end = body[fr_span.raw_range.clone()]
        .find('\n')
        .map_or(fr_span.raw_range.end, |offset| {
            fr_span.raw_range.start + offset + 1
        });
    let section = &body[heading_end..section_end];

    let prose = mask_fr_non_prose(section);
    let line_offset = body[..heading_end]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();

    let mut results = Vec::new();
    for (i, line) in prose.lines().enumerate() {
        for (word, re) in ADJECTIVE_REGEXES.iter() {
            if re.is_match(line) {
                results.push((word.clone(), line_offset + i + 1));
            }
        }
    }
    results
}

fn mask_fr_non_prose(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

    let mut ranges = Vec::new();
    let mut code_block_start = None;
    for (event, range) in Parser::new_ext(text, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code_block_start = Some(range.start),
            Event::End(TagEnd::CodeBlock) => {
                if let Some(start) = code_block_start.take() {
                    ranges.push(start..range.end);
                }
            }
            Event::Code(_) | Event::Html(_) | Event::InlineHtml(_) => ranges.push(range),
            _ => {}
        }
    }

    if ranges.is_empty() {
        return text.to_owned();
    }

    let mut masked = String::with_capacity(text.len());
    let mut range_index = 0;
    let mut byte_offset = 0;
    for ch in text.chars() {
        let char_end = byte_offset + ch.len_utf8();
        while range_index < ranges.len() && ranges[range_index].end <= byte_offset {
            range_index += 1;
        }
        let hidden = ranges
            .get(range_index)
            .is_some_and(|range| range.start < char_end && range.end > byte_offset);
        if hidden && ch != '\n' && ch != '\r' {
            masked.push(' ');
        } else {
            masked.push(ch);
        }
        byte_offset = char_end;
    }
    masked
}

/// Check for vague quantifiers in FR/requirements sections.
/// Returns vec of (found_word, line_number) — line numbers are relative to body start.
pub fn check_vague_quantifiers(body: &str) -> Vec<(String, usize)> {
    static QUANTIFIER_REGEXES: LazyLock<Vec<(String, Regex)>> = LazyLock::new(|| {
        VAGUE_QUANTIFIERS
            .iter()
            .filter_map(|word| {
                let pattern = format!(r"(?i)\b{}\b", regex::escape(word));
                Regex::new(&pattern).ok().map(|re| (word.to_string(), re))
            })
            .collect()
    });

    let fr_section = match extract_fr_section(body) {
        Some(s) => s,
        None => return Vec::new(),
    };

    let fr_start_offset = body.find(&fr_section).unwrap_or(0);
    let line_offset = body[..fr_start_offset].lines().count();

    let mut results = Vec::new();
    for (i, line) in fr_section.lines().enumerate() {
        for (word, re) in QUANTIFIER_REGEXES.iter() {
            if re.is_match(line) {
                results.push((word.clone(), line_offset + i + 1));
            }
        }
    }
    results
}

/// Check that FR items follow "[Actor] can [capability]" format.
/// Looks for lines starting with "- [ ]" or "- [x]" with FR-NNN prefix in FR section.
/// Returns vec of (problematic_line_text, line_number).
pub fn check_fr_format(body: &str) -> Vec<(String, usize)> {
    static FR_LINE_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^-\s+\[[ xX]\]\s+FR-\d+:\s*(.*)").unwrap());
    static ACTOR_CAN_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b\w+\b\s+can\s+").unwrap());

    let fr_section = match extract_fr_section(body) {
        Some(s) => s,
        None => return Vec::new(),
    };

    let fr_start_offset = body.find(&fr_section).unwrap_or(0);
    let line_offset = body[..fr_start_offset].lines().count();

    let mut results = Vec::new();
    for (i, line) in fr_section.lines().enumerate() {
        let trimmed = line.trim();
        if let Some(caps) = FR_LINE_RE.captures(trimmed) {
            let after_colon = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if !ACTOR_CAN_RE.is_match(after_colon) {
                results.push((trimmed.to_string(), line_offset + i + 1));
            }
        }
    }
    results
}

// ─── FR-002: Traceability Validation (BMAD Step 6) ─────────────────────────

/// Extract FR identifiers (e.g., "FR-001", "FR-002") from the FR section.
pub fn extract_fr_ids(body: &str) -> Vec<String> {
    static FR_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"FR-\d+").unwrap());

    let fr_section = match extract_fr_section(body) {
        Some(s) => s,
        None => return Vec::new(),
    };

    let mut ids: Vec<String> = FR_ID_RE
        .find_iter(&fr_section)
        .map(|m| m.as_str().to_string())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// Find orphan FRs — FR identifiers not mentioned outside the FR section itself.
/// Checks User Journey, User Stories, and general body text.
pub fn find_orphan_frs(body: &str) -> Vec<String> {
    let fr_ids = extract_fr_ids(body);
    if fr_ids.is_empty() {
        return Vec::new();
    }

    // Get body text excluding the FR section for tracing
    let body_without_fr = match extract_fr_section(body) {
        Some(fr_text) => body.replace(&fr_text, ""),
        None => return Vec::new(),
    };

    fr_ids
        .into_iter()
        .filter(|id| !body_without_fr.contains(id.as_str()))
        .collect()
}

/// Find orphan Goals — goals in the Goals section not supported by any FR.
/// Returns goal lines that don't reference or aren't referenced by any FR.
pub fn find_orphan_goals(body: &str) -> Vec<String> {
    let fr_section = match extract_fr_section(body) {
        Some(s) => s,
        None => return Vec::new(),
    };

    let goals_section = match extract_section(body, "Goals") {
        Some(s) => s,
        None => return Vec::new(),
    };

    // Extract goal items (bullet points)
    let goal_lines: Vec<&str> = goals_section
        .lines()
        .filter(|l| {
            let t = l.trim();
            t.starts_with("- ") || t.starts_with("* ") || t.starts_with("1.")
        })
        .collect();

    if goal_lines.is_empty() {
        return Vec::new();
    }

    // For each goal, check if any significant words appear in FR section
    let fr_lower = fr_section.to_lowercase();
    goal_lines
        .into_iter()
        .filter(|goal| {
            let goal_words: Vec<&str> = goal
                .trim_start_matches(|c: char| {
                    c == '-' || c == '*' || c.is_ascii_digit() || c == '.' || c == ' '
                })
                .split_whitespace()
                .filter(|w| w.len() > 3) // Skip short words
                .collect();
            // Goal is orphan if none of its significant words appear in FR
            !goal_words
                .iter()
                .any(|w| fr_lower.contains(&w.to_lowercase()))
        })
        .map(|l| l.trim().to_string())
        .collect()
}

// ─── FR-004: Domain Classification (BMAD Step 8) ───────────────────────────

/// Required sections by domain.
pub fn domain_required_sections(domain: &str) -> Vec<(&'static str, &'static str)> {
    match domain.to_lowercase().as_str() {
        "healthcare" | "health" => vec![
            ("Compliance", "HIPAA/regulatory compliance section"),
            ("Privacy", "Data privacy and patient data handling"),
            ("Audit", "Audit trail requirements"),
        ],
        "fintech" | "finance" => vec![
            ("Compliance", "Financial regulatory compliance"),
            ("Security", "Security requirements for financial data"),
            ("Audit", "Audit trail requirements"),
        ],
        "govtech" | "government" => vec![
            ("Compliance", "Government regulatory compliance"),
            (
                "Accessibility",
                "Accessibility requirements (WCAG/Section 508)",
            ),
            ("Security", "Security clearance/classification"),
        ],
        "edtech" | "education" => vec![
            ("Accessibility", "Accessibility requirements"),
            ("Privacy", "Student data privacy (FERPA/COPPA)"),
        ],
        "saas" | "b2b-saas" => vec![
            ("Multi-tenancy", "Multi-tenant architecture considerations"),
            ("SLA", "Service level agreements"),
            ("Security", "Security and data isolation"),
        ],
        _ => Vec::new(), // cli, library, etc. — no domain-specific requirements
    }
}

// ─── FR-005: Project-Type Classification (BMAD Step 9) ─────────────────────

/// Recommended sections by project type.
pub fn project_type_recommended_sections(project_type: &str) -> Vec<(&'static str, &'static str)> {
    match project_type.to_lowercase().as_str() {
        "api-backend" | "api" | "backend" => vec![
            ("API", "API contracts/endpoints"),
            ("Authentication", "Authentication/authorization approach"),
            (
                "Performance",
                "Performance requirements (latency, throughput)",
            ),
        ],
        "mobile-app" | "mobile" => vec![
            ("Platforms", "Supported platforms (iOS, Android)"),
            ("Offline", "Offline/connectivity handling"),
            ("Performance", "Performance requirements"),
        ],
        "saas-b2b" | "saas-b2c" | "web-app" => vec![
            ("Authentication", "Authentication/authorization"),
            ("Performance", "Performance requirements"),
            ("Accessibility", "Accessibility requirements"),
        ],
        "cli-tool" | "cli" => vec![
            ("Interface", "CLI interface/commands"),
            ("Error Handling", "Error messages and exit codes"),
        ],
        "library" | "sdk" | "framework" => vec![
            ("API", "Public API surface"),
            ("Compatibility", "Version compatibility/breaking changes"),
        ],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_section_exists() {
        let body = "## Goals\n\nSome goals here\n\n## Non-Goals\n\nNope";
        assert!(section_exists(body, "Goals"));
        assert!(section_exists(body, "Non-Goals"));
        assert!(!section_exists(body, "Missing"));
    }

    #[test]
    fn test_section_word_count() {
        let body =
            "## Problem\n\nThis is a problem with five words here and more.\n\n## Goals\n\nGoal 1";
        assert!(section_word_count(body, "Problem") >= 5);
    }

    #[test]
    fn test_find_placeholders() {
        let body = "Title: {{project_name}}\nDescription here\nTODO: fill this";
        let results = find_placeholders(body);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_has_numeric_targets() {
        assert!(has_numeric_targets("< 100ms"));
        assert!(has_numeric_targets("> 80%"));
        assert!(has_numeric_targets("achieve 99.9% uptime"));
        assert!(!has_numeric_targets("improve performance"));
    }

    #[test]
    fn test_find_tech_leakage() {
        let text = "User can login via React component";
        let leaks = find_tech_leakage(text);
        assert_eq!(leaks.len(), 1);
        assert_eq!(leaks[0].1, "react");
    }

    // PROB-038 — non-prose context exclusions

    /// PROB-038 — HTML comments containing tech names (template guidance)
    /// MUST NOT trigger leakage warning. Pre-PROB-038 the validator scanned
    /// raw text including `<!-- -->` blocks, false-flagging template hints
    /// like "DON'T leak React/Django/AWS into FR".
    #[test]
    fn find_tech_leakage_skips_html_comments() {
        let text = "<!-- Don't leak React, Django, AWS into FR -->\nUser can login";
        let leaks = find_tech_leakage(text);
        assert!(
            leaks.is_empty(),
            "tech names в HTML comments must not trigger; got: {leaks:?}"
        );
    }

    /// PROB-038 — multi-line HTML comments (typical в template files)
    /// also must be stripped.
    #[test]
    fn find_tech_leakage_skips_multiline_html_comments() {
        let text = "<!--\n  Avoid:\n  - React в FR\n  - PostgreSQL\n  - Redis\n-->\nFR-001: User can login";
        let leaks = find_tech_leakage(text);
        assert!(
            leaks.is_empty(),
            "multi-line HTML comments must not trigger; got: {leaks:?}"
        );
    }

    /// PROB-038 — fenced code blocks (\`\`\`) are documentation contexts;
    /// MUST NOT trigger leakage warning.
    #[test]
    fn find_tech_leakage_skips_fenced_code_blocks() {
        let text = "Description\n\n```\nReact component example\nDjango view\n```\n\nFR-001: User can login";
        let leaks = find_tech_leakage(text);
        assert!(
            leaks.is_empty(),
            "fenced code must not trigger; got: {leaks:?}"
        );
    }

    /// PROB-038 — inline backtick code (e.g. `\`PostgreSQL\``) MUST NOT
    /// trigger. Real prose still does.
    #[test]
    fn find_tech_leakage_skips_inline_backtick_code() {
        let text =
            "FR-001: User can use `Redis` if available — but the actual implementation is OAuth2";
        let leaks = find_tech_leakage(text);
        // Redis в backticks → skipped. OAuth2 в prose → flagged.
        assert!(
            !leaks.iter().any(|(_, name)| name == "redis"),
            "inline-backtick `Redis` must be skipped; got: {leaks:?}"
        );
        assert!(
            leaks.iter().any(|(_, name)| name == "oauth2"),
            "OAuth2 в prose must be flagged; got: {leaks:?}"
        );
    }

    /// PROB-038 — REGRESSION GUARD: real tech leakage в prose still triggers.
    /// Don't make the strip too aggressive.
    #[test]
    fn find_tech_leakage_still_catches_real_prose_leakage() {
        let text = "FR-001: User authenticates via React component with PostgreSQL backend";
        let leaks = find_tech_leakage(text);
        let names: Vec<&str> = leaks.iter().map(|(_, n)| n.as_str()).collect();
        assert!(names.contains(&"react"), "react в prose: {names:?}");
        assert!(
            names.contains(&"postgresql"),
            "postgresql в prose: {names:?}"
        );
    }

    // Issue #384 — the "encrypted at-rest" security idiom must NOT be flagged as
    // the REST protocol, while standalone "REST" / "REST API" still flags.

    /// Issue #384 — "encrypted at-rest" must NOT flag `rest`. `-` is a word
    /// boundary so `\bREST\b` used to match the `rest` inside `at-rest`.
    #[test]
    fn find_tech_leakage_skips_at_rest_idiom() {
        let text = "NFR-001: All secrets are encrypted at-rest and in transit";
        let leaks = find_tech_leakage(text);
        assert!(
            !leaks.iter().any(|(_, name)| name == "rest"),
            "`at-rest` idiom must not flag REST; got: {leaks:?}"
        );
    }

    /// Issue #384 — REGRESSION GUARD: a real REST protocol mention still flags.
    /// The narrow at-rest suppression must not blind the matcher to "REST API".
    #[test]
    fn find_tech_leakage_still_flags_rest_protocol() {
        let text = "FR-002: The service must expose a REST API for clients";
        let leaks = find_tech_leakage(text);
        assert!(
            leaks.iter().any(|(_, name)| name == "rest"),
            "standalone `REST API` must still flag REST; got: {leaks:?}"
        );
    }

    /// Issue #384 — variants of the idiom: "data-at-rest" (dash before `at`) and
    /// "at rest" (space separator) are both suppressed.
    #[test]
    fn find_tech_leakage_skips_at_rest_variants() {
        for text in ["Encrypt data-at-rest", "Stored at rest in the vault"] {
            let leaks = find_tech_leakage(text);
            assert!(
                !leaks.iter().any(|(_, name)| name == "rest"),
                "`{text}` must not flag REST; got: {leaks:?}"
            );
        }
    }

    /// Issue #384 — the word-boundary guard: a token that merely ENDS in `at`
    /// before `-rest` (e.g. "format-rest") is NOT the idiom and still flags REST.
    #[test]
    fn find_tech_leakage_at_rest_guard_does_not_overmatch() {
        let text = "FR-003: convert the payload to format-rest before sending";
        let leaks = find_tech_leakage(text);
        assert!(
            leaks.iter().any(|(_, name)| name == "rest"),
            "`format-rest` is not the at-rest idiom and must still flag; got: {leaks:?}"
        );
    }

    /// Issue #384 — suppression is case-insensitive on the idiom ("At-Rest").
    #[test]
    fn find_tech_leakage_skips_at_rest_mixed_case() {
        let text = "Data is encrypted At-Rest per policy";
        let leaks = find_tech_leakage(text);
        assert!(
            !leaks.iter().any(|(_, name)| name == "rest"),
            "`At-Rest` (mixed case) must not flag REST; got: {leaks:?}"
        );
    }

    // PROB-059 — Related Artifacts table extraction tests

    /// Happy path — table rows with IDs are extracted.
    #[test]
    fn extract_related_artifacts_table_ids_finds_table_rows() {
        let body = "
# PRD-007: Title

## Related Artifacts

| Artifact | Relation |
|---|---|
| PRD-001 | refines |
| EVID-042 | informs |
| RFC-003 | based_on |
";
        let ids = extract_related_artifacts_table_ids(body);
        assert_eq!(ids, vec!["EVID-042", "PRD-001", "RFC-003"]);
    }

    // ── issue #449 / #450: NFR measurability and Requirement/Scenario ──────

    /// #449. The 15 "hits" that made this rule look valuable in the corpus were
    /// all inside the template's own `<!-- BAD: ... -->` guidance. Flagging them
    /// would be unclosable — the only fix is deleting the instructions.
    #[test]
    fn nfr_adjectives_inside_html_comments_are_not_flagged() {
        let body = "\
## Non-Functional Requirements

<!-- BAD:  \"System should be fast and responsive\" -->
<!-- GOOD: \"p95 latency < 200ms at 50 rps\"        -->

- NFR-001: p95 latency < 200ms at 50 rps.
";
        assert!(
            check_nfr_measurability(body).is_empty(),
            "the template's own bad-example comment must not become a finding"
        );
    }

    /// The other half: a genuinely vague NFR outside comments still fires,
    /// otherwise the strip would have turned the rule into decoration.
    #[test]
    fn vague_nfr_prose_is_flagged() {
        let body = "\
## Non-Functional Requirements

- NFR-001: The export is fast and the service is robust.
";
        let found: Vec<String> = check_nfr_measurability(body)
            .into_iter()
            .map(|(w, _)| w)
            .collect();
        assert!(found.contains(&"fast".to_string()), "got {found:?}");
        assert!(found.contains(&"robust".to_string()), "got {found:?}");
    }

    #[test]
    fn fr_adjectives_ignore_non_prose_but_check_table_requirements() {
        let body = "\
## Summary

System should be fast before FR.

## Functional Requirements

<!-- BAD: \"System should be fast and responsive\" -->

```markdown
## Not a real heading
System should be robust.
```

The `responsive` code sample is not prose.

| Requirement | Description |
|---|---|
| FR-001 | System should be fast and robust. |

### Detail

The system should be responsive.
";

        assert_eq!(
            check_measurability_adjectives(body),
            vec![
                ("fast".to_string(), 18),
                ("robust".to_string(), 18),
                ("responsive".to_string(), 22),
            ],
            "table requirements and FR prose should report their original body lines"
        );
    }

    #[test]
    fn fr_adjective_line_numbers_handle_crlf_repeated_text_and_pipe_prose() {
        let body = "## Summary\r\n\r\nThe system is fast.\r\n\r\n## FR\r\n\r\nThe system is fast.\r\nThe service is robust | for all users.\r\n";
        assert_eq!(
            check_measurability_adjectives(body),
            vec![("fast".to_string(), 7), ("robust".to_string(), 8)]
        );
    }

    #[test]
    fn fr_filter_uses_markdown_code_events_for_all_fence_and_tick_lengths() {
        let body = "\
## Functional Requirements

~~~
System should fast and robust.
~~~

````markdown
System should fast and responsive.
```
System should efficient.
````

The ``responsive `code` sample`` is not prose.
The system is robust.
";
        assert_eq!(
            check_measurability_adjectives(body),
            vec![("robust".to_string(), 14)],
        );
    }

    #[test]
    fn fr_filter_does_not_let_unclosed_comment_in_code_hide_prose() {
        let body = "\
## Functional Requirements

```html
<!-- this comment is never closed in the code sample
```

The system is responsive.
";
        assert_eq!(
            check_measurability_adjectives(body),
            vec![("responsive".to_string(), 7)],
        );
    }

    #[test]
    fn fr_adjective_filter_ignores_template_bad_example() {
        let body = "\
## Functional Requirements

<!-- BAD: \"System should be fast and responsive\" -->

- FR-001: The system can export a report.
";
        assert!(check_measurability_adjectives(body).is_empty());
    }

    /// The section is optional; absence is `prd-nfr-exist`'s business, not this
    /// rule's. Returning findings here would double-report.
    #[test]
    fn no_nfr_section_yields_no_measurability_findings() {
        assert!(
            check_nfr_measurability("## Functional Requirements\n\n- FR-001: fast.\n").is_empty()
        );
    }

    /// #450. The blanket rule the issue asked for would fire on all six SPECs in
    /// this repository, none of which is defective — they are API-contract
    /// shaped. Silence on a spec that never opens a Requirement is the point.
    #[test]
    fn a_spec_without_requirement_headings_is_silent() {
        let body = "\
## Summary

A contract.

## API Contracts

### Endpoint: `GET /v1/things`

Returns things.
";
        assert!(requirements_without_scenarios(body).is_empty());
    }

    /// A requirement that opened and never delivered a scenario is the real
    /// defect: a promise with no oracle.
    #[test]
    fn a_requirement_without_a_scenario_is_reported() {
        let body = "\
## Requirements

### Requirement: Failing step halts the run

The runner MUST stop.

### Requirement: Report names the step

#### Scenario: step two fails

GIVEN three steps WHEN step two exits 1 THEN the report names step two
";
        let missing = requirements_without_scenarios(body);
        assert_eq!(missing.len(), 1, "got {missing:?}");
        assert!(missing[0].contains("Failing step halts"), "got {missing:?}");
    }

    /// A `##` heading closes the requirement above it — a scenario appearing
    /// later under a different section does not retroactively satisfy it.
    #[test]
    fn a_scenario_in_a_later_section_does_not_count() {
        let body = "\
## Requirements

### Requirement: Unsatisfied

## Appendix

#### Scenario: unrelated

GIVEN something
";
        assert_eq!(requirements_without_scenarios(body).len(), 1);
    }

    /// Requirement blocks inside fenced examples are documentation, not
    /// requirements — the same strip that saves the NFR rule saves this one.
    #[test]
    fn requirement_headings_inside_code_fences_are_ignored() {
        let body = "\
## Summary

Write requirements like this:

```markdown
### Requirement: Example with no scenario
```
";
        assert!(requirements_without_scenarios(body).is_empty());
    }

    /// #446 — tokens shaped like an id but whose prefix is not an artifact
    /// kind are not link candidates. `FR-1` is a requirement number and `I-3`
    /// an invariant number; neither can ever be a link target, so naming them
    /// produced a warning that could not be resolved by linking anything.
    #[test]
    fn extract_related_artifacts_table_ids_skips_non_artifact_tokens() {
        let body = "
# SPEC-003: Title

## Related Artifacts

| Artifact | Type | Relation |
|---|---|---|
| PRD-065 | PRD | refines (contract for FR-1, FR-2, FR-3, FR-5) |
| ADR-009 | ADR | based_on (invariants I-1, I-3) |
";
        let ids = extract_related_artifacts_table_ids(body);
        assert_eq!(
            ids,
            vec!["ADR-009", "PRD-065"],
            "only real artifact kinds survive; FR-* and I-* are not link targets"
        );
    }

    /// #446 guard — the filter must not become an allow-list that quietly
    /// drops real kinds. Every kind prefix the slug parser accepts has to
    /// survive extraction, otherwise the drift rule goes blind to that kind.
    #[test]
    fn extract_related_artifacts_table_ids_keeps_every_real_kind() {
        let body = "
## Related Artifacts

| Artifact | Relation |
|---|---|
| PRD-001 | refines |
| RFC-002 | informs |
| ADR-003 | based_on |
| EPIC-004 | belongs_to |
| SPEC-005 | refines |
| PROB-006 | informs |
| SOL-007 | informs |
| EVID-008 | informs |
| NOTE-009 | informs |
| REF-010 | informs |
| MEM-011 | informs |
";
        let ids = extract_related_artifacts_table_ids(body);
        assert_eq!(
            ids.len(),
            11,
            "all real kinds must survive the #446 prefix filter, got {ids:?}"
        );
    }

    /// Free-text mention OUTSIDE the Related Artifacts section is NOT
    /// collected — strict parser by design (no false-flag on "see also").
    #[test]
    fn extract_related_artifacts_table_ids_ignores_freetext_mentions() {
        let body = "
# PRD-007

## Problem

This builds on PRD-001 and refines RFC-003.

## Related Artifacts

| Artifact | Relation |
|---|---|
| EVID-042 | informs |
";
        let ids = extract_related_artifacts_table_ids(body);
        assert_eq!(ids, vec!["EVID-042"]);
    }

    /// HTML comments in the Related Artifacts section are stripped first.
    #[test]
    fn extract_related_artifacts_table_ids_skips_html_comments() {
        let body = "
## Related Artifacts

<!-- Example template:
| Artifact | Relation |
| FAKE-999 | bogus |
-->

| Artifact | Relation |
|---|---|
| PRD-001 | refines |
";
        let ids = extract_related_artifacts_table_ids(body);
        assert_eq!(ids, vec!["PRD-001"]);
    }

    /// No section → empty result, no panic.
    #[test]
    fn extract_related_artifacts_table_ids_returns_empty_when_no_section() {
        let body = "# PRD-007: Title\n\n## Problem\n\nText.";
        let ids = extract_related_artifacts_table_ids(body);
        assert!(ids.is_empty());
    }

    /// Frontmatter link target extraction.
    #[test]
    fn extract_frontmatter_link_targets_basic() {
        let yaml = r#"
id: PRD-007
links:
  - target: PRD-001
    relation: refines
  - target: EVID-042
    relation: informs
"#;
        let fm: Frontmatter = serde_yaml::from_str(yaml).unwrap();
        let targets = extract_frontmatter_link_targets(&fm);
        assert_eq!(targets, vec!["PRD-001", "EVID-042"]);
    }

    /// Empty links: → empty result.
    #[test]
    fn extract_frontmatter_link_targets_empty_when_no_links() {
        let yaml = "id: PRD-007\nstatus: draft";
        let fm: Frontmatter = serde_yaml::from_str(yaml).unwrap();
        let targets = extract_frontmatter_link_targets(&fm);
        assert!(targets.is_empty());
    }

    // ─── Issue #293: extract_affected_files — markdown-table support ──────

    /// Bullet-list form (legacy — must still work).
    #[test]
    fn extract_affected_files_bullet_list() {
        let body = "\
## Affected Files

- src/main.rs
- src/lib.rs
- docs/README.md
";
        let files = extract_affected_files(body);
        assert_eq!(
            files,
            vec![
                "src/main.rs".to_string(),
                "src/lib.rs".to_string(),
                "docs/README.md".to_string(),
            ]
        );
    }

    /// Issue #293 reproduction — markdown-table with backtick-quoted paths
    /// and `(planned)` annotations. Previously returned malformed entries
    /// (backticks plus annotations plus trailing pipe content),
    /// causing `forgeplan_drift` to silently miss changes.
    #[test]
    fn extract_affected_files_markdown_table_with_backticks_and_annotations() {
        let body = "\
## Affected Files

| File | Status |
|------|--------|
| `plugins/fpl-skills/skills/autorun/SKILL.md` | (planned) |
| `plugins/fpl-skills/.claude-plugin/plugin.json` | (planned) |
| `.claude-plugin/marketplace.json` | (planned) |
";
        let files = extract_affected_files(body);
        assert_eq!(
            files,
            vec![
                "plugins/fpl-skills/skills/autorun/SKILL.md".to_string(),
                "plugins/fpl-skills/.claude-plugin/plugin.json".to_string(),
                ".claude-plugin/marketplace.json".to_string(),
            ],
            "issue #293: backticks stripped + trailing pipe column stripped"
        );
    }

    /// Table separator rows MUST NOT be returned as paths.
    #[test]
    fn extract_affected_files_skips_table_separator_rows() {
        let body = "\
## Affected Files

| File | Status |
|------|--------|
| `src/main.rs` | done |
| -------- | -------- |
";
        let files = extract_affected_files(body);
        assert_eq!(
            files,
            vec!["src/main.rs".to_string()],
            "separator rows (`------`) must be filtered out"
        );
    }

    /// Mixed format — bullet list AND table row in same section.
    #[test]
    fn extract_affected_files_mixed_bullet_and_table() {
        let body = "\
## Affected Files

- src/legacy.rs
| `src/new.rs` | (planned) |
";
        let files = extract_affected_files(body);
        assert_eq!(
            files,
            vec!["src/legacy.rs".to_string(), "src/new.rs".to_string()]
        );
    }

    /// Path WITHOUT backticks in a table row still parses correctly.
    #[test]
    fn extract_affected_files_table_without_backticks() {
        let body = "\
## Affected Files

| File | Status |
|------|--------|
| src/raw.rs | done |
";
        let files = extract_affected_files(body);
        assert_eq!(files, vec!["src/raw.rs".to_string()]);
    }

    /// Empty section returns empty vec.
    #[test]
    fn extract_affected_files_empty_section() {
        let body = "## Affected Files\n\n";
        let files = extract_affected_files(body);
        assert!(files.is_empty());
    }

    /// Missing section returns empty vec.
    #[test]
    fn extract_affected_files_no_section() {
        let body = "## Other Section\n\n- foo.rs\n";
        let files = extract_affected_files(body);
        assert!(files.is_empty());
    }

    /// Trailing `(done)` / `(deprecated)` / multi-word annotations.
    #[test]
    fn extract_affected_files_strips_various_annotations() {
        let body = "\
## Affected Files

- src/a.rs (done)
- src/b.rs (in progress)
- src/c.rs (deprecated as of v2)
";
        let files = extract_affected_files(body);
        assert_eq!(
            files,
            vec![
                "src/a.rs".to_string(),
                "src/b.rs".to_string(),
                "src/c.rs".to_string(),
            ]
        );
    }
}
