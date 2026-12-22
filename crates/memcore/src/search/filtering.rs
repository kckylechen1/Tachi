use jiff::Timestamp;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use crate::types::{MemoryEntry, SearchResult};

/// Recheck provenance before ranking, including graph-injected summaries.
/// A source archived by its own distillation is expected. A different
/// successor, withdrawal or in-place correction invalidates the synthesis.
/// Older outputs without content digests still get the lifecycle check.
pub(super) fn stale_distills<'a>(
    conn: &rusqlite::Connection,
    entries: impl Iterator<Item = &'a MemoryEntry>,
) -> Result<HashSet<String>, crate::error::MemoryError> {
    let mut stale = HashSet::new();
    let mut statement = None;
    for entry in entries.filter(|e| e.is_foundry_distill()) {
        let Some(ids) = entry
            .metadata
            .get("source_memory_ids")
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        let digests = entry.metadata.get("source_content_sha256");
        let stmt =
            match &mut statement {
                Some(stmt) => stmt,
                None => statement.insert(conn.prepare(
                    "SELECT archived, superseded_by, path, topic, summary, text FROM memories WHERE id = ?1",
                )?),
            };
        for source in ids {
            let Some(id) = source.as_str() else {
                stale.insert(entry.id.clone());
                break;
            };
            let mut rows = stmt.query([id])?;
            let valid = if let Some(row) = rows.next()? {
                let successor: Option<String> = row.get(1)?;
                let archived: bool = row.get(0)?;
                let lifecycle_valid = match successor.as_deref() {
                    Some(target) if !target.is_empty() => target == entry.id && archived,
                    _ => !archived,
                };
                if let Some(map) = digests {
                    let fields: [String; 4] = [row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?];
                    let digest =
                        MemoryEntry::distill_fields_digest(fields.each_ref().map(String::as_str));
                    lifecycle_valid && map.get(id).and_then(|v| v.as_str()) == Some(digest.as_str())
                } else {
                    lifecycle_valid
                }
            } else {
                false
            };
            if !valid {
                stale.insert(entry.id.clone());
                break;
            }
        }
    }
    Ok(stale)
}

/// `admin`-gated (kckylechen1/Sigil#1585 review): this crate's sole caller
/// (`search::include_superseded_env_override_active`'s admin arm) is itself
/// admin-only, so under `not(admin)` this would otherwise be dead code.
#[cfg(feature = "admin")]
pub(super) fn env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key).ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("on")
    )
}

fn parse_utc_timestamp(ts: &str) -> Option<Timestamp> {
    let raw = ts.trim();
    if raw.is_empty() {
        return None;
    }
    Timestamp::from_str(raw).ok()
}

pub(super) fn valid_at(entry: &MemoryEntry, as_of: Option<&str>) -> bool {
    let Some(as_of) = as_of else {
        return true;
    };
    let valid_from = if entry.valid_from.trim().is_empty() {
        entry.timestamp.as_str()
    } else {
        entry.valid_from.as_str()
    };
    let Some(as_of_dt) = parse_utc_timestamp(as_of) else {
        return false;
    };

    let starts_before_as_of = parse_utc_timestamp(valid_from)
        .map(|valid_from_dt| valid_from_dt <= as_of_dt)
        .unwrap_or_else(|| valid_from <= as_of);
    let ends_after_as_of = entry
        .valid_until
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|until| {
            parse_utc_timestamp(until)
                .map(|until_dt| until_dt > as_of_dt)
                .unwrap_or_else(|| until > as_of)
        })
        .unwrap_or(true);

    starts_before_as_of && ends_after_as_of
}

pub(super) fn newest_by_shared_entity(entries: &HashMap<String, &MemoryEntry>) -> HashSet<String> {
    let mut by_entity: HashMap<&str, Vec<&MemoryEntry>> = HashMap::new();
    for entry in entries.values() {
        for entity in &entry.entities {
            let entity = entity.trim();
            if !entity.is_empty() {
                by_entity.entry(entity).or_default().push(*entry);
            }
        }
    }

    by_entity
        .into_values()
        .filter(|items| items.len() > 1)
        .filter_map(|items| {
            items
                .into_iter()
                // Pick the newest by parsed instant, tie-broken by id, so an
                // exact-time tie boosts the same target run to run (tachi#718);
                // HashMap order fed this before, and a lexical timestamp compare
                // would mis-order mixed formats (CP2). `max_by_key` evaluates the
                // key once per element — no per-comparison parse.
                // tachi#2126: prefer semantic validity start when present so
                // knowledge-update / preference recall boosts the current fact
                // over an older overlapping one. Fall back to write timestamp
                // when valid_from is empty (same as pre-#2126 behavior).
                .max_by_key(|entry| {
                    let freshness = if entry.valid_from.trim().is_empty() {
                        entry.timestamp.as_str()
                    } else {
                        entry.valid_from.as_str()
                    };
                    (
                        crate::scorer::timestamp_epoch_millis(freshness),
                        entry.id.clone(),
                    )
                })
                .map(|entry| entry.id.clone())
        })
        .collect()
}

