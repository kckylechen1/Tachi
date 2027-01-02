//! Candidate collection for hybrid search.

use rusqlite::{types::Value, Connection};
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use crate::{
    db::{
        escape_like_pattern, fetch_by_ids_with_vector_table,
        search_symbolic_candidates_with_relevance_and_domain, search_vec_with_domains,
        wiki_corpus_store_sql_splice, RecallTables,
    },
    error::MemoryError,
    namespace::surface_sql_splice,
    recall_config::TypoFallbackConfig,
    types::MemoryEntry,
};

use super::{
    expansion::search_fts_with_expansion_normalized_and_domain,
    ranking::{NormalPoolEvidence, SymbolicEvidenceQuery},
    recall_config, CandidatePhaseReceipt, ChannelPhaseReceipt, SearchOptions,
    TypoFallbackAttribution, TypoFallbackPhaseReceipt,
};

const SYMBOLIC_CANDIDATE_MULTIPLIER: usize = 10;

pub(super) struct CandidateSet {
    /// Optional-table presence probed at the start of this search.
    pub(super) tables: RecallTables,
    pub(super) vec_scores: HashMap<String, f64>,
    pub(super) fts_scores: HashMap<String, f64>,
    pub(super) typo_scores: HashMap<String, f64>,
    pub(super) typo_candidate_ids: HashSet<String>,
    pub(super) typo_attribution: TypoFallbackAttribution,
    pub(super) exact_id: Option<String>,
    pub(super) candidate_ids: Vec<String>,
    /// `None` is the normal hot path: no observer map, candidate-ID clone, or
    /// symbolic membership scan is performed unless the caller explicitly
    /// asks for bounded normal-leg coverage evidence. Typo fallback membership
    /// travels separately through `typo_candidate_ids` and #1447 attribution.
    pub(super) observed_evidence: Option<HashMap<String, super::CandidateLegEvidence>>,
    /// Every row of `candidate_ids`, already fetched by the typo-fallback
    /// activation gate (normal pool) and the typo prefilter (typo-only rows),
    /// with the same filters and embedding shape the bulk fetch uses. `None`
    /// when the query was not typo-eligible and the gate never fetched.
    pub(super) prefetched: Option<PrefetchedCandidates>,
}

/// Candidate rows and derived evidence the typo-fallback gate already read,
/// handed on so the bulk fetch and the rank phase do not read them again
/// (audit B4).
pub(super) struct PrefetchedCandidates {
    pub(super) entries: HashMap<String, MemoryEntry>,
    pub(super) normal_pool: NormalPoolEvidence,
}

struct TypoFallbackCandidates {
    scores: HashMap<String, f64>,
    candidate_ids: HashSet<String>,
    attribution: TypoFallbackAttribution,
    receipt: Option<TypoFallbackPhaseReceipt>,
    prefetched: Option<PrefetchedCandidates>,
}

impl TypoFallbackCandidates {
    fn not_activated(prefetched: Option<PrefetchedCandidates>) -> Self {
        Self {
            scores: HashMap::new(),
            candidate_ids: HashSet::new(),
            attribution: TypoFallbackAttribution::default(),
            receipt: None,
            prefetched,
        }
    }
}

/// [`collect_candidates_for_search`] with the query-constant inputs derived
/// here, for tests that drive candidate collection on its own.
#[cfg(test)]
pub(super) fn collect_candidates(
    conn: &Connection,
    query: &str,
    opts: &SearchOptions,
    include_superseded: bool,
    as_of_utc: Option<&str>,
    sample: bool,
    observed_ids: Option<&[String]>,
) -> Result<(CandidateSet, Option<CandidatePhaseReceipt>), MemoryError> {
    collect_candidates_for_search(
        conn,
        query,
        &mut SymbolicEvidenceQuery::new(query, opts),
        opts,
        include_superseded,
        as_of_utc,
        sample,
        observed_ids,
        super::ranking_reads_entry_vectors(opts),
    )
}

