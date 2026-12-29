//! All formatting and evidence helpers used across facade_memory_ops sub-modules.

use crate::utils::compact_text_line;
use serde_json::{json, Value};

pub(crate) fn wants_full_format(format: Option<&str>) -> bool {
    format
        .map(str::trim)
        .filter(|format| !format.is_empty())
        .is_some_and(|format| format.eq_ignore_ascii_case("full"))
}

pub(crate) fn wants_json(format: Option<&str>) -> bool {
    match format
        .map(str::trim)
        .filter(|format| !format.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("markdown" | "md" | "text" | "plain" | "human") => false,
        Some("json" | "application/json" | "structured" | "machine") => true,
        Some(_) => false,
        None => true,
    }
}

pub(crate) fn json_string(value: &Value) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("serialize JSON response: {e}"))
}

pub(crate) fn parse_json_or_empty(raw: String) -> Value {
    serde_json::from_str(&raw).unwrap_or_else(|_| {
        let preview: String = raw.chars().take(500).collect();
        json!({ "raw_preview": preview, "parse_error": true })
    })
}

// `scope`/`scope_warning` (#925) are only ever present on the raw response
// when the effective save/checkpoint scope differed from what was
// requested — keep them through the compact receipt so a silent downgrade
// (e.g. `scope=project` falling back to global on a single-DB daemon) stays
// visible instead of being dropped by this allowlist.
const SAVE_BASE_RECEIPT_KEYS: &[&str] = &[
    "id",
    "path",
    "status",
    "store",
    "enrichment",
    "scope",
    "scope_warning",
    "supersedes",
];
/// Per-route identity fields — kept whole when present, never echoed input text.
/// `read` is the wiki route's deterministic read-back locator
/// (`action=get` + resolved project + id); keeping it whole through the
/// compact receipt is what lets a caller act on the receipt alone.
const SAVE_VARIANT_ROUTE_KEYS: &[&str] = &[
    "wiki_path",
    "note_file",
    "note_path",
    "continuity_event",
    "read",
];

pub(crate) fn save_receipt_value(value: &Value) -> Value {
    let mut receipt = serde_json::Map::new();
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_else(|| {
            if value.get("saved").and_then(Value::as_bool) == Some(false) {
                "rejected"
            } else {
                "saved"
            }
        });
    receipt.insert(
        "ok".to_string(),
        json!(
            !matches!(status, "rejected" | "partial" | "error" | "failed")
                && (value.get("saved").and_then(Value::as_bool) != Some(false)
                    || status == "duplicate")
        ),
    );
    receipt.insert("status".to_string(), json!(status));
    for key in SAVE_BASE_RECEIPT_KEYS
        .iter()
        .chain(SAVE_VARIANT_ROUTE_KEYS.iter())
    {
        if let Some(field) = value.get(*key) {
            if !field.is_null() {
                receipt.insert((*key).to_string(), field.clone());
            }
        }
    }
    for key in [
        "saved",
        "reason",
        "noise",
        "rejected_by",
        "mode",
        "violations",
        "hint",
        "capture_gate_warnings",
        "secret_redactions",
        "secret_redaction_warning",
        "secret_redaction_categories",
        "near_duplicate_of",
        "near_duplicate_merged",
    ] {
        if let Some(field) = value.get(key) {
            receipt.insert(key.to_string(), field.clone());
        }
    }
    if value.get("auto_chunked").and_then(Value::as_bool) == Some(true) {
        for key in [
            "warning",
            "auto_chunked",
            "complete",
            "parent_path",
            "chunk_count",
            "chunk_saved",
            "chunk_existing",
            "chunk_total",
            "chunk_attempted",
            "chunk_unattempted",
            "chunk_ids",
            "chunks",
            "id_is_first_saved_chunk",
            "original_input_reconstructible",
            "db",
            "read_target",
            "confirm",
            "visibility",
            "recall_fence",
        ] {
            if let Some(field) = value.get(key) {
                receipt.insert(key.to_string(), field.clone());
            }
        }
    }
    // Every chunk went to the store the top level names, so a chunked receipt
    // states it once. It lists its chunks and has no fixed size to keep.
    let chunks = receipt.get_mut("chunks").and_then(Value::as_array_mut);
    let chunked = chunks.is_some();
    for chunk in chunks.into_iter().flatten() {
        if let Some(chunk) = chunk.as_object_mut() {
            chunk.remove("store");
        }
    }
    // `store` is the default receipt's elastic part, so the receipt never
    // grows past what it was without it: the database path yields first and
    // the whole object when that is not enough. `format=full` carries both.
    if !chunked && serde_json::to_string(&receipt).is_ok_and(|text| text.len() >= 500) {
        if let Some(store) = receipt.get_mut("store").and_then(Value::as_object_mut) {
            store.remove("db_path");
        }
        if serde_json::to_string(&receipt).is_ok_and(|text| text.len() >= 500) {
            receipt.remove("store");
        }
    }
    Value::Object(receipt)
}

pub(crate) fn shape_save_facade_response(
    raw: &str,
    format: Option<&str>,
    echo: Option<&str>,
    requested_path: Option<&str>,
) -> Result<String, String> {
    let mut value = parse_json_or_empty(raw.to_string());
    if wants_full_format(format) {
        if let (Some(obj), Some(echo_text)) = (
            value.as_object_mut(),
            echo.filter(|text| !text.trim().is_empty()),
        ) {
            obj.insert("echo".to_string(), json!(echo_text));
        }
        return json_string(&value);
    }

    let receipt = save_receipt_value(&value);
    if wants_json(format) {
        json_string(&receipt)
    } else {
        Ok(format_save_result(
            &serde_json::to_string(&receipt).map_err(|e| format!("serialize save receipt: {e}"))?,
            requested_path.or_else(|| receipt.get("path").and_then(Value::as_str)),
        ))
    }
}

