//! Cross-library ranking preference for project-bound sessions (tachi#899 / #896 Phase 2).
//!
//! When hybrid search merges **global + project** rows, pure `final_score` sort
//! lets older global roadmap/review noise bury a recent project decision
//! (ops-audit multi-DB case: expected project id rank 5 pre-fix).
//!
//! Policy (provisional knobs, not flat magic in call sites):
//! - Apply only when both scopes are present in the candidate set.
//! - Skip wiki-scoped queries (`path_prefix` under `/wiki`) so deliberate
//!   global/wiki research is not demoted.
//! - Multiply project-row `final_score` by `1 + boost` (default calibrated on
//!   the #897 multi-DB fixture), then re-sort with Project-before-Global
//!   tie-break.
//!
//! Escape hatch semantics — **owner-ratified, tachi#911 tail-sweep verdict A**
//! (multiplier-only; do not silently flip to "disable everything" without a
//! fresh owner decision, see tachi#911/#902 review thread): setting
//! `TACHI_RECALL_CROSS_LIBRARY_PROJECT_BOOST=0` disables ONLY the score
//! multiplier (`final_score *= 1.0 + boost` is skipped at `boost <= 0.0`).
//! The Project-before-Global tie-break below is a *separate, intentional*
//! policy — "on an exact score tie, prefer the project row" — and it stays
//! in effect even at `boost=0`. In other words: `boost=0` means "don't
//! artificially inflate project scores," not "don't care about project vs.
//! global at all." This function still returns `true` and still runs its
//! own sort (with the scope tie-break) whenever both scopes are present and
//! the query is non-wiki-scoped, regardless of boost value; it only returns
//! `false` (caller falls back to a plain `final_score` sort with no scope
//! tie-break) for the empty / single-scope / wiki-scoped cases.

use crate::memory_search_ops::search_helpers::ScopedSearchRow;
use crate::tool_params::SearchMemoryParams;
use crate::DbScope;
#[cfg(test)]
use memcore::SearchResult;

/// Default additive boost: project `final_score *= 1.0 + boost`.
///
/// Calibrated against `ops_audit_cross_library_dilution_*` (#897 fixture):
/// pre-fix project decision sat at rank ~5 under lexical multi-DB merge.
/// Raise only with ops-audit red→green evidence; never lower silently.
pub(crate) const DEFAULT_CROSS_LIBRARY_PROJECT_BOOST: f64 = 0.85;

