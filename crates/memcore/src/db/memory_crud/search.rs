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
    escape_like_pattern, normalize_sqlite_as_of, row_to_entry_indexed, serialize_f32,
    simple_query_input, MEMORY_SELECT_COLUMNS, MEMORY_SELECT_COLUMNS_QUALIFIED,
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
    let name = domain.map(str::to_owned);
    search_vec_with_domains(
        conn,
        query_vec,
        top_k,
        include_archived,
        include_superseded,
        path_prefix,
        as_of,
        surface,
        wiki_corpus_store,
        name.as_ref().map(std::slice::from_ref),
    )
}
#[allow(clippy::too_many_arguments)] // reason=bounded vector-channel argument list shared by the hybrid search callers; expires=2027-06-07; owner=kckylechen1
pub(crate) fn search_vec_with_domains(
    conn: &Connection,
    query_vec: &[f32],
    top_k: usize,
    include_archived: bool,
    include_superseded: bool,
    path_prefix: Option<&str>,
    as_of: Option<&str>,
    surface: Option<Surface>,
    wiki_corpus_store: bool,
    domain: Option<&[String]>,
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
    domain: Option<&[String]>,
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
                 AND m.domain IN (SELECT value FROM json_each(?7))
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
                crate::search::domain_json(domain)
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
    domain: Option<&[String]>,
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
    domain: Option<&[String]>,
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
              AND (?7 IS NULL OR m.domain IN (SELECT value FROM json_each(?7)))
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
            domain.map(crate::search::domain_json)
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
    domain: Option<&[String]>,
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
        let mut non_cjk_trigram_terms: Vec<String> = all_terms
            .iter()
            .filter(|term| !term.chars().any(crate::noise::is_cjk) && term.chars().count() >= 3)
            .cloned()
            .collect();
        // When 12+ multi-character CJK whitespace clauses starve every short
        // (3..=5 byte) ASCII anchor out of `symbolic_terms`'s byte-length top-12,
        // recover those truncated non-CJK trigrams from the full tokenizer
        // without altering queries that already kept non-CJK terms in `all_terms`.
        let rescued_truncated_ascii =
            if non_cjk_trigram_terms.is_empty() && query.chars().any(crate::noise::is_cjk) {
                for token in crate::scorer::tokenize(query) {
                    if !token.chars().any(crate::noise::is_cjk)
                        && token.chars().count() >= 3
                        && !non_cjk_trigram_terms.contains(&token)
                    {
                        non_cjk_trigram_terms.push(token);
                    }
                }
                !non_cjk_trigram_terms.is_empty()
            } else {
                false
            };
        if !non_cjk_trigram_terms.is_empty()
            && (rescued_truncated_ascii || non_cjk_trigram_terms.len() < all_terms.len())
        {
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
    map_row: row_to_entry_indexed,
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
    domain: Option<&[String]>,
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
    domain: Option<&[String]>,
) -> String {
    let sql = SYMBOLIC_TRIGRAM_SELECT_SQL_TEMPLATE
        .replace("{columns}", columns)
        .replace("{surface_clause}", &surface_sql_splice(surface, true))
        .replace("{wiki_clause}", &wiki_gate.splice(true));
    if domain.is_some() {
        sql.replace(
            " AND m.id NOT LIKE 'anchor:%'",
            " AND m.id NOT LIKE 'anchor:%' AND m.domain IN (SELECT value FROM json_each(?8))",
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
    domain: Option<&[String]>,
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
        params.push(crate::search::domain_json(domain).into());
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

/// Pre-#1331 full-table scan. Kept as the path-prefix-only path and as a
/// fallback when `memories_symbolic_fts` is absent (legacy test fixtures), and
/// for queries with a term shorter than three characters. Each row is tested
/// by [`SymbolicTerms::matches`], which selects exactly the rows the former
/// per-term `LIKE` did.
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
    domain: Option<&[String]>,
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
        params.push(serde_json::to_string(terms).unwrap_or_default().into());
        let idx = params.len();
        params.push(
            serde_json::to_string(&LikeSettings::read(conn)?)
                .expect("a bool and an optional usize serialize")
                .into(),
        );
        sql.push_str(&format!(
            " AND tachi_symbolic_match(?{idx}, ?{}, id, path, summary, text, keywords, entities, topic)",
            idx + 1
        ));
    }

    if let Some(domain) = domain {
        params.push(crate::search::domain_json(domain).into());
        sql.push_str(&format!(
            " AND domain IN (SELECT value FROM json_each(?{}))",
            params.len()
        ));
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

    // Fixed text per (projection, surface, gate, terms-present, domain): the
    // terms travel as one bound parameter, so repeat searches are served from
    // the statement cache (audit A6).
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), shape.map_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// What the connection's `LIKE` does to a pattern. The table scan binds it
/// next to the terms, so the function stays a pure function of its arguments.
#[derive(serde::Deserialize, serde::Serialize)]
struct LikeSettings {
    /// ASCII letters match in both cases: `PRAGMA case_sensitive_like` is off.
    fold_ascii: bool,
    /// `SQLITE_LIMIT_LIKE_PATTERN_LENGTH`, the pattern size in bytes above
    /// which LIKE fails; `None` when it is not enforced.
    pattern_limit: Option<usize>,
}

impl LikeSettings {
    fn read(conn: &Connection) -> rusqlite::Result<Self> {
        let pattern_limit =
            usize::try_from(conn.limit(rusqlite::limits::Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH)?)
                .ok();
        // `PRAGMA case_sensitive_like` sets the mode but returns no row, so
        // ask LIKE itself. Under a limit of zero every pattern fails, this
        // one included, and no term's pattern gets as far as folding: keep
        // the default rather than fail a search that reaches no row.
        let fold_ascii = if pattern_limit == Some(0) {
            true
        } else {
            conn.query_row("SELECT 'A' LIKE 'a'", [], |row| row.get(0))?
        };
        Ok(Self {
            fold_ascii,
            pattern_limit,
        })
    }
}

/// Terms of one symbolic table-scan query, built once per statement
/// execution under the bound [`LikeSettings`].
struct SymbolicTerms {
    /// Query terms as written, without LIKE escaping.
    terms: Vec<Vec<u8>>,
    /// The `LIKE` patterns the table scan used to bind, one per term:
    /// `'%' || term || '%'` with `\`, `%` and `_` escaped.
    patterns: Vec<Vec<u8>>,
    /// Terms whose first byte is `b`, for each byte `b`; an ASCII letter
    /// lists both of its cases where LIKE folds them.
    first: [u32; 256],
    /// Every term fits [`Self::first`] and none is empty or holds a NUL
    /// byte, so valid UTF-8 columns can take the single-pass scan.
    single_pass: bool,
    fold_ascii: bool,
    /// A term's pattern is over the connection's LIKE pattern limit. That
    /// term and the ones after it are left out: LIKE reports an over-long
    /// pattern only once it reaches it, which is for a row that no earlier
    /// term matched.
    pattern_too_long: bool,
}

impl SymbolicTerms {
    /// Arguments that are not the JSON list of terms and the JSON
    /// [`LikeSettings`] the table scan binds are a bug in the caller: fail
    /// the query instead of matching no row.
    fn new(json: &str, like_json: &str) -> rusqlite::Result<Self> {
        let terms: Vec<String> =
            serde_json::from_str(json).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let like: LikeSettings =
            serde_json::from_str(like_json).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let mut this = Self {
            terms: Vec::new(),
            patterns: Vec::new(),
            first: [0; 256],
            single_pass: true,
            fold_ascii: like.fold_ascii,
            pattern_too_long: false,
        };
        for term in &terms {
            let mut pattern = Vec::with_capacity(term.len() + 2);
            pattern.push(b'%');
            pattern.extend_from_slice(escape_like_pattern(term).as_bytes());
            pattern.push(b'%');
            if like
                .pattern_limit
                .is_some_and(|limit| pattern.len() > limit)
            {
                this.pattern_too_long = true;
                break;
            }
            this.terms.push(term.as_bytes().to_vec());
            this.patterns.push(pattern);
        }
        this.single_pass = this.terms.len() <= 32
            && this
                .terms
                .iter()
                .all(|term| !term.is_empty() && !term.contains(&0));
        if this.single_pass {
            for (index, term) in this.terms.iter().enumerate() {
                let lead = term[0];
                let bit = 1_u32 << index;
                this.first[usize::from(lead)] |= bit;
                if like.fold_ascii && lead.is_ascii_alphabetic() {
                    this.first[usize::from(lead ^ 0x20)] |= bit;
                }
            }
        }
        Ok(this)
    }

    /// Whether a term occurs in `column` exactly where
    /// `column LIKE '%' || term || '%' ESCAPE '\'` holds.
    fn matches(&self, column: &[u8]) -> bool {
        if !self.single_pass || std::str::from_utf8(column).is_err() {
            return self
                .patterns
                .iter()
                .any(|pattern| sqlite_like(pattern, column, self.fold_ascii));
        }
        for (index, &byte) in column.iter().enumerate() {
            if byte == 0 {
                break;
            }
            let mut candidates = self.first[usize::from(byte)];
            while candidates != 0 {
                let term = &self.terms[candidates.trailing_zeros() as usize];
                candidates &= candidates - 1;
                let head = column[index..].get(..term.len());
                let found = |head: &[u8]| {
                    if self.fold_ascii {
                        head.eq_ignore_ascii_case(term)
                    } else {
                        head == term
                    }
                };
                if head.is_some_and(found) {
                    return true;
                }
            }
        }
        false
    }
}

/// `string LIKE pattern ESCAPE '\'` as SQLite evaluates it.
fn sqlite_like(pattern: &[u8], string: &[u8], fold_ascii: bool) -> bool {
    sqlite_pattern_compare(c_str(pattern), c_str(string), fold_ascii) == SqliteMatch::Match
}

/// `bytes` up to its first NUL byte: the C string LIKE reads.
fn c_str(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    &bytes[..end]
}

/// The result of one SQLite `patternCompare` call. `NoWildcardMatch` is also
/// a miss; a caller that is scanning for the next start position retries only
/// on `NoMatch`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SqliteMatch {
    Match,
    NoMatch,
    NoWildcardMatch,
}

/// SQLite's `patternCompare` for `LIKE ... ESCAPE '\'` (3.54.1), transcribed
/// so that it also holds for bytes that are not valid UTF-8. Both slices are
/// NUL-free: the end of either is the terminator LIKE reads. `fold_ascii` is
/// its `noCase`.
fn sqlite_pattern_compare(mut pattern: &[u8], mut string: &[u8], fold_ascii: bool) -> SqliteMatch {
    /// SQLite's `Utf8Read`: the next code point, 0 at the end of the text.
    fn read(text: &mut &[u8]) -> u32 {
        let Some((&lead, rest)) = text.split_first() else {
            return 0;
        };
        *text = rest;
        if lead < 0xC0 {
            return u32::from(lead);
        }
        // `sqlite3Utf8Trans1`: payload bits of each lead byte from 0xC0 on.
        const PAYLOAD: [u8; 64] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b,
            0x1c, 0x1d, 0x1e, 0x1f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09,
            0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
            0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
        ];
        let mut code = u32::from(PAYLOAD[usize::from(lead - 0xC0)]);
        while let Some((&byte, rest)) = text.split_first() {
            if byte & 0xC0 != 0x80 {
                break;
            }
            code = code.wrapping_shl(6).wrapping_add(u32::from(byte) & 0x3F);
            *text = rest;
        }
        if code < 0x80 || (code & 0xFFFF_F800) == 0xD800 {
            code = 0xFFFD;
        }
        code
    }

    const WILDCARD: u32 = b'%' as u32;
    const SINGLE: u32 = b'_' as u32;
    const ESCAPE: u32 = b'\\' as u32;

    loop {
        // `zEscaped` is the pattern position right after an escape, which
        // equals the current position only in the iteration that read it.
        let mut escaped = false;
        let mut c = read(&mut pattern);
        if c == 0 {
            break;
        }
        if c == WILDCARD {
            let c = loop {
                match read(&mut pattern) {
                    WILDCARD => continue,
                    SINGLE => {
                        if read(&mut string) == 0 {
                            return SqliteMatch::NoWildcardMatch;
                        }
                    }
                    c => break c,
                }
            };
            if c == 0 {
                return SqliteMatch::Match;
            }
            // LIKE has no `[...]` sets, so an escape here quotes the next
            // character: the one the string is searched for.
            let c = if c == ESCAPE {
                let c = read(&mut pattern);
                if c == 0 {
                    return SqliteMatch::NoWildcardMatch;
                }
                c
            } else {
                c
            };
            if c < 0x80 {
                let upper = (c as u8).to_ascii_uppercase();
                let lower = (c as u8).to_ascii_lowercase();
                let first = if fold_ascii { upper } else { c as u8 };
                while let Some(skip) = string
                    .iter()
                    .position(|&byte| byte == first || (fold_ascii && byte == lower))
                {
                    string = &string[skip + 1..];
                    let outcome = sqlite_pattern_compare(pattern, string, fold_ascii);
                    if outcome != SqliteMatch::NoMatch {
                        return outcome;
                    }
                }
            } else {
                while !string.is_empty() {
                    let found = read(&mut string);
                    if found != c {
                        continue;
                    }
                    let outcome = sqlite_pattern_compare(pattern, string, fold_ascii);
                    if outcome != SqliteMatch::NoMatch {
                        return outcome;
                    }
                }
            }
            return SqliteMatch::NoWildcardMatch;
        }
        if c == ESCAPE {
            c = read(&mut pattern);
            if c == 0 {
                return SqliteMatch::NoMatch;
            }
            escaped = true;
        }
        let found = read(&mut string);
        if c == found {
            continue;
        }
        // LIKE folds case for ASCII only, and only where it folds at all.
        if fold_ascii && c < 0x80 && found < 0x80 && (c as u8).eq_ignore_ascii_case(&(found as u8))
        {
            continue;
        }
        if c == SINGLE && !escaped && found != 0 {
            continue;
        }
        return SqliteMatch::NoMatch;
    }
    if string.is_empty() {
        SqliteMatch::Match
    } else {
        SqliteMatch::NoMatch
    }
}

/// Argument `index` as the bytes LIKE compares: TEXT and BLOB values keep
/// their stored bytes and NULL matches nothing. The columns this reads have
/// TEXT affinity, so no other value class can reach them. A BLOB in a
/// database whose encoding is not UTF-8 is the one value LIKE would read
/// differently (in that encoding). Tachi creates UTF-8 databases and its
/// typed writes store TEXT; a writer that re-inserts a stored row's values,
/// such as the quarantine restore, carries such a value only if one was
/// already stored.
fn value_bytes<'a>(
    context: &'a rusqlite::functions::Context<'_>,
    index: usize,
) -> Option<&'a [u8]> {
    match context.get_raw(index) {
        rusqlite::types::ValueRef::Text(bytes) | rusqlite::types::ValueRef::Blob(bytes) => {
            Some(bytes)
        }
        _ => None,
    }
}

