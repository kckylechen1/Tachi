use rusqlite::Connection;
use std::collections::HashMap;
use std::time::Instant;

use crate::{
    db::search_fts_with_normalized_as_of_and_domain, error::MemoryError, namespace::Surface,
    recall_config::RecallConfig, scorer::tokenize,
};

use super::FtsExpansionGroupReceipt;

const MAX_SYMBOLIC_EXPANSION_TERMS: usize = 16;

fn push_unique(out: &mut Vec<String>, term: &str) {
    let term = term.trim().to_ascii_lowercase();
    if term.is_empty() || out.iter().any(|existing| existing == &term) {
        return;
    }
    out.push(term);
}

fn token_expansion_variants(token: &str) -> &'static [&'static [&'static str]] {
    match token {
        "mcp" => &[&["model", "context", "protocol"]],
        "llm" => &[&["language", "model"]],
        "rag" => &[&["retrieval", "augmented", "generation"]],
        "fts" => &[&["full", "text", "search"]],
        "rrf" => &[&["reciprocal", "rank", "fusion"]],
        "mmr" => &[&["maximal", "marginal", "relevance"], &["diversity"]],
        "ci" => &[&["workflow"], &["checks"], &["github", "actions"]],
        "pr" => &[&["pull", "request"]],
        "db" => &[&["database"], &["sqlite"]],
        "auth" => &[&["authentication"], &["authorization"]],
        "api" => &[&["endpoint"], &["interface"]],
        "cli" => &[&["command"], &["terminal"]],
        "repo" => &[&["repository"]],
        "vec" | "vector" => &[&["embedding"], &["semantic"]],
        "embedding" | "embeddings" => &[&["vector"], &["semantic"]],
        "semantic" => &[&["embedding"], &["vector"]],
        "recall" => &[&["retrieval"], &["search"]],
        "retrieval" => &[&["recall"], &["search"]],
        "upgrade" | "upgrades" => &[&["migration"], &["migrations"]],
        "migration" | "migrations" => &[&["upgrade"], &["upgrades"]],
        "revert" | "reverts" => &[&["rollback"], &["rolls", "back"]],
        "rollback" => &[&["revert"], &["rolls", "back"]],
        "bug" => &[&["error"], &["failure"], &["crash"]],
        "error" => &[&["bug"], &["failure"]],
        "failure" => &[&["error"], &["bug"]],
        "crash" => &[&["failure"], &["panic"]],
        "panic" => &[&["crash"], &["failure"]],
        _ => &[],
    }
}

fn phrase_expansion_variants(tokens: &[String]) -> Vec<String> {
    const PHRASES: &[(&[&str], &[&str])] = &[
        (&["model", "context", "protocol"], &["mcp"]),
        (&["language", "model"], &["llm"]),
        (&["retrieval", "augmented", "generation"], &["rag"]),
        (&["full", "text", "search"], &["fts"]),
        (&["reciprocal", "rank", "fusion"], &["rrf"]),
        (&["pull", "request"], &["pr"]),
        (&["github", "actions"], &["ci"]),
    ];

    let mut variants = Vec::new();
    for (phrase, replacement) in PHRASES {
        if phrase.len() > tokens.len() {
            continue;
        }
        for start in 0..=tokens.len() - phrase.len() {
            if phrase
                .iter()
                .enumerate()
                .all(|(idx, part)| tokens[start + idx] == *part)
            {
                let mut expanded =
                    Vec::with_capacity(tokens.len() - phrase.len() + replacement.len());
                expanded.extend(tokens[..start].iter().cloned());
                expanded.extend(replacement.iter().map(|part| (*part).to_string()));
                expanded.extend(tokens[start + phrase.len()..].iter().cloned());
                variants.push(expanded.join(" "));
            }
        }
    }
    variants
}

