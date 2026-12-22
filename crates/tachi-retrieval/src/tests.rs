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
            model: "model".into(),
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
