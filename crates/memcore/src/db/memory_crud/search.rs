use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::{params, Connection};
use std::borrow::Cow;
use std::collections::HashMap;

use crate::error::MemoryError;
use crate::namespace::{surface_sql_splice, Surface};
use crate::scorer::SymbolicQuery;
use crate::types::MemoryEntry;

use super::{
    escape_like_pattern, normalize_sqlite_as_of, row_to_entry, serialize_f32, simple_query_input,
    MEMORY_SELECT_COLUMNS, MEMORY_SELECT_COLUMNS_QUALIFIED,
};

/// The internal-row exclusion spliced into a retrieval query, or the empty
/// string when the gate does not apply (which keeps the generated query text
/// byte-identical to a build without this clause).
///
/// `allow_recall_cache` is the SQL half of the escape hatch
/// [`crate::namespace::is_namespace_search_noise`] has always honoured: a
/// caller that names `/recall-cache` in `path_prefix` asked for those rows on
/// purpose. tachi#1569 froze this: while the gate keyed on `path_prefix`
/// alone, the escape could never collide with it (a `/recall-cache` prefix is
/// not a `/wiki` prefix, so the clause simply never ran); keying the gate on
/// store identity makes the clause run on *every* read of the Wiki store,
/// including an opted-in one, so without this the SQL would delete rows in
/// the database before the Rust classifier could hand them back.
fn wiki_corpus_sql_clause(gated: bool, qualified: bool, allow_recall_cache: bool) -> String {
    if !gated {
        String::new()
    } else {
        format!(
            " AND ({})",
            crate::namespace::user_facing_wiki_sql_where(qualified, allow_recall_cache)
        )
    }
}

/// Whether a retrieval query must exclude the Wiki store's internal rows, and
/// whether the caller opted back into the recall-cache class.
///
/// Resolved once per query at the leg entry point and carried to wherever the
/// SQL is built, so a leg cannot answer the question two different ways in two
/// of its branches.
#[derive(Clone, Copy)]
pub(crate) struct WikiCorpusGate {
    gated: bool,
    allow_recall_cache: bool,
}

impl WikiCorpusGate {
    /// `wiki_corpus_store` is the store-identity half (tachi#1569) —
    /// authoritative, and the reason an unscoped search routed into the Wiki
    /// store by project-name inference is now filtered in SQL instead of
    /// relying on a downstream `retain`. The `path_prefix` half stays because
    /// a `/wiki`-prefixed query against a store that merely *holds* wiki rows
    /// (the legacy global DB, a bound project DB) still asks for the wiki
    /// corpus.
    fn resolve(wiki_corpus_store: bool, path_prefix: Option<&str>) -> Self {
        Self {
            gated: wiki_corpus_store || path_prefix_is_wiki_scope(path_prefix),
            allow_recall_cache: crate::namespace::path_prefix_opts_into_recall_cache(path_prefix),
        }
    }

    /// The gate a caller that is not reading the Wiki store and passes no
    /// path prefix would resolve: no clause at all.
    fn off() -> Self {
        Self {
            gated: false,
            allow_recall_cache: false,
        }
    }

    /// Store identity only, `path_prefix` deliberately ignored as a gate
    /// trigger (it still supplies the recall-cache opt-in).
    ///
    /// For the typo-fallback prefilter in `search::candidates`, a fourth
    /// candidate source with its own hand-built SQL that has never carried
    /// this clause — not even for a `/wiki` `path_prefix`. tachi#1569 closes
    /// the store-identity hole there (a wiki-store read must not smuggle
    /// internal rows in through the typo leg) without silently also changing
    /// what a `/wiki`-prefixed typo query returns, which is a pre-existing
    /// asymmetry and a separate decision.
    fn store_keyed_only(wiki_corpus_store: bool, path_prefix: Option<&str>) -> Self {
        Self {
            gated: wiki_corpus_store,
            allow_recall_cache: crate::namespace::path_prefix_opts_into_recall_cache(path_prefix),
        }
    }

    fn splice(self, qualified: bool) -> String {
        wiki_corpus_sql_clause(self.gated, qualified, self.allow_recall_cache)
    }
}

fn path_prefix_is_wiki_scope(path_prefix: Option<&str>) -> bool {
    path_prefix.is_some_and(|prefix| prefix == "/wiki" || prefix.starts_with("/wiki/"))
}

/// The Wiki clause for a query built outside this module that must respect
/// store identity — see [`WikiCorpusGate::store_keyed_only`] for why the
/// `path_prefix` trigger is not applied. Returns the empty string when the
/// store is not the Wiki corpus, leaving the caller's query text unchanged.
pub(crate) fn wiki_corpus_store_sql_splice(
    wiki_corpus_store: bool,
    path_prefix: Option<&str>,
    qualified: bool,
) -> String {
    WikiCorpusGate::store_keyed_only(wiki_corpus_store, path_prefix).splice(qualified)
}