/// A technical name followed by a Han question can stand in for its subject.
/// Trailing keywords supplement an earlier question and keep the normal OR
/// fallback, as do questions that name more than one independent component.
fn mixed_technical_phrase(query: &str) -> Option<&str> {
    let last_word = query.rfind(|ch: char| ch.is_ascii_alphabetic())?;
    if !query[last_word + 1..].chars().any(is_cjk) {
        return None;
    }
    let mut runs = query
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !ch.is_ascii_whitespace())
        .filter(|part| part.bytes().any(|byte| byte.is_ascii_alphabetic()));
    let phrase = runs.next()?.trim();
    if runs.next().is_some() {
        return None;
    }
    let mut words = phrase.split_ascii_whitespace();
    ((2..=4).contains(&words.clone().count())
        && words.all(|word| word.len() >= 2 && word.bytes().any(|byte| byte.is_ascii_alphabetic())))
    .then_some(phrase)
}

fn expanded_fts_queries(query: &str, max_queries: usize, has_vector_hits: bool) -> Vec<String> {
    let tokens = tokenize(query);
    if tokens.is_empty() {
        return Vec::new();
    }
    let max_queries = max_queries.max(1);

    let mut queries = Vec::new();
    push_unique(&mut queries, query.trim());
    // Without vector hits the OR fallback already reserves room for both
    // whole ASCII words and Han pairs. Keep its complementary evidence.
    if has_vector_hits && queries.len() < max_queries {
        if let Some(phrase) = mixed_technical_phrase(query) {
            push_unique(&mut queries, phrase);
            if queries.len() == max_queries {
                return queries;
            }
        }
    }
    for (idx, token) in tokens.iter().enumerate() {
        for replacement in token_expansion_variants(token) {
            let mut expanded = Vec::with_capacity(tokens.len() + replacement.len());
            expanded.extend(tokens[..idx].iter().cloned());
            expanded.extend(replacement.iter().map(|part| (*part).to_string()));
            expanded.extend(tokens[idx + 1..].iter().cloned());
            push_unique(&mut queries, &expanded.join(" "));
            if queries.len() >= max_queries {
                return queries;
            }
        }
    }

    for variant in phrase_expansion_variants(&tokens) {
        push_unique(&mut queries, &variant);
        if queries.len() >= max_queries {
            break;
        }
    }

    queries
}

// Keep complete phrases, compound names and short queries intact. For long
// plain-English descriptions, distinct content words supply stronger evidence
// than matching several grammatical words in an unrelated note.
fn english_content_terms(query: &str, tokens: &[String], minimum: usize) -> Option<Vec<String>> {
    const FUNCTION_WORDS: &[&str] = &[
        "an", "and", "are", "as", "at", "be", "been", "by", "for", "from", "how", "in", "is", "of",
        "on", "or", "over", "that", "the", "these", "this", "those", "to", "under", "up", "was",
        "we", "were", "what", "when", "where", "which", "who", "why", "with",
    ];
    if !query.is_ascii()
        || tokens.len() <= minimum
        || query.contains(['"', '\'', '`', '_'])
        || query.contains("::")
        || query.as_bytes().windows(3).any(|span| {
            span[0].is_ascii_alphanumeric()
                && matches!(span[1], b'-' | b'/' | b'.')
                && span[2].is_ascii_alphanumeric()
        })
    {
        return None;
    }
    let mut preceding_capital = false;
    for word in query.split_ascii_whitespace() {
        let capital = word.as_bytes().first().is_some_and(u8::is_ascii_uppercase);
        if capital && preceding_capital {
            return None;
        }
        preceding_capital = capital;
    }
    let mut content = Vec::new();
    let mut removed = false;
    for word in tokens {
        if FUNCTION_WORDS.contains(&word.as_str()) {
            removed = true;
        } else if !content.contains(word) {
            content.push(word.clone());
        }
    }
    (removed && content.len() >= minimum).then_some(content)
}