fn receipt_eval_entry(value: Option<&Value>) -> Value {
    let Some(value) = value else {
        return Value::Null;
    };
    let mut entry = serde_json::Map::new();
    for key in ["id", "path", "status", "enrichment"] {
        if let Some(field) = value.get(key) {
            if !field.is_null() {
                entry.insert(key.to_string(), field.clone());
            }
        }
    }
    Value::Object(entry)
}

/// Pipeline stages whose value is structured route output, not a single status scalar.
///
/// `precedent_recording` carries `{recorded, skipped}` (#950/#962): without
/// this entry, `pipeline_stage_status`'s generic object handling below drops
/// straight to the `recorded` field and silently discards `skipped`, so a
/// capture-gate rejection under the *default* (non-`full`) receipt format
/// looked identical to a clean run — exactly the silent-data-loss shape this
/// module exists to prevent. `signature_recording` (`signature_evidence.rs`)
/// returns the same `{recorded, skipped}` shape and has the identical latent
/// gap; it is not added here because fixing it is outside this fix's scope,
/// but the same one-line addition is the fix if/when it's picked up.
// `precedent_candidate_decomposition` (#1076, `precedent_candidate_ops.rs`)
// returns the identical `{recorded, skipped}` shape as `precedent_recording`
// for the identical reason — listed here from day one rather than knowingly
// re-introducing the gap the doc comment above flags for `signature_recording`.
const PIPELINE_VARIANT_OBJECT_STAGES: &[&str] = &[
    "pattern_feedback",
    "kanban_update",
    "precedent_recording",
    "precedent_candidate_decomposition",
];

fn pipeline_stage_status(value: &Value) -> Option<Value> {
    match value {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => Some(value.clone()),
        Value::Object(obj) => {
            if let Some(status) = obj.get("status") {
                return Some(status.clone());
            }
            if let Some(recorded) = obj.get("recorded") {
                return Some(recorded.clone());
            }
            None
        }
        _ => None,
    }
}

fn pipeline_stage_value(stage: &str, value: &Value) -> Option<Value> {
    if value.is_null() {
        return None;
    }
    if PIPELINE_VARIANT_OBJECT_STAGES.contains(&stage) {
        return Some(value.clone());
    }
    pipeline_stage_status(value)
}

fn whole_pipeline(value: Option<&Value>) -> Value {
    let Some(map) = value.and_then(Value::as_object) else {
        return Value::Null;
    };
    Value::Object(
        map.iter()
            .filter_map(|(key, value)| {
                pipeline_stage_value(key, value).map(|status| (key.clone(), status))
            })
            .collect(),
    )
}

fn whole_next_steps(value: Option<&Value>) -> Value {
    Value::Array(
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
    )
}

pub(crate) fn shape_complete_response(bundle: Value, format: Option<&str>) -> Value {
    if wants_full_format(format) {
        return bundle;
    }
    let mut receipt = serde_json::Map::new();
    // Successful completions keep the compact receipt's long-standing shape,
    // but a deferred canonical outcome must be unmistakable to callers.
    if bundle.get("recorded").and_then(Value::as_bool) == Some(false) {
        receipt.insert("recorded".to_string(), Value::Bool(false));
    }
    if let Some(count) = bundle.get("subagent_count") {
        receipt.insert("subagent_count".to_string(), count.clone());
    }
    if let Some(pr_ref) = bundle.get("pr_ref") {
        if !pr_ref.is_null() {
            receipt.insert("pr_ref".to_string(), pr_ref.clone());
        }
    }
    // Security signal, not an echo: the caller must see that its metadata
    // contained secret-ish content and was scrubbed.
    if let Some(redactions) = bundle.get("secret_redactions") {
        receipt.insert("secret_redactions".to_string(), redactions.clone());
    }
    receipt.insert(
        "eval_entry".to_string(),
        receipt_eval_entry(bundle.get("eval_entry")),
    );
    receipt.insert(
        "next_steps".to_string(),
        whole_next_steps(bundle.get("next_steps")),
    );
    receipt.insert(
        "pipeline".to_string(),
        whole_pipeline(bundle.get("pipeline")),
    );
    Value::Object(receipt)
}

fn section_tie_priority(section: &str) -> u8 {
    if section.eq_ignore_ascii_case("Memory") {
        0
    } else if section.eq_ignore_ascii_case("Wiki") {
        1
    } else {
        2
    }
}

fn cross_section_evidence_score(row: &Value) -> Option<f64> {
    let round = |v: f64| (v.clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    if let Some(score) = row.get("score").and_then(Value::as_object) {
        let has_channels = score.contains_key("vector")
            || score.contains_key("fts")
            || score.contains_key("symbolic");
        let direct = ["vector", "fts", "symbolic"]
            .into_iter()
            .filter_map(|key| score.get(key).and_then(Value::as_f64))
            .chain(row.get("rerank_score").and_then(Value::as_f64))
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0))
            .reduce(f64::max);
        if let Some(direct) = direct {
            if direct > f64::EPSILON
                || (has_channels && row.get("graph_injected") != Some(&json!(true)))
            {
                return Some(round(direct));
            }
        }
    }
    if let Some(rerank) = row
        .get("rerank_score")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    {
        return Some(round(rerank));
    }
    row.get("relevance")
        .and_then(Value::as_f64)
        .or_else(|| {
            row.get("score")
                .and_then(|s| s.get("final"))
                .and_then(Value::as_f64)
        })
        .filter(|v| v.is_finite())
        .map(round)
}

