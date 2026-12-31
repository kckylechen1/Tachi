//! Business logic for the `tachi_search` facade tool.
//!
//! Extracted from `tools.rs` (Stage 4 of large-rust-files refactor) to keep
//! the `#[tool]` wrapper thin. The wrapper in `impl MemoryServer` simply
//! delegates to [`handle_tachi_search`].

use crate::agent_markdown;
use crate::memory_search_ops::routing_config::{RecallSource, WorkspaceRecallPlan};
use crate::memory_search_ops::{
    complete_body, contested_vector, low_rerank_score, marginal_translation,
    search_memory_in_store, translated_body, weak_lexical_match, CLOSE_VECTOR_RATIO,
};
use crate::tool_params::*;
use crate::MemoryServer;
use serde_json::Value;

fn is_wiki_row(row: &Value) -> bool {
    row.get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| path == "/wiki" || path.starts_with("/wiki/"))
        || row
            .get("metadata")
            .and_then(|metadata| metadata.get("wiki"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || row
            .get("domain")
            .and_then(Value::as_str)
            .is_some_and(|domain| domain.eq_ignore_ascii_case("wiki"))
}

fn metadata_projection_kind(row: &Value) -> Option<&str> {
    row.get("metadata")
        .and_then(|metadata| metadata.get("projection_kind"))
        .and_then(Value::as_str)
}

fn is_continuity_projection_row(row: &Value) -> bool {
    if metadata_projection_kind(row).is_some() {
        return true;
    }

    row.get("path")
        .and_then(Value::as_str)
        .is_some_and(memcore::is_continuity_projection_path)
}

fn is_pattern_row(row: &Value) -> bool {
    matches!(
        metadata_projection_kind(row),
        Some("pattern") | Some("bonding")
    ) || row
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| path == "/user/patterns" || path.starts_with("/user/patterns/"))
}

fn filter_memory_rows(mut rows: Vec<Value>, top_k: usize, path_prefix: Option<&str>) -> Vec<Value> {
    rows.retain(|row| {
        let projection_is_explicitly_scoped =
            row.get("path").and_then(Value::as_str).is_some_and(|path| {
                memcore::path_prefix_opts_into_continuity_projection(path, path_prefix)
            });
        !is_wiki_row(row) && (!is_continuity_projection_row(row) || projection_is_explicitly_scoped)
    });
    rows.truncate(top_k);
    rows
}

fn parse_pattern_rows(mut rows: Vec<Value>, top_k: usize) -> Vec<Value> {
    rows.retain(is_pattern_row);
    rows.truncate(top_k);
    rows
}

fn strip_metadata(mut rows: Vec<Value>) -> Vec<Value> {
    for row in &mut rows {
        crate::continuity_ops::attach_pattern_ref_to_row(row);
        if let Some(object) = row.as_object_mut() {
            object.remove("metadata");
        }
    }
    rows
}

pub(crate) async fn handle_tachi_search(
    server: &MemoryServer,
    params: TachiSearchParams,
) -> Result<String, String> {
    if let Some(library) = params.read_library {
        library.validate_project(params.project.as_deref(), params.project_explicit)?;
    }
    memcore::db::validate_iso_date_range(params.after.as_deref(), params.before.as_deref())
        .map_err(|e| e.to_string())?;
    if let Some(body) =
        crate::cli_client::maybe_forward_server_read(server, "tachi_search", &params).await?
    {
        return Ok(body);
    }

    let mut result =
        collect_tachi_search_sections_detailed(server, &params, None, SearchView::Markdown).await;
    Ok(format_tachi_search_output(server, &params, &mut result))
}

pub(crate) async fn handle_tachi_search_with_resources(
    server: &MemoryServer,
    params: TachiSearchParams,
    bound_project: Option<&str>,
) -> Result<(String, Vec<rmcp::model::Resource>), String> {
    if let Some(library) = params.read_library {
        library.validate_project(params.project.as_deref(), params.project_explicit)?;
    }
    memcore::db::validate_iso_date_range(params.after.as_deref(), params.before.as_deref())
        .map_err(|e| e.to_string())?;
    let mut result = collect_tachi_search_sections_detailed(
        server,
        &params,
        bound_project,
        SearchView::Markdown,
    )
    .await;
    Ok((
        format_tachi_search_output(server, &params, &mut result),
        result.links,
    ))
}

pub(crate) const PROJECT_MATCH_NOTE: &str =
    "Project results stopped this search before the global layer. For shared evidence, omit project and use read_library=global.";

