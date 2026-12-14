use super::*;
use crate::tests::{
    create_named_project_db, make_server, make_server_with_project_fixture,
    make_server_with_temp_home,
};
use memcore::MemoryStore;

fn make_entry(id: &str) -> memcore::MemoryEntry {
    let mut entry = crate::tests::make_entry(id);
    entry.text = format!("Distinct evidence for {id}");
    entry
}

fn params(task: &str) -> TachiCompleteParams {
    let mut p = managed_completion_params("");
    p.dispatch_id = None;
    p.task_id = Some(task.into());
    p.task = format!("Verify memory evidence for {task}");
    p.format = Some("full".into());
    p.tests_run = vec!["cargo test".into()];
    p.evidence_refs = vec!["memory:lesson".into()];
    p
}

async fn pipeline(server: &MemoryServer, p: TachiCompleteParams) -> Value {
    let explicit = p.project.is_some();
    let response = handle_tachi_complete(server, p, explicit).await.unwrap();
    let bundle: Value = serde_json::from_str(&response).unwrap();
    assert_eq!(bundle["recorded"], true, "{bundle}");
    bundle["pipeline"].clone()
}

fn check(store: &MemoryStore, id: &str, expected: i64) {
    let row = store.get_with_options(id, true).unwrap().unwrap();
    assert_eq!(row.last_use_at.is_some(), expected != 0, "{id}");
    assert_eq!(
        (row.access_count, row.recall_count, row.query_diversity),
        (0, 0, 0)
    );
    assert_eq!(row.tier, "raw");
    let count: i64 = store
        .connection()
        .query_row(
            "SELECT count(*) FROM access_history WHERE memory_id=?1 AND event_kind='use'",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, expected, "{id}");
}

#[tokio::test]
async fn named_project_and_global_citations_are_unique_and_source_bound() {
    let (server, _) = make_server_with_project_fixture("citations");
    let other = create_named_project_db(&server.tachi_home_dir(), "other");
    let mut foreign = MemoryStore::open(other.to_str().unwrap()).unwrap();
    foreign.upsert(&make_entry("lesson")).unwrap();
    server
        .with_named_project_store("citations", |store| {
            for id in ["lesson", "collision"] {
                store.upsert(&make_entry(id)).unwrap();
            }
            Ok(())
        })
        .unwrap();
    let uri = server
        .with_global_store(|store| {
            for id in ["library", "collision"] {
                store.upsert(&make_entry(id)).unwrap();
            }
            let fp = crate::memory_resources::source_fingerprint(
                std::path::Path::new(store.connection().path().unwrap()),
                store.opened_physical_db_identity().unwrap(),
            )
            .unwrap();
            Ok(crate::memory_resources::resource_link_for_entry(
                &fp,
                &store.get("collision").unwrap().unwrap(),
            )
            .unwrap()
            .uri)
        })
        .unwrap();
    let mut p = params("named");
    p.project = Some("citations".into());
    p.evidence_refs.extend([
        "Memory_ID: library".into(),
        "memory:collision".into(),
        uri,
        "MEMORY:lesson".into(),
        "pattern:lesson".into(),
        "memory:two words".into(),
        "#123".into(),
    ]);
    let result = pipeline(&server, p).await;
    let feedback = &result["memory_use_feedback"];
    assert_eq!(feedback["requested_count"], 3, "{result}");
    assert_eq!(feedback["marked_count"], 3, "{result}");
    server
        .with_named_project_store("citations", |store| {
            check(store, "lesson", 1);
            check(store, "collision", 0);
            Ok(())
        })
        .unwrap();
    server
        .with_global_store(|store| {
            check(store, "library", 1);
            check(store, "collision", 1);
            Ok(())
        })
        .unwrap();
    check(&foreign, "lesson", 0);
}