fn fts_or_fallback_match_query(
    query: &str,
    max_terms: usize,
    has_vector_hits: bool,
) -> Option<String> {
    let max_terms = max_terms.max(1);
    if query.is_ascii() {
        if let Some(terms) = english_content_terms(query, &tokenize(query), max_terms) {
            return (max_terms >= 2).then(|| {
                terms
                    .into_iter()
                    .take(max_terms)
                    .map(|word| format!("{word}*"))
                    .collect::<Vec<_>>()
                    .join(" OR ")
            });
        }
    }
    let mut terms = Vec::new();
    let mut han_units = Vec::new();
    let mut han_pairs = Vec::new();
    let mut previous_han = None;
    let mut ascii = String::new();

    for ch in query.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() {
            ascii.push(ch.to_ascii_lowercase());
        } else {
            if ascii.len() >= 2 && terms.len() < max_terms {
                push_unique(&mut terms, &format!("{ascii}*"));
            }
            ascii.clear();
        }
        // With semantic candidates, preserve the calibrated hybrid query's
        // original token order and single-character Han evidence.
        if has_vector_hits {
            if terms.len() < max_terms && is_cjk(ch) {
                push_unique(&mut terms, &format!("\"{ch}\""));
            }
            if terms.len() == max_terms {
                break;
            }
            continue;
        }
        if is_cjk(ch) {
            if han_units.len() < max_terms {
                push_unique(&mut han_units, &format!("\"{ch}\""));
            }
            if let Some(prev) = previous_han {
                if han_pairs.len() < max_terms && prev != ch {
                    push_unique(&mut han_pairs, &format!("\"{prev}{ch}\""));
                }
            }
            previous_han = Some(ch);
        } else {
            previous_han = None;
        }
    }

    // In mixed queries, reserve the bounded fallback for whole technical
    // terms and contiguous Han pairs. Otherwise a long Han prefix exhausts
    // the budget and unrelated prose wins on scattered characters alone.
    // Pure Han and mixed queries without a pair retain tokenizer-unit recall.
    let han_terms = if terms.is_empty() || han_pairs.is_empty() {
        han_units
    } else {
        han_pairs
    };
    terms.extend(han_terms.into_iter().take(max_terms - terms.len()));
    (terms.len() >= 2).then(|| terms.join(" OR "))
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0x2CEB0..=0x2EBEF
            | 0x30000..=0x3134F
    )
}

pub(super) fn symbolic_query_with_expansion(query: &str) -> String {
    let tokens = tokenize(query);
    if tokens.is_empty() {
        return query.to_string();
    }

    // At least eight distinct remaining words still describe the object.
    let tokens = english_content_terms(query, &tokens, 8).unwrap_or(tokens);
    let mut terms = tokens.clone();
    for token in &tokens {
        for replacement in token_expansion_variants(token) {
            for part in *replacement {
                push_unique(&mut terms, part);
                if terms.len() >= tokens.len() + MAX_SYMBOLIC_EXPANSION_TERMS {
                    return terms.join(" ");
                }
            }
        }
    }
    for variant in phrase_expansion_variants(&tokens) {
        for part in tokenize(&variant) {
            push_unique(&mut terms, &part);
            if terms.len() >= tokens.len() + MAX_SYMBOLIC_EXPANSION_TERMS {
                return terms.join(" ");
            }
        }
    }
    terms.join(" ")
}

/// FTS scores plus the per-expansion-group receipts (#1097 S1). Aliased so the
/// signature stays under `clippy::type_complexity`; `None` groups means the
/// caller did not opt into sampling, not "zero groups ran".
type FtsScoresWithGroups = (HashMap<String, f64>, Option<Vec<FtsExpansionGroupReceipt>>);