/// `as_of_utc` must already be normalized by the caller
/// (`normalize_sqlite_as_of`).
///
/// `embed_rows` is whether candidate rows are fetched with their embeddings
/// (see [`super::ranking_reads_entry_vectors`]); it only matters when
/// `memories_vec` exists.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_candidates_for_search(
    conn: &Connection,
    query: &str,
    symbolic: &mut SymbolicEvidenceQuery,
    opts: &SearchOptions,
    include_superseded: bool,
    as_of_utc: Option<&str>,
    sample: bool,
    observed_ids: Option<&[String]>,
    embed_rows: bool,
) -> Result<(CandidateSet, Option<CandidatePhaseReceipt>), MemoryError> {
    let n = opts.candidates_per_channel;
    let phase_start = sample.then(Instant::now);
    // One presence probe per search for the optional recall tables, shared by
    // the symbolic leg, the typo fallback and the caller's bulk fetch
    // (`CandidateSet::tables`) instead of one `sqlite_master` probe per
    // helper (audit B11).
    let tables = RecallTables::probe(conn);

    // ── Vector KNN ───────────────────────────────────────────────────────────
    // Report an inactive channel as None. A literal lookup requires no
    // generated or caller-supplied vector.
    let vec_start = sample.then(Instant::now);
    let use_vector = opts.vec_available && !symbolic.is_number_reference();
    let mut vec_scores = if use_vector {
        if let Some(qv) = &opts.query_vec {
            search_vec_with_domains(
                conn,
                qv,
                n,
                opts.include_archived,
                include_superseded,
                opts.path_prefix.as_deref(),
                as_of_utc,
                opts.surface,
                opts.wiki_corpus_store,
                opts.domain_names(),
            )?
        } else {
            HashMap::new()
        }
    } else {
        HashMap::new()
    };
    apply_raw_vector_similarity_floor(conn, &mut vec_scores, recall_config(opts))?;
    let vec_receipt = if use_vector && opts.query_vec.is_some() {
        vec_start.map(|s| ChannelPhaseReceipt {
            elapsed: s.elapsed(),
            candidate_count: vec_scores.len(),
        })
    } else {
        None
    };

    // ── FTS + expansion + OR-fallback ────────────────────────────────────────
    // Per #1097 D3 each executed FTS group (the original query at idx 0, each
    // expanded variant at idx > 0, and the OR-fallback that fires only when
    // `merged.is_empty()`) gets its own `Instant`. Without per-group timing
    // a "FTS slow" report could not distinguish a noisy expanded variant
    // from the original query — and could not give a bounded follow-up.
    // `as_of_utc` is already normalized, so the FTS leg does not repeat the
    // `julianday` preflight (audit B11).
    // FTS drops '#' and can expand the remaining digits to a prefix. Such
    // matches must not become retrieval or access evidence for the literal.
    let (fts_scores, fts_groups) = if symbolic.is_number_reference() {
        (HashMap::new(), sample.then(Vec::new))
    } else {
        let fts = search_fts_with_expansion_normalized_and_domain(
            conn,
            query,
            n,
            opts.include_archived,
            include_superseded,
            opts.path_prefix.as_deref(),
            as_of_utc,
            recall_config(opts),
            sample,
            opts.surface,
            opts.wiki_corpus_store,
            opts.domain_names(),
            !vec_scores.is_empty(),
        )?;
        symbolic.translated = fts.translated;
        symbolic.translated_multi = fts.translated_multi;
        (fts.scores, fts.groups)
    };
    let fts_candidate_count = fts_scores.len();

    // ── Symbolic bag-of-words ────────────────────────────────────────────────
    // FTS5 can miss hyphenated slugs, exact ids, and short technical tokens
    // (`clean-cli`, `dry-run`, `RECALL_PROBE_*`). Pull a bounded lexical set so
    // symbolic scoring can add candidates instead of merely re-ranking FTS/vec.
    let symbolic_start = sample.then(Instant::now);
    let symbolic_candidate_ids = search_symbolic_candidates_with_relevance_and_domain(
        conn,
        query,
        symbolic.expanded_text(),
        n.saturating_mul(SYMBOLIC_CANDIDATE_MULTIPLIER)
            .max(opts.top_k),
        opts.include_archived,
        include_superseded,
        opts.path_prefix.as_deref(),
        as_of_utc,
        opts.surface,
        opts.wiki_corpus_store,
        tables.symbolic_fts,
        opts.domain_names(),
    )?;
    let symbolic_elapsed = symbolic_start.map(|s| s.elapsed());
    let symbolic_candidate_count = symbolic_candidate_ids.len();

    let exact_id = exact_memory_id_query(query);
    let mut normal_candidate_ids = vec_scores
        .keys()
        .chain(fts_scores.keys())
        .chain(symbolic_candidate_ids.iter())
        .chain(exact_id.as_ref())
        .cloned()
        .collect::<HashSet<_>>();
    let mut normal_candidate_ids = normal_candidate_ids.drain().collect::<Vec<_>>();
    normal_candidate_ids.sort();
    let typo = collect_typo_fallback_candidates(
        conn,
        query,
        symbolic,
        opts,
        include_superseded,
        as_of_utc,
        tables.vector && embed_rows,
        tables.symbolic_fts,
        &vec_scores,
        &fts_scores,
        &normal_candidate_ids,
        exact_id.as_deref(),
        sample,
    )?;
    let TypoFallbackCandidates {
        scores: typo_scores,
        candidate_ids: typo_candidate_ids,
        attribution: typo_attribution,
        receipt: typo_receipt,
        prefetched,
    } = typo;
    // Explicit type: the receipt below calls `candidate_ids.len()` inside a
    // closure, and method resolution can't wait for the `CandidateSet` literal
    // at the end of the function to pin the element type down. Matches
    // `CandidateSet::candidate_ids` exactly.
    let candidate_ids: Vec<String> = vec_scores
        .keys()
        .chain(fts_scores.keys())
        .chain(symbolic_candidate_ids.iter())
        .chain(exact_id.as_ref())
        .chain(typo_candidate_ids.iter())
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let observed_evidence = observed_ids.map(|ids| {
        ids.iter()
            .map(|id| {
                (
                    id.clone(),
                    super::CandidateLegEvidence {
                        vector: vec_scores.contains_key(id),
                        fts: fts_scores.contains_key(id),
                        symbolic: symbolic_candidate_ids.contains(id),
                        exact_id: exact_id.as_deref() == Some(id.as_str()),
                    },
                )
            })
            .collect()
    });

    let receipt = phase_start.map(|s| CandidatePhaseReceipt {
        total_elapsed: s.elapsed(),
        vec_available: opts.vec_available,
        vec: vec_receipt,
        fts_groups: fts_groups.unwrap_or_default(),
        fts_candidate_count,
        symbolic: ChannelPhaseReceipt {
            elapsed: symbolic_elapsed.unwrap_or_default(),
            candidate_count: symbolic_candidate_count,
        },
        typo_fallback: typo_receipt,
        merged_candidate_count: candidate_ids.len(),
    });

    Ok((
        CandidateSet {
            tables,
            vec_scores,
            fts_scores,
            typo_scores,
            typo_candidate_ids,
            typo_attribution,
            exact_id,
            candidate_ids,
            observed_evidence,
            prefetched,
        },
        receipt,
    ))
}