fn format_tachi_search_output(
    server: &MemoryServer,
    params: &TachiSearchParams,
    result: &mut SearchSections,
) -> String {
    let binding =
        crate::memory_search_ops::library_binding_receipt(server, params.project.as_deref());
    let mut binding_md = crate::memory_search_ops::format_binding_markdown(&binding);
    if crate::memory_search_ops::project_recall_missing(
        server,
        params.project.as_deref(),
        params.read_library,
    ) {
        binding_md.insert_str(
            0,
            &format!(
                "recall_status: partial — {}\n",
                crate::memory_search_ops::PROJECT_RECALL_WARNING
            ),
        );
    }
    if result.library_coverage.is_some() {
        binding_md.push_str(&format!("\n{PROJECT_MATCH_NOTE}"));
    }
    // The Markdown legend describes section-relative scores.
    if result.has_global_supplement() {
        if let Some((_, Value::Array(rows))) = result.sections.first_mut() {
            let global = rows.split_off(rows.len() - 1);
            result
                .sections
                .insert(1, ("Global memory".into(), Value::Array(global)));
        }
    }
    let mut output = agent_markdown::format_search_sections(&params.query, &result.sections);
    // #898 / #900 follow-up: surface binding on standalone tachi_search markdown
    // so agents not using tachi_memory still see single_db_mode warnings.
    if let Some(idx) = output.find('\n') {
        output.insert_str(idx + 1, &format!("{binding_md}\n"));
    } else {
        output.push('\n');
        output.push_str(&binding_md);
    }
    if result.scope_remapped {
        output = format!(
            "> **Note**: scope='{}' was interpreted as 'all'. Use `project` to target a named library under `~/.tachi/projects/<name>/tachi-memory.db`.\n\n{output}",
            result.scope
        );
    }

    output
}

#[cfg(test)]
pub(crate) async fn collect_tachi_search_sections(
    server: &MemoryServer,
    params: &TachiSearchParams,
) -> (Vec<(String, Value)>, bool, String) {
    let result =
        collect_tachi_search_sections_detailed(server, params, None, SearchView::Compact).await;
    (result.sections, result.scope_remapped, result.scope)
}

#[derive(Default)]
pub(crate) struct SearchSections {
    pub(crate) sections: Vec<(String, Value)>,
    pub(crate) scope_remapped: bool,
    pub(crate) scope: String,
    pub(crate) links: Vec<rmcp::model::Resource>,
    pub(crate) library_coverage: Option<Value>,
}