/// Read provisional boost from env, falling back to the calibrated default.
///
/// Cached via `OnceLock` so search hot paths do not re-parse env on every call
/// (Gemini #902 review). Tests that mutate the env must re-run in a fresh
/// process or accept the first-read value for the process lifetime.
pub(crate) fn cross_library_project_boost() -> f64 {
    static BOOST: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *BOOST.get_or_init(|| {
        std::env::var("TACHI_RECALL_CROSS_LIBRARY_PROJECT_BOOST")
            .ok()
            .and_then(|raw| raw.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(DEFAULT_CROSS_LIBRARY_PROJECT_BOOST)
            .min(10.0)
    })
}

fn wiki_scoped(params: &SearchMemoryParams) -> bool {
    params
        .path_prefix
        .as_deref()
        .map(str::trim)
        .is_some_and(|prefix| prefix == "/wiki" || prefix.starts_with("/wiki/"))
}

/// Apply project-row score preference + stable Project-before-Global tie-break.
///
/// Returns `true` when preference sorting was applied (multi-scope, non-wiki).
/// Returns `false` when the caller must fall back to a plain score sort
/// (empty, single-scope, or wiki-scoped). Centralizing this avoids path_prefix
/// trim mismatches between this module and `rows.rs` (Gemini #902).
pub(crate) fn apply_cross_library_project_preference<R: ScopedSearchRow>(
    results: &mut [R],
    params: &SearchMemoryParams,
) -> bool {
    apply_cross_library_project_preference_with_boost(
        results,
        params,
        cross_library_project_boost(),
    )
}

struct MixedCoverageGate {
    counts: Vec<usize>,
    cjk_pairs: Vec<usize>,
    global_candidates: Vec<(usize, f64)>,
    cjk_coherent_full_globals: Vec<f64>,
}

/// Boost-parameterized core of [`apply_cross_library_project_preference`],
/// split out so the `boost <= 0.0` multiplier-skip path (tachi#911 tail
/// sweep, verdict A) is directly unit-testable: `cross_library_project_boost()`
/// caches its env read in a process-wide `OnceLock`, so a test cannot
/// exercise both the default-boost and boost=0 behaviors in the same test
/// binary by mutating the env var — passing `boost` explicitly sidesteps
/// that.
fn apply_cross_library_project_preference_with_boost<R: ScopedSearchRow>(
    results: &mut [R],
    params: &SearchMemoryParams,
    boost: f64,
) -> bool {
    if results.is_empty() || wiki_scoped(params) {
        return false;
    }
    let mut has_project = false;
    let mut has_global = false;
    for row in results.iter() {
        match row.scope() {
            DbScope::Project => has_project = true,
            DbScope::Global => has_global = true,
        }
        if has_project && has_global {
            break;
        }
    }
    if !has_project || !has_global {
        return false;
    }

    // Verdict A (tachi#911 tail sweep, owner-ratified): `boost <= 0.0` skips
    // ONLY the score multiplier below. The Project-before-Global tie-break in
    // the sort that follows is a separate policy and intentionally still
    // applies — see module doc.
    if boost > 0.0 {
        let effective_query =
            super::rows::query_with_context_symbols(&params.query, &params.context_symbols);
        let mixed_subject = memcore::scorer::MixedNonCjkSubject::new(&effective_query);
        let pool_len = results.len();
        let coverage_gate: Option<MixedCoverageGate> = mixed_subject.as_ref().and_then(|subj| {
            let counts: Vec<usize> = results
                .iter()
                .map(|row| subj.matched_units(&row.result().entry))
                .collect();
            let cjk_pairs: Vec<usize> = results
                .iter()
                .map(|row| subj.cjk_pair_matches(&row.result().entry))
                .collect();
            let max_global = results
                .iter()
                .zip(counts.iter().copied())
                .filter(|(row, _)| matches!(row.scope(), DbScope::Global))
                .map(|(_, c)| c)
                .max()
                .unwrap_or(0);
            let global_candidates: Vec<(usize, f64)> = if max_global >= 2 {
                let max_tier_count = counts.iter().filter(|&&c| c >= max_global).count();
                if pool_len < 4 || max_tier_count.saturating_mul(4) <= pool_len {
                    results
                        .iter()
                        .zip(counts.iter().copied())
                        .filter(|(row, c)| {
                            matches!(row.scope(), DbScope::Global)
                                && *c >= 2
                                && subj.cjk_coherent(&row.result().entry)
                        })
                        .map(|(row, c)| (c, row.result().score.final_score))
                        .filter(|(_, s)| s.is_finite() && *s > 0.0)
                        .collect()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            // When a discriminative subset of candidates satisfies EVERY
            // non-CJK subject span AND strong CJK bigram overlap (>= 3), do not
            // let 1.85x project boost inflate a zero-CJK-overlap project hit
            // above an already higher-scoring Global hit.
            let full_units = subj.unit_count();
            let coherent_tier_count = counts
                .iter()
                .zip(cjk_pairs.iter())
                .filter(|&(&c, &p)| c == full_units && p >= 3)
                .count();
            let cjk_coherent_full_globals: Vec<f64> = if coherent_tier_count > 0
                && (pool_len < 4 || coherent_tier_count.saturating_mul(4) <= pool_len)
            {
                results
                    .iter()
                    .enumerate()
                    .filter(|&(i, row)| {
                        matches!(row.scope(), DbScope::Global)
                            && counts[i] == full_units
                            && cjk_pairs[i] >= 3
                    })
                    .map(|(_, row)| row.result().score.final_score)
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .collect()
            } else {
                Vec::new()
            };
            (!global_candidates.is_empty() || !cjk_coherent_full_globals.is_empty()).then_some(
                MixedCoverageGate {
                    counts,
                    cjk_pairs,
                    global_candidates,
                    cjk_coherent_full_globals,
                },
            )
        });

        let factor = 1.0 + boost;
        for (idx, row) in results.iter_mut().enumerate() {
            if matches!(row.scope(), DbScope::Project) {
                let raw_score = row.result().score.final_score;
                if let Some(gate) = coverage_gate.as_ref() {
                    let project_units = gate.counts[idx];
                    let outcovered_by_stronger_global = gate
                        .global_candidates
                        .iter()
                        .any(|&(g_units, g_score)| g_units > project_units && g_score >= raw_score);
                    let outmatched_by_cjk_coherent_global = gate.cjk_pairs[idx] == 0
                        && gate
                            .cjk_coherent_full_globals
                            .iter()
                            .any(|&g_score| g_score > raw_score);
                    if outcovered_by_stronger_global || outmatched_by_cjk_coherent_global {
                        // Do not inflate a partial-subject or zero-CJK project
                        // hit over a discriminative global row that already
                        // outscored it before project boost.
                        continue;
                    }
                }
                let result = row.result_mut();
                let score = result.score.final_score;
                if score.is_finite() && score > 0.0 {
                    result.score.final_score = score * factor;
                }
            }
        }
    }

    results.sort_by(|a, b| {
        let ar = a.result();
        let br = b.result();
        br.score
            .final_score
            .partial_cmp(&ar.score.final_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| scope_preference_key(a.scope()).cmp(&scope_preference_key(b.scope())))
            .then_with(|| br.entry.timestamp.cmp(&ar.entry.timestamp))
            .then_with(|| ar.entry.id.cmp(&br.entry.id))
    });
    true
}

/// Lower key sorts earlier on ties after score (Project preferred over Global).
fn scope_preference_key(scope: DbScope) -> u8 {
    match scope {
        DbScope::Project => 0,
        DbScope::Global => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memcore::{HybridScore, MemoryEntry};

    fn row(id: &str, score: f64, scope: DbScope) -> (SearchResult, DbScope) {
        let entry = MemoryEntry {
            id: id.to_string(),
            path: "/notes/x".to_string(),
            summary: id.to_string(),
            text: id.to_string(),
            importance: 0.7,
            timestamp: "2026-06-01T00:00:00+00:00".to_string(),
            valid_from: String::new(),
            valid_until: None,
            category: "fact".to_string(),
            topic: String::new(),
            keywords: Vec::new(),
            persons: Vec::new(),
            entities: Vec::new(),
            location: String::new(),
            source: "test".to_string(),
            scope: "general".to_string(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            vector: None,
            retention_policy: None,
            domain: None,
            metadata: serde_json::json!({}),
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        };
        (
            SearchResult {
                entry,
                score: HybridScore {
                    vector: 0.0,
                    fts: 0.0,
                    symbolic: 0.0,
                    decay: 0.0,
                    final_score: score,
                },
                superseded_by: None,
                graph_injected: false,
                graph_provenance: None,
            },
            scope,
        )
    }

    fn bare_params() -> SearchMemoryParams {
        SearchMemoryParams {
            query: "open issue priority project decision".to_string(),
            query_vec: None,
            top_k: 10,
            path_prefix: None,
            include_training: false,
            include_archived: false,
            candidates_per_channel: 20,
            mmr_threshold: None,
            graph_expand_hops: 0,
            graph_relation_filter: None,
            weights: None,
            context_symbols: Vec::new(),
            agent_role: None,
            project: None,
            domain: None,
            file_context: None,
            error_context: None,
            enable_rerank: false,
            conversation_scope: None,
            auto_conversation_scope: true,
            multi_evidence_pack: true,
            as_of: None,
            include_superseded: false,
            include_test: false,
            include_metadata: false,
            format: None,
        }
    }

    #[test]
    fn project_row_outranks_higher_global_after_preference() {
        let mut results = vec![
            row("global-heavy", 1.0, DbScope::Global),
            row("project-decision", 0.6, DbScope::Project),
        ];
        // With default boost 0.85: 0.6 * 1.85 = 1.11 > 1.0
        apply_cross_library_project_preference(&mut results, &bare_params());
        assert_eq!(results[0].0.entry.id, "project-decision");
        assert_eq!(results[1].0.entry.id, "global-heavy");
    }

    #[test]
    fn wiki_path_prefix_skips_preference() {
        let mut results = vec![
            row("global-wiki", 1.0, DbScope::Global),
            row("project-wiki", 0.6, DbScope::Project),
        ];
        let mut params = bare_params();
        params.path_prefix = Some("/wiki".to_string());
        assert!(!apply_cross_library_project_preference(
            &mut results,
            &params
        ));
        // Unchanged order: global still first
        assert_eq!(results[0].0.entry.id, "global-wiki");
    }

    #[test]
    fn wiki_path_prefix_trims_whitespace_before_skip() {
        // Discrimination: leading/trailing spaces must still count as wiki-scoped
        // so rows.rs fallback sort path is taken (Gemini #902 path_prefix mismatch).
        let mut results = vec![
            row("global-wiki", 1.0, DbScope::Global),
            row("project-wiki", 0.6, DbScope::Project),
        ];
        let mut params = bare_params();
        params.path_prefix = Some("  /wiki/  ".to_string());
        assert!(!apply_cross_library_project_preference(
            &mut results,
            &params
        ));
        assert_eq!(results[0].0.entry.id, "global-wiki");
    }

    #[test]
    fn single_scope_is_noop() {
        let mut results = vec![
            row("p1", 0.5, DbScope::Project),
            row("p2", 0.9, DbScope::Project),
        ];
        assert!(!apply_cross_library_project_preference(
            &mut results,
            &bare_params()
        ));
        assert_eq!(results[0].0.entry.id, "p1"); // order unchanged (no re-sort without both scopes)
        assert_eq!(results[0].0.score.final_score, 0.5);
    }

    #[test]
    fn multi_scope_returns_true_when_preference_sorted() {
        let mut results = vec![
            row("global-heavy", 1.0, DbScope::Global),
            row("project-decision", 0.6, DbScope::Project),
        ];
        assert!(apply_cross_library_project_preference(
            &mut results,
            &bare_params()
        ));
        assert_eq!(results[0].0.entry.id, "project-decision");
    }

    // tachi#911 tail sweep, verdict A (owner-ratified, multiplier-only):
    // `TACHI_RECALL_CROSS_LIBRARY_PROJECT_BOOST=0` disables the score
    // multiplier only; the Project-before-Global tie-break is a separate
    // policy that intentionally still applies at boost=0. These tests
    // RATIFY that split so a future refactor cannot silently collapse it
    // back into "boost=0 disables everything" (tried once, reverted here).
    // `cross_library_project_boost()` caches its env read in a process-wide
    // `OnceLock` shared with every other test in this binary, so these tests
    // exercise the boost-parameterized core directly instead of mutating the
    // env var (which would race/leak across the other tests above that rely
    // on the default 0.85 boost).

    #[test]
    fn zero_boost_skips_multiplier_but_still_ranks_project_first_on_tie() {
        let mut results = vec![
            row("global-equal", 0.5, DbScope::Global),
            row("project-equal", 0.5, DbScope::Project),
        ];
        let applied =
            apply_cross_library_project_preference_with_boost(&mut results, &bare_params(), 0.0);
        assert!(
            applied,
            "boost=0 must still report the tie-break sort as applied"
        );
        // No multiplier: scores stay exactly equal (no inflation of the
        // project row's final_score)...
        assert_eq!(results[0].0.score.final_score, 0.5);
        assert_eq!(results[1].0.score.final_score, 0.5);
        // ...but on an exact score tie, the Project-before-Global tie-break
        // still ranks the project row first (verdict A: this is intentional
        // and separate from the multiplier).
        assert_eq!(results[0].0.entry.id, "project-equal");
        assert_eq!(results[1].0.entry.id, "global-equal");
    }

    #[test]
    fn subject_dedup_preserves_project_first_on_tie() {
        let mut global = row("global", 0.5, DbScope::Global);
        global.0.entry.path = "/wiki/subject".into();
        let mut results = vec![global, row("project", 0.5, DbScope::Project)];
        assert!(apply_cross_library_project_preference_with_boost(
            &mut results,
            &bare_params(),
            0.0
        ));

        let results = crate::memory_search_ops::search_helpers::dedup_search_results(results, 1);
        assert_eq!(results[0].0.entry.id, "project");
        assert_eq!(results[1].0.entry.id, "global");
    }

    #[test]
    fn subject_dedup_keeps_replacement_position_within_score_ties() {
        let mut old = row("old", 0.5, DbScope::Global);
        old.0.entry.path = "/wiki/subject".into();
        let mut winner = row("winner", 0.5, DbScope::Global);
        winner.0.entry.path = old.0.entry.path.clone();
        winner.0.entry.category = "wiki".into();
        let results = vec![
            old,
            row("before", 0.5, DbScope::Global),
            winner,
            row("after", 0.5, DbScope::Global),
            row("highest", 0.9, DbScope::Global),
        ];

        let results = crate::memory_search_ops::search_helpers::dedup_search_results(results, 5);
        let ids: Vec<_> = results.iter().map(|(r, _)| r.entry.id.as_str()).collect();
        assert_eq!(ids, ["highest", "before", "winner", "after"]);
    }

    #[test]
    fn zero_boost_does_not_invert_a_genuine_score_lead() {
        // Boost=0 must not fabricate a project win when scores are not tied:
        // the multiplier is skipped, so the higher-scored global row still
        // legitimately outranks the lower-scored project row.
        let mut results = vec![
            row("global-heavy", 1.0, DbScope::Global),
            row("project-decision", 0.6, DbScope::Project),
        ];
        let applied =
            apply_cross_library_project_preference_with_boost(&mut results, &bare_params(), 0.0);
        assert!(applied);
        assert_eq!(results[0].0.entry.id, "global-heavy");
        assert_eq!(results[0].0.score.final_score, 1.0);
        assert_eq!(results[1].0.entry.id, "project-decision");
        assert_eq!(results[1].0.score.final_score, 0.6);
    }

    #[test]
    fn negative_boost_behaves_like_zero_boost() {
        // `cross_library_project_boost()` already floors env-provided negative
        // values to the calibrated default via `.filter(|v| *v >= 0.0)`, but
        // the boost-parameterized core is defensive against any `boost <= 0.0`
        // reaching it directly: multiplier skipped, tie-break still applied.
        let mut results = vec![
            row("global-equal", 0.5, DbScope::Global),
            row("project-equal", 0.5, DbScope::Project),
        ];
        let applied =
            apply_cross_library_project_preference_with_boost(&mut results, &bare_params(), -1.0);
        assert!(applied);
        assert_eq!(results[0].0.entry.id, "project-equal");
        assert_eq!(results[1].0.entry.id, "global-equal");
    }

    #[test]
    fn partial_mixed_subject_project_row_withholds_boost_when_global_matches_all_spans() {
        let mut global_full = row("global-full", 0.048, DbScope::Global);
        global_full.0.entry.text = "Tachi quartzdaemon socket path reference".to_string();
        let mut project_partial = row("project-partial", 0.033, DbScope::Project);
        project_partial.0.entry.text = "在 Tachi 里配置默认路径说明".to_string();

        let mut params = bare_params();
        params.query = "在 Tachi 里怎么配置 quartzdaemon 的默认路径".to_string();

        let mut results = vec![project_partial, global_full];
        assert!(apply_cross_library_project_preference(
            &mut results,
            &params
        ));
        assert_eq!(results[0].0.entry.id, "global-full");
        assert_eq!(results[1].0.entry.id, "project-partial");
        assert!(
            (results[1].0.score.final_score - 0.033).abs() < 1e-12,
            "partial project match must not receive cross-library boost when global matched more spans"
        );

        // When project ALSO matches both spans, it still earns the 1.85x project preference.
        let mut global_full = row("global-full", 0.048, DbScope::Global);
        global_full.0.entry.text = "Tachi quartzdaemon socket path reference".to_string();
        let mut project_full = row("project-full", 0.033, DbScope::Project);
        project_full.0.entry.text = "Tachi quartzdaemon project override".to_string();
        let mut both_full = vec![global_full, project_full];
        assert!(apply_cross_library_project_preference(
            &mut both_full,
            &params
        ));
        assert_eq!(both_full[0].0.entry.id, "project-full");
    }

    #[test]
    fn project_partial_keeps_boost_when_no_stronger_global_row_outcovers_it() {
        let mut params = bare_params();
        params.query = "在 Tachi 里怎么配置 quartzdaemon 的默认路径".to_string();

        // Case 1: Global has a 2-span tail row (1/4 of pool -> discriminative),
        // but its raw score (0.015) is below the bilingual 1-span Project hit
        // (0.038), so it must not strip project preference against 1-span Global rows.
        let mut project_bilingual = row("project-bilingual", 0.038, DbScope::Project);
        project_bilingual.0.entry.text = "在 Tachi 里配置守护进程默认路径决策".to_string();
        let mut global_one_span_a = row("global-one-span-a", 0.045, DbScope::Global);
        global_one_span_a.0.entry.text = "在 Tachi 里配置其它服务路径".to_string();
        let mut global_one_span_b = row("global-one-span-b", 0.041, DbScope::Global);
        global_one_span_b.0.entry.text = "在 Tachi 里检查默认路径".to_string();
        let mut global_weak_tail = row("global-weak-tail", 0.015, DbScope::Global);
        global_weak_tail.0.entry.text = "Tachi quartzdaemon tail mention".to_string();

        let mut results = vec![
            global_one_span_a,
            global_one_span_b,
            project_bilingual,
            global_weak_tail,
        ];
        assert!(apply_cross_library_project_preference(
            &mut results,
            &params
        ));
        assert_eq!(results[0].0.entry.id, "project-bilingual");

        // Case 2: Only Project has a 2-span row while Global rows have <= 1 span.
        let mut project_bilingual = row("project-bilingual", 0.038, DbScope::Project);
        project_bilingual.0.entry.text = "在 Tachi 里配置守护进程默认路径决策".to_string();
        let mut project_other_full = row("project-other-full", 0.020, DbScope::Project);
        project_other_full.0.entry.text = "Tachi quartzdaemon unrelated note".to_string();
        let mut global_one_span = row("global-one-span", 0.045, DbScope::Global);
        global_one_span.0.entry.text = "在 Tachi 里配置其它服务路径".to_string();
        let mut results_proj_only_full =
            vec![global_one_span, project_bilingual, project_other_full];
        assert!(apply_cross_library_project_preference(
            &mut results_proj_only_full,
            &params
        ));
        assert_eq!(results_proj_only_full[0].0.entry.id, "project-bilingual");
    }

    #[test]
    fn zero_cjk_project_rows_withhold_boost_against_cjk_coherent_full_subject_global_hit() {
        let mut params = bare_params();
        params.query =
            "为什么本地项目目录必须保持 Cobalt_Workspace_2026 而不能改成 Helios".to_string();

        let mut global_exact = row("global-bilingual-exact", 0.080, DbScope::Global);
        global_exact.0.entry.text =
            "本地项目目录必须保持 Cobalt_Workspace_2026 路径名，不能改成 Helios".to_string();

        let mut results = vec![global_exact];
        for idx in 0..5 {
            let mut proj = row(&format!("project-en-noise-{idx}"), 0.052, DbScope::Project);
            proj.0.entry.text = format!(
                "Helios runtime audit note referencing /opt/Cobalt_Workspace_2026 log {idx}"
            );
            results.push(proj);
        }

        assert!(apply_cross_library_project_preference(
            &mut results,
            &params
        ));
        assert_eq!(
            results[0].0.entry.id, "global-bilingual-exact",
            "zero-CJK project hits must not overtake a discriminative CJK-coherent full-subject global hit"
        );
    }
}
