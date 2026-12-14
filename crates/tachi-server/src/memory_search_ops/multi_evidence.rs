//! Multi-evidence pack + conversation scoping for search hits (tachi#2124).
//!
//! Complements vector MMR in memcore with **path-leaf diversity** and optional
//! conversation/path scope so multi-hop QA gets complementary turns instead of
//! near-duplicate hits, without touching temporal/`as_of` ranking (#2125).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

/// Options for assembling a bounded multi-evidence pack.
#[derive(Debug, Clone)]
pub(crate) struct MultiEvidencePackOpts {
    pub top_k: usize,
    pub enabled: bool,
    pub auto_conversation_scope: bool,
    /// Explicit conversation directory; independent of the SQL string prefix.
    pub explicit_scope: Option<String>,
}

/// Parent path used as a conversation/thread key (drop last segment).
pub(crate) fn conversation_key(path: &str) -> String {
    let path = path.trim();
    if path.is_empty() || path == "/" {
        return "/".to_string();
    }
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/".to_string(),
        Some(idx) => trimmed[..idx].to_string(),
        None => trimmed.to_string(),
    }
}

/// Last path segment (dialog/turn id for LoCoMo-style paths).
#[cfg(test)]
pub(crate) fn path_leaf(path: &str) -> String {
    let path = path.trim().trim_end_matches('/');
    match path.rfind('/') {
        Some(idx) => path[idx + 1..].to_string(),
        None => path.to_string(),
    }
}

fn row_path(row: &Value) -> &str {
    row.get("path").and_then(Value::as_str).unwrap_or("")
}

fn row_library(row: &Value) -> Option<&Value> {
    // Federated Wiki rows name the specific project in `store`; ordinary
    // memory search merges one project with global and labels them with `db`.
    row.get("store").or_else(|| row.get("db"))
}

/// Infer dominant conversation key from the first `probe` ranked hits.
pub(crate) fn infer_conversation_scope(rows: &[Value], probe: usize) -> Option<String> {
    let (leader, rest) = rows.split_first()?;
    let library = row_library(leader);
    // Paths are local to each library. Applying a majority directory across
    // a merged list can push a high-scoring hit behind every sibling of the
    // leading hit, even when that directory is just a project's scratch area.
    // When semantic evidence is available, retain the calibrated hybrid
    // pack. The weak lexical fallback cannot establish a shared conversation.
    if rest.iter().any(|row| row_library(row) != library)
        && !rows
            .iter()
            .any(|row| row["score"]["vector"].as_f64().is_some_and(|v| v > 0.0))
    {
        return None;
    }
    let probe = probe.clamp(1, rows.len());
    let mut counts: HashMap<String, usize> = HashMap::new();
    for row in rows.iter().take(probe) {
        let key = conversation_key(row_path(row));
        if key == "/" {
            continue;
        }
        *counts.entry(key).or_insert(0) += 1;
    }
    // Exactly one directory must cover at least half the probe. A tie
    // conveys no preference and must not depend on HashMap iteration order.
    let mut leaders = counts
        .into_iter()
        .filter(|(_, count)| *count >= probe.div_ceil(2));
    let (key, _) = leaders.next()?;
    leaders.next().is_none().then_some(key)
}

