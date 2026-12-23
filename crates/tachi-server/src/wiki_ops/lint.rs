use super::similarity::{ContradictionSignals, SimilarityCorpus};
use super::*;

fn default_checks() -> Vec<String> {
    vec![
        "orphans".to_string(),
        "contradictions".to_string(),
        "stale".to_string(),
        "missing_edges".to_string(),
        "dirty_data".to_string(),
        "duplicates".to_string(),
    ]
}

const VALID_CHECKS: [&str; 6] = [
    "orphans",
    "contradictions",
    "stale",
    "missing_edges",
    "dirty_data",
    "duplicates",
];

fn store_db_label(store_ref: &StoreRef) -> &'static str {
    match store_ref {
        StoreRef::LegacyGlobal => "global",
        StoreRef::BoundProject | StoreRef::NamedProject { .. } => "project",
    }
}

// ─── Wiki Lint ──────────────────────────────────────────────────────────────

const HYGIENE_LIMIT: usize = 25;

/// Count-only Wiki hygiene for agent alerts/briefing.
pub(crate) async fn wiki_hygiene_counts(
    server: &MemoryServer,
) -> Result<serde_json::Value, String> {
    let lint = handle_wiki_lint(
        server,
        WikiLintParams {
            path_prefix: Some("/wiki".to_string()),
            checks: vec![
                "orphans".to_string(),
                "stale".to_string(),
                "duplicates".to_string(),
            ],
            limit: HYGIENE_LIMIT,
            stale_days: 90,
            missing_edge_threshold: 0.72,
            contradiction_threshold: 0.75,
            // Hot path (every briefing/alerts call) — never a surprise
            // writer. See `WikiLintParams::persist_stale` doc.
            persist_stale: false,
            project: None,
        },
    )
    .await?;
    let parsed: serde_json::Value = serde_json::from_str(&lint).unwrap_or_else(|_| json!({}));
    Ok(json!({
        "orphans": parsed.get("orphans").and_then(|v| v.as_array()).map(|rows| rows.len()).unwrap_or(0),
        "stale_nodes": parsed.get("stale_nodes").and_then(|v| v.as_array()).map(|rows| rows.len()).unwrap_or(0),
        "duplicates": parsed.get("duplicates").and_then(|v| v.as_array()).map(|rows| rows.len()).unwrap_or(0),
        "pending_review": parsed.get("pending_review").and_then(|v| v.as_array()).map(|rows| rows.len()).unwrap_or(0),
    }))
}