/// Raw-`as_of` entry point: validates `as_of` itself, before the
/// empty-query return. Production hybrid search normalizes `as_of` once up
/// front (and is pinned to reject an unrepresentable instant by
/// `hybrid_search_rejects_sqlite_unrepresentable_as_of_*`), then calls
/// [`search_fts_with_expansion_normalized`] directly (audit B11).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn search_fts_with_expansion_config(
    conn: &Connection,
    query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    recall_config: &RecallConfig,
    sample: bool,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<FtsScoresWithGroups, MemoryError> {
    let as_of_utc = as_of
        .map(|instant| crate::db::normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    search_fts_with_expansion_normalized(
        conn,
        query,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc.as_deref(),
        recall_config,
        sample,
        surface,
        wiki_corpus_store,
    )
}

/// Expanded FTS for a caller that already holds a canonical,
/// SQLite-representable `as_of` (`normalize_sqlite_as_of`). The raw-`as_of`
/// test entry point above keeps its own validation, pinned by
/// `fts_expansion_rejects_sqlite_unrepresentable_as_of_before_empty_query`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn search_fts_with_expansion_normalized(
    conn: &Connection,
    query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    recall_config: &RecallConfig,
    sample: bool,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<FtsScoresWithGroups, MemoryError> {
    search_fts_with_expansion_normalized_and_domain(
        conn,
        query,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc,
        recall_config,
        sample,
        surface,
        wiki_corpus_store,
        None,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_fts_with_expansion_normalized_and_domain(
    conn: &Connection,
    query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    recall_config: &RecallConfig,
    sample: bool,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
    domain: Option<&str>,
    has_vector_hits: bool,
) -> Result<FtsScoresWithGroups, MemoryError> {
    let mut merged = HashMap::new();
    let mut groups: Option<Vec<FtsExpansionGroupReceipt>> = sample.then(Vec::new);
    for (idx, fts_query) in expanded_fts_queries(
        query,
        recall_config.max_expanded_fts_queries,
        has_vector_hits,
    )
    .into_iter()
    .enumerate()
    {
        let factor = if idx == 0 {
            1.0
        } else {
            recall_config.expanded_fts_score_factor
        };
        let group_start = sample.then(Instant::now);
        let group_hits = search_fts_with_normalized_as_of_and_domain(
            conn,
            &fts_query,
            true,
            limit,
            include_archived,
            include_superseded,
            path_prefix,
            as_of_utc,
            surface,
            wiki_corpus_store,
            domain,
        )?;
        let group_elapsed = group_start.map(|s| s.elapsed());
        let group_hit_count = group_hits.len();
        for (id, score) in group_hits {
            let adjusted = score * factor;
            merged
                .entry(id)
                .and_modify(|existing: &mut f64| *existing = existing.max(adjusted))
                .or_insert(adjusted);
        }
        if let (Some(elapsed), Some(buf)) = (group_elapsed, groups.as_mut()) {
            buf.push(FtsExpansionGroupReceipt {
                idx,
                is_fallback: false,
                elapsed,
                hit_count: group_hit_count,
            });
        }
    }
    if merged.is_empty() && recall_config.or_fallback_fts_score_factor > 0.0 {
        if let Some(or_query) = fts_or_fallback_match_query(
            query,
            recall_config.or_fallback_fts_max_terms,
            has_vector_hits,
        ) {
            let fallback_start = sample.then(Instant::now);
            let fallback_hits = search_fts_with_normalized_as_of_and_domain(
                conn,
                &or_query,
                false,
                limit,
                include_archived,
                include_superseded,
                path_prefix,
                as_of_utc,
                surface,
                wiki_corpus_store,
                domain,
            )?;
            let fallback_elapsed = fallback_start.map(|s| s.elapsed());
            let fallback_hit_count = fallback_hits.len();
            for (id, score) in fallback_hits {
                let adjusted = score * recall_config.or_fallback_fts_score_factor;
                merged
                    .entry(id)
                    .and_modify(|existing: &mut f64| *existing = existing.max(adjusted))
                    .or_insert(adjusted);
            }
            if let Some(elapsed) = fallback_elapsed {
                if let Some(groups_buf) = groups.as_mut() {
                    // `idx == 0` here is the original-query slot — we reuse
                    // it with `is_fallback = true` because the fallback
                    // query is a degenerated form of the original, not an
                    // expansion variant. The flag carries the distinction
                    // explicitly so a reader does not have to infer it.
                    groups_buf.push(FtsExpansionGroupReceipt {
                        idx: 0,
                        is_fallback: true,
                        elapsed,
                        hit_count: fallback_hit_count,
                    });
                }
            }
        }
    }
    Ok((merged, groups))
}
