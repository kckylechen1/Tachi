use super::*;

fn add_graph_edge(
    conn: &Connection,
    source_id: &str,
    target_id: &str,
    relation: &str,
    weight: f64,
) {
    add_edge(
        conn,
        &MemoryEdge {
            source_id: source_id.to_string(),
            target_id: target_id.to_string(),
            relation: relation.to_string(),
            weight,
            metadata: json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    )
    .unwrap();
}

#[test]
fn graph_expansion_cannot_reintroduce_a_different_release() {
    let mut conn = setup();
    for (id, text) in [
        ("seed", "QuartzLedgerCutover 发布 v1.2.3"),
        ("wrong-release", "QuartzLedgerCutover 发布 v1.2.4"),
        ("unrelated", "Separate component notes"),
    ] {
        insert_entry(&mut conn, memory_entry(id, text, &[]));
    }
    for id in ["wrong-release", "unrelated"] {
        add_graph_edge(&conn, "seed", id, "supports", 1.0);
    }
    let opts = SearchOptions {
        top_k: 4,
        graph_expand_hops: 1,
        record_access: false,
        ..Default::default()
    };
    let rows = hybrid_search(&conn, "QuartzLedgerCutover 发布 v1.2.3", &opts).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.entry.id.as_str()).collect::<Vec<_>>(),
        ["seed"]
    );
    let ordinary = hybrid_search(&conn, "QuartzLedgerCutover 发布", &opts).unwrap();
    assert!(ordinary
        .iter()
        .any(|r| r.entry.id == "unrelated" && r.graph_injected));
}

#[test]
fn graph_expansion_respects_domain_for_current_and_as_of_search() {
    let mut conn = setup();
    for (id, text, domain) in [
        (
            "seed",
            "DomainGraphNeedle current decision",
            Some("engineering"),
        ),
        (
            "same-domain",
            "Supporting detail reachable only by graph",
            Some("engineering"),
        ),
        (
            "other-domain",
            "Unrelated detail reachable only by graph",
            Some("trading"),
        ),
        (
            "no-domain",
            "Unclassified detail reachable only by graph",
            None,
        ),
    ] {
        let mut entry = memory_entry(id, text, &[]);
        entry.domain = domain.map(str::to_string);
        entry.valid_from = "2020-01-01T00:00:00Z".to_string();
        insert_entry(&mut conn, entry);
    }
    for id in ["same-domain", "other-domain", "no-domain"] {
        add_graph_edge(&conn, "seed", id, "supports", 1.0);
    }
    conn.execute(
        "UPDATE memory_edges SET valid_from = '2020-01-01T00:00:00Z' WHERE source_id = 'seed'",
        [],
    )
    .unwrap();

    for as_of in [None, Some("2021-01-01T00:00:00Z")] {
        let results = hybrid_search(
            &conn,
            "DomainGraphNeedle",
            &SearchOptions {
                domain: Some("engineering".to_string()),
                top_k: 4,
                graph_expand_hops: 1,
                record_access: false,
                as_of: as_of.map(str::to_string),
                ..Default::default()
            },
        )
        .unwrap();
        let ids = results
            .iter()
            .map(|result| result.entry.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, vec!["seed", "same-domain"], "as_of={as_of:?}");
        assert!(
            results[1].graph_injected,
            "eligible graph neighbors must still fill spare slots"
        );
    }
}