#[tokio::test]
async fn eval_and_dispatch_replays_do_not_multiply_use() {
    let (server, _home) = make_server_with_temp_home();
    let did = "20261214T000000Z-use-replay";
    let run = server.tachi_home_dir().join("runs").join(did);
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(
        run.join("status.json"),
        json!({"dispatch_id":did}).to_string(),
    )
    .unwrap();
    server
        .with_global_store(|store| {
            store.upsert(&make_entry("lesson")).unwrap();
            Ok(())
        })
        .unwrap();
    for (task, reason) in [
        ("first", None),
        ("first", Some("duplicate_completion_eval")),
        ("another", Some("duplicate_dispatch_completion")),
    ] {
        let mut p = params(task);
        p.dispatch_id = Some(did.into());
        let result = pipeline(&server, p).await;
        let feedback = &result["memory_use_feedback"];
        if let Some(reason) = reason {
            assert_eq!(feedback["reason"], reason, "{result}");
        } else {
            assert_eq!(feedback["marked_count"], 1, "{result}");
        }
    }
    server
        .with_global_store(|store| {
            check(store, "lesson", 1);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn negative_outcomes_and_circular_evidence_do_not_count() {
    let (server, _home) = make_server_with_temp_home();
    server
        .with_global_store(|store| {
            store.upsert(&make_entry("lesson")).unwrap();
            Ok(())
        })
        .unwrap();
    for outcome in ["failure", "partial", "success"] {
        let mut p = params(outcome);
        p.outcome = outcome.into();
        let reason = if outcome == "success" {
            p.tests_run.clear();
            p.diff_present = Some(false);
            "unverified_completion"
        } else {
            "non_success_outcome"
        };
        let result = pipeline(&server, p).await;
        assert_eq!(result["memory_use_feedback"]["reason"], reason, "{result}");
    }
    let did = "20261214T000000Z-intercept";
    seed_managed_working_status(&server, did, None);
    let (_receiver, _guard) = server.managed_run_controls.register(did).unwrap();
    let path = server
        .tachi_home_dir()
        .join("runs")
        .join(did)
        .join("status.json");
    let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    status["completion_predicate"] = json!({"type":"output_matches","pattern":"must_be_present"});
    std::fs::write(path, status.to_string()).unwrap();
    let mut p = params("intercept");
    p.dispatch_id = Some(did.into());
    let result = pipeline(&server, p).await;
    assert_eq!(
        result["completion_predicate"]["resolved_state"],
        "TASK_STATE_FAILED"
    );
    assert_eq!(
        result["memory_use_feedback"]["reason"],
        "non_success_outcome"
    );
    server
        .with_global_store(|store| {
            check(store, "lesson", 0);
            Ok(())
        })
        .unwrap();
}

#[tokio::test]
async fn nonordinary_and_wrong_source_citations_are_not_used() {
    let server = make_server();
    let mut p = params("ineligible");
    p.evidence_refs.clear();
    let ids = ["eval", "archived", "expired", "wiki", "forged"];
    server
        .with_global_store(|store| {
            for id in ids {
                let mut entry = make_entry(id);
                match id {
                    "eval" => entry.path = "/eval/2026/other".into(),
                    "archived" => entry.archived = true,
                    "expired" => entry.valid_until = Some("2001-01-01T00:00:00Z".into()),
                    "wiki" => entry.metadata = json!({"wiki":true}),
                    _ => {}
                }
                store.upsert(&entry).unwrap();
                p.evidence_refs.push(if id == "forged" {
                    crate::memory_resources::resource_link_for_entry(&"0".repeat(64), &entry)
                        .unwrap()
                        .uri
                } else {
                    format!("memory:{id}")
                });
            }
            Ok(())
        })
        .unwrap();
    let result = pipeline(&server, p).await;
    let feedback = &result["memory_use_feedback"];
    assert_eq!(feedback["ineligible_count"], 4, "{result}");
    assert_eq!(feedback["not_found_count"], 1);
    server
        .with_global_store(|store| {
            for id in ids {
                check(store, id, 0);
            }
            Ok(())
        })
        .unwrap();
}
