use super::*;
use crate::time_compat::rfc3339_compat;
use jiff::{SignedDuration, Timestamp};
use std::collections::HashMap;

fn test_entry(id: &str) -> crate::types::MemoryEntry {
    crate::types::MemoryEntry {
        id: id.into(),
        path: "/test".into(),
        summary: String::new(),
        text: String::new(),
        importance: 0.7,
        timestamp: rfc3339_compat(Timestamp::now()),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".into(),
        topic: String::new(),
        keywords: vec![],
        persons: vec![],
        entities: vec![],
        location: String::new(),
        source: "manual".into(),
        scope: "general".into(),
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata: serde_json::json!({}),
        retention_policy: None,
        domain: None,
        vector: None,
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".to_string(),
    }
}

#[test]
fn cosine_identity() {
    let v = vec![1.0_f32, 0.0, 0.0];
    assert!((cosine_similarity(&v, &v) - 1.0).abs() < 1e-9);
}

#[test]
fn cosine_orthogonal() {
    let a = vec![1.0_f32, 0.0];
    let b = vec![0.0_f32, 1.0];
    assert!((cosine_similarity(&a, &b)).abs() < 1e-9);
}

#[test]
fn cosine_dimension_mismatch_returns_zero() {
    let a = vec![1.0_f32, 0.0];
    let b = vec![1.0_f32, 0.0, 999.0];
    assert_eq!(cosine_similarity(&a, &b), 0.0);
}

#[test]
fn symbolic_exact_match() {
    let score = symbolic_score("hello world", "hello world", &[], &[]);
    assert!(score > 0.9, "score={score}");
}

#[test]
fn symbolic_exact_query_match_is_not_diluted_by_long_text() {
    let long_text = format!(
        "{} mcp handshake {}",
        "filler ".repeat(200),
        "extra ".repeat(200)
    );
    let score = symbolic_score("mcp handshake", &long_text, &[], &[]);
    assert!(score > 0.9, "score={score}");
}

#[test]
fn symbolic_score_credits_exact_entity_token() {
    let entities = vec!["688981".to_string()];
    let score = symbolic_score("688981", "无关正文", &[], &entities);
    assert!(score > 0.9, "score={score}");
    assert!(score <= 1.0, "score={score}");
}

#[test]
fn rrf_respects_channel_weights() {
    let a = test_entry("a");
    let b = test_entry("b");
    let entries = HashMap::from([("a".to_string(), &a), ("b".to_string(), &b)]);
    let vec_scores = HashMap::from([("a".to_string(), 0.9), ("b".to_string(), 0.8)]);
    let fts_scores = HashMap::from([("a".to_string(), 0.1), ("b".to_string(), 0.9)]);
    let symbolic_scores = HashMap::new();
    let access_times = HashMap::new();

    let vector_heavy = HybridWeights {
        semantic: 0.9,
        fts: 0.1,
        symbolic: 0.0,
        decay: 0.0,
        use_rrf: true,
    };
    let vector_ranked = hybrid_score(
        &entries,
        &vec_scores,
        &fts_scores,
        &symbolic_scores,
        &vector_heavy,
        &access_times,
    );
    assert!(
        vector_ranked["a"].final_score > vector_ranked["b"].final_score,
        "vector-heavy RRF should prefer vector rank"
    );

    let fts_heavy = HybridWeights {
        semantic: 0.1,
        fts: 0.9,
        symbolic: 0.0,
        decay: 0.0,
        use_rrf: true,
    };
    let fts_ranked = hybrid_score(
        &entries,
        &vec_scores,
        &fts_scores,
        &symbolic_scores,
        &fts_heavy,
        &access_times,
    );
    assert!(
        fts_ranked["b"].final_score > fts_ranked["a"].final_score,
        "fts-heavy RRF should prefer FTS rank"
    );
}

