//! Multi-evidence pack + conversation scoping for search hits (tachi#2124).
//!
//! Complements vector MMR in memcore with **path-leaf diversity** and optional
//! conversation/path scope so multi-hop QA gets complementary turns instead of
//! near-duplicate hits, without touching temporal/`as_of` ranking (#2125).

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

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
    let (key, count) = counts.into_iter().max_by_key(|(_, c)| *c)?;
    // ≥50% of probed hits share the key.
    if count * 2 >= probe {
        Some(key)
    } else {
        None
    }
}

fn in_scope(path: &str, scope: &str) -> bool {
    let path = path.trim();
    let scope = scope.trim().trim_end_matches('/');
    if scope.is_empty() {
        return true;
    }
    path == scope
        || path.starts_with(&(scope.to_string() + "/"))
        || path.trim_end_matches('/') == scope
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
    let scope_applied = opts.explicit_scope.clone().or_else(|| inferred.clone());
    let hard_scope = opts.explicit_scope.is_some();

    let mut selected: Vec<Value> = Vec::with_capacity(top_k);
    let mut selected_leaves: HashSet<String> = HashSet::new();
    let mut used: HashSet<usize> = HashSet::new();

    let prefer_scope = scope_applied.as_deref();

    // Pass 1: novel path leaves, preferring in-scope hits (rank order).
    while selected.len() < top_k {
        let mut picked: Option<usize> = None;
        for (idx, row) in rows.iter().enumerate() {
            if used.contains(&idx) {
                continue;
            }
            let path = row_path(row);
            if hard_scope {
                if let Some(scope) = prefer_scope {
                    if !in_scope(path, scope) {
                        continue;
                    }
                }
            }
            let leaf = path.to_string();
            if selected_leaves.contains(&leaf) && !leaf.is_empty() {
                continue;
            }
            if let Some(scope) = prefer_scope {
                // Soft: skip out-of-scope while in-scope novel leaves remain.
                if !in_scope(path, scope) {
                    let has_in_scope_novel = rows.iter().enumerate().any(|(j, r)| {
                        if used.contains(&j) {
                            return false;
                        }
                        let p = row_path(r);
                        in_scope(p, scope) && !selected_leaves.contains(p)
                    });
                    if has_in_scope_novel {
                        continue;
                    }
                }
            }
            picked = Some(idx);
            break;
        }
        let Some(idx) = picked else {
            break;
        };
        used.insert(idx);
        let path = row_path(&rows[idx]).to_string();
        selected_leaves.insert(path);
        selected.push(rows[idx].clone());
    }

    // Pass 2: fill remaining slots in rank order (allow leaf repeats / out-of-scope).
    for (idx, row) in rows.iter().enumerate() {
        if selected.len() >= top_k {
            break;
        }
        if used.contains(&idx) {
            continue;
        }
        if hard_scope {
            if let Some(scope) = prefer_scope {
                if !in_scope(row_path(row), scope) {
                    continue;
                }
            }
        }
        used.insert(idx);
        selected.push(row.clone());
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
            if let Some(scope) = scope_applied.as_deref() {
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