/// sqlite-vec's vec0 virtual table picks its nearest-`k` window FIRST, from
/// `MATCH ?1 AND k = ?3` alone; every `m.*` predicate below (archived,
/// superseded, path, as_of, anchor) is an ordinary post-JOIN filter that
/// only runs after vec0 has already committed to that window. On an
/// archived-heavy table, rows that get filtered out here still consumed a
/// slot in vec0's top-k budget, so the caller can receive far fewer than
/// `top_k` LIVE rows (tachi#1245: measured 54% archived -> effective live
/// yield ~0.46*top_k, worsening monotonically as TTL-archived rows
/// accumulate). One of those post-JOIN predicates (`id NOT LIKE
/// 'anchor:%'`) is UNCONDITIONAL -- it is not gated by any caller flag -- so
/// there is no combination of `include_archived`/`include_superseded`/
/// `path_prefix`/`as_of` that provably makes post-JOIN filtering a no-op.
/// `search_vec` therefore always widens vec0's internal `k` and re-queries
/// whenever the current pass came up short of `top_k`, capped at a bounded
/// number of widen attempts -- see `run_search_vec_query` /
/// `VEC_OVERFETCH_MULTIPLIER` below. When nothing actually gets filtered out
/// (the common case), the first query already returns `top_k` rows and the
/// loop below exits immediately, so this costs exactly one query, same as
/// before tachi#1245.
const VEC_OVERFETCH_MULTIPLIER: usize = 4;
/// sqlite-vec 0.1.9 rejects vec0 KNN queries above this value
/// (`SQLITE_VEC_VEC0_K_MAX` in the pinned dependency). Keep the over-fetch
/// loop inside the dependency's executable domain instead of letting a narrow
/// post-JOIN filter turn an otherwise valid search into a runtime error.
const SQLITE_VEC_KNN_MAX_K: usize = 4096;
/// Caps the widen loop at three retries and the sqlite-vec KNN ceiling: enough
/// headroom to survive the measured 54%-archived corpus (needs ~2x) with
/// margin for corpora that are far more archived-heavy, while keeping a
/// near-fully-archived table from turning every query into an effectively
/// unbounded scan -- it degrades to "as many live rows as vec0 turns up in
/// four bounded passes", not "scan every row looking for a live one".
const VEC_OVERFETCH_MAX_ATTEMPTS: usize = 3;