fn metadata_bool(entry: &MemoryEntry, key: &str) -> bool {
    entry
        .metadata
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn is_sft_training_entry(entry: &MemoryEntry) -> bool {
    metadata_bool(entry, "training_sample")
        || entry.path.starts_with("/sft/")
        || entry.topic.eq_ignore_ascii_case("sft-memory")
}

fn is_openclaw_low_signal_entry(entry: &MemoryEntry) -> bool {
    entry.path == "/openclaw/legacy"
        || entry.path.contains("/unnamed")
        || entry.topic.trim().is_empty() && entry.path.starts_with("/openclaw/")
}

/// `bypass_wiki_lifecycle_gate` mirrors [`super::SearchOptions::bypass_wiki_lifecycle_gate`]
/// — see its doc comment for why the Wiki search leg is the sole intended
/// `true` caller (it already applies its own `requested_lifecycle`-scoped
/// gate downstream, including the explicit drafts-browsing escape hatch).
pub(super) fn is_search_noise_entry(
    entry: &MemoryEntry,
    path_prefix: Option<&str>,
    bypass_wiki_lifecycle_gate: bool,
    include_test: bool,
) -> bool {
    crate::namespace::is_namespace_search_noise_with_test_policy(entry, path_prefix, include_test)
        || (!bypass_wiki_lifecycle_gate
            && crate::namespace::is_non_default_retrievable_wiki_row(entry))
}

/// Path-scoped quality multipliers (tachi#708 Phase D / ops-audit same-store).
///
/// Wiki ×1.15 and guide ×1.12 apply only when the search is scoped to that
/// bucket via `path_prefix`. Unscoped mixed search (`path_prefix = None`) keeps
/// them at 1.0 so older wiki/roadmap pages do not systematically bury fresh
/// project decisions (ops-audit rank-dilution / adjacent-wiki shapes).
pub(super) fn quality_multiplier(entry: &MemoryEntry, path_prefix: Option<&str>) -> f64 {
    let wiki_scoped = path_prefix.is_some_and(|p| p == "/wiki" || p.starts_with("/wiki/"));
    let guide_scoped = path_prefix.is_some_and(|p| p == "/guide" || p.starts_with("/guide/"));

    let base = if is_sft_training_entry(entry) {
        0.45
    } else if is_openclaw_low_signal_entry(entry) {
        0.55
    } else if entry.is_foundry_distill() {
        0.75
    } else if entry.is_wiki() {
        if wiki_scoped {
            1.15
        } else {
            1.0
        }
    } else if entry.is_guide() {
        if guide_scoped {
            1.12
        } else {
            1.0
        }
    } else if entry.is_kanban() || entry.is_handoff() {
        0.65
    } else {
        1.0
    };
    // High-importance entries get a floor of 1.0 so they aren't suppressed,
    // but foundry_distill and SFT training examples stay penalized regardless
    // of importance. Training examples are useful references when explicitly
    // scoped, but they should not crowd out distilled operational memory.
    if entry.importance >= 0.9
        && base < 1.0
        && !entry.is_foundry_distill()
        && !is_sft_training_entry(entry)
        && !is_openclaw_low_signal_entry(entry)
    {
        1.0
    } else {
        base
    }
}

pub(super) fn normalized_seed_weights(results: &[SearchResult]) -> HashMap<String, f64> {
    let max_score = results
        .iter()
        .map(|result| result.score.final_score)
        .filter(|score| score.is_finite() && *score > 0.0)
        .fold(0.0_f64, f64::max);

    results
        .iter()
        .map(|result| {
            let weight = if max_score > 0.0 {
                result.score.final_score / max_score
            } else {
                1.0
            };
            (result.entry.id.clone(), weight.clamp(0.05, 1.0))
        })
        .collect()
}

#[cfg(test)]
mod ingest_validity_tests {
    use super::*;
    use crate::temporal_normalize::resolve_ingest_validity_from_source;

    fn ingested_entry(id: &str, text: &str, timestamp: &str) -> MemoryEntry {
        let validity =
            resolve_ingest_validity_from_source(None, None, text, parse_utc_timestamp(timestamp));
        serde_json::from_value(serde_json::json!({
            "id": id,
            "text": text,
            "timestamp": timestamp,
            "valid_from": validity.valid_from.unwrap_or_else(|| timestamp.to_string()),
            "valid_until": validity.valid_until,
            "entities": ["Tachi"]
        }))
        .expect("memory fixture")
    }

    #[test]
    fn referenced_old_date_does_not_invert_entity_freshness() {
        let older = ingested_entry(
            "older-note",
            "Tachi rollback is still pending.",
            "2026-10-30T12:00:00.000Z",
        );
        let newer = ingested_entry(
            "newer-note",
            "Tachi rollback is complete; root cause was the incident on 2026-10-25.",
            "2026-10-31T12:00:00.000Z",
        );
        let entries = HashMap::from([(older.id.clone(), &older), (newer.id.clone(), &newer)]);
        assert_eq!(
            newest_by_shared_entity(&entries),
            HashSet::from([newer.id.clone()])
        );
        assert!(!valid_at(&newer, Some("2026-10-26T00:00:00.000Z")));
        assert!(valid_at(&newer, Some("2026-10-31T12:00:00.000Z")));
    }
}