/// `fetch_embeddings` is the bulk fetch's embedding shape (`memories_vec`
/// exists and rows are fetched with vectors), so the rows fetched here can
/// stand in for it.
#[allow(clippy::too_many_arguments)]
fn collect_typo_fallback_candidates(
    conn: &Connection,
    query: &str,
    symbolic: &SymbolicEvidenceQuery,
    opts: &SearchOptions,
    include_superseded: bool,
    as_of_utc: Option<&str>,
    fetch_embeddings: bool,
    symbolic_fts_table: bool,
    vec_scores: &HashMap<String, f64>,
    fts_scores: &HashMap<String, f64>,
    normal_candidate_ids: &[String],
    exact_id: Option<&str>,
    sample: bool,
) -> Result<TypoFallbackCandidates, MemoryError> {
    let config = &recall_config(opts).typo_fallback;
    let Some(query_terms) = eligible_typo_query_terms(query, config) else {
        return Ok(TypoFallbackCandidates::not_activated(None));
    };
    // Activation deliberately evaluates normal candidates with the same
    // retrieval-evidence predicate used after the final fetch/rank boundary.
    // Do not replace this with independent per-leg thresholds: weak
    // FTS/symbolic/vector rows can otherwise suppress fallback and then be
    // discarded by that later predicate. This fetch stays behind the typo
    // query eligibility gate, so the normal hot path remains allocation/I/O
    // unchanged. It uses the bulk fetch's exact filters and embedding shape,
    // so its rows, symbolic scores and supersession state are handed on
    // instead of being read and derived a second time (audit B4).
    let mut normal_candidate_entries = fetch_by_ids_with_vector_table(
        conn,
        normal_candidate_ids,
        opts.include_archived,
        false,
        fetch_embeddings,
        opts.domain_names(),
    )?;
    let (has_normal_evidence, normal_pool) =
        super::ranking::normal_candidates_have_final_retrieval_evidence(
            conn,
            symbolic,
            opts,
            super::ranking::NormalCandidateEligibility {
                entries: &normal_candidate_entries,
                vec_scores,
                fts_scores,
                exact_id,
            },
            include_superseded,
            as_of_utc,
        )?;
    if has_normal_evidence {
        return Ok(TypoFallbackCandidates::not_activated(Some(
            PrefetchedCandidates {
                entries: normal_candidate_entries,
                normal_pool,
            },
        )));
    }

    let started = Instant::now();
    let prefilter_ids = typo_prefilter_ids(
        conn,
        &query_terms,
        opts,
        include_superseded,
        as_of_utc,
        config,
        symbolic_fts_table,
    )?;
    let prefilter_candidate_count = prefilter_ids.len();
    // A typo match is independent retrieval evidence, not merely a source of
    // new IDs. Re-score prefiltered rows even when a weak vector leg already
    // contributed the same ID; otherwise a candidate can suppress fallback
    // and then be removed by the vector-only evidence floor.
    let mut entries = fetch_by_ids_with_vector_table(
        conn,
        &prefilter_ids,
        opts.include_archived,
        false,
        fetch_embeddings,
        opts.domain_names(),
    )?;
    let compared_candidate_count = entries.len();
    let mut token_comparison_count = 0usize;
    let mut edit_cell_count = 0usize;
    let mut accepted = entries
        .values()
        .filter_map(|entry| {
            typo_candidate_similarity(
                &query_terms,
                entry,
                config,
                &mut token_comparison_count,
                &mut edit_cell_count,
            )
            .map(|score| (entry.id.clone(), score * config.symbolic_score_factor))
        })
        .collect::<Vec<_>>();
    accepted.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    accepted.truncate(config.max_candidates);
    let typo_scores = accepted.into_iter().collect::<HashMap<_, _>>();
    let typo_candidate_ids = typo_scores.keys().cloned().collect::<HashSet<_>>();
    let attribution = TypoFallbackAttribution {
        activated: true,
        prefilter_candidate_count,
        compared_candidate_count,
        token_comparison_count,
        edit_cell_count,
        contributed_candidate_count: typo_candidate_ids.len(),
    };
    let receipt = sample.then(|| TypoFallbackPhaseReceipt {
        elapsed: started.elapsed(),
        prefilter_candidate_count,
        compared_candidate_count,
        token_comparison_count,
        edit_cell_count,
        contributed_candidate_count: typo_candidate_ids.len(),
    });
    // The bulk fetch would read exactly the normal pool plus the accepted typo
    // rows; the prefilter fetch used the same filters, so those rows are
    // already here.
    for id in &typo_candidate_ids {
        if !normal_candidate_entries.contains_key(id) {
            if let Some(entry) = entries.remove(id) {
                normal_candidate_entries.insert(id.clone(), entry);
            }
        }
    }
    Ok(TypoFallbackCandidates {
        scores: typo_scores,
        candidate_ids: typo_candidate_ids,
        attribution,
        receipt,
        prefetched: Some(PrefetchedCandidates {
            entries: normal_candidate_entries,
            normal_pool,
        }),
    })
}