pub(crate) fn sections_to_evidence(sections: &[(String, Value)]) -> Result<Value, String> {
    let mut streams: Vec<(usize, &str, &[Value])> = Vec::new();
    let mut tail: Vec<Value> = Vec::new();
    for (sec_idx, (section, value)) in sections.iter().enumerate() {
        match value {
            Value::Array(items) if !items.is_empty() => {
                streams.push((sec_idx, section.as_str(), items.as_slice()));
            }
            Value::Array(_) => {}
            Value::String(text) if text.starts_with("Error:") => {
                return Err(format!("search backend ({section}): {text}"));
            }
            Value::String(text) => tail.push(json!({ "section": section, "summary": text })),
            // A skipped search carries no evidence.
            other if other["status"] == "skipped" => {}
            other => tail.push(json!({ "section": section, "value": other })),
        }
    }

    let total_stream_rows: usize = streams.iter().map(|(_, _, items)| items.len()).sum();
    let mut rows = Vec::with_capacity(total_stream_rows + tail.len());
    let mut cursors = vec![0usize; streams.len()];
    while rows.len() < total_stream_rows {
        let mut best: Option<usize> = None;
        for (idx, (sec_idx, section, items)) in streams.iter().enumerate() {
            let cursor = cursors[idx];
            if cursor >= items.len() {
                continue;
            }
            let Some(best_idx) = best else {
                best = Some(idx);
                continue;
            };
            let (best_sec_idx, best_section, best_items) = streams[best_idx];
            let best_cursor = cursors[best_idx];
            let cand_score = cross_section_evidence_score(&items[cursor]);
            let best_score = cross_section_evidence_score(&best_items[best_cursor]);
            let ord = match (cand_score, best_score) {
                (Some(a), Some(b)) => a.total_cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (None, None) => best_cursor.cmp(&cursor),
            }
            .then_with(|| section_tie_priority(best_section).cmp(&section_tie_priority(section)))
            .then_with(|| best_sec_idx.cmp(sec_idx));
            if ord == std::cmp::Ordering::Greater {
                best = Some(idx);
            }
        }
        let Some(best_idx) = best else {
            break;
        };
        let (_, section, items) = streams[best_idx];
        let mut row = items[cursors[best_idx]].clone();
        if let Some(obj) = row.as_object_mut() {
            obj.insert("section".to_string(), json!(section));
        }
        rows.push(row);
        cursors[best_idx] += 1;
    }

    rows.extend(tail);
    Ok(Value::Array(rows))
}

pub(crate) fn format_save_result(raw: &str, requested_path: Option<&str>) -> String {
    let value = parse_json_or_empty(raw.to_string());
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("saved");
    if value.get("auto_chunked").and_then(Value::as_bool) == Some(true)
        || matches!(status, "rejected" | "partial" | "error" | "failed")
    {
        // Multi-row and rejected saves need their diagnostics and locators in
        // human output too; a single "Saved" line would discard the outcome.
        return format!(
            "Save -> {status}\n{}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| raw.to_string())
        );
    }
    let id = value.get("id").and_then(Value::as_str).unwrap_or("?");
    let path = value
        .get("path")
        .and_then(Value::as_str)
        .or(requested_path)
        .unwrap_or("/");
    let store_summary = value
        .get("store")
        .and_then(Value::as_object)
        .map(|store| {
            let scope = store
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("project");
            let label = store
                .get("project")
                .and_then(Value::as_str)
                .map(|project| format!("{scope}:{project}"))
                .unwrap_or_else(|| scope.to_string());
            match store.get("db_path").and_then(Value::as_str) {
                Some(db_path) => format!("; store: `{label}` @ `{db_path}`"),
                None => format!("; store: `{label}`"),
            }
        })
        .unwrap_or_default();
    let enrichment = value
        .get("enrichment")
        .map(|v| format!("; enrichment {v}"))
        .unwrap_or_default();
    let warning = value
        .get("warning")
        .and_then(Value::as_str)
        .map(|w| format!("\nWarning: {w}"))
        .unwrap_or_default();
    // #925: loud, dedicated signal for a silent scope downgrade — kept
    // separate from the generic `warning` above so it survives the compact
    // receipt allowlist and is unambiguous about what changed.
    let scope_warning = value
        .get("scope_warning")
        .and_then(Value::as_str)
        .map(|w| format!("\nScope warning: {w}"))
        .unwrap_or_default();
    let mut message = format!(
        "Saved -> `{path}` (id: `{id}`, status: {status}{store_summary}{enrichment}){warning}{scope_warning}"
    );
    for (key, label) in [
        ("secret_redactions", "Secrets redacted"),
        ("secret_redaction_warning", "Redaction warning"),
        ("secret_redaction_categories", "Redaction categories"),
        ("near_duplicate_of", "Near-duplicate of"),
        ("near_duplicate_merged", "Near-duplicate merged"),
        ("capture_gate_warnings", "Capture gate warnings"),
        ("supersedes", "Supersession outcomes"),
    ] {
        if let Some(diagnostic) = value.get(key) {
            let detail = diagnostic
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| diagnostic.to_string());
            message.push_str(&format!("\n{label}: {detail}"));
        }
    }
    message
}