impl SearchSections {
    // Shared Wiki is physically a named project. Only the Memory section
    // can contain both a workspace hit and a global supplement.
    pub(crate) fn has_global_supplement(&self) -> bool {
        matches!(self.sections.first(), Some((name, Value::Array(rows)))
            if name == "Memory"
                && rows.first().is_some_and(|row| row["db"] == "project")
                && rows.last().is_some_and(|row| row["db"] == "global"))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SearchView {
    Markdown,
    Compact,
    Full,
}

impl SearchView {
    // Keep the requested retrieval window. Only the displayed rows can
    // compete for the final slot or carry links in the response.
    fn visible_limit(self, top_k: usize) -> usize {
        let limit = crate::clamp_facade_top_k(top_k);
        match self {
            Self::Markdown => limit.min(agent_markdown::SEARCH_SECTION_LIMIT),
            Self::Compact | Self::Full => limit,
        }
    }
}

pub(crate) async fn collect_tachi_search_sections_detailed(
    server: &MemoryServer,
    params: &TachiSearchParams,
    bound_project: Option<&str>,
    view: SearchView,
) -> SearchSections {
    let visible_limit = view.visible_limit(params.top_k);
    let include_metadata = matches!(view, SearchView::Full);
    let resource_project = bound_project
        .filter(|_| {
            crate::memory_resources::resource_issuance_allowed(server, params, bound_project)
        })
        .map(str::to_string);
    let scope = params.scope.to_ascii_lowercase();
    let effective = match scope.as_str() {
        "wiki" | "memory" | "patterns" | "all" | "sft" => scope.as_str(),
        _ => "all",
    };
    let mut result = SearchSections {
        scope_remapped: effective != scope,
        scope: scope.clone(),
        ..Default::default()
    };
    let mut plan = WorkspaceRecallPlan::new(
        server,
        params.project.as_deref(),
        params.project_explicit,
        effective != "wiki",
        matches!(effective, "wiki" | "all"),
    );
    if params.read_library == Some(ReadLibrary::Global) {
        plan.select_global_layer();
    }
    let mut empty_sections = Vec::new();
    if effective != "wiki" {
        empty_sections.push((
            if effective == "patterns" {
                "Patterns"
            } else {
                "Memory"
            }
            .to_string(),
            Value::Array(Vec::new()),
        ));
    }
    if matches!(effective, "wiki" | "all") {
        empty_sections.push(("Wiki".to_string(), Value::Array(Vec::new())));
    }
    let mut searched = false;
    let mut skipped_sections = None;
    loop {
        let sources = match plan.next_layer(server) {
            Ok(Some(sources)) => sources,
            Ok(None) => break,
            Err(error) => {
                result.sections.push((
                    empty_sections[0].0.clone(),
                    Value::String(format!("Error: {error}")),
                ));
                return result;
            }
        };
        let workspace = plan.global_memory_pending();
        let default_global = params.read_library.is_none()
            && sources
                .first()
                .is_some_and(|s| matches!(s.store, StoreRef::LegacyGlobal));
        searched = true;
        let mut sections = Vec::new();
        let mut links = Vec::new();
        let mut query_vec = None;
        let mut skipped = false;
        for source in sources {
            let (source_sections, source_links) = collect_tachi_search_source(
                server,
                params,
                effective,
                resource_project.clone(),
                view,
                &source,
                &mut query_vec,
            )
            .await;
            let is_skip = |value: &Value| value["status"] == "skipped";
            let failed = source_sections
                .iter()
                .any(|(_, value)| !value.is_array() && !is_skip(value));
            skipped |= source_sections.iter().any(|(_, value)| is_skip(value));
            sections.extend(source_sections);
            links.extend(source_links);
            // A failed source is never a miss, even if another source in the
            // same logical layer produced evidence.
            if failed {
                crate::shared_defs::apply_section_evidence_budget(&mut sections);
                return SearchSections {
                    sections,
                    links,
                    ..result
                };
            }
        }
        if sections
            .iter()
            .any(|(_, value)| value.as_array().is_some_and(|rows| !rows.is_empty()))
        {
            let weak = if workspace || default_global {
                weak_memory_page(params, &sections, query_vec, visible_limit)
            } else {
                None
            };
            if let Some(page) = weak {
                let mut abstain = params.enable_rerank
                    && page.query_vec.is_some()
                    && (page.rejected || unsupported_singleton(&sections));
                if workspace {
                    match global_reference(server, &mut plan, params, include_metadata, page).await
                    {
                        Ok(Some(candidate)) => {
                            let added = add_global_reference(
                                &mut sections,
                                &mut links,
                                candidate,
                                visible_limit,
                            );
                            abstain &= !added;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            abstain = false;
                            sections
                                .push(("Memory".into(), Value::String(format!("Error: {error}"))));
                        }
                    }
                }
                // Abstain only after the optional read. Do not turn an
                // unsupported answer into permission to visit another project.
                if abstain {
                    return SearchSections {
                        sections: empty_sections,
                        ..result
                    };
                }
            } else if workspace {
                result.library_coverage = Some(serde_json::json!({
                    "stopped_at": "project_match",
                    "global_layer": "not_searched",
                    "if_shared": {"read_library": "global"},
                }));
            }
            crate::shared_defs::apply_section_evidence_budget(&mut sections);
            return SearchSections {
                sections,
                links,
                ..result
            };
        }
        // A skipped source routes like a miss; keep its marker in case no
        // later layer answers.
        if skipped {
            skipped_sections = Some(sections);
        }
    }
    if let Some(sections) = skipped_sections {
        return SearchSections { sections, ..result };
    }
    if !searched && effective == "wiki" {
        let error = if params.read_library == Some(ReadLibrary::Global) {
            "Error: read_library=global has no configured shared Wiki"
        } else {
            "Error: wiki search resolved zero stores: no bound workspace, shared Wiki, or configured fallback project"
        };
        empty_sections[0].1 = Value::String(error.to_string());
    }
    SearchSections {
        sections: empty_sections,
        ..result
    }
}

// Compare direct channels only. A section-relative score.final can be 1.0
// even for a single weak match.
struct WeakPage<'q> {
    query_vec: Option<Vec<f32>>,
    best_vector: f64,
    lexical_only: Option<f64>,
    rejected: bool,
    missing_name: Option<&'q str>,
    translation_from_han: Option<bool>,
    allow_hybrid_leader: bool,
}

fn unfiltered_memory_query(params: &TachiSearchParams, visible_limit: usize) -> bool {
    let query = params.query.trim();
    !(visible_limit < 2
        || query.is_empty()
        || (params.project.is_some() && params.project_explicit)
        || params.read_library.is_some()
        || !matches!(params.scope.to_ascii_lowercase().as_str(), "memory" | "all")
        || params.path_prefix.is_some()
        || params.conversation_scope.is_some()
        || params.domain.is_some()
        || params.category.is_some()
        || !params.keywords.is_empty()
        || params.tag_match.is_some()
        || params.after.is_some()
        || params.before.is_some()
        || params.agent_role.is_some()
        || params.as_of.is_some()
        || params.include_archived
        || params.include_superseded
        || params.include_training
        || params.include_test
        || params.file_context.is_some()
        || params.error_context.is_some()
        || !params.context_symbols.is_empty()
        || memcore::scorer::is_id_like_exact_query(query)
        || memcore::noise::short_number_reference(query).is_some()
        || memcore::noise::short_cjk_reference(query))
}

// A name inside a question can distinguish otherwise identical tasks.
// Ignore ordinary sentence initials, acronyms and ambiguous lists of names.
fn subject_name(query: &str) -> Option<&str> {
    let mut names = query
        .trim_start_matches(|ch: char| !ch.is_alphanumeric())
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .enumerate()
        .filter(|(i, word)| {
            word.len() >= 4
                && word.as_bytes()[0].is_ascii_uppercase()
                && (*i != 0
                    || word
                        .as_bytes()
                        .windows(2)
                        .any(|w| w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase()))
        });
    let (_, name) = names.next()?;
    (names.next().is_none() && name.bytes().any(|b| b.is_ascii_lowercase())).then_some(name)
}

fn mentions(row: &Value, name: &str) -> bool {
    ["text", "summary", "path", "topic"].iter().any(|field| {
        row[*field].as_str().is_some_and(|s| {
            s.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|t| t.eq_ignore_ascii_case(name))
        })
    })
}