#[test]
fn precision_multiplier_for_id_like_exact_probe() {
    let entry = crate::types::MemoryEntry {
        id: "recall-probe-alpha-20260607".into(),
        path: "/scratch/tachi/recall-probe-alpha-20260607".into(),
        summary: "alpha recall probe".into(),
        text: "RECALL_PROBE_ALPHA_20260607 clean-cli bridge behavior".into(),
        importance: 0.7,
        timestamp: rfc3339_compat(Timestamp::now()),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".into(),
        topic: String::new(),
        keywords: vec![],
        persons: vec![],
        entities: vec![],
        location: String::new(),
        source: "manual".into(),
        scope: "project".into(),
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata: serde_json::json!({}),
        retention_policy: None,
        domain: None,
        vector: None,
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".to_string(),
    };
    assert!(is_id_like_exact_query("RECALL_PROBE_ALPHA_20260607"));
    assert!(generic_precision_multiplier("RECALL_PROBE_ALPHA_20260607", &entry) >= 10.0);
    assert_eq!(
        generic_precision_multiplier("recall probe alpha", &entry),
        1.0
    );
}

#[test]
fn decay_never_accessed() {
    let mut entry = crate::types::MemoryEntry {
        id: "test".into(),
        path: "/".into(),
        summary: "".into(),
        text: "".into(),
        importance: 0.7,
        timestamp: rfc3339_compat(Timestamp::now() - SignedDuration::from_secs(60 * 86_400)),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".into(),
        topic: "".into(),
        keywords: vec![],
        persons: vec![],
        entities: vec![],
        location: "".into(),
        source: "".into(),
        scope: "general".into(),
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata: serde_json::Value::Object(Default::default()),
        vector: None,
        retention_policy: None,
        domain: None,
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".to_string(),
    };
    let s = decay_score(&entry);
    // 60-day old, no access → recency ~ exp(-0.693*2) ≈ 0.25, floor=0.7*0.3=0.21 → ~0.25
    assert!(s > 0.1 && s < 0.5, "unexpected decay={s}");

    // With importance floor
    entry.importance = 1.0;
    let s2 = decay_score(&entry);
    assert!(s2 >= 0.3, "importance floor violated: {s2}");
}

#[test]
fn decay_invalid_timestamp_does_not_rank_as_fresh() {
    let mut entry = test_entry("bad-timestamp");
    entry.timestamp = "not-a-timestamp".to_string();
    entry.importance = 0.1;
    entry.last_access = None;
    entry.text.clear();

    let score = decay_score(&entry);

    assert!(
        score <= 0.05,
        "invalid timestamp should fall back to stale reference, got {score}"
    );
}

#[test]
fn actr_access_history_uses_day_scale() {
    let entry = crate::types::MemoryEntry {
        id: "test".into(),
        path: "/".into(),
        summary: "".into(),
        text: "".into(),
        importance: 0.7,
        timestamp: rfc3339_compat(Timestamp::now() - SignedDuration::from_secs(60 * 86_400)),
        valid_from: String::new(),
        valid_until: None,
        category: "fact".into(),
        topic: "".into(),
        keywords: vec![],
        persons: vec![],
        entities: vec![],
        location: "".into(),
        source: "".into(),
        scope: "general".into(),
        archived: false,
        access_count: 0,
        scored_count: 0,
        last_access: None,
        last_use_at: None,
        revision: 1,
        metadata: serde_json::Value::Object(Default::default()),
        vector: None,
        retention_policy: None,
        domain: None,
        recall_count: 0,
        query_diversity: 0,
        tier: "raw".to_string(),
    };

    let never = decay_score_actr(&entry, None);
    let old = decay_score_actr(&entry, Some(&[60.0 * 86_400.0]));
    let recent = decay_score_actr(&entry, Some(&[3_600.0, 7_200.0]));

    assert!(old >= never, "old={old}, never={never}");
    assert!(recent > old, "recent={recent}, old={old}");
}

#[test]
fn default_decay_policy_preserves_existing_decay_entry_points() {
    let mut entry = test_entry("default-policy");
    entry.timestamp = rfc3339_compat(Timestamp::now() - SignedDuration::from_secs(10 * 86_400));
    entry.last_access = Some(rfc3339_compat(
        Timestamp::now() - SignedDuration::from_secs(2 * 86_400),
    ));
    entry.access_count = 3;

    let access_ages = [3_600.0, 7_200.0];
    assert_eq!(
        decay_score_with_config(&entry, RecallConfig::get()),
        decay_score_with_policy(&entry, RecallConfig::get(), &DEFAULT_DECAY_POLICY)
    );
    assert_eq!(
        decay_score_actr_with_config(&entry, Some(&access_ages), RecallConfig::get()),
        decay_score_actr_with_policy(
            &entry,
            Some(&access_ages),
            RecallConfig::get(),
            &DEFAULT_DECAY_POLICY,
        )
    );
}