fn eligible_typo_query_terms(query: &str, config: &TypoFallbackConfig) -> Option<Vec<String>> {
    if !config.enabled || config.symbolic_score_factor <= 0.0 {
        return None;
    }
    let terms = query
        .split_whitespace()
        .map(|term| term.to_ascii_lowercase())
        .collect::<Vec<_>>();
    if !(config.min_query_terms..=config.max_query_terms).contains(&terms.len()) {
        return None;
    }
    if terms.iter().any(|term| {
        !term.chars().all(|ch| ch.is_ascii_alphabetic())
            || !(config.min_token_chars..=config.max_token_chars).contains(&term.len())
    }) {
        return None;
    }
    Some(terms)
}

fn typo_prefilter_ids(
    conn: &Connection,
    query_terms: &[String],
    opts: &SearchOptions,
    include_superseded: bool,
    as_of_utc: Option<&str>,
    config: &TypoFallbackConfig,
    symbolic_fts_available: bool,
) -> Result<Vec<String>, MemoryError> {
    if !symbolic_fts_available {
        return Ok(Vec::new());
    }
    let mut trigrams = Vec::new();
    let mut seen = HashSet::new();
    for term in query_terms {
        let bytes = term.as_bytes();
        for window in bytes.windows(3) {
            let trigram = std::str::from_utf8(window).expect("ASCII query eligibility");
            if seen.insert(trigram.to_string()) {
                trigrams.push(trigram.to_string());
                if trigrams.len() >= config.max_query_trigrams {
                    break;
                }
            }
        }
        if trigrams.len() >= config.max_query_trigrams {
            break;
        }
    }
    if trigrams.is_empty() {
        return Ok(Vec::new());
    }
    let match_query = trigrams
        .iter()
        .map(|trigram| format!("\"{trigram}\""))
        .collect::<Vec<_>>()
        .join(" OR ");
    let path_like = opts
        .path_prefix
        .as_ref()
        .map(|prefix| format!("{}%", escape_like_pattern(prefix)));
    let surface_clause = surface_sql_splice(opts.surface, true);
    // tachi#1569: the typo prefilter is a fourth candidate source with its own
    // SQL, and it has never carried the Wiki internal-row clause. Store
    // identity closes it here so a read of the Wiki store cannot import
    // internal rows through this leg; the `/wiki`-`path_prefix` asymmetry with
    // the other three legs is pre-existing and left alone on purpose.
    let wiki_clause =
        wiki_corpus_store_sql_splice(opts.wiki_corpus_store, opts.path_prefix.as_deref(), true);
    let sql = format!(
        "SELECT m.id
           FROM memories_symbolic_fts
           JOIN memories m ON m.id = memories_symbolic_fts.id
          WHERE (?1 = 1 OR m.archived = 0)
            AND (?2 = 1 OR m.superseded_by IS NULL)
            AND (?3 IS NULL OR m.path LIKE ?3 ESCAPE '\\')
            AND (?4 IS NULL OR (COALESCE(NULLIF(m.valid_from, ''), m.timestamp) <= ?4 AND (m.valid_until IS NULL OR m.valid_until > ?4)))
            AND m.id NOT LIKE 'anchor:%'
            AND (?7 IS NULL OR m.domain IN (SELECT value FROM json_each(?7)))
            AND memories_symbolic_fts MATCH ?5{surface_clause}{wiki_clause}
          ORDER BY bm25(memories_symbolic_fts), m.id
          LIMIT ?6"
    );
    let params: Vec<Value> = vec![
        (opts.include_archived as i64).into(),
        (include_superseded as i64).into(),
        path_like.into(),
        as_of_utc.map(str::to_owned).into(),
        match_query.into(),
        (config.prefilter_candidate_limit as i64).into(),
        opts.domain_names().map(super::domain_json).into(),
    ];
    // Fixed text per (surface, gate); served from the statement cache.
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| row.get(0))?;
    rows.collect::<Result<Vec<String>, _>>().map_err(Into::into)
}

