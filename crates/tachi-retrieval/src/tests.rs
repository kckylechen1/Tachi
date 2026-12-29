use super::*;
use std::{
    future::Future,
    pin::Pin,
    task::{Context, Waker},
};
use tachi_model_api::{ModelFuture, RankedDocument};

#[test]
fn isolated_graph_excludes_transport_product_and_admin() {
    let output = std::process::Command::new(env!("CARGO"))
        .args([
            "tree",
            "--frozen",
            "-p",
            "tachi-retrieval",
            "--prefix",
            "none",
            "--format",
            "{p}|{f}",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for line in std::str::from_utf8(&output.stdout).unwrap().lines() {
        let (package, features) = line.split_once('|').unwrap();
        match package.split_whitespace().next().unwrap() {
            "memcore" => assert!(!features.split([',', ' ']).any(|f| f == "admin")),
            "tachi-llm" | "tachi-server" | "tachi-hub" | "tachi-foundry" | "reqwest"
            | "tachi-model-http" => panic!("{line}"),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Behavior {
    Normal,
    NewModel,
    Timeout,
    Short,
    WrongDimension,
    BadRank,
}

struct Mock {
    behavior: Behavior,
    calls: Mutex<Vec<(InputKind, Vec<String>)>>,
    ranks: Mutex<Vec<Vec<String>>>,
}

impl Embedder for Mock {
    fn spec(&self) -> EmbeddingSpec {
        EmbeddingSpec {
            provider: "mock".into(),
            model: if self.behavior == Behavior::NewModel {
                "model-v2"
            } else {
                "model"
            }
            .into(),
            dimensions: 1024,
            input_version: 1,
        }
    }
    fn embed<'a>(&'a self, texts: &'a [String], kind: InputKind) -> ModelFuture<'a, Vec<Vec<f32>>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push((kind, texts.to_vec()));
            tokio::task::yield_now().await;
            let mut vectors = vec![vec![1.; 1024]; texts.len()];
            match self.behavior {
                Behavior::Timeout => return Err(ModelError::Timeout),
                Behavior::Short => {
                    vectors.pop();
                }
                Behavior::WrongDimension => {
                    vectors.last_mut().unwrap().pop();
                }
                _ => {}
            }
            Ok(vectors)
        })
    }
}
impl Reranker for Mock {
    fn rerank<'a>(
        &'a self,
        _: &'a str,
        docs: &'a [String],
        n: usize,
    ) -> ModelFuture<'a, Vec<RankedDocument>> {
        Box::pin(async move {
            assert_eq!(n, docs.len());
            self.ranks.lock().unwrap().push(docs.to_vec());
            tokio::task::yield_now().await;
            match self.behavior {
                Behavior::Timeout => Err(ModelError::Timeout),
                Behavior::BadRank => Ok(vec![
                    RankedDocument {
                        index: n,
                        score: f64::NAN
                    };
                    n
                ]),
                _ => Ok((0..n)
                    .rev()
                    .map(|index| RankedDocument {
                        index,
                        score: index as f64 / n as f64,
                    })
                    .collect()),
            }
        })
    }
}

fn setup(behavior: Behavior) -> (Mutex<MemoryStore>, RetrievalService, Arc<Mock>) {
    let mock = Arc::new(Mock {
        behavior,
        calls: Mutex::default(),
        ranks: Mutex::default(),
    });
    let service = RetrievalService {
        providers: RetrievalProviders {
            embedder: Some(mock.clone()),
            reranker: Some(mock.clone()),
            ..Default::default()
        },
        ..Default::default()
    };
    (
        Mutex::new(MemoryStore::open_in_memory().unwrap()),
        service,
        mock,
    )
}

fn note(id: &str) -> MemoryEntry {
    serde_json::from_value(
        json!({"id":id,"text":format!("orchard {id}"),"timestamp":"2026-01-01T00:00:00Z"}),
    )
    .unwrap()
}