fn weak_memory_page<'q>(
    params: &'q TachiSearchParams,
    sections: &[(String, Value)],
    query_vec: Option<Vec<f32>>,
    visible_limit: usize,
) -> Option<WeakPage<'q>> {
    if !unfiltered_memory_query(params, visible_limit) {
        return None;
    }
    let (name, memory) = sections.first()?;
    let rows = memory.as_array()?;
    if name != "Memory" || rows.is_empty() {
        return None;
    }
    // Keep a graph expansion with its source. A scored and supported
    // workspace hit must never lose its slot to a global note.
    let full = rows.len() == visible_limit;
    if full
        && (rows.iter().any(|row| row["graph_injected"] == true)
            || rows.last().is_some_and(rerank_supports))
    {
        return None;
    }
    let config = memcore::RecallConfig::get();
    let mut best_vector = 0.0_f64;
    let mut protected = false;
    let mut lexical_only = Some(0.0_f64);
    // A low score only contradicts keyword matches no stronger than the
    // judged row on either lexical channel. Keep unscored stronger matches.
    let rejected_scores = rows
        .iter()
        .find(|row| low_rerank_score(row))
        .and_then(|row| {
            Some((
                row["score"]["symbolic"].as_f64()?,
                row["score"]["fts"].as_f64()?,
            ))
        });
    let review = params.enable_rerank && query_vec.is_some();
    let mut echoes = review && rows.len() > 1 && rejected_scores.is_some();
    let mut missing_name = review.then(|| subject_name(&params.query)).flatten();
    let mut comparable = review;
    let spare_slot = review
        && !full
        && config.vector_only_similarity_floor
            == memcore::RecallConfig::default().vector_only_similarity_floor;
    let mut translation = spare_slot;
    let mut allow_hybrid_leader = spare_slot;
    for (_, section) in sections {
        for row in section.as_array()? {
            let fts = row["score"]["fts"].as_f64()?;
            let symbolic = row["score"]["symbolic"].as_f64()?;
            let vector = row["score"]["vector"].as_f64()?;
            if row["match_type"] == "exact_token" || fts > config.or_fallback_fts_score_factor {
                return None;
            }
            let graph = row["graph_injected"] == true;
            let degraded = row.get("recall_quality").is_some();
            let confirmed = rerank_supports(row);
            // An edge cannot vouch for a seed that didn't survive selection.
            let can_reject = (echoes || missing_name.is_some())
                && !degraded
                && symbolic < 0.75
                && !confirmed
                && (!graph
                    || row["graph_provenance"]["from_id"]
                        .as_str()
                        .is_some_and(|id| !rows.iter().any(|other| other["id"] == id)));
            let semantic = vector > 0.0 && vector >= config.vector_only_similarity_floor;
            echoes &= can_reject
                && !semantic
                && (low_rerank_score(row)
                    || rejected_scores.is_some_and(|(s, f)| symbolic <= s && fts <= f));
            missing_name = missing_name.filter(|name| {
                can_reject
                    && vector < MIN_GLOBAL_SIMILARITY
                    && complete_body(row).is_some()
                    && !mentions(row, name)
            });
            translation &= !degraded && symbolic == 0.0 && fts == 0.0;
            allow_hybrid_leader &= !confirmed;
            let lexical = !weak_lexical_match(row);
            let supported = lexical && !low_rerank_score(row);
            comparable &= !degraded && !graph && !supported;
            protected |= supported || (semantic && (lexical || full || fts > 0.0));
            best_vector = best_vector.max(vector);
            if vector > 0.0 || row.get("rerank_score").is_some() {
                lexical_only = None;
            } else if let Some(best) = &mut lexical_only {
                *best = best.max(fts).max(symbolic);
            }
        }
    }
    // A split decision on two close semantic hits can justify another read.
    // A full page can give up only an unjudged, weaker tail with no FTS hit.
    let contested = protected
        && comparable
        && contested_vector(rows, best_vector)
        && (!full
            || rows.last().is_some_and(|row| {
                row.get("rerank_score").is_none()
                    && row["score"]["fts"] == 0.0
                    && row["score"]["vector"]
                        .as_f64()
                        .is_some_and(|v| v < best_vector)
            }));
    let rejected = missing_name.is_some() || (echoes && best_vector > 0.0);
    if (protected && !rejected && !contested) || (query_vec.is_none() && lexical_only.is_none()) {
        return None;
    }
    // A lone, marginal translation is a hypothesis. With room to spare,
    // keep a comparable translation from the other library as well.
    let translation_from_han = if translation
        && (config.vector_only_similarity_floor..MIN_GLOBAL_SIMILARITY).contains(&best_vector)
        && rows[0]["graph_injected"] != true
        && rows[1..].iter().all(|r| r["graph_injected"] == true)
        && sections[1..]
            .iter()
            .all(|(_, s)| s.as_array().is_some_and(Vec::is_empty))
    {
        marginal_translation(&params.query, &rows[0])
    } else {
        None
    };
    Some(WeakPage {
        rejected,
        query_vec,
        best_vector,
        lexical_only,
        missing_name,
        translation_from_han,
        allow_hybrid_leader: allow_hybrid_leader
            && comparable
            && best_vector < config.vector_only_similarity_floor,
    })
}

fn rerank_supports(row: &Value) -> bool {
    row.get("rerank_score").is_some() && !low_rerank_score(row)
}