pub(crate) fn format_extract_result(raw: &str) -> String {
    let value = parse_json_or_empty(raw.to_string());
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("completed");
    let extracted = value
        .get("facts_extracted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let saved = value
        .get("facts_saved")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let inserted = value
        .get("facts_inserted")
        .and_then(Value::as_u64)
        .unwrap_or(saved);
    let existing = value
        .get("facts_existing")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let failed = value
        .get("facts_failed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let dropped = value
        .get("facts_dropped")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut out = vec![format!(
        "Extract facts -> {status}; extracted {extracted}, saved {saved}; inserted {inserted}, existing {existing}, failed {failed}, dropped {dropped}"
    )];
    if let Some(facts) = value.get("facts").and_then(Value::as_array) {
        for (idx, fact) in facts.iter().enumerate() {
            let path = fact.get("path").and_then(Value::as_str).unwrap_or("/");
            let text = fact
                .get("summary")
                .or_else(|| fact.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push(format!(
                "{}. `{path}` - {}",
                idx + 1,
                compact_text_line(text, 100)
            ));
        }
    }
    out.join("\n")
}

pub(crate) fn checkpoint_message(
    raw: &str,
    display_path: Option<&str>,
    already_formatted: bool,
    echo: Option<&str>,
    format: Option<&str>,
) -> String {
    if already_formatted {
        raw.to_string()
    } else if wants_full_format(format) {
        let mut msg = format_save_result(raw, display_path);
        if let Some(echo) = echo.filter(|text| !text.trim().is_empty()) {
            msg.push_str(&format!(
                "\nSummary: {}",
                compact_text_line(echo.trim(), 220)
            ));
        }
        msg
    } else {
        format_save_result(raw, display_path)
    }
}

pub(crate) fn checkpoint_saved_payload(raw: &str, already_formatted: bool) -> Value {
    if already_formatted {
        Value::Null
    } else {
        parse_json_or_empty(raw.to_string())
    }
}

pub(super) const MARKDOWN_EVIDENCE_LIMIT: usize = 6;

pub(crate) fn format_agent_status(
    title: &str,
    fields: &[(&str, String)],
    rows: Option<&Value>,
    answer: Option<&str>,
) -> String {
    let mut out = vec![format!("## {title}")];
    for (key, value) in fields {
        out.push(format!("{key}: {value}"));
    }
    if let Some(rows) = rows {
        let evidence = evidence_rows(rows);
        if !evidence.is_empty() {
            out.push("\n### Evidence".to_string());
            for (idx, row) in evidence
                .into_iter()
                .take(MARKDOWN_EVIDENCE_LIMIT)
                .enumerate()
            {
                let topic = row.get("topic").and_then(Value::as_str).unwrap_or("entry");
                let path = row.get("path").and_then(Value::as_str).unwrap_or("/");
                let summary = row
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .or_else(|| row.get("excerpt").and_then(Value::as_str))
                    .unwrap_or("(no summary)");
                let score = evidence_score(row);
                let observed_at = row
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or("observation time unknown");
                let lifecycle = if has_declared_conflict(row) {
                    " conflicting evidence"
                } else if row.get("archived").and_then(Value::as_bool) == Some(true) {
                    " archived"
                } else if row.get("superseded_by").and_then(Value::as_str).is_some() {
                    " superseded"
                } else {
                    ""
                };
                let validity = match (
                    row.get("valid_from").and_then(Value::as_str),
                    row.get("valid_until").and_then(Value::as_str),
                ) {
                    (Some(from), Some(until)) => format!(" valid {from}..{until}"),
                    (Some(from), None) => format!(" valid from {from}"),
                    (None, Some(until)) => format!(" valid until {until}"),
                    (None, None) => String::new(),
                };
                out.push(format!(
                    "{}. **{}** {:.3} `{}`{} [{}{}{}]{} - {}",
                    idx + 1,
                    topic,
                    score,
                    path,
                    crate::agent_markdown::wiki_store_badge(row),
                    observed_at,
                    validity,
                    lifecycle,
                    crate::memory_search_ops::checkpoint_freshness::markdown_suffix(row),
                    compact_text_line(summary, 100)
                ));
            }
        }
    }
    if let Some(answer) = answer.filter(|s| !s.trim().is_empty()) {
        out.push("\n### Runtime binding".to_string());
        out.push(compact_text_line(answer, 600));
    }
    out.join("\n")
}

pub(crate) fn evidence_rows(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(rows) => rows.iter().filter(|v| !v.is_null()).collect(),
        Value::Object(map) => map
            .values()
            .flat_map(|value| match value {
                Value::Array(rows) => rows.iter().filter(|v| !v.is_null()).collect::<Vec<_>>(),
                other if !other.is_null() => vec![other],
                _ => vec![],
            })
            .collect(),
        other if !other.is_null() => vec![other],
        _ => vec![],
    }
}

pub(crate) fn evidence_score(row: &Value) -> f64 {
    row.get("relevance")
        .and_then(Value::as_f64)
        .or_else(|| {
            row.get("score")
                .and_then(|score| score.get("final"))
                .and_then(Value::as_f64)
        })
        .or_else(|| row.get("score").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

fn copy_references(row: &Value, out: &mut serde_json::Map<String, Value>) {
    if row.get("references_truncated") == Some(&Value::Bool(true)) {
        out.insert("references_truncated".into(), Value::Bool(true));
    }
    crate::shared_defs::add_compact_references(
        out,
        crate::shared_defs::evidence_references(row.get("references"), &row["metadata"]),
    );
}

pub(crate) fn evidence_ref(row: &Value) -> Value {
    let relevance = row
        .get("relevance")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| evidence_score(row));
    let timestamp = row
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty());
    // Prefer hydrated `text` (tachi#2114) over the short `excerpt` preview so
    // assembled evidence carries answerable spans for session-sized memories.
    let evidence_body = row
        .get("text")
        .filter(|value| value.as_str().is_some_and(|s| !s.trim().is_empty()))
        .or_else(|| row.get("excerpt"));
    let mut reference = json!({
        "id": row.get("id"),
        "path": row.get("path"),
        "summary": row.get("summary"),
        "excerpt": evidence_body,
        "topic": row.get("topic"),
        "relevance": relevance,
        "timestamp": timestamp,
        "observation_time_status": if timestamp.is_some() { "available" } else { "unknown" },
    });
    let object = reference
        .as_object_mut()
        .expect("evidence reference is an object");
    copy_references(row, object);
    for key in [
        "revision",
        "conflicts_with",
        "valid_from",
        "valid_until",
        "archived",
        "superseded_by",
        "checkpoint_freshness",
        "effective_authority_complete",
        "adjudication_attribution_basis",
        "source",
        "db",
        "store",
    ] {
        if let Some(value) = row.get(key).filter(|value| !value.is_null()) {
            object.insert(key.to_string(), value.clone());
        }
    }
    for key in ["superseded_by", "conflicts_with"] {
        if !object.contains_key(key) {
            if let Some(value) = row
                .get("metadata")
                .and_then(|metadata| metadata.get(key))
                .filter(|value| !value.is_null())
            {
                object.insert(key.to_string(), value.clone());
            }
        }
    }
    let source_memory_ids = row
        .get("source_memory_ids")
        .or_else(|| row.pointer("/metadata/source_memory_ids"))
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .take(8)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|ids| !ids.is_empty());
    if let Some(source_memory_ids) = source_memory_ids {
        object.insert("source_memory_ids".to_string(), json!(source_memory_ids));
    }
    let source_refs = row
        .get("source_refs")
        .or_else(|| row.pointer("/metadata/source_refs"))
        .and_then(Value::as_array)
        .and_then(|refs| {
            crate::shared_defs::compact_source_refs(Some(&Value::Array(refs.clone())))
        });
    if let Some(source_refs) = source_refs {
        object.insert("source_refs".to_string(), json!(source_refs));
    }
    reference
}

fn has_declared_conflict(row: &Value) -> bool {
    row.get("conflicts_with")
        .or_else(|| row.pointer("/metadata/conflicts_with"))
        .and_then(Value::as_array)
        .is_some_and(|ids| !ids.is_empty())
}

pub(crate) fn build_evidence_summary(mode: &str, query: &str, evidence: &Value) -> Value {
    let mut rows = evidence_rows(evidence);
    rows.sort_by(|a, b| {
        evidence_score(b)
            .partial_cmp(&evidence_score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let evidence_count = rows.len();
    let top_score = rows.first().map(|row| evidence_score(row)).unwrap_or(0.0);
    let has_conflict = rows.iter().any(|row| has_declared_conflict(row));
    let confidence = if evidence_count == 0 {
        "none"
    } else if has_conflict {
        "low"
    } else if top_score >= 0.75 {
        "high"
    } else if top_score >= 0.35 {
        "medium"
    } else {
        "low"
    };
    let key_evidence = rows
        .iter()
        .take(3)
        .map(|row| evidence_ref(row))
        .collect::<Vec<_>>();

    let mut gaps = Vec::new();
    if evidence_count == 0 {
        gaps.push("No evidence rows were retrieved.".to_string());
    }
    if top_score < 0.35 && evidence_count > 0 {
        gaps.push("Top evidence relevance is weak.".to_string());
    }
    if has_conflict {
        gaps.push("Retrieved evidence declares unresolved conflicts.".to_string());
    }
    if evidence_count > 0 {
        gaps.push("Retrieved evidence preserves historical observations; current fact verification was not performed.".to_string());
        if rows.iter().any(|row| {
            row.get("timestamp")
                .and_then(Value::as_str)
                .is_none_or(|timestamp| timestamp.trim().is_empty())
        }) {
            gaps.push("One or more evidence rows have no observation time.".to_string());
        }
    }
    json!({
        "mode": mode,
        "query": query,
        "confidence": confidence,
        "confidence_basis": "retrieved_evidence",
        "current_fact_status": "not_verified_current",
        "evidence_count": evidence_count,
        "top_relevance": top_score,
        "key_evidence": key_evidence,
        "gaps": gaps,
    })
}

pub(crate) fn slim_memory_rows(value: Value) -> Value {
    let rows = match value {
        Value::Array(rows) => rows,
        other => vec![other],
    };
    Value::Array(
        rows.into_iter()
            .take(12)
            .map(|row| {
                let mut slim = json!({
                    "id": row.get("id"),
                    "db": row.get("db"),
                    "path": row.get("path"),
                    "summary": row.get("summary"),
                    "topic": row.get("topic"),
                    "relevance": row.get("relevance"),
                });
                if let Some(store) = row.get("store").filter(|value| !value.is_null()) {
                    slim["store"] = store.clone();
                }
                copy_references(&row, slim.as_object_mut().expect("slim row is an object"));
                for key in [
                    "timestamp",
                    "revision",
                    "conflicts_with",
                    "valid_from",
                    "valid_until",
                    "archived",
                    "superseded_by",
                    "checkpoint_freshness",
                    "effective_authority_complete",
                    "adjudication_attribution_basis",
                    "source",
                ] {
                    if let Some(value) = row.get(key).filter(|value| !value.is_null()) {
                        slim[key] = value.clone();
                    }
                }
                let source_memory_ids = row
                    .get("source_memory_ids")
                    .and_then(Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .filter_map(Value::as_str)
                            .take(8)
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .filter(|ids| !ids.is_empty());
                if let Some(ids) = source_memory_ids {
                    slim["source_memory_ids"] = json!(ids);
                }
                if let Some(refs) = crate::shared_defs::compact_source_refs(row.get("source_refs"))
                {
                    slim["source_refs"] = refs;
                }
                slim
            })
            .collect(),
    )
}

pub(crate) fn slim_kanban(value: Value) -> Value {
    // #925: mark aged WORKING rows so zombie in-flight dispatches are not
    // presented as "current work" without age context.
    const STALE_WORKING_SECS: i64 = 6 * 3600;
    let now = jiff::Timestamp::now();
    json!({
        "count": value.get("count"),
        "incomplete": value.get("incomplete"),
        "limit_incomplete": value.get("limit_incomplete"),
        "warning": value.get("warning"),
        "incomplete_reasons": value.get("incomplete_reasons"),
        "kanban_fetch_truncated": value.get("kanban_fetch_truncated"),
        "flow_fetch_truncated": value.get("flow_fetch_truncated"),
        "run_fallback_incomplete": value.get("run_fallback_incomplete"),
        "run_scan_truncated": value.get("run_scan_truncated"),
        "run_scan_invalid_entries": value.get("run_scan_invalid_entries"),
        "tasks": value
            .get("tasks")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .take(5)
            .map(|task| {
                let state = task.get("state").and_then(Value::as_str).unwrap_or("");
                let updated_at = task.get("updated_at").and_then(Value::as_str);
                let age_secs = updated_at.and_then(|ts| {
                    crate::utils::parse_rfc3339(ts)
                        .ok()
                        .map(|dt| memcore::time_compat::whole_seconds_between(now, dt).max(0))
                });
                let stale = matches!(state, "TASK_STATE_WORKING" | "working" | "in_progress")
                    && age_secs.is_some_and(|age| age >= STALE_WORKING_SECS);
                json!({
                    "summary": task.get("summary"),
                    "state": task.get("state"),
                    "updated_at": task.get("updated_at"),
                    "age_secs": age_secs,
                    "stale": stale,
                })
            })
            .collect::<Vec<_>>(),
    })
}

pub(crate) fn merge_keywords(mut keywords: Vec<String>, defaults: &[&str]) -> Vec<String> {
    for default in defaults {
        if !keywords.iter().any(|keyword| keyword == default) {
            keywords.push((*default).to_string());
        }
    }
    keywords
}

pub(crate) fn parse_evidence_array(raw: String) -> Value {
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(rows)) => Value::Array(rows),
        // A skipped search carries no evidence rows.
        Ok(value) if value["status"] == "skipped" => match value.get("rows") {
            Some(Value::Array(rows)) => Value::Array(rows.clone()),
            _ => Value::Array(Vec::new()),
        },
        Ok(value) => Value::Array(vec![value]),
        Err(_) => Value::Array(vec![json!({ "raw": raw })]),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[test]
    fn compact_briefing_caps_accumulated_provenance_and_strips_unknown_fields() {
        let refs: Vec<_> = (0..20)
            .map(|i| {
                serde_json::json!({
                    "ref_type": "turn", "ref_id": format!("turn-{i}"), "revision": i,
                    "private_payload": "must not reach compact briefing"
                })
            })
            .collect();
        let ids: Vec<_> = (0..20).map(|i| format!("source-{i}")).collect();
        let source = serde_json::json!({
            "id": "accumulated", "db": "project", "timestamp": "2026-05-01T12:00:00Z",
            "source_refs": refs, "source_memory_ids": ids,
            "references": ["org/relay#42"], "references_truncated": true
        });
        let evidence = super::evidence_ref(&source);
        let rows = super::slim_memory_rows(serde_json::json!([source]));
        for hit in [&rows[0], &evidence] {
            assert_eq!(hit["references"], serde_json::json!(["org/relay#42"]));
            assert_eq!(hit["references_truncated"], true);
        }
        assert_eq!(rows[0]["source_refs"].as_array().unwrap().len(), 8);
        assert_eq!(rows[0]["source_memory_ids"].as_array().unwrap().len(), 8);
        assert_eq!(rows[0]["timestamp"], "2026-05-01T12:00:00Z");
        assert_eq!(rows[0]["db"], "project");
        for reference in rows[0]["source_refs"].as_array().unwrap() {
            assert_eq!(reference.as_object().unwrap().len(), 3);
            assert!(reference.get("private_payload").is_none());
        }
    }

    use super::*;

    #[test]
    fn extract_result_keeps_replay_safe_accounting_visible() {
        let formatted = format_extract_result(
            &json!({
                "status": "completed",
                "facts_extracted": 2,
                "facts_saved": 0,
                "facts_inserted": 0,
                "facts_existing": 2,
                "facts_failed": 0,
                "facts_dropped": 0,
                "facts": [],
            })
            .to_string(),
        );

        assert_eq!(
            formatted,
            "Extract facts -> completed; extracted 2, saved 0; inserted 0, existing 2, failed 0, dropped 0"
        );
    }

    #[test]
    fn compact_completion_surfaces_a_pending_canonical_outcome() {
        let receipt = shape_complete_response(
            json!({
                "recorded": false,
                "subagent_count": 0,
                "eval_entry": {"id": "eval-pending"},
                "next_steps": [],
                "pipeline": {
                    "dispatch_outcome": {"recorded": false},
                    "completion_receipt": {"status": "pending_canonical_outcome"}
                },
                "secret_redactions": 0,
            }),
            None,
        );

        assert_eq!(receipt["recorded"], json!(false));
        assert_eq!(
            receipt["pipeline"]["completion_receipt"],
            json!("pending_canonical_outcome")
        );
    }

    #[test]
    fn slim_kanban_marks_stale_working_rows() {
        let old = memcore::time_compat::rfc3339_compat(
            jiff::Timestamp::now() - jiff::SignedDuration::from_hours(12),
        );
        let fresh = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
        let board = json!({
            "count": 2,
            "tasks": [
                {
                    "summary": "zombie dispatch",
                    "state": "TASK_STATE_WORKING",
                    "updated_at": old,
                },
                {
                    "summary": "fresh work",
                    "state": "TASK_STATE_WORKING",
                    "updated_at": fresh,
                }
            ]
        });
        let slim = slim_kanban(board);
        let tasks = slim["tasks"].as_array().expect("tasks");
        assert_eq!(tasks[0]["stale"], json!(true));
        assert_eq!(tasks[1]["stale"], json!(false));
        assert!(tasks[0]["age_secs"]
            .as_i64()
            .is_some_and(|age| age >= 6 * 3600));
    }

    #[test]
    fn slim_kanban_preserves_incomplete_board_evidence() {
        let board = json!({
            "count": 0,
            "tasks": [],
            "incomplete": true,
            "limit_incomplete": true,
            "warning": "bounded fallback is incomplete",
            "incomplete_reasons": ["run_fallback_invalid_entries"],
            "kanban_fetch_truncated": false,
            "flow_fetch_truncated": false,
            "run_fallback_incomplete": true,
            "run_scan_truncated": false,
            "run_scan_invalid_entries": 1,
        });

        let slim = slim_kanban(board);

        assert_eq!(slim["incomplete"], json!(true), "{slim:#}");
        assert_eq!(slim["limit_incomplete"], json!(true), "{slim:#}");
        assert_eq!(
            slim["incomplete_reasons"],
            json!(["run_fallback_invalid_entries"]),
            "{slim:#}"
        );
        assert_eq!(slim["warning"], json!("bounded fallback is incomplete"));
        assert_eq!(slim["run_scan_invalid_entries"], json!(1));
    }

    #[test]
    fn evidence_summary_summarizes_key_evidence() {
        let evidence = json!([
            {
                "id": "low",
                "path": "/project/low",
                "summary": "Low relevance",
                "topic": "memory",
                "relevance": 0.2
            },
            {
                "id": "high",
                "path": "/project/high",
                "summary": "High relevance",
                "topic": "memory",
                "relevance": 0.82
            }
        ]);

        let thinking = build_evidence_summary("ask", "what happened", &evidence);

        assert_eq!(thinking["confidence"], json!("high"));
        assert_eq!(thinking["evidence_count"], json!(2));
        assert_eq!(thinking["key_evidence"][0]["id"], json!("high"));
        assert!(thinking["gaps"].as_array().unwrap().iter().any(|gap| {
            gap == "Retrieved evidence preserves historical observations; current fact verification was not performed."
        }));
    }

    #[test]
    fn evidence_summary_marks_missing_evidence() {
        let thinking = build_evidence_summary("ask", "why", &json!([]));

        assert_eq!(thinking["confidence"], json!("none"));
        assert_eq!(thinking["evidence_count"], json!(0));
        assert!(thinking["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap == "No evidence rows were retrieved."));
    }

    #[test]
    fn evidence_summary_keeps_history_time_and_does_not_claim_current_verification() {
        let thinking = build_evidence_summary(
            "ask",
            "what was last known versus now?",
            &json!([{
                "id": "may-observation",
                "path": "/scratch/history",
                "summary": "A high-relevance historical observation",
                "relevance": 0.95,
                "timestamp": "2026-05-01T12:00:00Z",
                "valid_from": "2026-05-01T12:00:00Z",
                "valid_until": "2026-08-31T23:59:59Z",
                "archived": true,
                "superseded_by": "new-observation",
                "source": "capture",
                "source_memory_ids": ["raw-1", "raw-2"],
                "source_refs": ["session:abc"],
            }]),
        );

        assert_eq!(thinking["confidence"], json!("high"));
        assert_eq!(thinking["confidence_basis"], json!("retrieved_evidence"));
        assert_eq!(
            thinking["current_fact_status"],
            json!("not_verified_current")
        );
        assert_eq!(
            thinking["key_evidence"][0]["timestamp"],
            json!("2026-05-01T12:00:00Z")
        );
        assert_eq!(
            thinking["key_evidence"][0]["valid_until"],
            json!("2026-08-31T23:59:59Z")
        );
        assert_eq!(
            thinking["key_evidence"][0]["source_memory_ids"],
            json!(["raw-1", "raw-2"])
        );
        assert_eq!(
            thinking["key_evidence"][0]["source_refs"],
            json!(["session:abc"])
        );
        assert!(thinking["gaps"].as_array().unwrap().iter().any(|gap| {
            gap == "Retrieved evidence preserves historical observations; current fact verification was not performed."
        }));
    }

    #[test]
    fn evidence_summary_marks_missing_observation_time_without_inventing_one() {
        let thinking = build_evidence_summary(
            "ask",
            "what was observed?",
            &json!([{"id": "unknown-time", "relevance": 0.9}]),
        );

        assert!(thinking["key_evidence"][0]["timestamp"].is_null());
        assert_eq!(
            thinking["key_evidence"][0]["observation_time_status"],
            json!("unknown")
        );
        assert!(thinking["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| { gap == "One or more evidence rows have no observation time." }));
    }
}
#[test]
fn slim_memory_rows_preserves_typed_wiki_store_identity() {
    let store = json!({"kind": "named_project", "project": "wiki"});
    let rows = slim_memory_rows(json!([{
        "id": "wiki-row",
        "path": "/wiki/example",
        "store": store,
        "revision": 7,
        "conflicts_with": ["other-observation"],
    }]));

    assert_eq!(rows[0]["store"], store);
    assert_eq!(rows[0]["revision"], 7);
    assert_eq!(rows[0]["conflicts_with"], json!(["other-observation"]));
}

#[test]
fn more_weak_rows_cannot_manufacture_high_confidence() {
    let rows = json!((0..12)
        .map(|n| json!({"id": n, "relevance": 0.1}))
        .collect::<Vec<_>>());
    let scaffold = build_evidence_summary("ask", "a sufficiently specific question", &rows);
    assert_eq!(scaffold["confidence"], "low");
    assert_eq!(scaffold["current_fact_status"], "not_verified_current");
}

#[test]
fn high_relevance_does_not_resolve_a_declared_conflict() {
    let rows = json!([{"id": "observation", "relevance": 0.99, "revision": 3,
        "conflicts_with": ["other-observation"]}]);
    let scaffold = build_evidence_summary("ask", "a sufficiently specific question", &rows);
    assert_eq!(scaffold["confidence"], "low");
    assert_eq!(scaffold["key_evidence"][0]["revision"], 3);
    assert_eq!(
        scaffold["key_evidence"][0]["conflicts_with"],
        json!(["other-observation"])
    );
    assert!(scaffold["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|gap| gap.as_str().unwrap().contains("unresolved conflicts")));
    assert!(format_agent_status("ask", &[], Some(&rows), None).contains("conflicting evidence"));
}

#[test]
fn a_skipped_search_parses_as_no_evidence_rows() {
    let skipped = json!({"status":"skipped","skipped_reason":"noise_query","rows":[]});
    assert_eq!(parse_evidence_array(skipped.to_string()), json!([]));
    assert_eq!(
        sections_to_evidence(&[("Memory".to_string(), skipped)]).unwrap(),
        json!([])
    );
}

#[test]
fn sections_to_evidence_interleaves_higher_scoring_wiki_ahead_of_weak_memory_and_preserves_ties() {
    let sections = vec![
        (
            "Memory".to_string(),
            json!([
                {"id": "m-weak", "relevance": 0.34, "score": {"vector": 0.34, "fts": 0.0, "symbolic": 0.0, "final": 1.0}}
            ]),
        ),
        (
            "Wiki".to_string(),
            json!([
                {"id": "w-strong", "relevance": 1.0, "score": {"vector": 0.86, "fts": 0.02, "symbolic": 0.75, "final": 1.0}},
                {"id": "w-tail", "relevance": 0.4, "score": {"vector": 0.25, "fts": 0.005, "symbolic": 0.10, "final": 0.4}}
            ]),
        ),
    ];
    let interleaved = sections_to_evidence(&sections).unwrap();
    let ids: Vec<(&str, &str)> = interleaved
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["id"].as_str().unwrap(),
                row["section"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        ids,
        vec![
            ("w-strong", "Wiki"),
            ("m-weak", "Memory"),
            ("w-tail", "Wiki"),
        ]
    );

    // A single weak Wiki row whose section-relative `relevance` was normalized to 1.0
    // must NOT outrank a stronger Memory hit based on direct evidence.
    let weak_wiki_sections = vec![
        (
            "Memory".to_string(),
            json!([
                {"id": "m-strong", "relevance": 0.84, "score": {"vector": 0.84, "fts": 0.02, "symbolic": 0.75, "final": 1.0}}
            ]),
        ),
        (
            "Wiki".to_string(),
            json!([
                {"id": "w-weak", "relevance": 1.0, "score": {"vector": 0.22, "fts": 0.005, "symbolic": 0.10, "final": 1.0}}
            ]),
        ),
    ];
    let ranked = sections_to_evidence(&weak_wiki_sections).unwrap();
    assert_eq!(ranked[0]["id"], json!("m-strong"));
    assert_eq!(ranked[1]["id"], json!("w-weak"));

    // Exact score ties prefer Memory, and within-section order never inverts.
    let tie_sections = vec![
        (
            "Memory".to_string(),
            json!([
                {"id": "m-first", "score": {"vector": 0.80, "fts": 0.0, "symbolic": 0.0, "final": 1.0}},
                {"id": "m-second-higher-channel", "score": {"vector": 0.90, "fts": 0.0, "symbolic": 0.0, "final": 0.95}}
            ]),
        ),
        (
            "Wiki".to_string(),
            json!([
                {"id": "w-tie", "score": {"vector": 0.80, "fts": 0.0, "symbolic": 0.0, "final": 1.0}},
                {"id": "w-low", "score": {"vector": 0.50, "fts": 0.0, "symbolic": 0.0, "final": 0.60}}
            ]),
        ),
    ];
    let tie_evidence = sections_to_evidence(&tie_sections).unwrap();
    let tie_ranked: Vec<&str> = tie_evidence
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        tie_ranked,
        vec!["m-first", "m-second-higher-channel", "w-tie", "w-low"]
    );
}

#[test]
fn a_chunked_receipt_states_its_store_once() {
    let store = json!({"scope": "project", "project": "repo", "db_path": "/home/me/.tachi/projects/repo/tachi-memory.db"});
    let chunk = |index: usize| json!({"id": format!("chunk-{index}"), "path": format!("/scratch/{}/{index}", "p".repeat(120)), "status": "saved", "store": store});
    let raw = json!({
        "id": "chunk-0", "path": "/scratch/0", "status": "saved", "auto_chunked": true,
        "store": store, "chunks": [chunk(0), chunk(1), chunk(2), chunk(3)],
    });

    let receipt = save_receipt_value(&raw);

    assert_eq!(receipt["store"], store);
    assert_eq!(receipt.to_string().matches("db_path").count(), 1);
    for index in 0..4 {
        let mut expected = chunk(index);
        expected.as_object_mut().unwrap().remove("store");
        assert_eq!(receipt["chunks"][index], expected);
    }
    assert_eq!(raw["chunks"][0]["store"], store, "format=full keeps it");
}

#[test]
fn default_receipt_keeps_its_budget_by_yielding_the_store() {
    let mut raw = json!({
        "id": "01234567-89ab-cdef-0123-456789abcdef",
        "path": "/scratch/budget",
        "status": "saved",
        "store": {"scope": "project", "project": "repo", "db_path": "/home/me/.tachi/projects/repo/tachi-memory.db"}
    });
    let receipt = save_receipt_value(&raw);
    assert_eq!(receipt["store"]["db_path"], raw["store"]["db_path"]);

    raw["store"]["db_path"] = json!(format!(
        "/projects/repo/{}/tachi-memory.db",
        "x".repeat(400)
    ));
    let receipt = save_receipt_value(&raw);
    assert!(
        receipt.to_string().len() < 500,
        "{}",
        receipt.to_string().len()
    );
    assert!(receipt["store"].get("db_path").is_none(), "{receipt}");
    assert_eq!(receipt["store"]["project"], json!("repo"));
    assert_eq!(
        raw["store"]["db_path"].as_str().unwrap().len(),
        431,
        "the full response is left intact"
    );

    // A duplicate receipt with a long path cannot afford even the trimmed
    // store: the whole object yields, and nothing else changes. What remains
    // is exactly the receipt the same save produced before `store` existed.
    let mut duplicate = json!({
        "id": "01234567-89ab-cdef-0123-456789abcdef",
        "path": format!("/scratch/{}", "p".repeat(212)),
        "status": "duplicate",
        "saved": false,
        "hint": "Identical text already saved at this path. force=true does NOT bypass this — pass your own explicit id= to create a second, distinct row anyway.",
        "store": {"scope": "project", "project": "repo", "db_path": "/home/me/.tachi/projects/repo/tachi-memory.db"}
    });
    let receipt = save_receipt_value(&duplicate);
    assert!(
        receipt.to_string().len() < 500,
        "{}",
        receipt.to_string().len()
    );
    assert!(receipt.get("store").is_none(), "{receipt}");
    assert_eq!(receipt["hint"], duplicate["hint"]);
    assert_eq!(receipt["path"], duplicate["path"]);
    duplicate.as_object_mut().unwrap().remove("store");
    assert_eq!(receipt, save_receipt_value(&duplicate));

    // `store` is the only part that yields: a first save keeps every
    // enrichment signal, with or without room for the store.
    let enrichment = json!({
        "queued": true,
        "embedding_pending": true,
        "summary_pending": true,
        "metadata_pending": true
    });
    for (length, keeps_store) in [(10, true), (280, false)] {
        let receipt = save_receipt_value(&json!({
            "id": "01234567-89ab-cdef-0123-456789abcdef",
            "path": format!("/scratch/{}", "p".repeat(length)),
            "status": "saved",
            "enrichment": enrichment,
            "store": {"scope": "project", "project": "repo", "db_path": "/home/me/.tachi/projects/repo/tachi-memory.db"}
        }));
        assert_eq!(receipt["enrichment"], enrichment, "{receipt}");
        assert_eq!(receipt.get("store").is_some(), keeps_store, "{receipt}");
    }
}