/// tachi#1446 lever 1, at the single line that reads the timestamp rather than
/// through the whole search stack: which column `recency` ages against, and
/// that the default is unchanged.
///
/// `importance = 0.0` removes the `importance * 0.3` floor so the raw `recency`
/// term is observable, and `text` is empty so `leading_event_datetime` cannot
/// supply a reference. The subject is 240 days stale (eight raw half-lives,
/// `recency ~ 0.004`) but was "accessed" a moment ago — i.e. exactly the shape
/// the exposure loop manufactures.
#[test]
fn use_provenance_recency_moves_the_age_reference_off_last_access() {
    let mut entry = test_entry("provenance-recency");
    entry.importance = 0.0;
    entry.timestamp = rfc3339_compat(Timestamp::now() - SignedDuration::from_secs(240 * 86_400));
    entry.last_access = Some(rfc3339_compat(Timestamp::now()));

    let off = RecallConfig {
        use_provenance_recency: false,
        ..RecallConfig::default()
    };
    let on = RecallConfig::default();

    let with_knob_off = decay_score_with_config(&entry, &off);
    assert!(
        with_knob_off > 0.99,
        "explicit legacy config must keep reading last_access: a row touched a moment ago has \
         age_days ~ 0, so recency ~ 1.0; got {with_knob_off}"
    );

    let with_knob_on = decay_score_with_config(&entry, &on);
    assert!(
        with_knob_on < 0.01,
        "with the knob on, a NULL last_use_at must fall through to the content timestamp — \
         240 days at a 30-day half-life is recency ~ 0.004, not {with_knob_on}"
    );

    // And the new column is genuinely read, not merely ignored: populate it and
    // the knob-on path tracks it.
    entry.last_use_at = Some(rfc3339_compat(Timestamp::now()));
    let with_use_recorded = decay_score_with_config(&entry, &on);
    assert!(
        with_use_recorded > 0.99,
        "a populated last_use_at must drive recency when the knob is on; got {with_use_recorded}"
    );

    // The off path is indifferent to the new column in both states. Asserted as
    // a band, not an equality: `default_decay_score_with_config` re-reads
    // `Utc::now()` on every call, so two calls that straddle a second boundary
    // legitimately differ in the last decimals.
    let off_after_write = decay_score_with_config(&entry, &off);
    assert!(
        off_after_write > 0.99,
        "writing last_use_at must not change what explicit legacy config reads; got {off_after_write}"
    );
}

/// tachi#1446 **lever 3** — the surprise score's `overlooked` component, whose
/// polarity is the inverse of every other lever: exposure does not earn this
/// bonus, it permanently *revokes* it.
///
/// `access_count == 0 && importance > 0.7` awards `0.20 * 0.3 = 0.06` of the
/// composite. Nothing ever decrements `access_count`, so the first search that
/// returns a high-importance memory takes it from 0 to 1 and the memory stops
/// counting as overlooked forever — on the strength of the system having
/// looked at it once.
///
/// With the knob on the predicate is `last_use_at IS NULL`, which needs no new
/// column: nothing but `db::record_memory_use` writes that column, so an
/// exposed-but-never-used memory keeps the bonus and a genuinely used one
/// loses it.
#[test]
fn use_provenance_recency_moves_the_overlooked_bonus_off_exposure() {
    let off = RecallConfig {
        use_provenance_recency: false,
        ..RecallConfig::default()
    };
    let on = RecallConfig::default();

    // Same everything except the two provenance columns. `importance = 0.8`
    // clears the `> 0.7` gate; `avg_importance = 0.8` zeroes component 1, and
    // a `total_same_topic` of 2 fixes component 3, so the ONLY term that can
    // differ between these calls is `overlooked`.
    let never_touched = {
        let mut e = test_entry("overlooked-never-touched");
        e.importance = 0.8;
        e
    };
    let exposed_only = {
        let mut e = never_touched.clone();
        e.id = "overlooked-exposed".into();
        e.access_count = 12;
        e.last_access = Some(rfc3339_compat(Timestamp::now()));
        e
    };
    let genuinely_used = {
        let mut e = exposed_only.clone();
        e.id = "overlooked-used".into();
        e.last_use_at = Some(rfc3339_compat(Timestamp::now()));
        e
    };

    let score = |entry: &crate::types::MemoryEntry, config: &RecallConfig| {
        surprise_score_with_config(entry, 0.8, 0, 2, config)
    };

    let baseline = score(&never_touched, &off);
    // 0.20 * 0.3 = 0.06 is the whole magnitude of this lever.
    assert!(
        (baseline - score(&exposed_only, &off) - 0.06).abs() < 1e-12,
        "control: under explicit legacy config, exposure alone must cost exactly the 0.06 overlooked \
         component ({baseline} vs {})",
        score(&exposed_only, &off)
    );

    assert!(
        (score(&exposed_only, &on) - baseline).abs() < 1e-12,
        "with the knob on, an exposed-but-never-used memory must keep the overlooked bonus: \
         {} != {baseline}",
        score(&exposed_only, &on)
    );
    assert!(
        (baseline - score(&genuinely_used, &on) - 0.06).abs() < 1e-12,
        "with the knob on, a genuinely used memory must lose it — otherwise the lever is \
         deleted, not switched: {} vs {baseline}",
        score(&genuinely_used, &on)
    );

    // The default path is indifferent to the new column, in both directions.
    assert!(
        (score(&genuinely_used, &off) - score(&exposed_only, &off)).abs() < 1e-12,
        "writing last_use_at must not change what explicit legacy config computes"
    );
    assert!(
        (surprise_score(&never_touched, 0.8, 0, 2) - baseline).abs() < 1e-12,
        "the config-free entry point must keep returning the default-config number"
    );
}