/// KNN vector search via sqlite-vec.
/// Returns (doc_id -> cosine_distance) for the top `top_k` results.
/// Cosine *distance* is in [0, 2]; we convert to similarity [0, 1]:
///   similarity = 1 - distance/2
#[allow(clippy::too_many_arguments)]
pub fn search_vec(
    conn: &Connection,
    query_vec: &[f32],
    top_k: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<HashMap<String, f64>, MemoryError> {
    search_vec_with_domain(
        conn,
        query_vec,
        top_k,
        include_archived,
        include_superseded,
        path_prefix,
        as_of,
        surface,
        wiki_corpus_store,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn search_vec_with_domain(
    conn: &Connection,
    query_vec: &[f32],
    top_k: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
    domain: Option<&str>,
) -> Result<HashMap<String, f64>, MemoryError> {
    let as_of_utc = as_of
        .map(|instant| normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    let blob = serialize_f32(query_vec);
    let wiki_gate = WikiCorpusGate::resolve(wiki_corpus_store, path_prefix);
    let path_like = path_prefix.map(|prefix| format!("{}%", escape_like_pattern(prefix)));

    let mut k_fetch = top_k.min(SQLITE_VEC_KNN_MAX_K);
    let mut rows = run_search_vec_query(
        conn,
        &blob,
        k_fetch,
        include_archived,
        include_superseded,
        path_like.as_deref(),
        as_of_utc.as_deref(),
        surface,
        wiki_gate,
        domain,
    )?;

    // Widen unconditionally whenever the current pass came up short --
    // there is no flag combination that provably rules out post-JOIN
    // filtering (the anchor exclusion is always active), so a fast-path
    // guard keyed on caller flags would be wrong by construction (it must
    // also treat the anchor filter as always-active, which makes it
    // redundant with just trying and checking the actual result length).
    // When nothing was filtered out, `rows.len() >= top_k` already holds
    // after the first query above and this loop is a no-op -- zero extra
    // queries, identical to pre-tachi#1245 cost.
    if top_k > 0 && domain.is_none() {
        for _ in 0..VEC_OVERFETCH_MAX_ATTEMPTS {
            if rows.len() >= top_k {
                break;
            }
            let widened_k = k_fetch
                .saturating_mul(VEC_OVERFETCH_MULTIPLIER)
                .min(SQLITE_VEC_KNN_MAX_K);
            if widened_k == k_fetch {
                break;
            }
            k_fetch = widened_k;
            rows = run_search_vec_query(
                conn,
                &blob,
                k_fetch,
                include_archived,
                include_superseded,
                path_like.as_deref(),
                as_of_utc.as_deref(),
                surface,
                wiki_gate,
                domain,
            )?;
        }
    }

    // Budget contract: never return more than the caller asked for. Each
    // widen pass re-queries (rather than appending) so `rows` is always the
    // single, fully distance-ordered result for the current `k_fetch`;
    // truncating here just applies the caller's cap to that ordering.
    rows.truncate(top_k);

    let mut scores = HashMap::new();
    for (id, dist) in rows {
        // sqlite-vec returns L2 / cosine distance depending on vec0 config;
        // treat as cosine distance in [0, 2] -> similarity in [0, 1]
        let sim = (1.0 - dist / 2.0).clamp(0.0, 1.0);
        scores.insert(id, sim);
    }
    Ok(scores)
}

/// Single vec0 KNN query at a given `k`, with the post-JOIN predicates
/// applied in SQL exactly as before tachi#1245 -- only `k` varies across
/// widen attempts. Returns rows ordered ascending by distance (vec0 +
/// `ORDER BY v.distance` guarantee this).
#[allow(clippy::too_many_arguments)]
fn run_search_vec_query(
    conn: &Connection,
    blob: &[u8],
    k: usize,
    include_archived: bool,
    include_superseded: bool,
    path_like: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_gate: WikiCorpusGate,
    domain: Option<&str>,
) -> Result<Vec<(String, f64)>, MemoryError> {
    // `surface` gates an extra `AND (...)` predicate mirroring [`Surface`]'s
    // Rust classifier (`surface_sql_splice`). `None` produces an empty
    // string -- the query text is byte-identical to before this parameter
    // existed, preserving the fused-pool behavior exactly.
    let surface_clause = surface_sql_splice(surface, true);
    let wiki_clause = wiki_gate.splice(true);
    if let Some(domain) = domain {
        // vec0 computes its global top-k before joined predicates run. A
        // domain-scoped query instead computes exact L2 distances only
        // for eligible rows, so strong out-of-domain vectors cannot consume
        // the candidate budget. This path intentionally trades KNN speed for
        // scoped recall correctness.
        let mut stmt = conn.prepare_cached(&format!(
            r#"SELECT v.id, vec_distance_l2(v.embedding, ?1) AS distance
               FROM memories_vec v
               JOIN memories m ON m.id = v.id
               WHERE (?2 = 1 OR m.archived = 0)
                 AND lower(trim(m.category)) <> 'sticky'
                 AND lower(trim(m.path)) <> '/sticky'
                 AND lower(trim(m.path)) NOT LIKE '/sticky/%'
                 AND (?4 = 1 OR m.superseded_by IS NULL)
                 AND (?5 IS NULL OR m.path LIKE ?5 ESCAPE '\')
                 AND (?6 IS NULL OR (COALESCE(NULLIF(m.valid_from, ''), m.timestamp) <= ?6 AND (m.valid_until IS NULL OR m.valid_until > ?6)))
                 AND m.domain = ?7
                 AND vec_distance_l2(v.embedding, ?1) IS NOT NULL
                 AND m.id NOT LIKE 'anchor:%'{surface_clause}{wiki_clause}
               ORDER BY distance, m.id
               LIMIT ?3"#,
        ))?;
        let rows = stmt.query_map(
            params![
                blob,
                include_archived as i64,
                k as i64,
                include_superseded as i64,
                path_like,
                as_of_utc,
                domain
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?)),
        )?;
        return rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
    }
    // Fixed text per (surface, gate); `k` is a bound parameter, so widen
    // passes and repeat searches reuse the cached statement (audit A6).
    let mut stmt = conn.prepare_cached(&format!(
        r#"SELECT v.id, v.distance
           FROM memories_vec v
           JOIN memories m ON m.id = v.id
           WHERE v.embedding MATCH ?1
              AND k = ?3
              AND (?2 = 1 OR m.archived = 0)
               AND lower(trim(m.category)) <> 'sticky'
               AND lower(trim(m.path)) <> '/sticky'
               AND lower(trim(m.path)) NOT LIKE '/sticky/%'
               AND (?4 = 1 OR m.superseded_by IS NULL)
               AND (?5 IS NULL OR m.path LIKE ?5 ESCAPE '\')
               AND (?6 IS NULL OR (COALESCE(NULLIF(m.valid_from, ''), m.timestamp) <= ?6 AND (m.valid_until IS NULL OR m.valid_until > ?6)))
               AND m.id NOT LIKE 'anchor:%'{surface_clause}{wiki_clause}
             ORDER BY v.distance"#,
    ))?;

    let rows = stmt.query_map(
        params![
            blob,
            include_archived as i64,
            k as i64,
            include_superseded as i64,
            path_like,
            as_of_utc
        ],
        |row| {
            let id: String = row.get(0)?;
            let dist: f64 = row.get(1)?;
            Ok((id, dist))
        },
    )?;

    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Full-text search using the FTS5 virtual table.
/// Returns (doc_id -> normalised BM25 score [0, 1]).
#[allow(clippy::too_many_arguments)]
pub fn search_fts(
    conn: &Connection,
    query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<HashMap<String, f64>, MemoryError> {
    let as_of_utc = as_of
        .map(|instant| normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    search_fts_with_normalized_as_of(
        conn,
        query,
        true,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc.as_deref(),
        surface,
        wiki_corpus_store,
    )
}

/// Shared execution path for FTS callers that already hold a canonical,
/// SQLite-representable `as_of`. The caller owns that preflight so expansion
/// can validate once before fan-out instead of once per expanded query.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_fts_with_normalized_as_of(
    conn: &Connection,
    query: &str,
    use_simple_query: bool,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<HashMap<String, f64>, MemoryError> {
    search_fts_with_normalized_as_of_and_domain(
        conn,
        query,
        use_simple_query,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc,
        surface,
        wiki_corpus_store,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn search_fts_with_normalized_as_of_and_domain(
    conn: &Connection,
    query: &str,
    use_simple_query: bool,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
    domain: Option<&str>,
) -> Result<HashMap<String, f64>, MemoryError> {
    let safe_query = use_simple_query.then(|| simple_query_input(query));
    let match_query = safe_query.as_deref().unwrap_or(query);
    if match_query.is_empty() || (!use_simple_query && match_query.trim().is_empty()) {
        return Ok(HashMap::new());
    }

    search_fts_match(
        conn,
        match_query,
        use_simple_query,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc,
        surface,
        WikiCorpusGate::resolve(wiki_corpus_store, path_prefix),
        domain,
    )
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) fn search_fts_raw_match(
    conn: &Connection,
    match_query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<HashMap<String, f64>, MemoryError> {
    let as_of_utc = as_of
        .map(|instant| normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    search_fts_with_normalized_as_of(
        conn,
        match_query,
        false,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc.as_deref(),
        surface,
        wiki_corpus_store,
    )
}

#[allow(clippy::too_many_arguments)]
fn search_fts_match(
    conn: &Connection,
    match_query: &str,
    use_simple_query: bool,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_gate: WikiCorpusGate,
    domain: Option<&str>,
) -> Result<HashMap<String, f64>, MemoryError> {
    let path_like = path_prefix.map(|prefix| format!("{}%", escape_like_pattern(prefix)));
    let match_operand = if use_simple_query {
        "simple_query(?1)"
    } else {
        "?1"
    };
    // `surface` gates an extra `AND (...)` predicate mirroring [`Surface`]'s
    // Rust classifier (`surface_sql_splice`). `None` produces an empty
    // string -- the query text is byte-identical to before this parameter
    // existed, preserving the fused-pool behavior exactly.
    let surface_clause = surface_sql_splice(surface, true);
    let wiki_clause = wiki_gate.splice(true);
    // The ordinary path uses simple_query() for automatic CJK segmentation.
    // Raw match mode is only for internally constructed, sanitized FTS expressions.
    // Fixed text per (match operand, surface, gate): expansion groups and
    // repeat searches reuse the cached statement (audit A6).
    let mut stmt = conn.prepare_cached(&format!(
        r#"SELECT memories_fts.id, -bm25(memories_fts) AS score
           FROM memories_fts
           JOIN memories m ON m.id = memories_fts.id
           WHERE memories_fts MATCH {match_operand}
              AND (?2 = 1 OR m.archived = 0)
              AND lower(trim(m.category)) <> 'sticky'
              AND lower(trim(m.path)) <> '/sticky'
              AND lower(trim(m.path)) NOT LIKE '/sticky/%'
              AND (?4 = 1 OR m.superseded_by IS NULL)
              AND (?5 IS NULL OR m.path LIKE ?5 ESCAPE '\')
              AND (?6 IS NULL OR (COALESCE(NULLIF(m.valid_from, ''), m.timestamp) <= ?6 AND (m.valid_until IS NULL OR m.valid_until > ?6)))
              AND (?7 IS NULL OR m.domain = ?7)
              AND m.id NOT LIKE 'anchor:%'{surface_clause}{wiki_clause}
             ORDER BY bm25(memories_fts)
            LIMIT ?3"#,
    ))?;

    let rows = stmt.query_map(
        params![
            match_query,
            include_archived as i64,
            limit as i64,
            include_superseded as i64,
            path_like,
            as_of_utc,
            domain
        ],
        |row| {
            let id: String = row.get(0)?;
            let score: f64 = row.get(1)?;
            Ok((id, score))
        },
    )?;

    let mut raw: Vec<(String, f64)> = rows.collect::<Result<_, _>>()?;
    if raw.is_empty() {
        return Ok(HashMap::new());
    }

    // Normalise BM25 scores to [0, 1] based on the max in this result set.
    let max_score = raw
        .iter()
        .map(|(_, s)| *s)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_score = if max_score <= 0.0 { 1.0 } else { max_score };

    Ok(raw
        .drain(..)
        .map(|(id, s)| (id, (s / max_score).clamp(0.0, 1.0)))
        .collect())
}

/// Pull a bounded lexical candidate set for exact IDs, path slugs, keywords,
/// and short technical terms that FTS tokenization may miss.
///
/// The SQL predicate finds the symbolic match set, but it MUST NOT apply the
/// candidate cap by recency. A newer partial match is not more relevant than
/// an older row that covers more of the query. Score every matching row first,
/// then keep the best `limit`; timestamp is only the stable tie-breaker.
///
/// The caller provides the final ranker's expansion-aware query separately
/// from the raw match query. Its token coverage is evaluated in SQL, so the
/// database can still enforce the cap without materializing or scoring an
/// unbounded result set in Rust. Replacing this with `ORDER BY timestamp DESC
/// LIMIT` makes an older strong symbolic-only result structurally unable to
/// compete at all (tachi#1144).
#[allow(clippy::too_many_arguments)]
pub fn search_symbolic_candidates(
    conn: &Connection,
    query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
) -> Result<Vec<MemoryEntry>, MemoryError> {
    let as_of_utc = as_of
        .map(|instant| normalize_sqlite_as_of(conn, instant))
        .transpose()?;
    search_symbolic_candidate_rows(
        conn,
        query,
        query,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc.as_deref(),
        surface,
        wiki_corpus_store,
        memories_symbolic_fts_available(conn),
        None,
        &SYMBOLIC_ENTRY_ROWS,
    )
}

/// In-crate variant used by hybrid search, where the final ranker's expanded
/// symbolic query must decide pre-cap eligibility. The public helper above
/// preserves its existing raw-query API for other consumers.
///
/// Returns candidate ids only, in the same relevance-first order and under
/// the same LIMIT as the public helper: hybrid search re-fetches every
/// candidate through `fetch_by_ids`, so materialising full rows here was
/// discarded work (audit B1). The caller resolves `symbolic_fts_available`
/// once per search ([`RecallTables`]) instead of each leg re-probing
/// `sqlite_master` (audit B11).
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_symbolic_candidates_with_relevance_and_domain(
    conn: &Connection,
    query: &str,
    relevance_query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
    symbolic_fts_available: bool,
    domain: Option<&str>,
) -> Result<Vec<String>, MemoryError> {
    let mut primary = search_symbolic_candidate_rows(
        conn,
        query,
        relevance_query,
        limit,
        include_archived,
        include_superseded,
        path_prefix,
        as_of_utc,
        surface,
        wiki_corpus_store,
        symbolic_fts_available,
        domain,
        &SYMBOLIC_ID_ROWS,
    )?;
    if primary.len() >= limit
        && limit >= 4
        && crate::noise::short_number_reference(relevance_query).is_none()
    {
        let all_terms = symbolic_terms(query);
        let non_cjk_trigram_terms: Vec<String> = all_terms
            .iter()
            .filter(|term| !term.chars().any(crate::noise::is_cjk) && term.chars().count() >= 3)
            .cloned()
            .collect();
        if !non_cjk_trigram_terms.is_empty() && non_cjk_trigram_terms.len() < all_terms.len() {
            let non_cjk_relevance = crate::scorer::tokenize(relevance_query)
                .into_iter()
                .filter(|token| !token.chars().any(crate::noise::is_cjk))
                .collect::<Vec<_>>()
                .join(" ");
            if !non_cjk_relevance.is_empty() {
                ensure_symbolic_score_function(conn)?;
                let wiki_gate = WikiCorpusGate::resolve(wiki_corpus_store, path_prefix);
                let path_like =
                    path_prefix.map(|prefix| format!("{}%", escape_like_pattern(prefix)));
                let anchor_limit = (limit / 4).max(1);
                let anchors = if symbolic_fts_available {
                    search_symbolic_via_trigram(
                        conn,
                        &non_cjk_trigram_terms,
                        &non_cjk_relevance,
                        anchor_limit,
                        include_archived,
                        include_superseded,
                        path_like.as_deref(),
                        as_of_utc,
                        surface,
                        wiki_gate,
                        domain,
                        &SYMBOLIC_ID_ROWS,
                    )?
                } else {
                    search_symbolic_via_table_scan(
                        conn,
                        &non_cjk_trigram_terms,
                        &non_cjk_relevance,
                        anchor_limit,
                        include_archived,
                        include_superseded,
                        path_like.as_deref(),
                        as_of_utc,
                        surface,
                        wiki_gate,
                        domain,
                        &SYMBOLIC_ID_ROWS,
                    )?
                };
                let existing: std::collections::HashSet<&str> =
                    primary.iter().map(String::as_str).collect();
                let missing: Vec<String> = anchors
                    .into_iter()
                    .filter(|id| !existing.contains(id.as_str()))
                    .collect();
                if !missing.is_empty() {
                    let keep = limit.saturating_sub(missing.len());
                    primary.truncate(keep);
                    primary.extend(missing);
                }
            }
        }
    }
    Ok(primary)
}

/// The projection a symbolic candidate query returns. Only the SELECT list
/// and the row mapper differ between shapes; the WHERE, ORDER BY and LIMIT
/// clauses (and therefore membership and order) are shared.
struct SymbolicRowShape<T> {
    /// SELECT list for the trigram path (`m.` join alias).
    qualified_columns: &'static str,
    /// SELECT list for the table-scan path (bare `memories`).
    unqualified_columns: &'static str,
    map_row: fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
}

const SYMBOLIC_ENTRY_ROWS: SymbolicRowShape<MemoryEntry> = SymbolicRowShape {
    qualified_columns: MEMORY_SELECT_COLUMNS_QUALIFIED,
    unqualified_columns: MEMORY_SELECT_COLUMNS,
    map_row: row_to_entry,
};

const SYMBOLIC_ID_ROWS: SymbolicRowShape<String> = SymbolicRowShape {
    qualified_columns: "m.id",
    unqualified_columns: "id",
    map_row: symbolic_id_row,
};

fn symbolic_id_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<String> {
    row.get(0)
}

#[allow(clippy::too_many_arguments)]
fn search_symbolic_candidate_rows<T>(
    conn: &Connection,
    query: &str,
    relevance_query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
    symbolic_fts_available: bool,
    domain: Option<&str>,
    shape: &SymbolicRowShape<T>,
) -> Result<Vec<T>, MemoryError> {
    let terms = match crate::noise::short_number_reference(relevance_query) {
        Some(reference) => vec![reference.to_owned()],
        None => symbolic_terms(query),
    };

    if terms.is_empty() && path_prefix.is_none() {
        return Ok(Vec::new());
    }

    // Store connections register the scorer at open; this lazy, idempotent
    // registration covers bare connections (fixtures, harnesses) without
    // re-registering -- which would expire every cached statement -- on
    // each search (audit A6).
    ensure_symbolic_score_function(conn)?;

    let wiki_gate = WikiCorpusGate::resolve(wiki_corpus_store, path_prefix);
    let path_like = path_prefix.map(|prefix| format!("{}%", escape_like_pattern(prefix)));

    // Prefer the trigram index when every term is trigram-eligible (#1331).
    // SQLite's FTS5 trigram tokenizer requires ≥3 Unicode characters per
    // MATCH token; `symbolic_terms` still admits ≥3 UTF-8 *bytes* (so a
    // single CJK character enters the term list). Short-grapheme queries
    // must keep the pre-#1331 LIKE table-scan path or MATCH returns empty
    // while LIKE would have hit. Path-prefix-only queries keep the ordinary
    // `memories` path. Legacy fixtures without the virtual table also fall
    // back to the LIKE scan.
    if !terms.is_empty() && symbolic_fts_available && terms_trigram_match_eligible(&terms) {
        return search_symbolic_via_trigram(
            conn,
            &terms,
            relevance_query,
            limit,
            include_archived,
            include_superseded,
            path_like.as_deref(),
            as_of_utc,
            surface,
            wiki_gate,
            domain,
            shape,
        );
    }

    search_symbolic_via_table_scan(
        conn,
        &terms,
        relevance_query,
        limit,
        include_archived,
        include_superseded,
        path_like.as_deref(),
        as_of_utc,
        surface,
        wiki_gate,
        domain,
        shape,
    )
}

/// Presence probe for the trigram index. Same predicate as before (a
/// `type = 'table'` row named `memories_symbolic_fts`, any error reads as
/// absent); the statement text is fixed, so it is served from the
/// connection's statement cache.
fn memories_symbolic_fts_available(conn: &Connection) -> bool {
    conn.prepare_cached(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memories_symbolic_fts'",
    )
    .and_then(|mut stmt| stmt.query_row([], |_| Ok(())))
    .is_ok()
}

/// Presence of the optional recall tables, resolved once per hybrid search
/// and handed to every leg that used to re-probe `sqlite_master` on its own
/// (audit B11). Deliberately *not* cached across searches: fixtures and
/// repair paths create and drop these tables on live connections, and a
/// per-search probe keeps each search seeing the schema as of its start.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecallTables {
    /// A `sqlite_master` row named `memories_vec` exists (any object type,
    /// matching the historical `fetch_by_ids` probe).
    pub(crate) vector: bool,
    /// A `type = 'table'` row named `memories_symbolic_fts` exists (matching
    /// the historical symbolic and typo-prefilter probes).
    pub(crate) symbolic_fts: bool,
}

impl RecallTables {
    /// Both probes in one cached statement. Each predicate is the one its
    /// former per-helper probe used, and a failed probe reads as "absent"
    /// for both, as each helper's own probe did.
    pub(crate) fn probe(conn: &Connection) -> Self {
        conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'memories_vec'),
                    EXISTS (SELECT 1 FROM sqlite_master
                             WHERE type = 'table' AND name = 'memories_symbolic_fts')",
        )
        .and_then(|mut stmt| {
            stmt.query_row([], |row| {
                Ok(Self {
                    vector: row.get(0)?,
                    symbolic_fts: row.get(1)?,
                })
            })
        })
        .unwrap_or(Self {
            vector: false,
            symbolic_fts: false,
        })
    }
}

/// Production SQL body for trigram-accelerated symbolic retrieval (#1331).
///
/// Shared with the receipts harness EXPLAIN assertion so the plan test cannot
/// drift from a handwritten mirror. `{columns}` is substituted with either the
/// full [`MEMORY_SELECT_COLUMNS_QUALIFIED`] list (runtime) or `m.id` (plan).
/// `{surface_clause}` is substituted via [`surface_sql_splice`] -- empty
/// string when `surface` is `None`, so callers that pass `None` (including
/// the receipts EXPLAIN plan test) get the byte-identical pre-surface query
/// shape.
pub const SYMBOLIC_TRIGRAM_SELECT_SQL_TEMPLATE: &str = "SELECT {columns}
         FROM memories_symbolic_fts
         JOIN memories m ON m.id = memories_symbolic_fts.id
         WHERE (?1 = 1 OR m.archived = 0)
           AND lower(trim(m.category)) <> 'sticky'
           AND lower(trim(m.path)) <> '/sticky'
           AND lower(trim(m.path)) NOT LIKE '/sticky/%'
           AND (?2 = 1 OR m.superseded_by IS NULL)
           AND (?3 IS NULL OR m.path LIKE ?3 ESCAPE '\\')
           AND (?4 IS NULL OR (COALESCE(NULLIF(m.valid_from, ''), m.timestamp) <= ?4 AND (m.valid_until IS NULL OR m.valid_until > ?4)))
           AND m.id NOT LIKE 'anchor:%'
           AND memories_symbolic_fts MATCH ?5{surface_clause}{wiki_clause}
         ORDER BY tachi_symbolic_score(?6, m.id, m.path, m.topic, m.summary, m.text, m.keywords, m.entities) DESC, julianday(m.timestamp) DESC, m.id ASC
         LIMIT ?7";

/// Build the production trigram SELECT statement for the given column list
/// and surface scope, with the Wiki gate OFF. `surface = None` reproduces the
/// pre-surface query text.
///
/// tachi#1569 checked the callers before touching this default: the only one
/// outside this module is the receipts harness's `EXPLAIN QUERY PLAN`
/// assertion (`crates/memcore/examples/receipts_workloads.rs:993`), which
/// wants the *plan shape* of the ungated statement and passes `None` for
/// surface for the same reason. Production retrieval does not come through
/// here — it calls `symbolic_trigram_select_sql_with_gate` with the gate the
/// leg resolved — so the default stays off rather than becoming a third
/// answer to "is this the Wiki store" that no store ever supplied.
pub fn symbolic_trigram_select_sql(columns: &str, surface: Option<Surface>) -> String {
    symbolic_trigram_select_sql_with_gate(columns, surface, WikiCorpusGate::off(), None)
}

fn symbolic_trigram_select_sql_with_gate(
    columns: &str,
    surface: Option<Surface>,
    wiki_gate: WikiCorpusGate,
    domain: Option<&str>,
) -> String {
    let sql = SYMBOLIC_TRIGRAM_SELECT_SQL_TEMPLATE
        .replace("{columns}", columns)
        .replace("{surface_clause}", &surface_sql_splice(surface, true))
        .replace("{wiki_clause}", &wiki_gate.splice(true));
    if domain.is_some() {
        sql.replace(
            " AND m.id NOT LIKE 'anchor:%'",
            " AND m.id NOT LIKE 'anchor:%' AND m.domain = ?8",
        )
    } else {
        sql
    }
}

/// Trigram-accelerated symbolic candidate retrieval (#1331).
///
/// Uses FTS5 `MATCH` on `memories_symbolic_fts` (trigram tokenizer). Quoted
/// phrase MATCH is contiguous substring search across the same columns the
/// table-scan path LIKEs — equivalent for terms with ≥3 Unicode characters
/// (gated by [`terms_trigram_match_eligible`]), without `ESCAPE` (which
/// disables the trigram LIKE optimization and falls back to a virtual-table
/// scan). Scoring and the final row payload still read from `memories`,
/// preserving #1154's relevance-first ORDER BY / LIMIT contract.
#[allow(clippy::too_many_arguments)]
fn search_symbolic_via_trigram<T>(
    conn: &Connection,
    terms: &[String],
    relevance_query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_like: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_gate: WikiCorpusGate,
    domain: Option<&str>,
    shape: &SymbolicRowShape<T>,
) -> Result<Vec<T>, MemoryError> {
    let match_query = symbolic_trigram_match_query(terms);
    let sql =
        symbolic_trigram_select_sql_with_gate(shape.qualified_columns, surface, wiki_gate, domain);

    let mut params: Vec<Value> = vec![
        (include_archived as i64).into(),
        (include_superseded as i64).into(),
        path_like.map(str::to_owned).into(),
        as_of_utc.map(str::to_owned).into(),
        match_query.into(),
        relevance_query.to_owned().into(),
        (limit.max(1) as i64).into(),
    ];
    if let Some(domain) = domain {
        params.push(domain.to_owned().into());
    }

    // Fixed text per (projection, surface, gate): served from the statement
    // cache on repeat searches (audit A6).
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), shape.map_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Build an FTS5 trigram MATCH expression that OR's quoted phrases.
/// Quoting keeps `%` / `_` / FTS operators inside the term literal so
/// eligibility matches the table-scan path's escaped LIKE semantics.
fn symbolic_trigram_match_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Pre-#1331 full-table LIKE scan. Kept as the path-prefix-only path and as
/// a fallback when `memories_symbolic_fts` is absent (legacy test fixtures).
#[allow(clippy::too_many_arguments)]
fn search_symbolic_via_table_scan<T>(
    conn: &Connection,
    terms: &[String],
    relevance_query: &str,
    limit: usize,
    include_archived: bool,
    include_superseded: bool,
    path_like: Option<&str>,
    as_of_utc: Option<&str>,
    surface: Option<Surface>,
    wiki_gate: WikiCorpusGate,
    domain: Option<&str>,
    shape: &SymbolicRowShape<T>,
) -> Result<Vec<T>, MemoryError> {
    // Unqualified (`qualified = false`): this path SELECTs from bare
    // `memories`, no `m.` join alias.
    let surface_clause = surface_sql_splice(surface, false);
    let wiki_clause = wiki_gate.splice(false);
    let columns = shape.unqualified_columns;
    let mut sql = format!(
        "SELECT {columns} FROM memories
         WHERE (?1 = 1 OR archived = 0)
           AND lower(trim(category)) <> 'sticky'
           AND lower(trim(path)) <> '/sticky'
           AND lower(trim(path)) NOT LIKE '/sticky/%'
           AND (?2 = 1 OR superseded_by IS NULL)
           AND (?3 IS NULL OR path LIKE ?3 ESCAPE '\\')
           AND (?4 IS NULL OR (COALESCE(NULLIF(valid_from, ''), timestamp) <= ?4 AND (valid_until IS NULL OR valid_until > ?4)))
           AND id NOT LIKE 'anchor:%'{surface_clause}{wiki_clause}"
    );

    let mut params: Vec<Value> = vec![
        (include_archived as i64).into(),
        (include_superseded as i64).into(),
        path_like.map(str::to_owned).into(),
        as_of_utc.map(str::to_owned).into(),
    ];

    if !terms.is_empty() {
        let mut term_clauses = Vec::new();
        for term in terms {
            let pattern = format!("%{}%", escape_like_pattern(term));
            params.push(pattern.into());
            let idx = params.len();
            term_clauses.push(symbolic_term_match_clause(idx));
        }
        sql.push_str(" AND (");
        sql.push_str(&term_clauses.join(" OR "));
        sql.push(')');
    }

    if let Some(domain) = domain {
        params.push(domain.to_owned().into());
        sql.push_str(&format!(" AND domain = ?{}", params.len()));
    }

    // The pre-cap score is the final ranker's exact token scorer, not a SQL
    // LIKE-count approximation. The scalar function keeps ordering and LIMIT
    // in SQLite while preventing substring coverage from changing eligibility.
    params.push(relevance_query.to_owned().into());
    let relevance_query_idx = params.len();
    params.push((limit.max(1) as i64).into());
    let limit_idx = params.len();
    // `julianday` compares parsed instants, not the raw TEXT representation:
    // mixed RFC3339 precision/offset rows otherwise mis-order an equal-score
    // tie (tachi#718 CP2, tachi#1144).
    sql.push_str(&format!(
        " ORDER BY tachi_symbolic_score(?{relevance_query_idx}, id, path, topic, summary, text, keywords, entities) DESC, julianday(timestamp) DESC, id ASC LIMIT ?{limit_idx}"
    ));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), shape.map_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Client-data key marking a connection on which `tachi_symbolic_score` is
/// registered. The pointer stored under it is a static sentinel and is never
/// dereferenced; only its non-null presence is read.
const SYMBOLIC_SCORE_REGISTERED_KEY: &std::ffi::CStr = c"tachi.symbolic_score_registered";
static SYMBOLIC_SCORE_REGISTERED_SENTINEL: u8 = 1;

fn symbolic_score_function_registered(conn: &Connection) -> bool {
    // SAFETY: `conn.handle()` is this live connection's `sqlite3*`, and the
    // key is a NUL-terminated static string. SQLite only reads the key.
    !unsafe {
        rusqlite::ffi::sqlite3_get_clientdata(conn.handle(), SYMBOLIC_SCORE_REGISTERED_KEY.as_ptr())
    }
    .is_null()
}

/// Register `tachi_symbolic_score` unless this connection already has it.
///
/// Store open paths call this once per connection. Symbolic search calls it
/// again as the fallback for bare connections, and it is then a single
/// client-data lookup: re-running `create_scalar_function` on every search
/// would expire every prepared statement on the connection (SQLite
/// redefinition semantics), defeating the statement cache (audit A6).
pub(crate) fn ensure_symbolic_score_function(conn: &Connection) -> Result<(), MemoryError> {
    if symbolic_score_function_registered(conn) {
        return Ok(());
    }
    register_symbolic_score_function(conn)?;
    // SAFETY: as above for handle and key. The value is the address of a
    // `'static` byte and the destructor is `None`, so SQLite never frees it
    // and the pointer stays valid for the connection's whole lifetime.
    //
    // A failed set (SQLITE_NOMEM) only means a later call registers the
    // function again, which is the pre-cache behaviour, so it is ignored.
    let _ = unsafe {
        rusqlite::ffi::sqlite3_set_clientdata(
            conn.handle(),
            SYMBOLIC_SCORE_REGISTERED_KEY.as_ptr(),
            std::ptr::addr_of!(SYMBOLIC_SCORE_REGISTERED_SENTINEL)
                .cast_mut()
                .cast(),
            None,
        )
    };
    Ok(())
}

fn register_symbolic_score_function(conn: &Connection) -> Result<(), MemoryError> {
    conn.create_scalar_function(
        "tachi_symbolic_score",
        8,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            // The query argument is the same bound parameter on every row, so
            // tokenize it once per statement execution and keep it as SQLite
            // auxiliary data (SQLite drops it whenever the argument changes).
            let query = match context.get_aux::<SymbolicQuery>(0)? {
                Some(query) => query,
                None => {
                    let query = context.get::<String>(0)?;
                    context.set_aux(0, SymbolicQuery::for_retrieval(&query))?
                }
            };
            let id = text_arg(context, 1)?;
            let path = text_arg(context, 2)?;
            let topic = text_arg(context, 3)?;
            let summary = text_arg(context, 4)?;
            let text = text_arg(context, 5)?;
            // `row_to_entry` treats a legacy NULL JSON column as an empty
            // array. Mirror that fallback so candidate selection cannot fail
            // before final ranking sees the same row.
            let keywords = optional_text_arg(context, 6)?;
            let entities = optional_text_arg(context, 7)?;
            Ok(crate::scorer::symbolic_score_stored_entry(
                &query,
                &[&id, &path, &topic, &summary, &text],
                &keywords,
                &entities,
            ))
        },
    )?;
    Ok(())
}

/// A `TEXT` argument borrowed from SQLite instead of copied into a `String`.
/// Any other value (NULL, a number, invalid UTF-8) goes through
/// `Context::get::<String>`, so it converts or fails exactly as before.
fn text_arg<'a>(
    context: &'a rusqlite::functions::Context<'_>,
    idx: usize,
) -> rusqlite::Result<Cow<'a, str>> {
    if let rusqlite::types::ValueRef::Text(bytes) = context.get_raw(idx) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            return Ok(Cow::Borrowed(text));
        }
    }
    context.get::<String>(idx).map(Cow::Owned)
}

/// [`text_arg`] for a nullable column: NULL reads as `""`, like
/// `get::<Option<String>>().unwrap_or_default()`.
fn optional_text_arg<'a>(
    context: &'a rusqlite::functions::Context<'_>,
    idx: usize,
) -> rusqlite::Result<Cow<'a, str>> {
    if let rusqlite::types::ValueRef::Null = context.get_raw(idx) {
        return Ok(Cow::Borrowed(""));
    }
    text_arg(context, idx)
}

fn symbolic_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = crate::scorer::tokenize(query)
        .into_iter()
        .filter(|term| term.len() >= 3)
        .collect();
    terms.extend(
        query
            .split_whitespace()
            .map(|term| {
                term.trim_matches(|c: char| {
                    !c.is_alphanumeric() && !matches!(c, '-' | '_' | '/' | '.')
                })
                .to_ascii_lowercase()
            })
            .filter(|term| term.len() >= 3),
    );
    terms.sort();
    terms.dedup();
    terms.sort_by_key(|term| std::cmp::Reverse(term.len()));
    terms.truncate(12);
    terms
}

/// FTS5 trigram MATCH needs ≥3 Unicode characters per term. Byte-length
/// gating in [`symbolic_terms`] is necessary but not sufficient (one CJK
/// character is 3 UTF-8 bytes / 1 char).
fn terms_trigram_match_eligible(terms: &[String]) -> bool {
    !terms.is_empty() && terms.iter().all(|term| term.chars().count() >= 3)
}

fn symbolic_term_match_clause(parameter_index: usize) -> String {
    symbolic_term_match_clause_on_alias("", parameter_index)
}

fn symbolic_term_match_clause_on_alias(alias: &str, parameter_index: usize) -> String {
    let prefix = if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    };
    format!(
        "({prefix}id LIKE ?{parameter_index} ESCAPE '\\'
          OR {prefix}path LIKE ?{parameter_index} ESCAPE '\\'
          OR {prefix}summary LIKE ?{parameter_index} ESCAPE '\\'
          OR {prefix}text LIKE ?{parameter_index} ESCAPE '\\'
          OR {prefix}keywords LIKE ?{parameter_index} ESCAPE '\\'
          OR {prefix}entities LIKE ?{parameter_index} ESCAPE '\\'
          OR {prefix}topic LIKE ?{parameter_index} ESCAPE '\\')"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tachi#1569 (c): with the gate off — which is what every non-Wiki store
    /// resolves — the generated query text is byte-identical to a build with
    /// no Wiki clause at all. The clause is spliced, not conditionally
    /// formatted, so "off" has to mean *zero characters*, not a harmless
    /// `AND 1=1`.
    #[test]
    fn a_non_wiki_store_adds_no_query_text() {
        for path_prefix in [None, Some("/notes"), Some("/recall-cache")] {
            let gate = WikiCorpusGate::resolve(false, path_prefix);
            assert_eq!(
                gate.splice(true),
                "",
                "qualified splice must be empty for a non-wiki store ({path_prefix:?})"
            );
            assert_eq!(
                gate.splice(false),
                "",
                "unqualified splice must be empty for a non-wiki store ({path_prefix:?})"
            );
        }
        assert_eq!(WikiCorpusGate::off().splice(true), "");
        assert_eq!(
            symbolic_trigram_select_sql("m.id", None),
            SYMBOLIC_TRIGRAM_SELECT_SQL_TEMPLATE
                .replace("{columns}", "m.id")
                .replace("{surface_clause}", "")
                .replace("{wiki_clause}", ""),
            "the ungated trigram statement (receipts EXPLAIN harness) must keep its exact text"
        );
    }

    /// The store-identity half is sufficient on its own: no `path_prefix`
    /// needed, which is the whole point of tachi#1569.
    #[test]
    fn store_identity_alone_turns_the_gate_on() {
        let gate = WikiCorpusGate::resolve(true, None);
        assert!(gate.splice(true).starts_with(" AND ("));
        assert!(
            gate.splice(true).contains("m.path != '/wiki/_log'"),
            "the qualified form must use m.-qualified columns"
        );
        assert!(
            gate.splice(false).contains("path != '/wiki/_log'")
                && !gate.splice(false).contains("m.path"),
            "the unqualified form must not reference the join alias"
        );

        // …and the request-shape half still works for a wiki-prefixed query
        // against a store that merely holds wiki rows.
        assert!(!WikiCorpusGate::resolve(false, Some("/wiki"))
            .splice(true)
            .is_empty());
    }

    /// The recall-cache opt-in drops exactly the cache terms and nothing else.
    #[test]
    fn the_opt_in_drops_only_the_recall_cache_terms() {
        let opted_in = WikiCorpusGate::resolve(true, Some("/recall-cache")).splice(true);
        assert!(!opted_in.is_empty(), "the gate still fires when opted in");
        assert!(
            !opted_in.contains("recall_rerank_cache"),
            "the cache terms must be gone: {opted_in}"
        );
        assert!(
            opted_in.contains("m.path != '/wiki/_log'") && opted_in.contains("anchor:*"),
            "every other internal class must survive the opt-in: {opted_in}"
        );

        let strict = WikiCorpusGate::resolve(true, Some("/wiki")).splice(true);
        assert!(strict.contains("recall_rerank_cache"));
    }

    /// The typo-fallback prefilter is store-keyed only (see
    /// `WikiCorpusGate::store_keyed_only`): a `/wiki` prefix does not turn it
    /// on, store identity does.
    #[test]
    fn the_typo_prefilter_splice_is_store_keyed_only() {
        assert_eq!(wiki_corpus_store_sql_splice(false, Some("/wiki"), true), "");
        assert!(!wiki_corpus_store_sql_splice(true, None, true).is_empty());
    }
}