fn in_scope(path: &str, scope: &str) -> bool {
    let path = path.trim();
    let scope = scope.trim().trim_end_matches('/');
    if scope.is_empty() {
        return true;
    }
    path.strip_prefix(scope)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

// An inferred directory can break a close call. Preserve an earlier
// cross-directory result when both retrieval channels beat its competitors.
fn stronger_hybrid_evidence(ranked: &Value, scoped: &Value) -> bool {
    ["vector", "fts"].into_iter().all(|channel| {
        let score = |row: &Value| row["score"][channel].as_f64().unwrap_or(0.0);
        score(ranked) > score(scoped).max(0.0)
    })
}

/// Reorder/select a path-diverse multi-evidence pack in place.
///
/// When `enabled` is false, only truncates to `top_k` (no annotations).
pub(crate) fn apply_multi_evidence_pack(rows: &mut Vec<Value>, opts: &MultiEvidencePackOpts) {
    let top_k = opts.top_k.max(1);
    if rows.is_empty() {
        return;
    }
    if let Some(scope) = opts.explicit_scope.as_deref() {
        rows.retain(|row| in_scope(row_path(row), scope));
        let surviving_seeds: HashSet<(String, String)> = rows
            .iter()
            .filter(|row| row.get("graph_injected").and_then(Value::as_bool) != Some(true))
            .filter_map(|row| {
                Some((
                    row.get("id")?.as_str()?.to_string(),
                    row.get("db")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ))
            })
            .collect();
        rows.retain(|row| {
            if row.get("graph_injected").and_then(Value::as_bool) != Some(true) {
                return true;
            }
            match row
                .get("graph_provenance")
                .and_then(|p| p.get("from_id"))
                .and_then(Value::as_str)
            {
                Some(from_id) => surviving_seeds.contains(&(
                    from_id.to_string(),
                    row.get("db")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                )),
                None => !surviving_seeds.is_empty(),
            }
        });
    }
    if !opts.enabled {
        rows.truncate(top_k);
        return;
    }

    let inferred = if opts.auto_conversation_scope && opts.explicit_scope.is_none() {
        infer_conversation_scope(rows, 5.min(rows.len())).and_then(|scope| {
            // Soft scope must not demote a higher-ranked out-of-scope hit
            // (ops_audit cross-library #899: project decision at rank 1 with
            // `/wiki` majority in top-5 must stay rank 1).
            let top = rows.first().map(|r| row_path(r)).unwrap_or("");
            if in_scope(top, &scope) {
                Some(scope)
            } else {
                None
            }
        })
    } else {
        None
    };
    let scope_applied = opts.explicit_scope.as_deref().or(inferred.as_deref());
    let mut seen = HashSet::new();
    let mut scoped = VecDeque::new();
    let mut other = VecDeque::new();
    for (idx, row) in rows.iter().enumerate() {
        let path = row_path(row);
        if !path.is_empty() && !seen.insert(path) {
            continue;
        }
        if inferred
            .as_deref()
            .is_some_and(|scope| in_scope(path, scope))
        {
            scoped.push_back(idx);
        } else {
            other.push_back(idx);
        }
    }

    // Merge unique leaves in retrieval order within each group. A directory
    // preference cannot displace a better-ranked hit that beats its next
    // sibling on both the vector and full-text channels.
    // Independent stores produce separate search scores. Preserve the
    // existing cross-library grouping when the score scales are mixed.
    let one_library = inferred.is_some()
        && rows.first().is_some_and(|first| {
            rows.iter()
                .all(|row| row_library(row) == row_library(first))
        });
    let mut used = vec![false; rows.len()];
    let mut selected = Vec::with_capacity(top_k.min(rows.len()));
    while selected.len() < top_k {
        let prefer_other = match (other.front(), scoped.front()) {
            (Some(&a), Some(&b)) => {
                one_library && a < b && stronger_hybrid_evidence(&rows[a], &rows[b])
            }
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let group = if prefer_other {
            &mut other
        } else {
            &mut scoped
        };
        let idx = group.pop_front().expect("selected a nonempty group");
        used[idx] = true;
        selected.push(rows[idx].take());
    }
    // Fill unused slots with repeated leaves in their original ranked order.
    for (idx, row) in rows.iter_mut().enumerate() {
        if selected.len() == top_k {
            break;
        }
        if !used[idx] {
            selected.push(row.take());
        }
    }

    // Annotate pack metadata.
    for (rank, row) in selected.iter_mut().enumerate() {
        if let Some(obj) = row.as_object_mut() {
            let path = obj
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            obj.insert("conversation_key".into(), json!(conversation_key(&path)));
            obj.insert("pack_rank".into(), json!(rank));
            if let Some(scope) = scope_applied {
                obj.insert("scope_applied".into(), json!(scope));
            }
        }
    }

    *rows = selected;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hit(path: &str, id: &str) -> Value {
        json!({
            "id": id,
            "path": path,
            "text": format!("body-{id}"),
            "excerpt": format!("ex-{id}"),
            "score": { "final_score": 0.9 }
        })
    }

    #[test]
    fn conversation_key_drops_leaf() {
        assert_eq!(
            conversation_key("/facts/locomo/conv-26/D1-3"),
            "/facts/locomo/conv-26"
        );
        assert_eq!(path_leaf("/facts/locomo/conv-26/D1-3"), "D1-3");
    }

    #[test]
    fn evidence_repair_chunk_leaf_names_do_not_collide_across_documents() {
        let mut rows = vec![
            hit("/notes/A/c000", "a0"),
            hit("/notes/B/c000", "b0"),
            hit("/notes/A/c001", "a1"),
        ];
        apply_multi_evidence_pack(
            &mut rows,
            &MultiEvidencePackOpts {
                top_k: 2,
                enabled: true,
                auto_conversation_scope: false,
                explicit_scope: Some("/notes".into()),
            },
        );
        assert_eq!(
            rows.iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["a0", "b0"]
        );
    }

    #[test]
    fn pack_keeps_complementary_path_leaves() {
        let mut rows = vec![
            hit("/facts/locomo/conv-26/D1-1", "a"),
            hit("/facts/locomo/conv-26/D1-1", "a-dup"), // same leaf
            hit("/facts/locomo/conv-26/D2-4", "b"),
            hit("/facts/locomo/conv-26/D3-2", "c"),
            hit("/facts/locomo/conv-26/D1-1", "a-dup2"),
        ];
        apply_multi_evidence_pack(
            &mut rows,
            &MultiEvidencePackOpts {
                top_k: 3,
                enabled: true,
                auto_conversation_scope: true,
                explicit_scope: None,
            },
        );
        assert_eq!(rows.len(), 3);
        let leaves: Vec<_> = rows.iter().map(|r| path_leaf(row_path(r))).collect();
        assert_eq!(leaves, vec!["D1-1", "D2-4", "D3-2"]);
        assert_eq!(rows[0]["pack_rank"], json!(0));
        assert_eq!(rows[0]["id"], json!("a"));
        assert!(rows.iter().all(|r| r.get("a-dup").is_none()));
        assert!(!rows.iter().any(|r| r["id"] == json!("a-dup")));
    }

    #[test]
    fn soft_auto_scope_prefers_dominant_conversation() {
        let mut rows = vec![
            hit("/facts/locomo/conv-26/D1-1", "26a"),
            hit("/facts/locomo/conv-48/D9-1", "48a"),
            hit("/facts/locomo/conv-26/D1-2", "26b"),
            hit("/facts/locomo/conv-26/D1-3", "26c"),
            hit("/facts/locomo/conv-48/D9-2", "48b"),
        ];
        for row in &mut rows {
            row["db"] = json!("project");
        }
        apply_multi_evidence_pack(
            &mut rows,
            &MultiEvidencePackOpts {
                top_k: 3,
                enabled: true,
                auto_conversation_scope: true,
                explicit_scope: None,
            },
        );
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| row_path(r).contains("conv-26")));
        assert_eq!(rows[0]["scope_applied"], json!("/facts/locomo/conv-26"));
    }

    #[test]
    fn inferred_directory_cannot_displace_a_stronger_hybrid_hit() {
        let mut rows = vec![
            hit("/threads/alpha/start", "start"),
            hit("/notes/decision", "decision"),
            hit("/threads/alpha/detail", "detail"),
            hit("/threads/alpha/archive", "archive"),
        ];
        for (row, (vector, fts)) in
            rows.iter_mut()
                .zip([(0.8, 0.4), (0.6, 0.5), (0.5, 0.4), (0.55, 0.0)])
        {
            row["score"] = json!({"vector": vector, "fts": fts});
        }
        let opts = MultiEvidencePackOpts {
            top_k: 2,
            enabled: true,
            auto_conversation_scope: true,
            explicit_scope: None,
        };
        let mut stronger = rows.clone();
        apply_multi_evidence_pack(&mut stronger, &opts);
        assert_eq!(stronger[1]["id"], "decision");

        let mut mixed = rows.clone();
        for row in &mut mixed {
            row["db"] = json!("project");
        }
        mixed[1]["db"] = json!("global");
        apply_multi_evidence_pack(&mut mixed, &opts);
        assert_eq!(mixed[1]["id"], "detail");

        // When a sibling has stronger lexical evidence, directory inference
        // can still prefer it over the better vector match.
        rows[2]["score"]["fts"] = json!(0.7);
        apply_multi_evidence_pack(&mut rows, &opts);
        assert_eq!(rows[1]["id"], "detail");
    }

    #[test]
    fn mixed_library_pack_keeps_a_high_ranked_hit_outside_the_leading_directory() {
        let mut ranked = vec![
            hit("/scratch/build/first", "leader"),
            hit("/notes/decision", "runner-up"),
            hit("/scratch/build/second", "sibling"),
            hit("/scratch/build/third", "third"),
            hit("/scratch/build/fourth", "fourth"),
        ];
        for row in &mut ranked {
            row["db"] = json!("project");
        }
        // Ordinary cross-library recall, then two Wiki stores whose short
        // db labels are identical. Both share the same ordered candidate list.
        let mut ordinary = ranked.clone();
        ordinary[1]["db"] = json!("global");
        for row in &mut ranked {
            row["store"] = json!({"kind": "bound_project"});
        }
        ranked[1]["store"] = json!({"kind": "named_project", "project": "shared"});
        for mut rows in [ordinary, ranked] {
            apply_multi_evidence_pack(
                &mut rows,
                &MultiEvidencePackOpts {
                    top_k: 3,
                    enabled: true,
                    auto_conversation_scope: true,
                    explicit_scope: None,
                },
            );
            let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
            assert_eq!(ids, ["leader", "runner-up", "sibling"]);
            assert!(rows.iter().all(|row| row.get("scope_applied").is_none()));
        }

        let mut hybrid = vec![
            hit("/scratch/build/first", "leader"),
            hit("/notes/decision", "runner-up"),
            hit("/scratch/build/second", "sibling"),
        ];
        hybrid[0]["db"] = json!("project");
        hybrid[0]["score"] = json!({"vector": 0.6});
        hybrid[1]["db"] = json!("global");
        hybrid[2]["db"] = json!("project");
        assert_eq!(
            infer_conversation_scope(&hybrid, 3).as_deref(),
            Some("/scratch/build")
        );
    }

    #[test]
    fn explicit_scope_hard_filters_pack() {
        let mut rows = vec![
            hit("/facts/locomo/conv-26/D1-1", "26a"),
            hit("/facts/locomo/conv-48/D9-1", "48a"),
            hit("/facts/locomo/conv-26/D1-2", "26b"),
        ];
        apply_multi_evidence_pack(
            &mut rows,
            &MultiEvidencePackOpts {
                top_k: 5,
                enabled: true,
                auto_conversation_scope: false,
                explicit_scope: Some("/facts/locomo/conv-26".into()),
            },
        );
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| row_path(r).contains("conv-26")));
        assert!(!rows.iter().any(|r| r["id"] == json!("48a")));
    }

    #[test]
    fn opt_out_preserves_rank_order() {
        let mut rows = vec![
            hit("/facts/locomo/conv-26/D1-1", "a"),
            hit("/facts/locomo/conv-26/D1-1", "a-dup"),
            hit("/facts/locomo/conv-48/D9-1", "b"),
        ];
        apply_multi_evidence_pack(
            &mut rows,
            &MultiEvidencePackOpts {
                top_k: 2,
                enabled: false,
                auto_conversation_scope: true,
                explicit_scope: None,
            },
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], json!("a"));
        assert_eq!(rows[1]["id"], json!("a-dup"));
        assert!(rows[0].get("pack_rank").is_none());
    }

    #[test]
    fn auto_scope_requires_a_unique_leader_at_half_the_hits() {
        let opts = MultiEvidencePackOpts {
            top_k: 4,
            enabled: true,
            auto_conversation_scope: true,
            explicit_scope: None,
        };
        let mut tied = vec![
            hit("/notes/A/first", "a1"),
            hit("/notes/B/first", "b1"),
            hit("/notes/A/second", "a2"),
            hit("/notes/B/second", "b2"),
        ];
        let mut unique = tied.clone();
        unique[3] = hit("/notes/C/first", "c1");

        assert_eq!(infer_conversation_scope(&tied, 4), None);
        apply_multi_evidence_pack(&mut tied, &opts);
        let ids: Vec<_> = tied.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a1", "b1", "a2", "b2"]);
        assert!(tied.iter().all(|row| row.get("scope_applied").is_none()));

        assert_eq!(
            infer_conversation_scope(&unique, 4).as_deref(),
            Some("/notes/A")
        );
        apply_multi_evidence_pack(&mut unique, &opts);
        assert_eq!(unique[1]["id"], "a2");
        assert_eq!(unique[1]["scope_applied"], "/notes/A");
    }

    #[test]
    fn infer_scope_requires_majority() {
        let rows = vec![
            hit("/facts/locomo/conv-26/D1-1", "a"),
            hit("/facts/locomo/conv-48/D9-1", "b"),
            hit("/facts/locomo/conv-99/D2-1", "c"),
        ];
        assert!(infer_conversation_scope(&rows, 3).is_none());
    }

    #[test]
    fn soft_scope_does_not_demote_rank1_out_of_inferred_scope() {
        // Cross-library dilution (#899): project decision is rank-1; three /wiki
        // hits make /wiki a majority of top-5, but soft scope must not apply.
        let mut rows = vec![
            hit("/notes/project/decisions", "ops-xlib-project-decision"),
            hit("/wiki/memory-operating-system", "ops-xlib-global-roadmap"),
            hit("/wiki/phase2-precision", "ops-xlib-global-phase2"),
            hit("/wiki/quarterly-review", "ops-xlib-global-review"),
            hit("/guide/ranking-review", "ops-xlib-global-guide"),
        ];
        apply_multi_evidence_pack(
            &mut rows,
            &MultiEvidencePackOpts {
                top_k: 5,
                enabled: true,
                auto_conversation_scope: true,
                explicit_scope: None,
            },
        );
        assert_eq!(rows[0]["id"], json!("ops-xlib-project-decision"));
        assert!(rows[0].get("scope_applied").is_none());
    }
}