struct FakeTradingStyleDecay;

impl DecayPolicy for FakeTradingStyleDecay {
    fn score_decay(
        &self,
        entry: &crate::types::MemoryEntry,
        _recall_config: &RecallConfig,
        access_ages: Option<&[f64]>,
    ) -> f64 {
        let latest_access_days = access_ages
            .and_then(|ages| ages.iter().copied().reduce(f64::min))
            .map(|secs| secs / 86_400.0)
            .unwrap_or(30.0);
        if entry.tier == "pattern" && latest_access_days <= 1.0 {
            0.95
        } else {
            0.20
        }
    }
}

struct FakeAffectStyleDecay;

impl DecayPolicy for FakeAffectStyleDecay {
    fn score_decay(
        &self,
        entry: &crate::types::MemoryEntry,
        _recall_config: &RecallConfig,
        _access_ages: Option<&[f64]>,
    ) -> f64 {
        entry
            .metadata
            .get("affect_weight")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.10)
    }
}

#[test]
fn fake_trading_style_decay_policy_can_drive_hybrid_decay_without_domain_names() {
    let mut recent_signal = test_entry("recent-signal");
    recent_signal.tier = "pattern".to_string();
    let mut stale_signal = test_entry("stale-signal");
    stale_signal.tier = "pattern".to_string();
    let entries = HashMap::from([
        ("recent-signal".to_string(), &recent_signal),
        ("stale-signal".to_string(), &stale_signal),
    ]);
    let vec_scores = HashMap::from([
        ("recent-signal".to_string(), 0.1),
        ("stale-signal".to_string(), 0.1),
    ]);
    let fts_scores = HashMap::new();
    let symbolic_scores = HashMap::new();
    let access_times = HashMap::from([
        ("recent-signal".to_string(), vec![30.0 * 60.0]),
        ("stale-signal".to_string(), vec![14.0 * 86_400.0]),
    ]);
    let weights = HybridWeights {
        semantic: 0.0,
        fts: 0.0,
        symbolic: 0.0,
        decay: 1.0,
        use_rrf: false,
    };

    let scored = hybrid_score_with_policy(
        &entries,
        &vec_scores,
        &fts_scores,
        &symbolic_scores,
        &weights,
        &access_times,
        DecayPolicyContext::new(RecallConfig::get(), &FakeTradingStyleDecay),
    );

    assert_eq!(scored["recent-signal"].decay, 0.95);
    assert_eq!(scored["stale-signal"].decay, 0.20);
    assert!(scored["recent-signal"].final_score > scored["stale-signal"].final_score);
}

