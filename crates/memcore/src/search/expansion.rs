use rusqlite::{Connection, OptionalExtension};
use std::collections::HashMap;
use std::time::Instant;

use crate::{
    db::search_fts_with_normalized_as_of_and_domain,
    error::MemoryError,
    namespace::Surface,
    recall_config::RecallConfig,
    scorer::{tokenize, SymbolicQuery},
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

pub(crate) fn token_expansion_variants(token: &str) -> &'static [&'static [&'static str]] {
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

pub(super) fn expansion_groups(token: &str) -> impl Iterator<Item = &'static [&'static str]> {
    token_expansion_variants(token).iter().copied()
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

/// Leftmost longest match within a Han run. Keep multiword groups here
/// so e.g. 混合检索 cannot fall through to the shorter 检索.
fn engineering_concept(query: &str) -> Option<&'static str> {
    type Terms = HashMap<char, Vec<(&'static str, &'static str)>>;
    static TERMS: std::sync::LazyLock<Terms> = std::sync::LazyLock::new(|| {
        let mut terms = Terms::new();
        for line in include_str!("engineering-terms.txt").lines() {
            let (names, aliases) = line.split_once('=').expect("engineering term");
            for name in names.split('/') {
                terms
                    .entry(name.chars().next().expect("term name"))
                    .or_default()
                    .push((name, aliases));
            }
        }
        terms
    });
    let mut concept = None;
    let mut rest = query;
    while let Some(first) = rest.chars().next() {
        if let Some(&(name, aliases)) = TERMS
            .get(&first)
            .into_iter()
            .flatten()
            .filter(|(name, _)| rest.starts_with(name))
            .max_by_key(|(name, _)| name.len())
        {
            if concept
                .replace(aliases)
                .is_some_and(|prior| prior != aliases)
            {
                return None;
            }
            rest = &rest[name.len()..];
        } else {
            rest = &rest[first.len_utf8()..];
        }
    }
    concept
}

fn technical_translation(
    query: &str,
    config: &RecallConfig,
) -> Option<(String, Vec<&'static str>)> {
    let mut words = query
        .split(|ch: char| is_cjk(ch) || !ch.is_alphanumeric())
        .filter(|part| !part.is_empty());
    let anchor = words.next()?.to_ascii_lowercase();
    if words.next().is_some()
        || anchor.len() < 2
        || !anchor.is_ascii()
        || !anchor.bytes().any(|b| b.is_ascii_alphabetic())
        || !query.chars().any(is_cjk)
    {
        return None;
    }
    let aliases = engineering_concept(query)?
        .split('/')
        .filter(|a| a.bytes().all(|b| b.is_ascii_alphanumeric()))
        .collect::<Vec<_>>();
    // Existing expansions already represent the subject. A synonym of
    // that subject cannot supply a second independent concept.
    for &alias in &aliases {
        if alias == anchor
            || token_expansion_variants(&anchor)
                .iter()
                .any(|parts| parts.contains(&alias))
            || token_expansion_variants(alias)
                .iter()
                .any(|parts| parts.contains(&anchor.as_str()))
        {
            return None;
        }
    }
    // Short queries already accept single-term OR hits. Keep their pool intact.
    super::ranking::query_requires_pair_evidence(query, config).then_some((anchor, aliases))
}

pub(super) struct TranslatedPair {
    pub(super) id: String,
    pub(super) query: SymbolicQuery,
}

// A second row (even in a different alias group) makes the translation
// ambiguous. Probe at most two rows per group, then read the one possible
// winner once to confirm literal whole words with the symbolic tokenizer.
fn unique_translation(
    conn: &Connection,
    anchor: &str,
    aliases: &[&str],
    mut probe: impl FnMut(usize, &str) -> Result<HashMap<String, f64>, MemoryError>,
) -> Result<Option<(TranslatedPair, f64)>, MemoryError> {
    let mut candidate = None;
    let mut matches = Vec::new();
    for (offset, alias) in aliases.iter().enumerate() {
        // Both operands are restricted to ASCII alphanumerics above.
        let pair = format!(r#""{anchor}" AND "{alias}""#);
        let expression = format!("summary : ({pair}) OR text : ({pair})");
        for (id, score) in probe(offset, &expression)? {
            if candidate.as_ref().is_some_and(|prior| prior != &id) {
                return Ok(None);
            }
            candidate = Some(id);
            matches.push((alias, score));
        }
    }
    let Some(id) = candidate else { return Ok(None) };
    let mut stmt = conn.prepare_cached("SELECT summary, text FROM memories WHERE id = ?1")?;
    let fields = stmt
        .query_row([&id], |row| {
            Ok([row.get::<_, String>(0)?, row.get::<_, String>(1)?])
        })
        .optional()?;
    let Some(fields) = fields else {
        return Ok(None);
    };
    let best = matches
        .into_iter()
        .filter_map(|(alias, score)| {
            let query = SymbolicQuery::new(&format!("{anchor} {alias}"));
            let exact = fields
                .iter()
                .any(|field| query.score_fields(&[field], [], []) == 1.0);
            (exact && score.is_finite() && score > 0.0).then_some((query, score))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1));
    Ok(best.map(|(query, score)| (TranslatedPair { id, query }, score)))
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

fn fts_or_fallback_match_query(
    query: &str,
    max_terms: usize,
    has_vector_hits: bool,
) -> Option<String> {
    let max_terms = max_terms.max(1);
    let mut terms = Vec::new();
    let mut han_units = Vec::new();
    let mut han_pairs = Vec::new();
    let mut previous_han = None;
    let mut ascii = String::new();
    // One-character identifiers such as #7 are still constraints even
    // though they are too short for a standalone FTS prefix.
    let mut has_short_term = false;

    for ch in query.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() {
            ascii.push(ch.to_ascii_lowercase());
        } else {
            has_short_term |= ascii.len() == 1;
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

    // A phrase for a lone acronym can reach an English-only entry. With
    // other technical terms or an ID, a broad alias on its own can instead
    // displace specific matches. Never take a slot from an existing Han pair.
    if !has_short_term
        && terms.len() == 1
        && !han_pairs.is_empty()
        && terms.len() + han_pairs.len() < max_terms
    {
        let token = terms[0].trim_end_matches('*');
        if let Some(parts) = expansion_groups(token).find(|parts| parts.len() > 1) {
            terms.push(format!("\"{}\"", parts.join(" ")));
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

/// Focused FTS fallback for the ASCII technical subject of a mixed CJK + ASCII
/// query, preventing a dense pool of Chinese phrasing matches from evicting
/// every non-CJK technical record under `LIMIT`. Multi-term ASCII subjects stay
/// conjunctive so partial noise cannot bypass explicit co-occurrence.
fn fts_mixed_ascii_subject_query(query: &str) -> Option<String> {
    if !query.chars().any(is_cjk) {
        return None;
    }
    let subject_query = crate::scorer::strip_query_release_versions(query);
    let mut ascii_terms = Vec::new();
    let mut ascii = String::new();
    let mut has_short_term = false;
    for ch in subject_query.chars().chain(std::iter::once(' ')) {
        if ch.is_ascii_alphanumeric() {
            ascii.push(ch.to_ascii_lowercase());
        } else {
            has_short_term |= ascii.len() == 1;
            if ascii.len() >= 2 {
                push_unique(&mut ascii_terms, &format!("{ascii}*"));
            }
            ascii.clear();
        }
    }
    if ascii_terms.is_empty() || ascii_terms.len() > 4 {
        return None;
    }
    if ascii_terms.len() == 1 {
        let mut expr = ascii_terms[0].clone();
        if !has_short_term {
            let token = expr.trim_end_matches('*');
            if let Some(parts) = expansion_groups(token).find(|parts| parts.len() > 1) {
                expr = format!("{expr} OR \"{}\"", parts.join(" "));
            }
        }
        return Some(expr);
    }
    if has_short_term {
        return None;
    }
    Some(ascii_terms.join(" "))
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
#[cfg(test)]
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
    let result = search_fts_with_expansion_normalized_and_domain(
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
    )?;
    Ok((result.scores, result.groups))
}

#[derive(Default)]
pub(super) struct ExpandedFts {
    pub(super) scores: HashMap<String, f64>,
    pub(super) groups: Option<Vec<FtsExpansionGroupReceipt>>,
    pub(super) translated: Option<TranslatedPair>,
}

impl ExpandedFts {
    fn merge(&mut self, id: String, score: f64) {
        self.scores
            .entry(id)
            .and_modify(|prior| *prior = prior.max(score))
            .or_insert(score);
    }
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
    domain: Option<&[String]>,
    has_vector_hits: bool,
) -> Result<ExpandedFts, MemoryError> {
    let mut result = ExpandedFts::default();
    let mut groups: Option<Vec<FtsExpansionGroupReceipt>> = sample.then(Vec::new);
    let mut run_group = |idx: usize,
                         fts_query: &str,
                         simple: bool,
                         is_fallback: bool,
                         group_limit: usize|
     -> Result<HashMap<String, f64>, MemoryError> {
        let group_start = sample.then(Instant::now);
        let group_hits = search_fts_with_normalized_as_of_and_domain(
            conn,
            fts_query,
            simple,
            group_limit,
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
        if let (Some(elapsed), Some(buf)) = (group_elapsed, groups.as_mut()) {
            buf.push(FtsExpansionGroupReceipt {
                idx,
                is_fallback,
                elapsed,
                hit_count: group_hit_count,
            });
        }
        Ok(group_hits)
    };
    let queries = expanded_fts_queries(
        query,
        recall_config.max_expanded_fts_queries,
        has_vector_hits,
    );
    for (idx, fts_query) in queries.iter().enumerate() {
        let factor = if idx == 0 {
            1.0
        } else {
            recall_config.expanded_fts_score_factor
        };
        for (id, score) in run_group(idx, fts_query, true, false, limit)? {
            result.merge(id, score * factor);
        }
    }
    let fallback_enabled = recall_config.or_fallback_fts_score_factor > 0.0;
    if !result.scores.is_empty() || !fallback_enabled {
        return Ok(ExpandedFts { groups, ..result });
    }
    let or_query = fts_or_fallback_match_query(
        query,
        recall_config.or_fallback_fts_max_terms,
        has_vector_hits,
    );
    if let Some(or_query_str) = &or_query {
        // Ordinary variants own the budget first. Only use spare slots on
        // a lexical miss, before broadening to the usual OR fallback.
        let remaining = recall_config
            .max_expanded_fts_queries
            .saturating_sub(queries.len());
        let factor = recall_config.expanded_fts_score_factor;
        if !has_vector_hits && limit >= 2 && remaining > 0 && factor.is_finite() && factor > 0.0 {
            if let Some((anchor, aliases)) = technical_translation(query, recall_config)
                .filter(|(_, aliases)| aliases.len() <= remaining)
            {
                if let Some((pair, score)) =
                    unique_translation(conn, &anchor, &aliases, |offset, expression| {
                        run_group(queries.len() + offset, expression, false, false, 2)
                    })?
                {
                    result.merge(pair.id.clone(), score * factor);
                    result.translated = Some(pair);
                }
            }
        }
        // Keep the ordinary OR pool even when a unique translation survives.
        for (id, score) in run_group(0, or_query_str, false, true, limit)? {
            result.merge(id, score * recall_config.or_fallback_fts_score_factor);
        }
    }
    let saturated_or_fallback = result.scores.len() >= limit;
    if let Some(subject_query) = fts_mixed_ascii_subject_query(query)
        .filter(|subject| or_query.as_deref() != Some(subject.as_str()))
    {
        let subject_omitted_from_or = has_vector_hits
            && result.scores.len() >= recall_config.or_fallback_fts_max_terms
            && !or_query
                .as_deref()
                .unwrap_or("")
                .contains(subject_query.as_str());
        if saturated_or_fallback || subject_omitted_from_or {
            let rescue_limit = (limit / 4).max(2).min(limit);
            let subject_hits = run_group(1, &subject_query, false, true, rescue_limit)?;
            let subject_factor = result
                .scores
                .values()
                .copied()
                .filter(|score| score.is_finite() && *score > 0.0)
                .reduce(f64::min)
                .map_or(recall_config.or_fallback_fts_score_factor * 0.95, |min| {
                    min * 0.5
                });
            for (id, score) in subject_hits {
                result.scores.entry(id).or_insert(score * subject_factor);
            }
        }
    }
    Ok(ExpandedFts { groups, ..result })
}
