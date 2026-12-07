use anyhow::Result;
use console::style;

use forgeplan_core::hints::{self, Hint};

use crate::commands::common;

pub async fn run(
    query: Option<&str>,
    category: Option<&str>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let (_workspace, source, _read_guard) = common::open_read_source(&[]).await?;

    let common::ReadSource::Captured(read) = &source;
    let mut records: Vec<_> = read
        .records()
        .iter()
        .filter(|record| record.kind == "memory")
        .collect();

    // Filter by query (case-insensitive substring in title or body)
    if let Some(q) = query {
        let q_lower = q.to_lowercase();
        records.retain(|r| {
            r.title.to_lowercase().contains(&q_lower) || r.body.to_lowercase().contains(&q_lower)
        });
    }

    // Filter by category (from frontmatter in body)
    if let Some(cat) = category {
        let cat_lower = cat.to_lowercase();
        records.retain(|r| {
            read.captured_frontmatter(&r.canonical_key)
                .and_then(|fm| fm.get("category"))
                .and_then(|value| value.as_str())
                .map(|c| c.to_lowercase() == cat_lower)
                .unwrap_or(false)
        });
    }

    // Sort by created_at descending (newest first). Captured records retain
    // an empty timestamp when it is absent from the source; never substitute
    // the capture time for an unknown legacy-index creation time.
    records.sort_by(|a, b| b.created_at.cmp(&a.created_at));

    // Limit
    records.truncate(limit);

    let mut hints_vec: Vec<Hint> = Vec::new();

    if records.is_empty() {
        // PRD-071 contract: when no memories matched, suggest capturing one.
        hints_vec.push(
            Hint::suggestion("Capture a memory with `memory_retain`")
                .with_action("forgeplan recall --limit 5".to_string()),
        );
        if json {
            let payload = serde_json::json!({
                "memories": [],
                "_next_action": hints::primary_action(&hints_vec),
            });
            crate::json_envelope::emit_result(&payload)?;
        } else {
            println!("  No memories found.");
            print!("{}", hints::render_next_action_line(&hints_vec));
        }
        return Ok(());
    }

    // PRD-071 contract: pick first memory id and suggest promotion. Default
    // kind=note (cheapest, always-available); user picks a real kind.
    let first_id = records[0].id.clone();
    hints_vec.push(
        Hint::suggestion(format!("Promote {} to a real artifact", first_id))
            .with_action(format!("forgeplan promote {} --kind note", first_id)),
    );

    if json {
        let json_data: Vec<_> = records
            .iter()
            .map(|r| {
                let category = read
                    .captured_frontmatter(&r.canonical_key)
                    .and_then(|fm| fm.get("category"))
                    .and_then(|value| value.as_str())
                    .unwrap_or("fact");
                let plain = common::extract_plain_text(&r.body);
                serde_json::json!({
                    "id": r.id,
                    "category": category,
                    // Issue #411: agents consume this payload and had NO way
                    // to see provenance. Emitted UNSHORTENED — JSON has no
                    // width budget, and truncating a machine-readable field
                    // is data loss. `null` when unresolvable.
                    "author": common::resolve_display_author(r.author.as_deref(), &r.body),
                    "created_at": r.created_at,
                    "text": plain,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "memories": json_data,
            "_next_action": hints::primary_action(&hints_vec),
        });
        crate::json_envelope::emit_result(&payload)?;
        return Ok(());
    }

    for r in &records {
        let category = read
            .captured_frontmatter(&r.canonical_key)
            .and_then(|fm| fm.get("category"))
            .and_then(|value| value.as_str())
            .unwrap_or("fact");
        let date: String = r.created_at.chars().take(10).collect();
        let plain = common::extract_plain_text(&r.body);
        let truncated: String = plain.chars().take(80).collect();

        // Issue #411: recall already showed the "when" and not the "who",
        // which is arbitrary — provenance IS the trust signal that decides
        // whether a reader acts on a remembered fact. Rendered as a dim
        // inline token rather than a column: recall rows are free-flow (no
        // fixed widths), so this needs no alignment work — only the same
        // shortening policy the list table uses.
        let author = common::resolve_display_author(r.author.as_deref(), &r.body)
            .map(|a| common::shorten_author(&a, common::AUTHOR_COL_MAX))
            .unwrap_or_else(|| common::AUTHOR_MISSING.to_string());
        // The row names the memory by the id a reader knows AND by the key
        // that names it exactly — two memories never share a key.
        let key = &r.canonical_key;
        println!(
            "{}  {}  {}  {}  {}  {}",
            style(&r.id).bold(),
            style(&key).dim(),
            style(format!("[{}]", category)).dim(),
            style(&author).dim(),
            style(&date).dim(),
            truncated,
        );
    }

    print!("{}", hints::render_next_action_line(&hints_vec));
    Ok(())
}