fn typo_candidate_similarity(
    query_terms: &[String],
    entry: &MemoryEntry,
    config: &TypoFallbackConfig,
    token_comparison_count: &mut usize,
    edit_cell_count: &mut usize,
) -> Option<f64> {
    let candidate_tokens = bounded_candidate_tokens(entry, config);
    if candidate_tokens.len() < query_terms.len() {
        return None;
    }

    // `best_by_assignment[mask]` is the highest total similarity after the
    // candidate tokens visited so far assigned exactly the query terms in
    // `mask`. Processing one candidate token at a time means each token can
    // fill at most one bit: two misspellings can never borrow one occurrence.
    // The work is bounded by `max_candidate_tokens * 2^max_query_terms *
    // max_query_terms` (at defaults: 48 * 256 * 8), in addition to the
    // already-metered edit-distance comparisons.
    let full_assignment = (1usize << query_terms.len()) - 1;
    let mut best_by_assignment = vec![f64::NEG_INFINITY; full_assignment + 1];
    best_by_assignment[0] = 0.0;
    for candidate_term in &candidate_tokens {
        let mut similarities = vec![None; query_terms.len()];
        for (query_index, query_term) in query_terms.iter().enumerate() {
            *token_comparison_count = token_comparison_count.saturating_add(1);
            let length_delta = query_term.len().abs_diff(candidate_term.len());
            if length_delta > config.max_edit_distance {
                continue;
            }
            let distance = osa_distance(query_term, candidate_term, edit_cell_count);
            if distance > config.max_edit_distance {
                continue;
            }
            let similarity =
                1.0 - distance as f64 / query_term.len().max(candidate_term.len()).max(1) as f64;
            if similarity + f64::EPSILON >= config.min_token_similarity {
                similarities[query_index] = Some(similarity);
            }
        }
        let before_candidate = best_by_assignment.clone();
        for (assignment, score) in before_candidate.into_iter().enumerate() {
            if !score.is_finite() {
                continue;
            }
            for (query_index, similarity) in similarities.iter().enumerate() {
                let query_bit = 1usize << query_index;
                if assignment & query_bit != 0 {
                    continue;
                }
                let Some(similarity) = *similarity else {
                    continue;
                };
                let extended = assignment | query_bit;
                best_by_assignment[extended] = best_by_assignment[extended].max(score + similarity);
            }
        }
    }
    best_by_assignment[full_assignment]
        .is_finite()
        .then(|| best_by_assignment[full_assignment] / query_terms.len() as f64)
}

