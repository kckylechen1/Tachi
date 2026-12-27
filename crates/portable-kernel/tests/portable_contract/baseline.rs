use super::{smoke_entry, MemoryStore};
use serde_json::Value;
use std::collections::BTreeSet;

#[test]
fn required_schema_goldens_cover_both_profiles() {
    for version in ["41", "44", "48"] {
        let path = format!(
            "{}/../memcore/src/db/schema/goldens/required-v{version}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let golden: Value = serde_json::from_slice(&data).unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(golden.as_object().unwrap().len(), 1);
        let profiles = golden[version].as_object().expect("schema version");
        assert_eq!(profiles.len(), 2);
        for name in ["PortableKernel", "TachiFull"] {
            let profile = &profiles[name];
            let classes = profile["classification"]
                .as_object()
                .expect("classification map");
            let required = profile["required"].as_object().expect("required objects");
            let classified: BTreeSet<_> = classes
                .iter()
                .filter(|(_, v)| v["class"] == "required")
                .map(|(k, _)| k)
                .collect();
            assert_eq!(classified, required.keys().collect(), "v{version} {name}");
            let memories = &required["table:memories"];
            assert_eq!(memories["owner"], "memories");
            assert!(!memories["columns"]
                .as_array()
                .expect("memory columns")
                .is_empty());
            assert!(memories["sql"].as_str().unwrap().contains("memories"));
        }
    }
}

#[test]
fn only_finalized_hits_record_display_but_both_candidates_are_scored() {
    let mut store = MemoryStore::open_in_memory().unwrap();
    let ids = ["amber", "jade"];
    for id in ids {
        let mut entry = smoke_entry(id);
        entry.text = format!("telescope {id}");
        store.upsert(&entry).unwrap();
    }
    let counters = |id: &str| {
        let row = store.get(id).unwrap().unwrap();
        (
            row.access_count,
            row.last_access.is_some(),
            row.recall_count,
            row.scored_count,
        )
    };
    for id in ids {
        assert_eq!(counters(id), (0, false, 0, 0));
    }
    let (mut hits, plan) = store.search_prepare_access("telescope", None).unwrap();
    assert_eq!(hits.len(), 2);
    for id in ids {
        assert!(hits.iter().any(|hit| hit.entry.id == id));
        assert_eq!(counters(id), (0, false, 0, 0));
    }
    store
        .finalize_search_access(plan, hits.iter_mut().filter(|hit| hit.entry.id == "amber"))
        .unwrap();
    assert_eq!(counters("amber"), (1, true, 1, 1));
    assert_eq!(counters("jade"), (0, false, 0, 1));
}