// A weak singleton can bypass rerank or survive it without its seed.
// Missing vector data or a degraded search is not negative evidence.
fn unsupported_singleton(sections: &[(String, Value)]) -> bool {
    let Some(((name, Value::Array(rows)), rest)) = sections.split_first() else {
        return false;
    };
    if name != "Memory"
        || rows.len() != 1
        || !rest
            .iter()
            .all(|(_, section)| section.as_array().is_some_and(Vec::is_empty))
    {
        return false;
    }
    let row = &rows[0];
    if row.get("recall_quality").is_some() || rerank_supports(row) {
        return false;
    }
    row["graph_injected"] == true
        || row["score"]["vector"].as_f64().is_some_and(|v| {
            v > 0.0 && v < memcore::RecallConfig::get().vector_only_similarity_floor
        })
}

const MIN_GLOBAL_SIMILARITY: f64 = 0.50;

async fn global_reference(
    server: &MemoryServer,
    plan: &mut WorkspaceRecallPlan,
    params: &TachiSearchParams,
    include_metadata: bool,
    mut page: WeakPage<'_>,
) -> Result<Option<Value>, String> {
    let Some(source) = plan.take_global_supplement(server)? else {
        return Ok(None);
    };
    let mut search = SearchMemoryParams {
        query_vec: page.query_vec.take(),
        graph_expand_hops: 0,
        ..memory_params(params, 1, include_metadata)
    };
    // A translation can rank below several keyword hits. Keep the normal
    // per-channel window, with no extra expansion for a one-note supplement.
    let semantic = search.query_vec.is_some();
    if semantic {
        search.top_k = search.candidates_per_channel;
        search.multi_evidence_pack = false;
    }
    let limit = search.top_k;
    let result = search_memory_in_store(server, search, &source, None, false).await?;
    let rows = filter_memory_rows(result.rows, limit, None);
    if semantic {
        if let Some(index) = page.global_vector_match(&rows) {
            return Ok(rows.into_iter().nth(index));
        }
    }
    Ok(rows.into_iter().next().filter(|row| {
        page.missing_name.is_none_or(|name| mentions(row, name))
            && !weak_lexical_match(row)
            && page.lexical_only.is_some_and(|best| {
                row["score"]["symbolic"]
                    .as_f64()
                    .is_some_and(|score| score > best)
            })
    }))
}

impl WeakPage<'_> {
    fn global_vector_match(&self, rows: &[Value]) -> Option<usize> {
        let floor = memcore::RecallConfig::get().vector_only_similarity_floor;
        let mut best = 0.0;
        let mut winner = None;
        for (i, row) in rows.iter().enumerate() {
            let Some(score) = row["score"]["vector"].as_f64() else {
                continue;
            };
            if score <= best
                || score < floor
                || self.missing_name.is_some_and(|s| !mentions(row, s))
            {
                continue;
            }
            let stronger = score >= MIN_GLOBAL_SIMILARITY && score > self.best_vector;
            let close_translation = self.translation_from_han.is_some_and(|han| {
                score > self.best_vector * CLOSE_VECTOR_RATIO
                    && row.get("recall_quality").is_none()
                    && complete_body(row).is_some_and(|body| translated_body(han, body))
            });
            // Below 0.50 require independent lexical support and a single
            // qualifying vector at the head of the global hybrid results.
            let corroborated = self.allow_hybrid_leader
                && i == 0
                && score < MIN_GLOBAL_SIMILARITY
                && row["score"]["fts"].as_f64().is_some_and(|s| s > 0.0)
                && row["score"]["symbolic"].as_f64().is_some_and(|s| s > 0.0)
                && complete_body(row).is_some()
                && rows.iter().all(|r| r.get("recall_quality").is_none())
                && !rows[1..].iter().any(|other| {
                    other["score"]["vector"]
                        .as_f64()
                        .is_some_and(|v| v >= floor)
                });
            if stronger || close_translation || corroborated {
                best = score;
                winner = Some(i);
            }
        }
        winner
    }
}

fn add_global_reference(
    sections: &mut [(String, Value)],
    links: &mut Vec<rmcp::model::Resource>,
    mut candidate: Value,
    top_k: usize,
) -> bool {
    if candidate["graph_injected"] == true
        || sections
            .iter()
            .flat_map(|(_, v)| v.as_array().into_iter().flatten())
            .any(|row| row["id"] == candidate["id"])
    {
        return false;
    }
    // Preserve project order and the caller's limit. A displaced row
    // cannot leave behind a ResourceLink to a hidden project result.
    let Some((_, Value::Array(rows))) = sections.first_mut() else {
        return false;
    };
    if rows.len() == top_k {
        rows.pop();
        retain_visible_links(links, rows);
    }
    if rows
        .first()
        .is_some_and(|row| row.get("pack_rank").is_some())
    {
        candidate["pack_rank"] = serde_json::json!(rows.len());
    }
    rows.push(candidate);
    true
}

fn retain_visible_links(links: &mut Vec<rmcp::model::Resource>, rows: &[Value]) {
    if links.is_empty() {
        return;
    }
    let ids: std::collections::HashSet<&str> =
        rows.iter().filter_map(|row| row["id"].as_str()).collect();
    links.retain(|link| {
        crate::memory_resources::parse_resource_uri(&link.uri)
            .is_some_and(|reference| ids.contains(reference.id.as_str()))
    });
}

