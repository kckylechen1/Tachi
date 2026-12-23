//! Foundry distill candidate scans on [`MemoryStore`].

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::{db, error::MemoryError, MemoryEntry, MemoryStore};

impl MemoryEntry {
    /// Track the source prose separately from the row revision, which also
    /// changes during neighborhood maintenance and lifecycle transitions.
    pub fn distill_content_digest(&self) -> String {
        Self::distill_fields_digest([&self.path, &self.topic, &self.summary, &self.text])
    }

    pub(crate) fn distill_fields_digest(fields: [&str; 4]) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for field in fields {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        format!("{:x}", hash.finalize())
    }
}

impl MemoryStore {
    /// Collect the `source_memory_ids` already covered by recent distill
    /// outputs written with `distill_source`.
    pub fn distill_processed_source_ids(
        &self,
        distill_source: &str,
        scan_limit: i64,
    ) -> Result<HashSet<String>, MemoryError> {
        let mut stmt = self.conn.prepare(
            "SELECT metadata FROM memories
             WHERE archived = 0 AND source = ?1
             ORDER BY timestamp DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![distill_source, scan_limit], |row| {
            row.get::<_, String>(0)
        })?;
        let mut processed_ids = HashSet::new();
        for row in rows {
            let raw = row?;
            let metadata: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
            processed_ids.extend(
                metadata
                    .get("source_memory_ids")
                    .and_then(|v| v.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
                    .map(ToOwned::to_owned),
            );
        }
        Ok(processed_ids)
    }

    /// Load active distill candidate entries oldest-first, excluding rows
    /// already produced by `exclude_source` or already superseded.
    /// Exclude direct records before LIMIT so they cannot starve later groups.
    /// Keep this predicate aligned with tachi_foundry's direct_project_record.
    pub fn distill_candidate_entries(
        &self,
        exclude_source: &str,
        scan_limit: i64,
    ) -> Result<Vec<MemoryEntry>, MemoryError> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM memories
             WHERE archived = 0
               AND (superseded_by IS NULL OR superseded_by = '')
               AND source != ?1
               AND source COLLATE NOCASE NOT IN ('tachi_checkpoint', 'external:tachi_checkpoint')
               AND NOT (instr(keywords, '\"checkpoint\"') > 0
                   AND instr(keywords, '\"agent-session\"') > 0)
               AND path != '/agent/checkpoints'
               AND path NOT GLOB '/agent/checkpoints/*'
               AND NOT (scope = 'project' AND (
                   (category = 'decision' AND (path = '/decisions' OR path GLOB '/decisions/*'))
                   OR (category = 'experience' AND (path = '/experience' OR path GLOB '/experience/*'))
               ))
             ORDER BY timestamp ASC
             LIMIT ?2",
        )?;
        let ids = stmt
            .query_map(rusqlite::params![exclude_source, scan_limit], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut by_id = db::fetch_by_ids(&self.conn, &ids, false)?;
        Ok(ids.into_iter().filter_map(|id| by_id.remove(&id)).collect())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::types::MemoryEntry;
    use crate::MemoryStore;

    fn test_entry(id: &str, source: &str, timestamp: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            path: "/test".to_string(),
            summary: format!("{id} summary"),
            text: format!("{id} text"),
            importance: 0.5,
            timestamp: timestamp.to_string(),
            valid_from: String::new(),
            valid_until: None,
            category: "fact".to_string(),
            topic: String::new(),
            keywords: Vec::new(),
            persons: Vec::new(),
            entities: Vec::new(),
            location: String::new(),
            source: source.to_string(),
            scope: "general".to_string(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            metadata: json!({}),
            vector: None,
            retention_policy: None,
            domain: None,
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        }
    }

    #[test]
    fn distill_processed_source_ids_collects_ids_from_output_metadata() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        let mut output = test_entry("output", "foundry_distill", "2026-07-05T00:00:00Z");
        output.metadata = json!({ "source_memory_ids": ["a", "b"] });
        store.upsert(&output).expect("seed output");
        let mut archived = test_entry("archived", "foundry_distill", "2026-07-04T00:00:00Z");
        archived.metadata = json!({ "source_memory_ids": ["c"] });
        archived.archived = true;
        store.upsert(&archived).expect("seed archived");

        let processed = store
            .distill_processed_source_ids("foundry_distill", 100)
            .expect("collect processed ids");
        assert_eq!(processed.len(), 2);
        assert!(processed.contains("a"));
        assert!(processed.contains("b"));
    }

    #[test]
    fn direct_project_records_do_not_consume_the_scan_window() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let mut checkpoint = test_entry("checkpoint", "mcp", "2026-07-01T00:00:00Z");
        checkpoint.path = "/agent/checkpoints/2026-07-01".into();
        store.upsert(&checkpoint).unwrap();
        store
            .upsert(&test_entry(
                "custom",
                "tachi_checkpoint",
                "2026-07-01T00:00:00Z",
            ))
            .unwrap();
        let mut tagged = test_entry("tagged", "mcp", "2026-07-01T00:00:00Z");
        tagged.keywords = vec!["checkpoint".into(), "agent-session".into()];
        store.upsert(&tagged).unwrap();
        for (category, path) in [
            ("decision", "/decisions/voice"),
            ("experience", "/experience"),
        ] {
            let mut row = test_entry(category, "mcp", "2026-07-01T00:00:00Z");
            row.category = category.into();
            row.path = path.into();
            row.scope = "project".into();
            store.upsert(&row).unwrap();
        }
        store
            .upsert(&test_entry("later", "mcp", "2026-07-02T00:00:00Z"))
            .unwrap();
        assert_eq!(
            store
                .distill_candidate_entries("foundry_distill", 1)
                .unwrap()[0]
                .id,
            "later"
        );
    }

    #[test]
    fn distill_candidate_entries_excludes_source_and_orders_oldest_first() {
        let mut store = MemoryStore::open_in_memory().expect("open test store");
        store
            .upsert(&test_entry("newer", "test", "2026-07-02T00:00:00Z"))
            .expect("seed newer");
        store
            .upsert(&test_entry("older", "test", "2026-07-01T00:00:00Z"))
            .expect("seed older");
        store
            .upsert(&test_entry(
                "distilled",
                "foundry_distill",
                "2026-06-30T00:00:00Z",
            ))
            .expect("seed distilled");
        let mut archived = test_entry("archived", "test", "2026-06-29T00:00:00Z");
        archived.archived = true;
        store.upsert(&archived).expect("seed archived");

        let entries = store
            .distill_candidate_entries("foundry_distill", 100)
            .expect("collect candidates");
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["older", "newer"]);
    }
}