/// Client-data key marking a connection on which `tachi_symbolic_score` is
/// registered.
const SYMBOLIC_SCORE_REGISTERED_KEY: &std::ffi::CStr = c"tachi.symbolic_score_registered";

/// Register `tachi_symbolic_score` and `tachi_symbolic_match` unless this
/// connection already has them.
///
/// Store open paths call this once per connection. Symbolic search calls it
/// again as the fallback for bare connections, and it is then a single
/// client-data lookup: re-running `create_scalar_function` on every search
/// would expire every prepared statement on the connection (SQLite
/// redefinition semantics), defeating the statement cache (audit A6).
pub(crate) fn ensure_symbolic_score_function(conn: &Connection) -> Result<(), MemoryError> {
    if crate::db::common::connection_flag_set(conn, SYMBOLIC_SCORE_REGISTERED_KEY) {
        return Ok(());
    }
    register_symbolic_score_function(conn)?;
    // A failed set only means a later call registers the function again,
    // which is the pre-cache behaviour, so it is ignored.
    crate::db::common::set_connection_flag(conn, SYMBOLIC_SCORE_REGISTERED_KEY);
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
    // The table-scan half of symbolic retrieval: the terms, the connection's
    // LIKE settings, then the seven columns. One pass over each column
    // answers every term at once, where the `LIKE` OR-chain it replaced
    // rescanned the row once per term (up to twelve for a Chinese query,
    // whose single-character terms are all too short for the trigram index).
    conn.create_scalar_function(
        "tachi_symbolic_match",
        9,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |context| {
            // Both bound arguments are fixed for one statement execution.
            let terms = match context.get_aux::<SymbolicTerms>(0)? {
                Some(terms) => terms,
                None => context.set_aux(
                    0,
                    SymbolicTerms::new(&context.get::<String>(0)?, &context.get::<String>(1)?)?,
                )?,
            };
            let matched = (2..9).any(|index| {
                value_bytes(context, index).is_some_and(|column| terms.matches(column))
            });
            // LIKE refuses an over-long pattern only once it reaches it, so a
            // row that an earlier term matched never sees the error.
            if !matched && terms.pattern_too_long {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
                    Some("LIKE or GLOB pattern too complex".to_owned()),
                ));
            }
            Ok(matched)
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

    /// `tachi_symbolic_match` replaced the per-term `LIKE` of the table-scan
    /// path, so it has to agree with that `LIKE` wherever the two could part
    /// ways: ASCII case folding on both of its paths, the `ESCAPE`
    /// characters, NUL bytes, column bytes that are not valid UTF-8, a
    /// case-sensitive LIKE, and the pattern length limit.
    #[test]
    fn symbolic_match_agrees_with_the_like_it_replaced() {
        use rusqlite::limits::Limit;

        const TOO_COMPLEX: &str = "LIKE or GLOB pattern too complex";
        let conn = Connection::open_in_memory().expect("open memory db");
        ensure_symbolic_score_function(&conn).expect("register symbolic functions");

        // ASCII in both cases, the LIKE wildcards and escape, NUL, and the
        // bytes of valid and malformed UTF-8 alike.
        let alphabet = [
            b'a', b'A', b'0', b'_', b'%', b'\\', 0x00, b' ', 0xC0, 0x80, 0xC1, 0x81, 0xE4, 0xB8,
            0xAD, 0xED, 0xA0, 0x80, 0xF0, 0x9F, 0x98, 0xF4, 0x90, 0xBF, 0xFF,
        ];
        // Whole characters, so these columns are valid UTF-8 like every
        // stored row and take the single-pass scan.
        let pieces = [
            "a", "A", "0", "_", "%", "\\", " ", "中", "文", "事", "务", "回", "滚", "Σ", "σ", "ς",
            "é", "É", "😀", "한", "\0", "ab", "AB", "Ab", "aB", "xy", "XY", "xY", "Xy",
        ];
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Malformed lead bytes that `sqlite3Utf8Read` turns into an ASCII or
        // U+FFFD code point, where LIKE and a byte-wise scan would part ways.
        let mut columns: Vec<Vec<u8>> = vec![
            // The rows the table starts with; see `LEADING_ROWS`.
            b"a".to_vec(),
            "中".as_bytes().to_vec(),
            b"ab".to_vec(),
            b"a\xc1\x81b".to_vec(),
            b"\xc1\x81\xc1\x81".to_vec(),
            b"\xc0\x80\xc1\x81".to_vec(),
            b"\xed\xa0\x80a".to_vec(),
            b"\xf4\x90\x80\x80a".to_vec(),
            "中a文\u{FFFD}".as_bytes().to_vec(),
            "事务回滚".as_bytes().to_vec(),
            b"A_a0\\".to_vec(),
            b"%%__\\\\".to_vec(),
            b"a\0b".to_vec(),
            // Multi-letter words in damaged rows: only the ported path reads
            // them, and it has to fold, or not fold, after the first letter.
            b"AB\xc1\x81".to_vec(),
            b"\xc1\x81Ab".to_vec(),
            b"aB\xffXy".to_vec(),
            b"\xffXy\x80".to_vec(),
        ];
        columns.extend((0..400).map(|_| {
            (0..next() % 14)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect()
        }));
        columns.extend((0..400).map(|_| {
            (0..next() % 14)
                .map(|_| pieces[(next() % pieces.len() as u64) as usize])
                .collect::<String>()
                .into_bytes()
        }));

        /// Rows ahead of the NULL row that match the common first terms, so
        /// an over-long later term fails on a row that follows a kept one.
        const LEADING_ROWS: usize = 3;

        let term_sets: Vec<Vec<String>> = vec![
            vec!["a".into(), "中文".into()],
            vec!["a".into(), "é".into(), "😀".into()],
            vec!["中".into(), "中文".into()],
            vec![],
            vec!["a".into()],
            vec!["A".into()],
            vec!["a0".into()],
            vec!["\0".into()],
            vec!["a\0b".into()],
            vec!["_".into()],
            vec!["%".into()],
            vec!["\\".into()],
            vec!["\\".into(), "%%".into()],
            vec!["中".into()],
            vec!["中".into(), "文".into()],
            vec!["中文".into()],
            vec!["\u{FFFD}".into()],
            vec!["Σ".into()],
            vec!["σ".into()],
            vec!["ς".into()],
            vec!["事务".into(), "回滚".into()],
            vec![
                "é".into(),
                "É".into(),
                "한".into(),
                "😀".into(),
                "0_".into(),
            ],
            vec!["ab".into()],
            vec!["aB".into()],
            vec!["Ab".into(), "xY".into()],
            // A NUL term sends every column down the ported path.
            vec!["\0".into(), "aB".into(), "Xy".into()],
            // Past what the single-pass table holds: only the ported path runs.
            (0..30)
                .map(|index| format!("t{index}"))
                .chain(["ab", "AB", "Xy", "xY"].map(str::to_owned))
                .collect(),
        ];

        // The LIKE settings the function is told about. With a limit of five
        // bytes the two- and three-character CJK and emoji patterns are the
        // over-long ones; with a limit of zero every pattern is.
        for (case_sensitive_like, pattern_limit) in [
            (false, 50_000),
            (true, 50_000),
            (false, 5),
            (true, 5),
            (false, 0),
            (true, 0),
        ] {
            conn.execute_batch(&format!(
                "PRAGMA case_sensitive_like = {}",
                if case_sensitive_like { "ON" } else { "OFF" }
            ))
            .expect("set LIKE case sensitivity");
            conn.set_limit(Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, pattern_limit)
                .expect("set LIKE pattern limit");
            let like_settings = serde_json::to_string(
                &LikeSettings::read(&conn).expect("reading the settings is itself a plain query"),
            )
            .expect("serialize LIKE settings");

            for affinity in ["TEXT", "BLOB"] {
                conn.execute_batch(&format!(
                    "DROP TABLE IF EXISTS probe; CREATE TABLE probe (v {affinity})"
                ))
                .expect("create probe table");
                {
                    // A BLOB stays a BLOB in either column; CAST makes the TEXT
                    // table hold its bytes under the TEXT class, like a damaged
                    // text row would.
                    let insert_sql = if affinity == "TEXT" {
                        "INSERT INTO probe (v) VALUES (CAST(?1 AS TEXT))"
                    } else {
                        "INSERT INTO probe (v) VALUES (?1)"
                    };
                    let mut insert = conn.prepare_cached(insert_sql).expect("prepare insert");
                    let mut insert_all = |columns: &[Vec<u8>], null: bool| {
                        if null {
                            conn.execute("INSERT INTO probe (v) VALUES (NULL)", [])
                                .expect("insert NULL");
                        }
                        for column in columns {
                            insert.execute([column.as_slice()]).expect("insert column");
                        }
                    };
                    // Rows that match the common first terms come first, so
                    // an over-long later term fails on a row that follows a
                    // kept one.
                    insert_all(&columns[..LEADING_ROWS], false);
                    insert_all(&columns[LEADING_ROWS..], true);
                }
                let rows = columns.len() + 1;
                // The NULL row sits after the leading rows.
                let column_at = |index: usize| -> Option<&[u8]> {
                    match index.cmp(&LEADING_ROWS) {
                        std::cmp::Ordering::Less => Some(columns[index].as_slice()),
                        std::cmp::Ordering::Equal => None,
                        std::cmp::Ordering::Greater => columns.get(index - 1).map(Vec::as_slice),
                    }
                };

                let mut like = conn
                    .prepare_cached("SELECT v LIKE ?1 ESCAPE '\\' FROM probe")
                    .expect("prepare LIKE");
                // The other six columns are NULL so the function, like the
                // single `LIKE` below, answers from `v` alone.
                let mut matcher = conn
                    .prepare_cached(
                        "SELECT tachi_symbolic_match(?1, ?2, NULL, NULL, NULL, NULL, NULL, NULL, v) FROM probe",
                    )
                    .expect("prepare matcher");

                // Rows kept on each of the matcher's two paths, and rows dropped
                // there. All four counts have to be non-zero where any pattern
                // fits under the limit, or the corpus would not be telling
                // that path apart from LIKE.
                let mut outcomes = [0_u32; 4];
                let mut too_complex_rows = 0_u32;
                let mut errors_after_a_kept_row = 0_u32;
                for terms in &term_sets {
                    // The rows the old OR-chain kept, term by term. A row that
                    // an earlier term matched never reaches a later term's
                    // LIKE, so it never sees that pattern's error.
                    let mut expected: Vec<Result<bool, ()>> = vec![Ok(false); rows];
                    for term in terms {
                        let pattern = format!("%{}%", escape_like_pattern(term));
                        let likes: rusqlite::Result<Vec<Option<bool>>> = like
                            .query_map([&pattern], |row| row.get::<_, Option<bool>>(0))
                            .and_then(|rows| rows.collect());
                        for (index, slot) in expected.iter_mut().enumerate() {
                            // A row an earlier term matched, or whose LIKE
                            // already failed, never reaches this term.
                            if *slot != Ok(false) {
                                continue;
                            }
                            match &likes {
                                Ok(likes) => *slot = Ok(likes[index].unwrap_or(false)),
                                Err(error) => {
                                    assert_eq!(error.to_string(), TOO_COMPLEX);
                                    *slot = Err(());
                                }
                            }
                        }
                    }

                    let json = serde_json::to_string(terms).expect("serialize terms");
                    let mut matched = matcher
                        .query_map(params![json, &like_settings], |row| row.get::<_, bool>(0))
                        .expect("start matcher");
                    let mut stopped_at = None;
                    let mut kept_before = false;
                    for (index, want) in expected.iter().enumerate() {
                        let column = || column_at(index);
                        match (want, matched.next().expect("the matcher stopped early")) {
                            (Ok(want), Ok(got)) => assert_eq!(
                                *want,
                                got,
                                "{affinity}, case-sensitive {case_sensitive_like}, limit \
                                 {pattern_limit}: column {index} ({:?}), terms {terms:?}",
                                column()
                            ),
                            (Err(()), Err(error)) => {
                                assert_eq!(
                                    error.to_string(),
                                    TOO_COMPLEX,
                                    "{affinity}, case-sensitive {case_sensitive_like}, limit \
                                     {pattern_limit}: column {index} ({:?}), terms {terms:?}",
                                    column()
                                );
                                too_complex_rows += 1;
                                stopped_at = Some(index);
                                break;
                            }
                            (want, got) => panic!(
                                "{affinity}, case-sensitive {case_sensitive_like}, limit {}: \
                                 column {index} ({:?}), terms {terms:?}: LIKE said {want:?}, \
                                 the matcher said {got:?}",
                                pattern_limit,
                                column()
                            ),
                        }
                        kept_before |= want == &Ok(true);
                        if let Some(column) = column_at(index) {
                            let single_pass = terms.len() <= 32
                                && terms
                                    .iter()
                                    .all(|term| !term.is_empty() && !term.contains('\0'));
                            let ported = !single_pass || std::str::from_utf8(column).is_err();
                            outcomes[usize::from(ported) * 2 + usize::from(want == &Ok(true))] += 1;
                        }
                    }
                    if stopped_at.is_some_and(|index| index > 0 && kept_before) {
                        errors_after_a_kept_row += 1;
                    }
                    if stopped_at.is_none() {
                        assert!(
                            matched.next().is_none(),
                            "the matcher yielded a row past the table"
                        );
                    }
                }
                if pattern_limit != 0 {
                    assert!(
                        outcomes.iter().all(|&count| count > 0),
                        "{affinity}, case-sensitive {case_sensitive_like}, limit {pattern_limit}: \
                         {outcomes:?}"
                    );
                }
                assert_eq!(
                    too_complex_rows > 0,
                    pattern_limit != 50_000,
                    "{affinity}, case-sensitive {case_sensitive_like}, limit {pattern_limit}: \
                     the pattern limit was exercised {too_complex_rows} times"
                );
                // Only where some patterns fit and others do not can the
                // error land past the first row.
                if pattern_limit != 0 && pattern_limit != 50_000 {
                    assert!(
                        errors_after_a_kept_row > 0,
                        "{affinity}, case-sensitive {case_sensitive_like}, limit {pattern_limit}: \
                         no over-long pattern failed on a row after a kept one"
                    );
                }

                // An empty table evaluates no LIKE, so an over-long first term
                // is not an error there, for LIKE and for the function alike.
                conn.execute_batch(&format!(
                    "DROP TABLE probe; CREATE TABLE probe (v {affinity})"
                ))
                .expect("recreate the probe table empty");
                let pattern = "%中文%";
                let likes: rusqlite::Result<Vec<Option<bool>>> = like
                    .query_map([&pattern], |row| row.get::<_, Option<bool>>(0))
                    .and_then(|rows| rows.collect());
                assert_eq!(likes.expect("LIKE on no row"), Vec::<Option<bool>>::new());
                let json =
                    serde_json::to_string(&vec!["中文".to_owned()]).expect("serialize terms");
                let matched: rusqlite::Result<Vec<bool>> = matcher
                    .query_map(params![json, &like_settings], |row| row.get::<_, bool>(0))
                    .and_then(|rows| rows.collect());
                assert_eq!(
                    matched.expect("the function on no row"),
                    Vec::<bool>::new(),
                    "{affinity}, case-sensitive {case_sensitive_like}, limit {pattern_limit}"
                );
            }
        }
    }
}