#[test]
fn fake_chat_affect_decay_policy_can_use_adapter_metadata_without_kernel_names() {
    let mut calm = test_entry("calm");
    calm.metadata = serde_json::json!({ "affect_weight": 0.25 });
    let mut urgent = test_entry("urgent");
    urgent.metadata = serde_json::json!({ "affect_weight": 0.85 });

    let calm_score =
        decay_score_actr_with_policy(&calm, None, RecallConfig::get(), &FakeAffectStyleDecay);
    let urgent_score =
        decay_score_actr_with_policy(&urgent, None, RecallConfig::get(), &FakeAffectStyleDecay);

    assert_eq!(calm_score, 0.25);
    assert_eq!(urgent_score, 0.85);
    assert!(urgent_score > calm_score);
}

#[test]
fn rrf_blend_rewards_absolute_vector_similarity_without_penalizing_missing_vector() {
    let vec_scores = HashMap::from([
        ("a".to_string(), 0.99),
        ("b".to_string(), 0.98),
        ("c".to_string(), 0.97),
    ]);
    let base = 0.02;

    let blended = blend_rrf_with_vector_signal("c", base, &vec_scores, 1.0);
    assert!(blended > base, "blended={blended}, base={base}");

    let missing = blend_rrf_with_vector_signal("x", base, &vec_scores, 1.0);
    assert_eq!(missing, base);
}