fn pause(future: Pin<&mut impl Future>) {
    assert!(future
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
}

#[tokio::test]
async fn summary_first_timeout_invalidates_previous_vector() {
    let (store, mut service, mock) = setup(Behavior::Normal);
    service.input.summary_first = true;
    let mut entry = note("fruit");
    entry.summary = "first harvest".into();
    service.save(&store, &entry).await.unwrap();
    assert_eq!(store.lock().unwrap().vector_stats().unwrap(), (1, 1));
    assert_eq!(mock.calls.lock().unwrap()[0].1, ["first harvest"]);
    let (_, mut timeout, _) = setup(Behavior::Timeout);
    timeout.input = service.input;
    entry.summary = "second harvest".into();
    assert!(matches!(
        timeout.save(&store, &entry).await.unwrap(),
        EmbeddingOutcome::Pending { .. }
    ));
    assert_eq!(store.lock().unwrap().vector_stats().unwrap(), (1, 0));
    assert_eq!(timeout.status(&store, false).unwrap().pending, 1);
}

#[tokio::test]
async fn embedding_generation_change_requires_opt_in_and_respects_missing_first_limit() {
    let (store, original, _) = setup(Behavior::Normal);
    original.save(&store, &note("old")).await.unwrap();
    let (_, next, mock) = setup(Behavior::NewModel);
    let status = next.status(&store, false).unwrap();
    assert_eq!((status.pending, status.mismatched_generation), (0, 1));
    assert_eq!(
        next.backfill(&store, Default::default())
            .await
            .unwrap()
            .attempted,
        0
    );
    store.lock().unwrap().upsert(&note("missing")).unwrap();
    let request = BackfillRequest {
        limit: 1,
        reembed_mismatched: true,
        ..Default::default()
    };
    assert_eq!(
        next.backfill(&store, request.clone())
            .await
            .unwrap()
            .written,
        1
    );
    assert_eq!(mock.calls.lock().unwrap()[0].1, ["orchard missing"]);
    assert_eq!(next.status(&store, false).unwrap().mismatched_generation, 1);
    assert_eq!(next.backfill(&store, request).await.unwrap().written, 1);
    assert_eq!(mock.calls.lock().unwrap()[1].1, ["orchard old"]);
    assert_eq!(next.status(&store, false).unwrap().mismatched_generation, 0);
}

#[tokio::test]
async fn offline_and_unconfigured_are_local() {
    let (store, mut service, mock) = setup(Behavior::Normal);
    service.policy.mode = RetrievalMode::Offline;
    for local in [service, RetrievalService::default()] {
        assert!(matches!(
            local.save(&store, &note("a")).await.unwrap(),
            EmbeddingOutcome::Skipped { .. }
        ));
        assert_eq!(
            local
                .search(&store, "orchard", Default::default())
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(matches!(
            local.backfill(&store, Default::default()).await,
            Err(RetrievalError::Offline | RetrievalError::Model(ModelError::NotConfigured))
        ));
    }
    assert!(mock.calls.lock().unwrap().is_empty());
    assert!(mock.ranks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_vector_is_queryable_and_both_search_awaits_release_store() {
    let (store, service, mock) = setup(Behavior::Normal);
    assert!(matches!(
        service.save(&store, &note("apple")).await.unwrap(),
        EmbeddingOutcome::Stored {
            dimensions: 1024,
            ..
        }
    ));
    assert_eq!(store.lock().unwrap().vector_stats().unwrap(), (1, 1));
    let mut search = std::pin::pin!(service.search(&store, "unrelated", Default::default()));
    for _ in 0..2 {
        pause(search.as_mut());
        let other = store.try_lock().expect("provider held DB lock");
        assert_eq!(
            other.search_prepare_access("apple", None).unwrap().0.len(),
            1
        );
    }
    let hits = search.await.unwrap();
    assert!(hits[0].score.vector > 0.9);
    assert_eq!(mock.calls.lock().unwrap()[1].0, InputKind::Query);
    assert_eq!(mock.ranks.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn save_failure_keeps_note_and_required_query_propagates_error() {
    for behavior in [Behavior::Timeout, Behavior::WrongDimension] {
        let (store, mut service, _) = setup(behavior);
        assert!(matches!(
            service.save(&store, &note("a")).await.unwrap(),
            EmbeddingOutcome::Pending { .. }
        ));
        assert_eq!(service.status(&store, false).unwrap().pending, 1);
        assert_eq!(
            service
                .search(&store, "orchard", Default::default())
                .await
                .unwrap()
                .len(),
            1
        );
        service.policy.mode = RetrievalMode::Required;
        assert!(matches!(
            service.search(&store, "orchard", Default::default()).await,
            Err(RetrievalError::Model(_))
        ));
    }
}

#[tokio::test]
async fn edits_and_deletion_while_saving_invalidate_vector() {
    for delete in [false, true] {
        let (store, service, _) = setup(Behavior::Normal);
        let entry = note("a");
        let mut saving = std::pin::pin!(service.save(&store, &entry));
        pause(saving.as_mut());
        {
            let mut db = store.try_lock().unwrap();
            let mut saved = db.get("a").unwrap().unwrap();
            if delete {
                assert!(db.delete("a").unwrap())
            } else {
                saved.text = "replacement".into();
                db.upsert(&saved).unwrap();
            }
        }
        assert!(matches!(
            saving.await.unwrap(),
            EmbeddingOutcome::Skipped { .. }
        ));
        let mut db = store.lock().unwrap();
        if delete {
            db.upsert(&entry).unwrap();
        }
        assert_eq!(db.vector_stats().unwrap(), (1, 0));
    }
}

#[tokio::test]
async fn rerank_preserves_hybrid_on_failure_and_counts_only_blended_winners() {
    for behavior in [Behavior::Normal, Behavior::Timeout, Behavior::BadRank] {
        let (store, service, mock) = setup(behavior);
        for id in ["apple", "banana", "peach"] {
            store.lock().unwrap().upsert(&note(id)).unwrap()
        }
        let options = |top_k| SearchOptions {
            top_k,
            mmr_threshold: None,
            query_vec: Some(vec![1.; 1024]),
            ..Default::default()
        };
        let hybrid = store
            .lock()
            .unwrap()
            .search_prepare_access("orchard", Some(options(40)))
            .unwrap()
            .0;
        assert_eq!(hybrid.len(), 3);
        let winners = service.search(&store, "orchard", options(2)).await.unwrap();
        assert_eq!(mock.ranks.lock().unwrap()[0].len(), 3);
        assert!(mock.calls.lock().unwrap().is_empty());
        let expected = if behavior == Behavior::Normal {
            let rows: Vec<_> = hybrid
                .iter()
                .map(|r| json!({"id":r.entry.id,"score":{"final":r.score.final_score}}))
                .collect();
            memcore::search::merge_rerank_order_with_hybrid_floor(
                &rows,
                &[(2, 0.8), (1, 0.5), (0, 0.)],
                2,
            )
            .into_iter()
            .map(|r| r["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
        } else {
            hybrid.iter().take(2).map(|r| r.entry.id.clone()).collect()
        };
        assert_eq!(
            winners
                .iter()
                .map(|r| r.entry.id.clone())
                .collect::<Vec<_>>(),
            expected
        );
        for row in hybrid {
            let entry = store.lock().unwrap().get(&row.entry.id).unwrap().unwrap();
            let displayed = if expected.contains(&entry.id) { 1 } else { 0 };
            assert_eq!(entry.access_count, displayed);
            assert_eq!(entry.recall_count, displayed);
        }
    }
}

#[tokio::test]
async fn backfill_dry_run_batch_validation_and_idempotence() {
    for behavior in [Behavior::Normal, Behavior::Short, Behavior::WrongDimension] {
        let (store, service, mock) = setup(behavior);
        for id in ["a", "b", "c"] {
            store.lock().unwrap().upsert(&note(id)).unwrap()
        }
        let mut request = BackfillRequest {
            dry_run: true,
            batch_size: 2,
            ..Default::default()
        };
        let dry = service.backfill(&store, request.clone()).await.unwrap();
        assert_eq!((dry.eligible, dry.pending, dry.attempted), (3, 3, 0));
        assert_eq!(service.status(&store, false).unwrap().pending, 3);
        assert!(mock.calls.lock().unwrap().is_empty());
        request.dry_run = false;
        let report = service.backfill(&store, request.clone()).await.unwrap();
        assert_eq!(report.attempted, 3);
        if behavior == Behavior::Normal {
            assert_eq!(report.written, 3);
            assert_eq!(
                service.backfill(&store, request).await.unwrap().attempted,
                0
            );
        } else {
            assert_eq!(report.failed, 3);
            assert_eq!(service.status(&store, false).unwrap().pending, 3);
        }
        assert_eq!(mock.calls.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn backfill_skips_changed_revision() {
    let (store, service, _) = setup(Behavior::Normal);
    let mut entry = note("a");
    store.lock().unwrap().upsert(&entry).unwrap();
    let mut fill = std::pin::pin!(service.backfill(&store, Default::default()));
    pause(fill.as_mut());
    entry.text = "changed".into();
    store.try_lock().unwrap().upsert(&entry).unwrap();
    let report = fill.await.unwrap();
    assert_eq!((report.written, report.skipped_revision), (0, 1));
}

#[tokio::test]
async fn same_revision_replacement_cannot_inherit_in_flight_embedding() {
    let (store, service, _) = setup(Behavior::Normal);
    let mut entry = note("a");
    store.lock().unwrap().upsert(&entry).unwrap();
    let mut fill = std::pin::pin!(service.backfill(&store, Default::default()));
    pause(fill.as_mut());
    {
        let mut db = store.try_lock().unwrap();
        let original = db.get("a").unwrap().unwrap();
        assert!(db.delete("a").unwrap());
        entry.text = "replacement".into();
        db.upsert(&entry).unwrap();
        assert_eq!(db.get("a").unwrap().unwrap().revision, original.revision);
    }
    assert_eq!(fill.await.unwrap().skipped_revision, 1);
    assert_eq!(store.lock().unwrap().vector_stats().unwrap(), (1, 0));
}

#[tokio::test]
async fn scoped_providers_only_receive_authorized_documents() {
    let (store, service, mock) = setup(Behavior::Normal);
    for name in ["ani", "global", "rei", "untagged"] {
        let mut row = note(name);
        row.domain = (name != "untagged").then(|| name.into());
        store.lock().unwrap().upsert(&row).unwrap();
    }
    let domains = DomainFilter::AnyOf(vec!["ani".into(), "global".into()]);
    let report = service
        .backfill(
            &store,
            BackfillRequest {
                domains: domains.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!((report.eligible, report.written), (2, 2));
    let hits = service
        .search(
            &store,
            "orchard",
            SearchOptions {
                domains: Some(domains),
                top_k: 1,
                query_vec: Some(vec![1.; 1024]),
                mmr_threshold: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    for mut docs in [
        mock.calls.lock().unwrap()[0].1.clone(),
        mock.ranks.lock().unwrap()[0].clone(),
    ] {
        docs.sort();
        assert_eq!(docs, ["orchard ani", "orchard global"]);
    }
    for id in ["ani", "global", "rei", "untagged"] {
        let row = store.lock().unwrap().get(id).unwrap().unwrap();
        let displayed = if hits[0].entry.id == id { 1 } else { 0 };
        assert_eq!((row.access_count, row.recall_count), (displayed, displayed));
        assert_eq!(row.vector.is_some(), matches!(id, "ani" | "global"));
    }
}

#[test]
fn prepared_access_excludes_overwrites_and_same_revision_replacements() {
    for mode in [
        "overwrite",
        "recreate_new_text",
        "recreate_same_text_new_path",
    ] {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let mut entry = note("apple");
        entry.domain = Some("garden".into());
        store.upsert(&entry).unwrap();
        let (mut hits, plan) = store.search_prepare_access("orchard", None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.revision, 1);
        match mode {
            "overwrite" => {
                entry.importance = 0.95;
            }
            "recreate_new_text" => {
                assert!(store.delete("apple").unwrap());
                entry.text = "new apple tree".into();
            }
            "recreate_same_text_new_path" => {
                assert!(store.delete("apple").unwrap());
                entry.path = "/recreated/apple".into();
                entry.importance = 0.95;
            }
            _ => unreachable!(),
        }
        store.upsert(&entry).unwrap();
        store.finalize_search_access(plan, &mut hits).unwrap();
        let row = store.get("apple").unwrap().unwrap();
        assert_eq!(row.revision, if mode == "overwrite" { 2 } else { 1 });
        assert_eq!(
            (row.access_count, row.scored_count, row.recall_count),
            (0, 0, 0)
        );
    }
}

#[tokio::test]
async fn secret_inputs_stay_local_across_save_query_rerank_and_backfill() {
    let (store, mut service, mock) = setup(Behavior::Normal);
    for (i, secret) in [
        "sk-abcdefghijklmnopqrstuvwxyz123456",
        "voy-abcdefghijklmnopqrstuvwxyz123456",
        "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghij",
        "AKIAIOSFODNN7EXAMPLE",
        "Authorization: Bearer synthetic-token",
        "password: 123456",
    ]
    .into_iter()
    .enumerate()
    {
        let mut entry = note(&format!("apple{i}"));
        entry.text = format!("orchard {secret}");
        assert_eq!(
            service.save(&store, &entry).await.unwrap(),
            EmbeddingOutcome::Skipped {
                reason: "excluded by egress policy".into()
            }
        );
        let hits = service
            .search(&store, &entry.text, Default::default())
            .await
            .unwrap();
        assert!(hits.iter().any(|hit| hit.entry.id == entry.id));
        service.policy.mode = RetrievalMode::Required;
        assert!(matches!(
            service.search(&store, secret, Default::default()).await,
            Err(RetrievalError::EgressBlocked)
        ));
        service.policy.mode = RetrievalMode::Auto;
    }
    assert!(mock.calls.lock().unwrap().is_empty());
    let hits = service
        .search(&store, "orchard", Default::default())
        .await
        .unwrap();
    assert!(!hits.is_empty());
    store.lock().unwrap().upsert(&note("safe")).unwrap();
    let report = service.backfill(&store, Default::default()).await.unwrap();
    assert_eq!(
        (report.skipped_policy, report.attempted, report.written),
        (6, 1, 1)
    );
    assert_eq!(
        *mock.calls.lock().unwrap(),
        [
            (InputKind::Query, vec!["orchard".to_owned()]),
            (InputKind::Document, vec!["orchard safe".to_owned()]),
        ]
    );
    assert!(mock.ranks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn host_filter_also_applies_with_builtin_screening_disabled() {
    let (store, mut service, mock) = setup(Behavior::Normal);
    service.policy.screen_secrets_before_egress = false;
    service.providers.egress_filter = Some(Arc::new(|s| !s.contains("private")));
    let entry = note("private");
    assert!(matches!(
        service.save(&store, &entry).await.unwrap(),
        EmbeddingOutcome::Skipped { .. }
    ));
    let mut permissive = service.clone();
    permissive.providers.egress_filter = None;
    let snapshot = permissive
        .saved_document(&store.lock().unwrap(), "private")
        .unwrap();
    assert!(matches!(
        service.embed_saved(snapshot).await,
        Err(EmbeddingOutcome::Skipped { .. })
    ));
    let report = service.backfill(&store, Default::default()).await.unwrap();
    assert_eq!(report.skipped_policy, 1);
    let mut options = SearchOptions::default();
    service
        .prepare_query("private", &mut options)
        .await
        .unwrap();
    assert!(options.query_vec.is_none());
    let (hits, _) = store
        .lock()
        .unwrap()
        .search_prepare_access("orchard", None)
        .unwrap();
    assert_eq!(hits.len(), 1);
    let mut candidates = vec![(0, hits[0].clone())];
    service.rerank("orchard", &mut candidates, 1).await;
    candidates[0].1.entry = note("safe");
    service.rerank("private", &mut candidates, 1).await;
    assert!(mock.calls.lock().unwrap().is_empty());
    assert!(mock.ranks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn adaptive_rerank_skips_only_unambiguous_complete_results() {
    let (store, mut service, mock) = setup(Behavior::Normal);
    let mut rows = {
        let mut db = store.lock().unwrap();
        for id in ["apple", "banana"] {
            db.upsert(&note(id)).unwrap();
        }
        db.search_prepare_access("orchard", None).unwrap().0
    };
    assert_eq!(rows.len(), 2);
    // Put the leader second to exercise unsorted candidates.
    rows[0].score.final_score = 0.4;
    rows[0].score.symbolic = 0.9;
    for (adaptive, count, top_k, score, symbolic, expected) in [
        (false, 1, 1, 0.9, 0.5, 1),
        (true, 1, 1, 0.9, 0.5, 0),
        (true, 2, 2, 0.9, 0.5, 0),
        (true, 2, 2, 0.5, 0.9, 1),
        (true, 2, 2, 0.9, 0.49, 1),
        (true, 2, 1, 0.9, 0.9, 1),
    ] {
        service.policy.adaptive_rerank = adaptive;
        rows[1].score.final_score = score;
        rows[1].score.symbolic = symbolic;
        let mut candidates = rows.iter().take(count).cloned().enumerate().collect();
        service.rerank("orchard", &mut candidates, top_k).await;
        assert_eq!(
            std::mem::take(&mut *mock.ranks.lock().unwrap()).len(),
            expected
        );
    }
}

#[tokio::test]
async fn adaptive_rerank_uses_relative_dominance_at_rrf_scale() {
    let (store, mut service, mock) = setup(Behavior::Normal);
    service.policy.adaptive_rerank = true;
    for (runner_text, expected_calls) in [("orchard banana", 0), ("orchard apple harvest", 1)] {
        let rows = {
            let mut db = store.lock().unwrap();
            db.upsert(&note("apple")).unwrap();
            let mut runner = note("banana");
            runner.text = runner_text.into();
            db.upsert(&runner).unwrap();
            db.search_prepare_access("orchard apple", None).unwrap().0
        };
        assert_eq!(rows.len(), 2);
        assert!(rows[0].score.fts > 0.0 && rows[0].score.symbolic >= 0.5);
        assert!(rows
            .iter()
            .all(|row| (0.01..0.06).contains(&row.score.final_score)));
        let mut candidates = rows.into_iter().map(|row| (0, row)).collect();
        service.rerank("orchard apple", &mut candidates, 2).await;
        assert_eq!(mock.ranks.lock().unwrap().len(), expected_calls);
    }
}