fn bounded_candidate_tokens(entry: &MemoryEntry, config: &TypoFallbackConfig) -> Vec<String> {
    let keyword_text = entry.keywords.join(" ");
    let entity_text = entry.entities.join(" ");
    let structured_fields = [
        entry.topic.as_str(),
        keyword_text.as_str(),
        entity_text.as_str(),
        entry.path.as_str(),
        entry.id.as_str(),
    ];
    let free_text_fields = [entry.summary.as_str(), entry.text.as_str()];
    let mut tokens = Vec::new();

    // Structured metadata receives a separate per-field budget and precedes
    // summary/body text. A verbose body therefore cannot consume the only
    // scan budget before topic, keywords, entities, path, or id are seen.
    for field in structured_fields {
        if tokens.len() >= config.max_candidate_tokens {
            break;
        }
        let bounded = field
            .chars()
            .take(config.max_structured_field_chars)
            .collect::<String>();
        for token in crate::scorer::tokenize(&bounded) {
            if token.chars().all(|ch| ch.is_ascii_alphabetic())
                && (config.min_token_chars..=config.max_token_chars).contains(&token.len())
            {
                tokens.push(token);
                if tokens.len() >= config.max_candidate_tokens {
                    break;
                }
            }
        }
    }
    for field in free_text_fields {
        if tokens.len() >= config.max_candidate_tokens {
            break;
        }
        let bounded = field
            .chars()
            .take(config.max_candidate_chars)
            .collect::<String>();
        for token in crate::scorer::tokenize(&bounded) {
            if token.chars().all(|ch| ch.is_ascii_alphabetic())
                && (config.min_token_chars..=config.max_token_chars).contains(&token.len())
            {
                tokens.push(token);
                if tokens.len() >= config.max_candidate_tokens {
                    break;
                }
            }
        }
    }
    tokens
}