#[test]
fn graph_spreading_activation_decays_by_hop_and_relation_type() {
    use crate::types::MemoryEdge;

    let seeds = HashMap::from([("a".to_string(), 1.0)]);
    let edges = vec![
        MemoryEdge {
            source_id: "a".to_string(),
            target_id: "b".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
        MemoryEdge {
            source_id: "b".to_string(),
            target_id: "c".to_string(),
            relation: "causes".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
        MemoryEdge {
            source_id: "a".to_string(),
            target_id: "d".to_string(),
            relation: "contradicts".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    ];

    let activation = graph_spreading_activation_with_seed_weights(&seeds, &edges, 2, 0.5);
    assert!(!activation.contains_key("a"));
    assert!(activation["b"] > activation["c"]);
    assert!(activation["b"] > activation["d"]);
    assert!(activation["c"] > 0.0);
}

#[test]
fn graph_spreading_activation_uses_weighted_seeds_and_converging_paths() {
    use crate::types::MemoryEdge;

    let mut seed_weights = HashMap::new();
    seed_weights.insert("strong".to_string(), 1.0);
    seed_weights.insert("weak".to_string(), 0.25);
    let edges = vec![
        MemoryEdge {
            source_id: "strong".to_string(),
            target_id: "shared".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
        MemoryEdge {
            source_id: "weak".to_string(),
            target_id: "shared".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
        MemoryEdge {
            source_id: "weak".to_string(),
            target_id: "weak-only".to_string(),
            relation: "supports".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            valid_from: String::new(),
            valid_to: None,
        },
    ];

    let activation = graph_spreading_activation_with_seed_weights(&seed_weights, &edges, 1, 0.5);
    assert!(!activation.contains_key("strong"));
    assert!(!activation.contains_key("weak"));
    assert!(activation["shared"] > activation["weak-only"]);
    assert!(activation["shared"] > 0.45);
}

#[test]
fn graph_spreading_activation_rejects_non_finite_edge_weight() {
    use crate::types::MemoryEdge;

    let seeds = HashMap::from([("seed".to_string(), 1.0)]);
    let edges = vec![MemoryEdge {
        source_id: "seed".to_string(),
        target_id: "poisoned".to_string(),
        relation: "supports".to_string(),
        weight: f64::NAN,
        metadata: serde_json::json!({}),
        created_at: String::new(),
        valid_from: String::new(),
        valid_to: None,
    }];

    let activation = graph_spreading_activation_with_seed_weights(&seeds, &edges, 1, 0.5);
    assert!(
        !activation.contains_key("poisoned"),
        "non-finite legacy/imported edge weights must be inert rather than propagate NaN"
    );
}

/// tachi#718 CP2 — a score tie must break by TRUE instant, not lexical string
/// order. The three real-world timestamp formats below are mis-ordered by a raw
/// `str` compare: `.` (0x2E) < `Z` (0x5A), so `...00:00:00Z` sorts ABOVE the
/// strictly-newer `...00:00:00.500Z`; and a `+01:00` offset is compared as text,
/// ignoring the zone. Parsed to an instant the order is unambiguous. RED under
/// the string-compare tie-break, GREEN once the key is parsed epoch millis.
#[test]
fn recall_tiebreak_orders_mixed_timestamp_formats_by_true_instant() {
    let score = 1.0;
    // True instants (UTC): plain=00:00:00.000, millis=00:00:00.500,
    // offset(01:30+01:00)=00:30:00.000. Newest-first → offset, millis, plain.
    let mut rows = [
        (score, "2026-01-01T00:00:00Z", "plain"),
        (score, "2026-01-01T00:00:00.500Z", "millis"),
        (score, "2026-01-01T01:30:00+01:00", "offset"),
    ];
    rows.sort_by(|a, b| {
        cmp_recall_rank(
            (a.0, timestamp_epoch_millis(a.1), a.2),
            (b.0, timestamp_epoch_millis(b.1), b.2),
        )
    });
    let order: Vec<&str> = rows.iter().map(|r| r.2).collect();
    assert_eq!(
        order,
        ["offset", "millis", "plain"],
        "score-tied rows must order by parsed instant desc, not lexical string"
    );
}

/// chrono's `timestamp_millis()` FLOORS pre-epoch instants
/// (-1s + 999ms = -1ms → **-1**, not 0). jiff's `as_millisecond()`
/// truncates toward zero, so the ranking key restores the floor via
/// div_euclid — without it, this instant would tie the epoch at 0 and the
/// tie-break would fall to entry id (astra re-review of #2372).
#[test]
fn ranking_key_floors_pre_epoch_milliseconds_like_chrono() {
    assert_eq!(
        timestamp_epoch_millis("1969-12-31T23:59:59.999999Z"),
        -1,
        "pre-epoch sub-second instant must sort strictly before the epoch"
    );
    assert_eq!(timestamp_epoch_millis("1970-01-01T00:00:00Z"), 0);
    assert_eq!(timestamp_epoch_millis("1970-01-01T00:00:00.999Z"), 999);
    assert_eq!(timestamp_epoch_millis("1969-12-31T23:59:59Z"), -1_000);
}

/// Audit B2: the streaming `SymbolicQuery` matcher must return bit-identical
/// scores to the previous per-entry `HashSet<String>` implementation, for the
/// entry scorer, the stored-row (UDF) scorer, and the free-text scorer.
mod symbolic_query_differential {
    use super::super::text::{symbolic_score_fields_reference, SymbolicQuery};
    use super::*;

    const PIECES: &[&str] = &[
        "Rust",
        "rust",
        "RUST",
        "memory",
        "Memory-safety",
        "dry-run",
        "clean_cli",
        "a",
        "é",
        "É",
        "ab",
        "x1",
        "42",
        "7",
        "中文",
        "記憶",
        "搜索",
        "ΣΟΦΟΣ",
        "σοφος",
        "ὈΔΥΣΣΕΎΣ",
        "İstanbul",
        "straße",
        "STRASSE",
        "ǅemal",
        "tachi#1144",
        "RECALL_PROBE_A",
        "  ",
        "\t",
        "-",
        "/",
        ".",
        "κόσμε",
        "Ⅻ",
        "½",
        "٣٤",
        "e\u{301}",
        "ﬁne",
        "日本語テキスト",
        "한국어",
        "abc中def",
    ];

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize
        }
        fn text(&mut self, max_pieces: usize) -> String {
            let n = self.next() % (max_pieces + 1);
            let mut out = String::new();
            for _ in 0..n {
                out.push_str(PIECES[self.next() % PIECES.len()]);
                match self.next() % 4 {
                    0 => {}
                    1 => out.push(' '),
                    2 => out.push('-'),
                    _ => out.push_str(", "),
                }
            }
            out
        }
        fn list(&mut self, max_items: usize) -> Vec<String> {
            let n = self.next() % (max_items + 1);
            (0..n).map(|_| self.text(3)).collect()
        }
    }

    #[test]
    fn streaming_matcher_matches_hashset_reference() {
        let mut rng = Lcg(0x005e_edb2);
        let (mut partial, mut full) = (0usize, 0usize);
        for case in 0..20_000 {
            // Some queries exceed the linear-scan threshold so the hashed
            // lookup path is exercised too.
            let query = rng.text(if case % 10 == 0 { 40 } else { 8 });
            let fields: Vec<String> = (0..5).map(|_| rng.text(12)).collect();
            let keywords = rng.list(4);
            let entities = rng.list(4);
            let field_refs: Vec<&str> = fields.iter().map(String::as_str).collect();

            let expected =
                symbolic_score_fields_reference(&query, &field_refs, &keywords, &entities);
            if expected == 1.0 {
                full += 1;
            } else if expected > 0.0 {
                partial += 1;
            }

            let mut entry = test_entry(&fields[0]);
            entry.path = fields[1].clone();
            entry.topic = fields[2].clone();
            entry.summary = fields[3].clone();
            entry.text = fields[4].clone();
            entry.keywords = keywords.clone();
            entry.entities = entities.clone();
            let got_entry = symbolic_score_entry(&query, &entry);
            assert_eq!(
                got_entry.to_bits(),
                expected.to_bits(),
                "case {case}: query={query:?} fields={fields:?} kw={keywords:?} ent={entities:?}"
            );

            let stored = symbolic_score_stored_entry(
                &SymbolicQuery::new(&query),
                &[&fields[0], &fields[1], &fields[2], &fields[3], &fields[4]],
                &serde_json::to_string(&keywords).unwrap(),
                &serde_json::to_string(&entities).unwrap(),
            );
            assert_eq!(stored.to_bits(), expected.to_bits(), "case {case} (stored)");

            let text_only = symbolic_score(&query, &fields[4], &keywords, &entities);
            let text_expected =
                symbolic_score_fields_reference(&query, &[&fields[4]], &keywords, &entities);
            assert_eq!(
                text_only.to_bits(),
                text_expected.to_bits(),
                "case {case} (text)"
            );
        }
        // The generator must exercise partial and full overlap (early exit),
        // not only disjoint pairs.
        assert!(
            partial > 1_000 && full > 1_000,
            "partial={partial} full={full}"
        );
    }

    /// `for_each_token` skips the lowering when it believes `to_lowercase`
    /// leaves the text alone. That belief once rested on the `Uppercase`
    /// property, which titlecase letters lack although `to_lowercase`
    /// rewrites them.
    #[test]
    fn tokens_match_tokenize_for_letters_rewritten_without_uppercase_property() {
        use super::super::text::for_each_token;
        for text in ["ǅemal ǈ ǋ ǲ", "ὈΔΥΣΣΕΎΣ ᾈ ᾏ ᾼ ῌ ῼ", "İstanbul ǅemal-ᾈ 中文"]
        {
            let mut tokens = Vec::new();
            for_each_token(text, |token| {
                tokens.push(token.to_owned());
                true
            });
            assert_eq!(tokens, tokenize(text), "{text:?}");
        }
    }

    /// `for_each_token` clears every CJK character without a mapping lookup,
    /// which is only exact while none of them is cased.
    #[test]
    fn cjk_characters_are_uncased() {
        let mut checked = 0usize;
        for code in 0u32..=0x10FFFF {
            let Some(ch) = char::from_u32(code) else {
                continue;
            };
            if !crate::noise::is_cjk(ch) {
                continue;
            };
            checked += 1;
            let mut lower = ch.to_lowercase();
            assert_eq!(
                (lower.next(), lower.next()),
                (Some(ch), None),
                "U+{code:04X}"
            );
        }
        // Han, kana and Hangul are all in the range the shortcut covers.
        assert!(
            ['中', 'あ', '한']
                .iter()
                .all(|&ch| crate::noise::is_cjk(ch))
                && checked > 10_000,
            "{checked} characters classified as CJK"
        );
    }

    /// Two tokens that share their first eight bytes differ only in length.
    /// The hashed token index keeps the length as a separate part of a token's
    /// identity, or a document token becomes a match for a longer query token.
    #[test]
    fn tokens_sharing_their_first_eight_bytes_stay_distinct() {
        for (query, field) in [
            ("abcdefghij", "abcdefgh"),
            ("abcdefghi", "abcdefgh"),
            ("abcdefghij", "abcdefghik"),
            ("abcdefgh", "abcdefghij"),
        ] {
            let expected = symbolic_score_fields_reference(query, &[field], &[], &[]);
            assert_eq!(expected, 0.0, "{query:?} is not {field:?}");
            assert_eq!(
                symbolic_score_entry(query, &test_entry(field)),
                0.0,
                "{query:?} against {field:?}"
            );
            assert_eq!(
                symbolic_score_stored_entry(
                    &SymbolicQuery::new(query),
                    &[field, "", "", "", ""],
                    "[]",
                    "[]"
                ),
                0.0,
                "{query:?} against stored {field:?}"
            );
        }
        assert_eq!(
            symbolic_score_entry("abcdefgh", &test_entry("abcdefgh")),
            1.0,
            "a token of exactly eight bytes still matches itself"
        );
    }

    /// `json_string_elements` borrows what `serde_json` would decode, or
    /// reports an escape it cannot resolve; an invalid document is no
    /// elements on both paths.
    #[test]
    fn json_string_elements_agree_with_decoding() {
        use super::super::text::json_string_elements;
        let pieces = [
            "", "a", "中文", "x y", "\"", "\\", "\\n", "\u{1}", "/", "é", "𝄞", "\n", ",", "]",
        ];
        let mut rng = Lcg(0x51a5_0b00_4a50);
        let (mut valid, mut escaped, mut invalid) = (0, 0, 0);
        for case in 0..20_000 {
            let mut doc = String::new();
            if rng.next().is_multiple_of(8) {
                doc.push(' ');
            }
            if !rng.next().is_multiple_of(16) {
                doc.push('[');
                for _ in 0..rng.next() % 5 {
                    if rng.next().is_multiple_of(6) {
                        doc.push('\n');
                    }
                    if rng.next().is_multiple_of(16) {
                        doc.push(',');
                    } else if rng.next().is_multiple_of(20) {
                        doc.push_str("42");
                    } else {
                        doc.push('"');
                        doc.push_str(pieces[rng.next() % pieces.len()]);
                        doc.push('"');
                    }
                }
                if !rng.next().is_multiple_of(12) {
                    doc.push(']');
                }
            }
            if rng.next().is_multiple_of(8) {
                doc.push_str(" x");
            }
            let decoded = serde_json::from_str::<Vec<String>>(&doc);
            match (json_string_elements(&doc), decoded) {
                (Err(()), _) => {
                    assert!(doc.contains('\\'), "case {case} {doc:?}");
                    escaped += 1;
                }
                (Ok(elements), Ok(values)) => {
                    assert_eq!(elements, values, "case {case} {doc:?}");
                    valid += 1;
                }
                (Ok(elements), Err(_)) => {
                    assert!(
                        elements.is_empty(),
                        "case {case} {doc:?} bytes={:?} elements={:?}",
                        doc.as_bytes(),
                        elements
                    );
                    invalid += 1;
                }
            }
        }
        assert!(
            valid > 4_000 && escaped > 1_000 && invalid > 5_000,
            "valid={valid} escaped={escaped} invalid={invalid}"
        );
    }

    #[test]
    fn stored_scorer_keeps_invalid_json_fallback() {
        let query = SymbolicQuery::new("alpha beta");
        let fields = ["", "", "", "", "alpha"];
        // Invalid JSON and a non-string element both read as "no keywords".
        for bad in ["not json", "[\"beta\", 1]", ""] {
            let got = symbolic_score_stored_entry(&query, &fields, bad, "[]");
            let expected =
                symbolic_score_fields_reference("alpha beta", &["", "", "", "", "alpha"], &[], &[]);
            assert_eq!(got.to_bits(), expected.to_bits(), "{bad:?}");
        }
        let got = symbolic_score_stored_entry(&query, &fields, "[\"be\\u0074a\"]", "[]");
        assert_eq!(got, 1.0);
    }

    #[test]
    fn entity_whole_string_token_is_ascii_lowercased_only() {
        // The whole trimmed entity is a token lowercased ASCII-only, so
        // "ÉCOLE" never matches the query token "école", while "Tachi" does
        // match "tachi" both ways.
        for (query, entity) in [
            ("école", "ÉCOLE"),
            ("tachi", " Tachi "),
            ("foo bar", "foo bar"),
            ("中", "中"),
        ] {
            let expected =
                symbolic_score_fields_reference(query, &[""], &[], &[entity.to_string()]);
            let got = symbolic_score(query, "", &[], &[entity.to_string()]);
            assert_eq!(got.to_bits(), expected.to_bits(), "{query:?} / {entity:?}");
        }
    }
}