fn memory_params(
    params: &TachiSearchParams,
    top_k: usize,
    include_metadata: bool,
) -> SearchMemoryParams {
    SearchMemoryParams {
        query: params.query.clone(),
        query_vec: None,
        top_k: top_k.saturating_mul(3).max(top_k),
        path_prefix: params.path_prefix.clone(),
        include_training: params.include_training,
        include_archived: params.include_archived,
        candidates_per_channel: 20,
        mmr_threshold: Some(0.85),
        graph_expand_hops: 1,
        graph_relation_filter: None,
        weights: None,
        context_symbols: params.context_symbols.clone(),
        agent_role: params.agent_role.clone(),
        project: params.project.clone(),
        domain: params.domain.clone(),
        file_context: params.file_context.clone(),
        error_context: params.error_context.clone(),
        enable_rerank: params.enable_rerank,
        conversation_scope: params.conversation_scope.clone(),
        auto_conversation_scope: params.auto_conversation_scope,
        multi_evidence_pack: params.multi_evidence_pack,
        as_of: params.as_of.clone(),
        include_superseded: params.include_superseded,
        include_test: params.include_test,
        tags: params.keywords.clone(),
        tag_match: params.tag_match,
        category: params.category.clone(),
        after: params.after.clone(),
        before: params.before.clone(),
        limit: params.limit,
        offset: params.offset,
        include_metadata,
        // The facade formats the typed rows after library selection.
        format: Some("json".to_string()),
    }
}