pub(crate) async fn handle_wiki_lint(
    server: &MemoryServer,
    params: WikiLintParams,
) -> Result<String, String> {
    let checks: Vec<String> = if params.checks.is_empty() {
        default_checks()
    } else {
        params.checks.clone()
    };
    if let Some(unknown) = checks
        .iter()
        .find(|check| !VALID_CHECKS.contains(&check.as_str()))
    {
        return Err(format!(
            "invalid wiki_lint check '{unknown}'; expected one of {}",
            VALID_CHECKS.join(", ")
        ));
    }
    // tachi#1561 (L6): `wiki_lint` is a wiki-corpus hygiene tool, but its
    // `path_prefix` was passed straight to `list_wiki_entries_for_plan` with
    // no root check — `path_prefix="/"` (or `/anchors`, `/user/affect`, ...)
    // turned it into a whole-store walker that reports ids, paths and
    // timestamps for every row it touches. Clamp to the same two knowledge
    // roots `browse`/`read` accept (`is_public_knowledge_artifact_path`), and
    // reject anything else as a parameter error rather than silently
    // rewriting it to `/wiki` — a silently-narrowed scope would make a lint
    // report claim coverage it never had.
    let path_prefix = params
        .path_prefix
        .as_deref()
        .map(str::trim)
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or("/wiki");
    if !is_public_knowledge_artifact_path(path_prefix) {
        return Err(format!(
            "invalid wiki_lint path_prefix '{path_prefix}'; must be inside a knowledge \
             artifact root (/wiki or /guide)"
        ));
    }
    let limit = params.limit.max(1).min(500);
    let stale_cutoff = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_secs(
            i64::from(params.stale_days) * 86_400,
        ))
        .ok()
        .map(crate::utils::timestamp_key);
    let plan = match params.project.as_deref() {
        Some(project) => WikiReadPlan::from_project(Some(project))?,
        None => WikiReadPlan::MigrationAudit,
    };
    let nodes = list_wiki_entries_for_plan(server, &plan, path_prefix, limit)?;
    let check_stale = checks.iter().any(|check| check == "stale");
    let check_missing_edges = checks.iter().any(|check| check == "missing_edges");
    let check_duplicates = checks.iter().any(|check| check == "duplicates");
    let check_contradictions = checks.iter().any(|check| check == "contradictions");

    let mut orphans = Vec::new();
    let mut stale_nodes = Vec::new();
    let mut pending_review = Vec::new();
    let mut contradiction_candidates = Vec::new();
    let mut missing_edge_hints = Vec::new();
    let mut dirty_data = Vec::new();
    let mut duplicates = Vec::new();
    let mut stale_keys = HashSet::<(StoreRef, String)>::new();

    let mut connected_ids = HashMap::<StoreRef, HashMap<String, HashSet<String>>>::new();
    let mut semantic_stale_targets = HashMap::<StoreRef, HashSet<String>>::new();
    let check_orphans = checks.iter().any(|check| check == "orphans");
    let mut index_edges = |node: &StoredWikiEntry, edges: Vec<memcore::MemoryEdge>| {
        let entry = &node.entry;
        let store_ref = &node.store;
        if check_orphans && edges.is_empty() {
            orphans.push(json!({
                "id": entry.id,
                "path": entry.path,
                "db": store_db_label(store_ref),
                "store": store_ref,
            }));
        }
        for edge in edges {
            if check_stale && matches!(edge.relation.as_str(), "contradicts" | "supersedes") {
                semantic_stale_targets
                    .entry(store_ref.clone())
                    .or_default()
                    .insert(edge.target_id.clone());
            }
            if check_missing_edges {
                let neighbors = connected_ids.entry(store_ref.clone()).or_default();
                neighbors
                    .entry(edge.source_id.clone())
                    .or_default()
                    .insert(edge.target_id.clone());
                neighbors
                    .entry(edge.target_id)
                    .or_default()
                    .insert(edge.source_id);
            }
        }
    };

    // Each named checkout opens a separate connection to verify the role stamp.
    // Bound the read gate to one hygiene page, retaining the physical identity
    // checks around the batch and per-node checkouts for write-back lint.
    for group in nodes.chunk_by(|a, b| a.store == b.store) {
        let store_ref = &group[0].store;
        let batch_size =
            if !params.persist_stale && matches!(store_ref, StoreRef::NamedProject { .. }) {
                HYGIENE_LIMIT
            } else {
                1
            };
        for batch in group.chunks(batch_size) {
            with_wiki_store_read(server, store_ref, |store| {
                for node in batch {
                    let edges = store
                        .get_edges(&node.entry.id, "both", None)
                        .map_err(|e| format!("wiki_lint get edges: {e}"))?;
                    index_edges(node, edges);
                }
                Ok(())
            })?;
        }
    }
    for node in &nodes {
        let entry = &node.entry;
        let store_ref = &node.store;
        if derive_wiki_lifecycle(&entry.metadata, &entry.path) == WikiLifecycleV1::PendingReview {
            pending_review.push(json!({
                "id": entry.id,
                "path": entry.path,
                "db": store_db_label(store_ref),
                "store": store_ref,
            }));
        }
        if check_stale {
            if let Some(ts) = crate::utils::Rfc3339Stamp::order_key(&entry.timestamp) {
                if stale_cutoff.is_some_and(|cutoff| ts < cutoff)
                    && !matches!(
                        entry.retention_policy.as_deref(),
                        Some("permanent" | "pinned")
                    )
                {
                    stale_nodes.push(json!({
                        "id": entry.id,
                        "path": entry.path,
                        "timestamp": entry.timestamp,
                        "db": store_db_label(store_ref),
                        "store": store_ref,
                        "reason": "retention_age",
                    }));
                    stale_keys.insert((store_ref.clone(), entry.id.clone()));
                }
            }
        }
        if checks.iter().any(|check| check == "dirty_data")
            && (entry.text.contains("<think）")
                || entry.summary.contains("<think）")
                || entry.text.contains("<think>")
                || entry.summary.contains("<think>"))
        {
            dirty_data.push(json!({
                "id": entry.id,
                "path": entry.path,
                "issue": "think_tag_leak",
                "db": store_db_label(store_ref),
                "store": store_ref,
            }));
        }
    }

    // #1072 RED case 4: "permanent/pinned does not exempt [content] from
    // semantic staleness" — canon doc §7. This pass is deliberately
    // independent of `retention_policy` (unlike the retention-age pass
    // above, which explicitly exempts permanent/pinned): any node targeted
    // by a `contradicts` or `supersedes` edge from another node is flagged
    // regardless of retention policy. Targets are indexed by physical store
    // from every node's "both"-direction query above.
    //
    // Scoping note (documented, not hidden — see `knowledge_artifact`
    // module doc): this covers the "supersedes/contradicts edges" trigger
    // from canon doc §7's required-behavior list. Full external trusted-doc
    // blob-SHA drift detection ("source revision drift, trusted-ref
    // changes") is a separate leaf's worth of work (needs #1002's
    // `CanonicalDocRefV1` resolver wired into wiki writes).
    let mut semantic_stale_to_persist: Vec<(MemoryEntry, StoreRef)> = Vec::new();
    if check_stale {
        for node in &nodes {
            let entry = &node.entry;
            let store_ref = &node.store;
            if stale_keys.contains(&(store_ref.clone(), entry.id.clone())) {
                continue;
            }
            let contradicted_or_superseded = semantic_stale_targets
                .get(store_ref)
                .is_some_and(|targets| targets.contains(&entry.id));
            if contradicted_or_superseded {
                stale_nodes.push(json!({
                    "id": entry.id,
                    "path": entry.path,
                    "timestamp": entry.timestamp,
                    "db": store_db_label(store_ref),
                    "store": store_ref,
                    "reason": "semantic_stale_contradicted_or_superseded",
                }));
                // #1072 fix-round (#1215 BUG 6): "lint appends a diagnostic
                // row only; persisted lifecycle stays active and
                // retrievable." Canon doc §7's required behavior is
                // retrieval EXCLUSION, not just a report. Queue this node
                // for a real `metadata.lifecycle = "stale"` write-back — see
                // `WikiLintParams::persist_stale` doc for why this is
                // opt-in, and only when the entry isn't already gated
                // (`pending_review`/etc — downgrading FROM active TO stale
                // is this pass's job; it must not clobber a stronger
                // existing gate like `rejected`).
                if params.persist_stale
                    && derive_wiki_lifecycle(&entry.metadata, &entry.path)
                        == WikiLifecycleV1::Active
                {
                    semantic_stale_to_persist.push((entry.clone(), store_ref.clone()));
                }
            }
        }
    }
    let mut stale_persist_errors: Vec<String> = Vec::new();
    for (mut entry, store_ref) in semantic_stale_to_persist {
        let Some(obj) = entry.metadata.as_object_mut() else {
            continue;
        };
        obj.insert(
            "lifecycle".to_string(),
            json!(WikiLifecycleV1::Stale.as_str()),
        );
        obj.insert(
            "stale_reason".to_string(),
            json!("semantic_stale_contradicted_or_superseded"),
        );
        let write_result = with_wiki_store(server, &store_ref, |store| {
            store
                .upsert(&entry)
                .map_err(|e| format!("wiki_lint stale persist: {e}"))
        });
        if let Err(err) = write_result {
            tracing::warn!(
                "wiki_lint persist_stale write failed for {}: {err}",
                entry.id
            );
            stale_persist_errors.push(err);
        }
    }

    if check_contradictions || check_missing_edges || check_duplicates {
        // Cap pairwise comparison to avoid O(n²) blowup on large wikis.
        // Tokenize each document once; visit at most 124,750 pairs in input order.
        const PAIRWISE_NODE_CAP: usize = 500;
        let nodes_for_pairwise = &nodes[..nodes.len().min(PAIRWISE_NODE_CAP)];
        let mut corpus = SimilarityCorpus::new(
            nodes_for_pairwise
                .iter()
                .map(|node| node.entry.text.as_str()),
        );
        let contradiction_signals: Vec<_> = if check_contradictions {
            nodes_for_pairwise
                .iter()
                .map(|node| ContradictionSignals::new(&node.entry.text))
                .collect()
        } else {
            Vec::new()
        };
        for i in 0..nodes_for_pairwise.len() {
            corpus.for_each_later_pair(i, |j, similarity| {
                let left = &nodes_for_pairwise[i].entry;
                let right = &nodes_for_pairwise[j].entry;
                let store_ref = &nodes_for_pairwise[i].store;
                if store_ref != &nodes_for_pairwise[j].store {
                    return;
                }
                if check_missing_edges
                    && similarity > params.missing_edge_threshold
                    && !connected_ids
                        .get(store_ref)
                        .and_then(|neighbors| neighbors.get(&left.id))
                        .is_some_and(|targets| targets.contains(&right.id))
                {
                    missing_edge_hints.push(json!({
                        "left_id": left.id,
                        "right_id": right.id,
                        "left_path": left.path,
                        "right_path": right.path,
                        "similarity": similarity,
                        "db": store_db_label(store_ref),
                        "store": store_ref,
                    }));
                }
                if check_duplicates && similarity > 0.95 {
                    duplicates.push(json!({
                        "left_id": left.id,
                        "right_id": right.id,
                        "left_path": left.path,
                        "right_path": right.path,
                        "similarity": similarity,
                        "db": store_db_label(store_ref),
                        "store": store_ref,
                    }));
                }
                if check_contradictions {
                    let contradiction =
                        contradiction_signals[i].score(&contradiction_signals[j], similarity);
                    if contradiction > params.contradiction_threshold {
                        contradiction_candidates.push(json!({
                            "left_id": left.id,
                            "right_id": right.id,
                            "left_path": left.path,
                            "right_path": right.path,
                            "score": contradiction,
                            "db": store_db_label(store_ref),
                            "store": store_ref,
                        }));
                    }
                }
            });
        }
    }

    append_wiki_log(
        server,
        "lint",
        &format!("{} | {} node(s)", path_prefix, nodes.len()),
    );

    serde_json::to_string(&json!({
        "path_prefix": path_prefix,
        "project": params.project,
        "stores": stores_for_wiki_plan(server, &plan),
        "checks": checks,
        "orphans": orphans,
        "stale_nodes": stale_nodes,
        "pending_review": pending_review,
        "contradiction_candidates": contradiction_candidates,
        "missing_edge_hints": missing_edge_hints,
        "dirty_data": dirty_data,
        "duplicates": duplicates,
        "stale_persisted": params.persist_stale,
        "stale_persist_errors": stale_persist_errors,
    }))
    .map_err(|e| format!("serialize wiki_lint: {e}"))
}