/// Optimal-string-alignment distance: insertion/deletion/substitution plus one
/// adjacent transposition. Inputs are ASCII-only by the fallback eligibility
/// contract, so byte indexing is character indexing.
fn osa_distance(left: &str, right: &str, edit_cell_count: &mut usize) -> usize {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let columns = right.len() + 1;
    let rows = left.len() + 1;
    *edit_cell_count = edit_cell_count.saturating_add(rows.saturating_mul(columns));
    let mut distance = vec![0usize; rows * columns];
    for row in 0..rows {
        distance[row * columns] = row;
    }
    for (column, cell) in distance.iter_mut().take(columns).enumerate() {
        *cell = column;
    }
    for row in 1..rows {
        for column in 1..columns {
            let substitution_cost = usize::from(left[row - 1] != right[column - 1]);
            let mut value = (distance[(row - 1) * columns + column] + 1)
                .min(distance[row * columns + column - 1] + 1)
                .min(distance[(row - 1) * columns + column - 1] + substitution_cost);
            if row > 1
                && column > 1
                && left[row - 1] == right[column - 2]
                && left[row - 2] == right[column - 1]
            {
                value = value.min(distance[(row - 2) * columns + column - 2] + 1);
            }
            distance[row * columns + column] = value;
        }
    }
    distance[left.len() * columns + right.len()]
}

fn exact_memory_id_query(query: &str) -> Option<String> {
    let trimmed = query.trim().trim_matches(|c| matches!(c, '`' | '"' | '\''));
    uuid::Uuid::parse_str(trimmed)
        .ok()
        .map(|_| trimmed.to_string())
}

/// Drop raw-tier vector-channel hits whose similarity is below the configured floor.
fn apply_raw_vector_similarity_floor(
    conn: &Connection,
    vec_scores: &mut HashMap<String, f64>,
    config: &crate::RecallConfig,
) -> Result<(), MemoryError> {
    let floor = config.raw_vector_similarity_floor;
    if vec_scores.is_empty() || floor <= 0.0 {
        return Ok(());
    }

    let ids: Vec<String> = vec_scores.keys().cloned().collect();
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let sql = format!("SELECT id, tier FROM memories WHERE id IN ({placeholders})");
    let mut stmt = conn.prepare(&sql)?;
    let tiers = stmt
        .query_map(rusqlite::params_from_iter(ids.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<HashMap<_, _>, _>>()?;

    vec_scores.retain(|id, sim| {
        tiers
            .get(id)
            .is_none_or(|tier| tier != "raw" || *sim >= floor)
    });
    Ok(())
}