async fn collect_tachi_search_source(
    server: &MemoryServer,
    params: &TachiSearchParams,
    effective_scope: &str,
    resource_project: Option<String>,
    view: SearchView,
    source: &RecallSource,
    query_vec: &mut Option<Vec<f32>>,
) -> (Vec<(String, Value)>, Vec<rmcp::model::Resource>) {
    let top_k = crate::clamp_facade_top_k(params.top_k);
    let mut sections: Vec<(String, Value)> = Vec::new();
    let mut resource_links = Vec::new();

    if source.memory && matches!(effective_scope, "memory" | "all" | "sft") {
        let mut mem_params = memory_params(params, top_k, matches!(view, SearchView::Full));
        if effective_scope == "sft" {
            mem_params.path_prefix = Some("/sft".into());
            mem_params.include_training = true;
        }
        let memory_path_prefix = mem_params.path_prefix.clone();
        if let Some(reason) = crate::memory_search_ops::memory_query_skip_reason(&mem_params) {
            sections.push((
                "Memory".to_string(),
                serde_json::json!({
                    "status": "skipped", "skipped_reason": reason, "rows": []
                }),
            ));
        } else {
            let workspace_query = unfiltered_memory_query(params, view.visible_limit(params.top_k));
            match search_memory_in_store(
                server,
                mem_params,
                source,
                resource_project,
                workspace_query,
            )
            .await
            {
                Ok(page) => {
                    *query_vec = page.query_vec;
                    let rows = filter_memory_rows(
                        page.rows,
                        view.visible_limit(params.top_k),
                        memory_path_prefix.as_deref(),
                    );
                    resource_links = page.links;
                    retain_visible_links(&mut resource_links, &rows);
                    sections.push(("Memory".to_string(), Value::Array(rows)));
                }
                Err(error) => sections.push((
                    "Memory".to_string(),
                    Value::String(format!("Error: {error}")),
                )),
            }
        }
    }

    if source.memory && effective_scope == "patterns" {
        let pattern_params = SearchMemoryParams {
            path_prefix: Some(
                params
                    .path_prefix
                    .clone()
                    .unwrap_or_else(|| "/user/patterns".to_string()),
            ),
            candidates_per_channel: top_k.max(20),
            format: None,
            ..memory_params(params, top_k, true)
        };
        if let Some(reason) = crate::memory_search_ops::memory_query_skip_reason(&pattern_params) {
            sections.push((
                "Patterns".to_string(),
                serde_json::json!({
                    "status": "skipped", "skipped_reason": reason, "rows": []
                }),
            ));
        } else {
            match search_memory_in_store(server, pattern_params, source, None, false).await {
                Ok(page) => {
                    let rows = parse_pattern_rows(page.rows, top_k);
                    sections.push(("Patterns".to_string(), Value::Array(strip_metadata(rows))));
                }
                Err(e) => {
                    sections.push(("Patterns".to_string(), Value::String(format!("Error: {e}"))))
                }
            }
        }
    }

    if source.wiki && matches!(effective_scope, "wiki" | "all") {
        let wiki_path_prefix = match (&params.path_prefix, &params.category) {
            (Some(prefix), _) => prefix.clone(),
            (None, Some(category)) if !category.trim().is_empty() => {
                format!("/wiki/{}", category.trim().trim_start_matches('/'))
            }
            _ => "/wiki".to_string(),
        };
        let wiki_params = SearchMemoryParams {
            top_k,
            path_prefix: Some(wiki_path_prefix),
            // Wiki routes `category` via `/wiki/<category>` path prefix rather
            // than the memory row's `category` column.
            category: None,
            format: None,
            ..memory_params(params, top_k, false)
        };
        let plan = WikiReadPlan::NamedOnly(source.store.clone());
        match crate::wiki_ops::search_wiki_rows_for_plan(
            server,
            wiki_params,
            &plan,
            None,
            source.record_access,
        )
        .await
        {
            Ok(result) => sections.push(("Wiki".to_string(), Value::Array(result.rows))),
            Err(error) => {
                sections.push(("Wiki".to_string(), Value::String(format!("Error: {error}"))))
            }
        }
    }

    (sections, resource_links)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn missing_product_is_not_supported_by_generic_hits_in_memory_and_wiki() {
        let mut params: TachiSearchParams = serde_json::from_value(json!({
            "query":"Which GraniteStore driver rebuilt the index?", "enable_rerank":true
        }))
        .unwrap();
        let rejected = |params: &TachiSearchParams, pages: &[(String, Value)]| {
            weak_memory_page(params, pages, Some(vec![1.0]), 5).is_some_and(|page| page.rejected)
        };
        let mut pages = vec![
            (
                "Memory".into(),
                json!([
                    {"text":"A driver rebuilt the index", "score":{"symbolic":0.4,"fts":0.4,"vector":0.46}}
                ]),
            ),
            (
                "Wiki".into(),
                json!([
                    {"text":"Driver reference", "score":{"symbolic":0.2,"fts":0.3,"vector":0.0}}
                ]),
            ),
        ];
        assert!(rejected(&params, &pages));
        let page = weak_memory_page(&params, &pages, Some(vec![1.0]), 5).unwrap();
        let shared = [
            json!({"text":"Indexer driver", "score":{"vector":0.65}}),
            json!({"text":"GraniteStore index instructions", "score":{"vector":0.58}}),
        ];
        assert_eq!(page.global_vector_match(&shared), Some(1));
        pages[0].1[0]["text_fragment"] = json!(true);
        assert!(!rejected(&params, &pages));
        pages[0].1[0]["text_fragment"] = json!(false);
        params.query = "“Which driver rebuilt the index?”".to_string();
        assert!(!rejected(&params, &pages));
        params.query = "Which GraniteStore driver rebuilt the index?".to_string();
        params.enable_rerank = false;
        assert!(!rejected(&params, &pages));
        params.enable_rerank = true;
        pages[1].1[0]["text"] = json!("granitestore driver setup");
        assert!(!rejected(&params, &pages));
        pages.pop();
        pages[0].1[0]["recall_quality"] = json!({"degraded":"rerank_fallback"});
        assert!(!rejected(&params, &pages));
    }

    #[test]
    fn orphan_graph_edges_do_not_rescue_rejected_sources() {
        let params = serde_json::from_value(json!({
            "query":"会议纪要从哪里导出", "enable_rerank":true
        }))
        .unwrap();
        let mut pages = vec![(
            "Memory".into(),
            json!([
                {"id":"a","score":{"symbolic":0.52,"fts":0.4,"vector":0.43},"rerank_score":0.27},
                {"id":"b","score":{"symbolic":0.6,"fts":0.2,"vector":0.0},"rerank_score":0.32},
                {"graph_injected":true,"graph_provenance":{"from_id":"missing"},"score":{"symbolic":0.0,"fts":0.0,"vector":0.0}}
            ]),
        )];
        let rejected = |pages: &[(String, Value)]| {
            weak_memory_page(&params, pages, Some(vec![1.0]), 5).is_some_and(|page| page.rejected)
        };
        assert!(rejected(&pages));
        pages[0].1[2]["graph_provenance"]["from_id"] = json!("a");
        assert!(!rejected(&pages));
    }

    #[test]
    fn inconclusive_rerank_can_compare_global_without_evicting_a_supported_tail() {
        let params = serde_json::from_value(json!({
            "query":"本地存储 audit 何时切换", "enable_rerank":true
        }))
        .unwrap();
        let mut pages = vec![(
            "Memory".into(),
            json!([
                {"score":{"symbolic":0.3,"fts":0.2,"vector":0.51},"rerank_score":0.61},
                {"score":{"symbolic":0.3,"fts":0.0,"vector":0.54},"rerank_score":0.59},
                {"score":{"symbolic":0.1,"fts":0.0,"vector":0.46}}
            ]),
        )];
        let compare = |pages: &[(String, Value)]| {
            weak_memory_page(&params, pages, Some(vec![1.0]), 3).is_some()
        };
        assert!(compare(&pages));
        // A decisive keyword hit can win reranking below the vector floor.
        let mut with_fts = pages.clone();
        with_fts[0].1.as_array_mut().unwrap().insert(
            0,
            json!(
                {"score":{"symbolic":0.4,"fts":0.35,"vector":0.43},"rerank_score":0.94}
            ),
        );
        assert!(weak_memory_page(&params, &with_fts, Some(vec![1.0]), 5).is_none());
        pages[0].1[0]["rerank_score"] = json!(0.58);
        assert!(!compare(&pages));
        pages[0].1[0]["rerank_score"] = json!(0.89);
        assert!(!compare(&pages));
        pages[0].1[0]["rerank_score"] = json!(0.61);
        pages[0].1[2]["rerank_score"] = json!(0.58);
        assert!(!compare(&pages));
    }

    #[test]
    fn global_hybrid_leader_needs_unambiguous_support_below_the_supplement_floor() {
        let params = serde_json::from_value(json!({
            "query":"where is the archive index rebuilt", "enable_rerank":true
        }))
        .unwrap();
        let mut pages = vec![(
            "Memory".into(),
            json!([{"score":{"symbolic":0.2,"fts":0.31,"vector":0.38}}]),
        )];
        let shared = [
            json!({"text":"Archive index rebuild schedule","score":{"symbolic":0.4,"fts":0.45,"vector":0.47}}),
            json!({"text":"Other archives","score":{"symbolic":0.2,"fts":0.3,"vector":0.38}}),
        ];
        let choose = |pages: &[(String, Value)], rows: &[Value]| {
            weak_memory_page(&params, pages, Some(vec![1.0]), 2)
                .and_then(|page| page.global_vector_match(rows))
        };
        assert_eq!(choose(&pages, &shared), Some(0));
        let mut similar = shared.clone();
        similar[1]["score"]["vector"] = json!(0.46);
        assert_eq!(choose(&pages, &similar), None);
        let mut no_fts = shared.clone();
        no_fts[0]["score"]["fts"] = json!(0.0);
        assert_eq!(choose(&pages, &no_fts), None);
        let mut reversed = shared.clone();
        reversed.reverse();
        assert_eq!(choose(&pages, &reversed), None);
        // Reranking can establish a translated project answer even with
        // limited keyword overlap and a vector below the default floor.
        let mut confirmed = pages.clone();
        confirmed[0].1[0]["rerank_score"] = json!(0.99);
        assert_eq!(choose(&confirmed, &shared), None);
        pages[0].1[0]["recall_quality"] = json!({"degraded":"lexical_only"});
        assert_eq!(choose(&pages, &shared), None);
    }

    #[test]
    fn close_translation_needs_a_spare_slot_and_an_uncertain_translation() {
        let params = serde_json::from_value(json!({
            "query":"哪个设备负责归档", "enable_rerank":true
        }))
        .unwrap();
        let mut pages = vec![(
            "Memory".into(),
            json!([
                {"text":"Archive host", "score":{"symbolic":0.0,"fts":0.0,"vector":0.49},"rerank_score":0.51}
            ]),
        )];
        let shared = [
            json!({"text":"设备目录","score":{"vector":0.49}}),
            json!({"text":"Tape library","score":{"vector":0.48}}),
            json!({"text":"Audit log","score":{"vector":0.45}}),
        ];
        let choose = |pages: &[(String, Value)]| {
            weak_memory_page(&params, pages, Some(vec![1.0]), 2)
                .and_then(|page| page.global_vector_match(&shared))
        };
        assert_eq!(choose(&pages), Some(1));
        pages[0].1[0]["rerank_score"] = json!(0.86);
        assert_eq!(choose(&pages), None);
        pages[0].1[0]["rerank_score"] = json!(0.51);
        pages[0].1.as_array_mut().unwrap().push(json!({
            "score":{"symbolic":0.0,"fts":0.0,"vector":0.0},"graph_injected":true
        }));
        assert_eq!(choose(&pages), None);
    }

    #[test]
    fn weak_memory_page_preserves_unjudged_stronger_matches_and_degraded_results() {
        let params: TachiSearchParams = serde_json::from_value(json!({
            "query":"where is the notes archive", "scope":"all", "enable_rerank":true
        }))
        .unwrap();
        let verdict = |params: &TachiSearchParams, pages: &[(String, Value)]| {
            weak_memory_page(params, pages, Some(vec![1.0]), 5).is_some_and(|page| page.rejected)
        };
        let mut page = vec![
            (
                "Memory".to_string(),
                json!([
                    {"score":{"symbolic":0.6,"fts":0.35,"vector":0.0},"rerank_score":0.32},
                    {"score":{"symbolic":0.6,"fts":0.27,"vector":0.43}}
                ]),
            ),
            (
                "Wiki".to_string(),
                json!([{"score":{"symbolic":0.2,"fts":0.0,"vector":0.0}}]),
            ),
        ];
        assert!(verdict(&params, &page));
        let mut scoped = params.clone();
        scoped.project = Some("target".into());
        assert!(!verdict(&scoped, &page));
        scoped.project_explicit = false;
        assert!(verdict(&scoped, &page));
        scoped.path_prefix = Some("/archive".to_owned());
        assert!(!verdict(&scoped, &page));
        page[1].1[0]["score"]["symbolic"] = json!(0.7);
        assert!(!verdict(&params, &page));
        page.pop();
        for (key, value) in [
            ("recall_quality", json!({"degraded":"lexical_only"})),
            ("rerank_score", json!(0.67)),
            ("match_type", json!("exact_token")),
            ("score", json!({"symbolic":0.6,"fts":0.27,"vector":0.48})),
        ] {
            let mut copy = page.clone();
            copy[0].1[1][key] = value;
            assert!(!verdict(&params, &copy), "{key}");
        }
        page[0].1[0].as_object_mut().unwrap().remove("rerank_score");
        assert!(!verdict(&params, &page));
    }
}