#[test]
fn graph_expansion_orders_neighbors_by_spreading_activation() {
    let mut conn = setup();
    insert(
        &mut conn,
        "seed",
        "TrendLock durable decision rule",
        &["trendlock"],
    );
    insert(
        &mut conn,
        "support",
        "Support note only reachable by graph",
        &["support"],
    );
    insert(
        &mut conn,
        "related",
        "Related note only reachable by graph",
        &["related"],
    );
    add_edge(
        &conn,
        &MemoryEdge {
            source_id: "seed".to_string(),
            target_id: "related".to_string(),
            // similar_to shares related_to's 0.55 weight class (tachi#773 S1:
            // related_to is legal-but-deprecated for new writes; this test
            // only cares about the weak-vs-strong edge ranking, not the
            // specific deprecated relation name).
            relation: "similar_to".to_string(),
            weight: 1.0,
            metadata: json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    )
    .unwrap();
    add_edge(
        &conn,
        &MemoryEdge {
            source_id: "seed".to_string(),
            target_id: "support".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    )
    .unwrap();

    let bounded_opts = SearchOptions {
        top_k: 1,
        record_access: false,
        graph_expand_hops: 1,
        ..Default::default()
    };
    let bounded = hybrid_search(&conn, "TrendLock", &bounded_opts).unwrap();
    assert_eq!(
        bounded
            .iter()
            .map(|result| result.entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["seed"],
        "graph expansion may fill unused top_k slots, but must not append hidden rows after the ranked set is already full"
    );

    let expanded_opts = SearchOptions {
        top_k: 3,
        ..bounded_opts
    };
    let results = hybrid_search(&conn, "TrendLock", &expanded_opts).unwrap();
    let ids = results
        .iter()
        .map(|result| result.entry.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["seed", "support", "related"]);
    assert!(results[1].score.final_score > results[2].score.final_score);
}

/// #1097 S1 D7-②: extend the existing graph-enabled fixture (above) rather
/// than minting a parallel one. Asserts the receipt covers BOTH branches of
/// `append_graph_expansion`'s early-return guard (graph_expansion.rs:24-26):
/// the "graph enabled" branch (hops > 0, expansion runs) and the "graph
/// disabled" branch (hops == 0, immediate return). Red on the
/// pre-instrumentation code: `hybrid_search_with_receipt` and
/// `GraphPhaseReceipt` do not exist there.
#[test]
fn receipt_covers_graph_enabled_and_disabled_branches() {
    let mut conn = setup();
    insert(
        &mut conn,
        "seed",
        "TrendLock durable decision rule",
        &["trendlock"],
    );
    insert(
        &mut conn,
        "support",
        "Support note only reachable by graph",
        &["support"],
    );
    add_edge(
        &conn,
        &MemoryEdge {
            source_id: "seed".to_string(),
            target_id: "support".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    )
    .unwrap();

    // Graph ENABLED — graph_expand_hops=1, the early-return guard at
    // graph_expansion.rs:24-26 falls through, expansion runs and surfaces
    // the "support" neighbor.
    let opts_on = SearchOptions {
        top_k: 2,
        record_access: false,
        graph_expand_hops: 1,
        ..Default::default()
    };
    let (results_on, receipt_on) =
        hybrid_search_with_receipt(&conn, "TrendLock", &opts_on).unwrap();
    let graph_on = receipt_on
        .graph_expansion
        .as_ref()
        .expect("graph_expansion receipt must be Some when sampled");
    assert!(graph_on.enabled, "graph_expand_hops=1 → enabled=true");
    assert!(
        !graph_on.failed,
        "a successful graph expansion is not failed"
    );
    assert_eq!(
        graph_on.expanded_count, 1,
        "exactly the support neighbor should be expanded"
    );
    assert!(
        results_on.iter().any(|r| r.entry.id == "support"),
        "graph expansion must surface the support neighbor"
    );

    // Graph DISABLED — graph_expand_hops=0, the early-return guard at
    // graph_expansion.rs:24-26 fires immediately. The receipt still records
    // the phase (enabled=false) so "graph disabled" is visibly distinct from
    // "graph ran but expanded nothing".
    let opts_off = SearchOptions {
        top_k: 1,
        record_access: false,
        graph_expand_hops: 0,
        ..Default::default()
    };
    let (results_off, receipt_off) =
        hybrid_search_with_receipt(&conn, "TrendLock", &opts_off).unwrap();
    let graph_off = receipt_off
        .graph_expansion
        .as_ref()
        .expect("graph_expansion receipt must still be Some (the function was called)");
    assert!(!graph_off.enabled, "graph_expand_hops=0 → enabled=false");
    assert!(!graph_off.failed, "a disabled graph phase is not failed");
    assert_eq!(graph_off.expanded_count, 0);
    assert!(
        !results_off.iter().any(|r| r.entry.id == "support"),
        "graph-disabled search must not surface the support neighbor"
    );
}

/// tachi#1647 2d: two-hop fixture — `seed` matches the FTS query directly
/// (an ordinary hit); `hop1` is reachable only via a `supports` edge from
/// `seed`; `hop2` is reachable only via an `elaborates` edge from `hop1`,
/// two hops from `seed`. Covers every conformance clause in the packet in
/// one fixture: every injected result is attributable, the ordinary hit is
/// never marked, expansion-off carries no graph fields, and the receipt's
/// per-relation counts match what was actually returned.
#[test]
fn graph_injection_provenance_attributes_every_result_to_its_seed() {
    let mut conn = setup();
    insert(
        &mut conn,
        "seed",
        "TrendLock durable decision rule",
        &["trendlock"],
    );
    insert(
        &mut conn,
        "hop1",
        "One-hop neighbor only reachable by graph",
        &["hop1"],
    );
    insert(
        &mut conn,
        "hop2",
        "Two-hop neighbor only reachable by graph",
        &["hop2"],
    );
    add_edge(
        &conn,
        &MemoryEdge {
            source_id: "seed".to_string(),
            target_id: "hop1".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    )
    .unwrap();
    add_edge(
        &conn,
        &MemoryEdge {
            source_id: "hop1".to_string(),
            target_id: "hop2".to_string(),
            relation: "elaborates".to_string(),
            weight: 1.0,
            metadata: json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    )
    .unwrap();

    let opts = SearchOptions {
        top_k: 3,
        record_access: false,
        graph_expand_hops: 2,
        ..Default::default()
    };
    let (results, receipt) = hybrid_search_with_receipt(&conn, "TrendLock", &opts).unwrap();
    let ids = results
        .iter()
        .map(|r| r.entry.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        vec!["seed", "hop1", "hop2"],
        "both graph hops must be injected to fill the unused top_k slots"
    );

    // Ordinary hit: never marked.
    let seed = results.iter().find(|r| r.entry.id == "seed").unwrap();
    assert!(
        !seed.graph_injected,
        "the FTS-matched seed is not a graph injection"
    );
    assert!(
        seed.graph_provenance.is_none(),
        "an ordinary hit must never carry graph_provenance"
    );

    // Every injected result is attributable: marker + relation + from_id.
    let hop1 = results.iter().find(|r| r.entry.id == "hop1").unwrap();
    assert!(hop1.graph_injected);
    let hop1_provenance = hop1
        .graph_provenance
        .as_ref()
        .expect("hop1 must be attributable — it was discovered via graph BFS");
    assert_eq!(
        hop1_provenance.via_edge, "supports",
        "hop1's discovery edge is seed->hop1 (supports)"
    );
    assert_eq!(hop1_provenance.from_id, "seed");
    assert_eq!(hop1_provenance.distance, 1);
    assert!(
        hop1_provenance.activation.is_finite() && hop1_provenance.activation > 0.0,
        "a real BFS discovery must carry non-zero spreading activation"
    );

    let hop2 = results.iter().find(|r| r.entry.id == "hop2").unwrap();
    assert!(hop2.graph_injected);
    let hop2_provenance = hop2
        .graph_provenance
        .as_ref()
        .expect("hop2 must be attributable — it was discovered via graph BFS");
    assert_eq!(
        hop2_provenance.via_edge, "elaborates",
        "hop2's discovery edge is hop1->hop2 (elaborates)"
    );
    assert_eq!(
        hop2_provenance.from_id, "seed",
        "the parent chain traces back through hop1 to the originating seed"
    );
    assert_eq!(hop2_provenance.distance, 2);
    assert!(
        hop2_provenance.activation.is_finite() && hop2_provenance.activation > 0.0,
        "a real BFS discovery must carry non-zero spreading activation"
    );

    // Receipt counts match what was actually returned, keyed by relation.
    let graph_receipt = receipt
        .graph_expansion
        .as_ref()
        .expect("graph_expansion receipt must be Some when sampled");
    assert_eq!(graph_receipt.expanded_count, 2);
    let expected_counts: std::collections::BTreeMap<String, usize> =
        [("elaborates".to_string(), 1), ("supports".to_string(), 1)]
            .into_iter()
            .collect();
    assert_eq!(graph_receipt.relation_counts, expected_counts);
    assert_eq!(
        graph_receipt.relation_counts.values().sum::<usize>(),
        graph_receipt.expanded_count,
        "relation_counts must always sum to expanded_count"
    );

    // Expansion-off: no graph fields survive on any result — zero new bytes.
    let opts_off = SearchOptions {
        top_k: 1,
        record_access: false,
        graph_expand_hops: 0,
        ..Default::default()
    };
    let (results_off, receipt_off) =
        hybrid_search_with_receipt(&conn, "TrendLock", &opts_off).unwrap();
    assert!(
        results_off
            .iter()
            .all(|r| !r.graph_injected && r.graph_provenance.is_none()),
        "expansion-off must not mark or attribute any result"
    );
    let graph_receipt_off = receipt_off.graph_expansion.as_ref().unwrap();
    assert!(!graph_receipt_off.enabled);
    assert!(graph_receipt_off.relation_counts.is_empty());
}

#[test]
fn equivalent_graph_paths_tie_without_changing_injection_provenance() {
    let mut conn = setup();
    insert(&mut conn, "seed", "NeedleRoot decision", &["needleroot"]);
    for (id, time) in [
        ("aa", "2022-01-01T00:00:00Z"),
        ("zz", "2021-01-01T00:00:00Z"),
    ] {
        let mut entry = memory_entry(id, "Graph-only neighbor", &[id]);
        entry.timestamp = time.to_string();
        insert_entry(&mut conn, entry);
        // BFS encounters supports first for aa and last for zz.
        add_graph_edge(&conn, id, "seed", "supports", 0.8);
        add_graph_edge(&conn, "seed", id, "elaborates", 0.8);
        add_graph_edge(&conn, "seed", id, "references", 0.8);
    }

    let edges = crate::db::graph_expand(&conn, &["seed".into()], 1, None, false)
        .unwrap()
        .edges;
    let weights = HashMap::from([("seed".to_string(), 1.0)]);
    let activation =
        crate::scorer::graph_spreading_activation_with_seed_weights(&weights, &edges, 1, 0.5);
    assert_eq!(activation["aa"].to_bits(), activation["zz"].to_bits());
    // Contributions of 0.36, 0.34 and 0.28 must all count.
    assert!((activation["aa"] - 0.695872).abs() < 1e-12);

    let opts = SearchOptions {
        top_k: 3,
        graph_expand_hops: 1,
        record_access: false,
        ..Default::default()
    };
    let results = hybrid_search(&conn, "NeedleRoot", &opts).unwrap();
    let neighbors: Vec<_> = results
        .iter()
        .filter_map(|r| {
            Some((
                r.entry.id.as_str(),
                r.graph_provenance.as_ref()?.via_edge.as_str(),
            ))
        })
        .collect();
    assert_eq!(neighbors, [("aa", "supports"), ("zz", "elaborates")]);
}

/// tachi#1647 follow-up: the receipt must name the edge that actually
/// inserted a node during BFS, not a stronger same-depth parent found later.
#[test]
fn graph_injection_provenance_keeps_first_inserting_edge_over_stronger_parent() {
    let mut conn = setup();
    insert(
        &mut conn,
        "seed",
        "NeedleRoot durable decision rule",
        &["needleroot"],
    );
    for id in ["aa-parent", "zz-parent", "leaf"] {
        insert(
            &mut conn,
            id,
            "Graph-only neighbor with no query terms",
            &[id],
        );
    }

    add_graph_edge(&conn, "seed", "aa-parent", "references", 1.0);
    add_graph_edge(&conn, "seed", "zz-parent", "references", 1.0);
    add_graph_edge(&conn, "aa-parent", "leaf", "follows", 0.1);
    add_graph_edge(&conn, "zz-parent", "leaf", "supports", 1.0);

    let opts = SearchOptions {
        top_k: 4,
        record_access: false,
        graph_expand_hops: 2,
        ..Default::default()
    };
    let (results, receipt) = hybrid_search_with_receipt(&conn, "NeedleRoot", &opts).unwrap();
    let leaf = results.iter().find(|r| r.entry.id == "leaf").unwrap();
    let provenance = leaf
        .graph_provenance
        .as_ref()
        .expect("leaf must carry graph injection provenance");
    assert_eq!(
        provenance.via_edge, "follows",
        "aa-parent->leaf sorts first and injected leaf even though zz-parent->leaf is stronger"
    );
    assert_eq!(provenance.from_id, "seed");
    assert_eq!(provenance.distance, 2);

    let expected_counts: std::collections::BTreeMap<String, usize> = results
        .iter()
        .filter_map(|result| {
            result
                .graph_provenance
                .as_ref()
                .map(|provenance| provenance.via_edge.clone())
        })
        .fold(std::collections::BTreeMap::new(), |mut acc, relation| {
            *acc.entry(relation).or_insert(0) += 1;
            acc
        });
    let graph_receipt = receipt
        .graph_expansion
        .as_ref()
        .expect("graph_expansion receipt must be Some when sampled");
    assert_eq!(
        graph_receipt.relation_counts, expected_counts,
        "receipt relation_counts must be derived from the returned rows' own provenance"
    );
    assert_eq!(graph_receipt.relation_counts.get("follows"), Some(&1));
}

/// Equal raw edge weights do not make provenance consult scorer strength:
/// attribution stays the first eligible edge processed by BFS batch order.
#[test]
fn graph_injection_provenance_pins_equal_weight_tie_to_first_processed_edge() {
    let mut conn = setup();
    insert(
        &mut conn,
        "seed",
        "TieRoot durable decision rule",
        &["tieroot"],
    );
    for id in ["aa-parent", "zz-parent", "leaf"] {
        insert(
            &mut conn,
            id,
            "Graph-only neighbor with no query terms",
            &[id],
        );
    }

    add_graph_edge(&conn, "seed", "aa-parent", "references", 1.0);
    add_graph_edge(&conn, "seed", "zz-parent", "references", 1.0);
    add_graph_edge(&conn, "aa-parent", "leaf", "references", 1.0);
    add_graph_edge(&conn, "zz-parent", "leaf", "supports", 1.0);

    let opts = SearchOptions {
        top_k: 4,
        record_access: false,
        graph_expand_hops: 2,
        ..Default::default()
    };
    let (results, _) = hybrid_search_with_receipt(&conn, "TieRoot", &opts).unwrap();
    let leaf = results.iter().find(|r| r.entry.id == "leaf").unwrap();
    let provenance = leaf
        .graph_provenance
        .as_ref()
        .expect("leaf must carry graph injection provenance");
    assert_eq!(
        provenance.via_edge, "references",
        "aa-parent->leaf and zz-parent->leaf have equal edge.weight; the first processed edge wins"
    );
    assert_eq!(provenance.from_id, "seed");
    assert_eq!(provenance.distance, 2);
}

#[test]
fn as_of_search_anchors_graph_edge_validity_at_the_instant() {
    // Hyperion #3010 wiring: hybrid_search must route an as_of search's graph
    // expansion through the instant-anchored edge predicate. A future-dated
    // edge (valid_from 2027) links the seed to the neighbor: a plain expanded
    // search injects the neighbor, a 2026-01-01 replay must not.
    let mut conn = setup();
    // BOTH entries carry explicit past validity windows: entry-level
    // valid_at alone cannot exclude future-nbr at the replay instant, so
    // only the edge's temporal predicate can — deleting the as_of routing
    // would let the neighbor leak back in.
    let mut seed = memory_entry("seed", "ReplayEdge probe text", &["replayedge"]);
    seed.valid_from = "2019-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, seed);
    let mut future_nbr = memory_entry(
        "future-nbr",
        "Only reachable through a future-dated edge",
        &["irrelevantkw"],
    );
    future_nbr.valid_from = "2019-01-01T00:00:00Z".to_string();
    insert_entry(&mut conn, future_nbr);
    add_edge(
        &conn,
        &MemoryEdge {
            source_id: "seed".to_string(),
            target_id: "future-nbr".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: json!({}),
            created_at: "2026-08-01T00:00:00Z".to_string(),
            valid_from: "2027-01-01T00:00:00Z".to_string(),
            valid_to: None,
        },
    )
    .unwrap();

    let plain_opts = SearchOptions {
        top_k: 5,
        record_access: false,
        graph_expand_hops: 1,
        ..Default::default()
    };
    let plain = hybrid_search(&conn, "ReplayEdge probe text", &plain_opts).unwrap();
    let plain_ids: Vec<&str> = plain.iter().map(|r| r.entry.id.as_str()).collect();
    assert!(
        plain_ids.contains(&"future-nbr"),
        "now-anchored expansion ignores edge valid_from: {plain_ids:?}"
    );

    let replay_opts = SearchOptions {
        as_of: Some("2026-01-01T00:00:00Z".to_string()),
        ..plain_opts
    };
    let replay = hybrid_search(&conn, "ReplayEdge probe text", &replay_opts).unwrap();
    let replay_ids: Vec<&str> = replay.iter().map(|r| r.entry.id.as_str()).collect();
    assert_eq!(
        replay_ids,
        vec!["seed"],
        "the future edge must not leak into the replay"
    );
}

/// A `path_prefix` scopes the whole search, not just the candidate legs:
/// graph expansion must not reintroduce rows the scope excluded. The
/// boundary is a LITERAL string prefix (matching the `LIKE '<prefix>%'`
/// legs for wildcard-free prefixes) — `%`/`_` in the caller's prefix are
/// path characters, never SQL wildcards.
#[test]
fn graph_expansion_cannot_escape_path_prefix_scope() {
    let mut conn = setup();
    let mut seed = memory_entry(
        "prefix-seed",
        "PrefixBoundary probe needle",
        &["prefixboundary"],
    );
    seed.path = "/scratch/tachi/v1.5-recall-probe-matrix".to_string();
    insert_entry(&mut conn, seed);
    let mut inside = memory_entry(
        "prefix-inside-nbr",
        "Neighbor inside the scoped prefix",
        &["irrelevantkwinside"],
    );
    inside.path = "/scratch/tachi/v1.5-recall-probe-matrix/run-7".to_string();
    insert_entry(&mut conn, inside);
    let mut outside = memory_entry(
        "prefix-outside-nbr",
        "Neighbor outside the scoped prefix",
        &["irrelevantkwoutside"],
    );
    outside.path = "/scratch/other/graph-neighbor".to_string();
    insert_entry(&mut conn, outside);
    add_graph_edge(&conn, "prefix-seed", "prefix-inside-nbr", "supports", 1.0);
    add_graph_edge(&conn, "prefix-seed", "prefix-outside-nbr", "supports", 1.0);

    let scoped_opts = SearchOptions {
        top_k: 5,
        record_access: false,
        graph_expand_hops: 1,
        path_prefix: Some("/scratch/tachi/v1.5-recall-probe-matrix".to_string()),
        ..Default::default()
    };
    let scoped = hybrid_search(&conn, "PrefixBoundary probe needle", &scoped_opts).unwrap();
    let scoped_paths: Vec<&str> = scoped.iter().map(|r| r.entry.path.as_str()).collect();
    assert!(
        scoped_paths.iter().all(|path| path.starts_with("/scratch/tachi/v1.5-recall-probe-matrix")),
        "every row returned by a path-scoped search must sit under the prefix, got {scoped_paths:?}"
    );
    let scoped_ids: Vec<&str> = scoped.iter().map(|r| r.entry.id.as_str()).collect();
    assert_eq!(scoped_ids, vec!["prefix-seed", "prefix-inside-nbr"]);

    // Unscoped, the same edges still expand — the boundary narrows only
    // scoped searches, it does not disable graph expansion.
    let unscoped_opts = SearchOptions {
        top_k: 5,
        record_access: false,
        graph_expand_hops: 1,
        ..Default::default()
    };
    let unscoped = hybrid_search(&conn, "PrefixBoundary probe needle", &unscoped_opts).unwrap();
    let unscoped_ids: Vec<&str> = unscoped.iter().map(|r| r.entry.id.as_str()).collect();
    assert_eq!(
        unscoped_ids,
        vec!["prefix-seed", "prefix-inside-nbr", "prefix-outside-nbr"]
    );
}

/// The scope boundary is a STRING prefix, matching the final-eligibility
/// check the ranked rows already pass (`!entry.path.starts_with(prefix)`):
/// `/inside/scope` also admits `/inside/scope-extra` (a sibling by path
/// segment, not a child). Pinning this prevents the graph filter from being
/// over-tightened into a segment-boundary match that the rest of the
/// pipeline does not apply.
#[test]
fn graph_expansion_path_prefix_is_a_string_prefix_not_a_segment_boundary() {
    let mut conn = setup();
    let mut seed = memory_entry("strprefix-seed", "StrPrefix probe needle", &["strprefix"]);
    seed.path = "/inside/scope".to_string();
    insert_entry(&mut conn, seed);
    let mut sibling = memory_entry(
        "strprefix-sibling",
        "Sibling under the same string prefix",
        &["irrelevantkwsibling"],
    );
    sibling.path = "/inside/scope-extra".to_string();
    insert_entry(&mut conn, sibling);
    add_graph_edge(
        &conn,
        "strprefix-seed",
        "strprefix-sibling",
        "supports",
        1.0,
    );

    let opts = SearchOptions {
        top_k: 5,
        record_access: false,
        graph_expand_hops: 1,
        path_prefix: Some("/inside/scope".to_string()),
        ..Default::default()
    };
    let results = hybrid_search(&conn, "StrPrefix probe needle", &opts).unwrap();
    let ids: Vec<&str> = results.iter().map(|r| r.entry.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["strprefix-seed", "strprefix-sibling"],
        "string-prefix admission must match the final-eligibility prefix check"
    );
}

/// `%` and `_` in a caller's prefix are path characters, not SQL wildcards.
/// The candidate legs' SQL `LIKE` may pre-filter widely, but final
/// eligibility (`ranking.rs`'s `!entry.path.starts_with(prefix)`) is a
/// literal check — graph expansion must enforce the same literal boundary
/// instead of re-expanding the wildcard.
#[test]
fn graph_expansion_prefix_wildcards_stay_literal() {
    let mut conn = setup();
    let mut seed = memory_entry(
        "literal-seed",
        "LiteralWildcard probe needle",
        &["literalwildcard"],
    );
    seed.path = "/lit/10%".to_string();
    insert_entry(&mut conn, seed);
    let mut neighbor = memory_entry(
        "literal-wildcard-nbr",
        "Neighbor admitted only if % expands",
        &["irrelevantkwwild"],
    );
    neighbor.path = "/lit/10anything".to_string();
    insert_entry(&mut conn, neighbor);
    add_graph_edge(
        &conn,
        "literal-seed",
        "literal-wildcard-nbr",
        "supports",
        1.0,
    );

    // Control: the seed itself literally satisfies the prefix and surfaces;
    // only the graph neighbor's admission depends on the boundary's
    // wildcard handling.
    let control_opts = SearchOptions {
        top_k: 5,
        record_access: false,
        graph_expand_hops: 0,
        path_prefix: Some("/lit/10%".to_string()),
        ..Default::default()
    };
    let control = hybrid_search(&conn, "LiteralWildcard probe needle", &control_opts).unwrap();
    let control_ids: Vec<&str> = control.iter().map(|r| r.entry.id.as_str()).collect();
    assert_eq!(control_ids, vec!["literal-seed"]);

    let opts = SearchOptions {
        top_k: 5,
        record_access: false,
        graph_expand_hops: 1,
        path_prefix: Some("/lit/10%".to_string()),
        ..Default::default()
    };
    let results = hybrid_search(&conn, "LiteralWildcard probe needle", &opts).unwrap();
    let ids: Vec<&str> = results.iter().map(|r| r.entry.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["literal-seed"],
        "the expanded-row boundary must treat % literally, got {ids:?}"
    );
}

#[test]
fn short_reference_does_not_add_a_graph_only_neighbor() {
    let mut conn = setup();
    insert(&mut conn, "literal", "Project release #427", &[]);
    insert(&mut conn, "other", "Second unrelated release", &[]);
    add_graph_edge(&conn, "literal", "other", "supports", 1.0);
    let opts = SearchOptions {
        top_k: 3,
        graph_expand_hops: 1,
        record_access: false,
        ..Default::default()
    };
    let (rows, receipt) = hybrid_search_with_receipt(&conn, "#427", &opts).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.entry.id.as_str()).collect::<Vec<_>>(),
        ["literal"]
    );
    assert!(!receipt.graph_expansion.unwrap().enabled);
}

#[test]
fn scoped_graph_rejects_cross_domain_edges_before_second_hop() {
    let mut conn = setup();
    for (id, name, text) in [
        ("seed", Some("ani"), "amberorchard"),
        ("neighbor", Some("ani"), "local evidence"),
        ("global", Some("global"), "amberorchard detail"),
        ("bridge", Some("rei"), "private evidence"),
        ("hidden", Some("ani"), "beyond bridge"),
        ("other", Some("global"), "different partition"),
        ("null", None, "amberorchard"),
        ("private", Some("rei"), "amberorchard"),
    ] {
        let mut row = memory_entry(id, text, &[]);
        row.domain = name.map(str::to_owned);
        insert_entry(&mut conn, row);
    }
    for (from, to) in [
        ("seed", "neighbor"),
        ("seed", "bridge"),
        ("bridge", "hidden"),
        ("seed", "other"),
    ] {
        add_graph_edge(&conn, from, to, "supports", 1.);
    }
    let rows = hybrid_search(
        &conn,
        "amberorchard",
        &SearchOptions {
            domains: Some(crate::DomainFilter::AnyOf(vec![
                "ani".into(),
                "global".into(),
            ])),
            graph_expand_hops: 2,
            top_k: 10,
            mmr_threshold: None,
            ..Default::default()
        },
    )
    .unwrap();
    let mut ids = rows.iter().map(|r| r.entry.id.as_str()).collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, ["global", "neighbor", "seed"]);
}
