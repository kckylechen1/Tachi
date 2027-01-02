//! R12 — logical memory hygiene backfill.
//!
//! This rule is intentionally opt-in. It repairs historical stores whose daily
//! distill runs wrote durable summaries but left the raw source rows active.

use super::{DbContext, Finding, RepairError, RepairRule, RuleReport};

pub struct MemoryHygiene;

const RULE_ID: &str = "R12";
const RULE_NAME: &str = "Memory hygiene";

fn has_table(ctx: &DbContext, name: &str) -> bool {
    ctx.conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |row| row.get::<_, i64>(0),
        )
        .is_ok()
}

fn push_count(report: &mut RuleReport, kind: &str, count: usize) {
    if count > 0 {
        report.findings.push(Finding::new(kind, count));
    }
}

fn apply_r12_supersession(
    replacement: &mut memcore::store::immutable_supersession::ImmutableSupersessionTransaction<'_>,
    source_id: &str,
    target_id: &str,
    archive_reason: &str,
) -> Result<bool, memcore::MemoryError> {
    let source = replacement
        .get_memory(source_id)?
        .ok_or_else(|| memcore::MemoryError::NotFound(source_id.to_string()))?;
    let target = replacement
        .get_memory(target_id)?
        .ok_or_else(|| memcore::MemoryError::NotFound(target_id.to_string()))?;
    let expected = memcore::SupersessionExpectedState::active_unsuperseded(&source, Some(&target));
    let outcome = replacement.claim_and_archive_immutable_supersession_for_r12(
        source_id,
        target_id,
        Some(&expected),
    )?;
    if !outcome.is_applied() {
        return Ok(false);
    }
    let now = memcore::now_utc_iso();
    replacement.add_canonical_supersession_edge(
        &memcore::MemoryEdge {
            source_id: target_id.to_string(),
            target_id: source_id.to_string(),
            relation: "supersedes".to_string(),
            weight: 1.0,
            metadata: serde_json::json!({
                "source": "r12_memory_hygiene",
                "reason": archive_reason,
            }),
            created_at: now.clone(),
            valid_from: now,
            valid_to: None,
        },
        &memcore::db::EdgeProvenance {
            authority: Some(memcore::db::EdgeAuthority::StructuralBookkeeping),
            ..Default::default()
        },
    )?;
    replacement.update_claimed_source_metadata(
        source_id,
        &serde_json::json!({
            "repair_rule": "R12",
            "archive_reason": archive_reason,
        }),
    )?;
    Ok(true)
}

impl RepairRule for MemoryHygiene {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn name(&self) -> &'static str {
        RULE_NAME
    }

    fn dry_run(&self, ctx: &mut DbContext) -> Result<RuleReport, RepairError> {
        let mut report = RuleReport::new(self.id(), self.name(), ctx.label.clone());
        if !has_table(ctx, "derived_items") || !has_table(ctx, "memory_edges") {
            return Ok(report);
        }

        let counts =
            memcore::store::immutable_supersession::count_r12_memory_hygiene_candidates(&ctx.conn)?;
        push_count(
            &mut report,
            "legacy_foundry_distill_raw",
            counts.legacy_foundry_distill_raw,
        );
        push_count(
            &mut report,
            "missing_distill_derived_items",
            counts.missing_distill_derived_items,
        );
        push_count(
            &mut report,
            "missing_distilled_from_edges",
            counts.missing_distilled_from_edges,
        );
        push_count(
            &mut report,
            "covered_safe_raw_sources",
            counts.covered_safe_raw_sources,
        );
        push_count(
            &mut report,
            "safe_duplicate_raw_sources",
            counts.safe_duplicate_raw_sources,
        );
        Ok(report)
    }

    fn apply(&self, ctx: &mut DbContext) -> Result<RuleReport, RepairError> {
        let mut report = RuleReport::new(self.id(), self.name(), ctx.label.clone());
        if !has_table(ctx, "derived_items") || !has_table(ctx, "memory_edges") {
            return Ok(report);
        }

        let db_path = ctx.path.to_string_lossy().into_owned();
        let mut semantic_store = memcore::MemoryStore::open_existing_read_write(&db_path)?;
        let (promoted, derived_inserted, edges_inserted, covered_archived, duplicates_archived) =
            semantic_store.with_immutable_supersession_transaction(|replacement| {
                let preparation = replacement.prepare_r12_memory_hygiene()?;
                let mut covered_archived = 0usize;
                for (source_id, target_id) in &preparation.covered_pairs {
                    if apply_r12_supersession(
                        replacement,
                        source_id,
                        target_id,
                        "distill_source_superseded",
                    )? {
                        covered_archived += 1;
                    }
                }
                let mut duplicates_archived = 0usize;
                for (source_id, target_id) in &preparation.duplicate_pairs {
                    if apply_r12_supersession(
                        replacement,
                        source_id,
                        target_id,
                        "duplicate_raw_fold",
                    )? {
                        duplicates_archived += 1;
                    }
                }
                Ok((
                    preparation.promoted,
                    preparation.derived_inserted,
                    preparation.edges_inserted,
                    covered_archived,
                    duplicates_archived,
                ))
            })?;

        push_count(&mut report, "legacy_foundry_distill_raw", promoted);
        push_count(
            &mut report,
            "missing_distill_derived_items",
            derived_inserted,
        );
        push_count(&mut report, "missing_distilled_from_edges", edges_inserted);
        push_count(&mut report, "covered_safe_raw_sources", covered_archived);
        push_count(
            &mut report,
            "safe_duplicate_raw_sources",
            duplicates_archived,
        );
        report.applied =
            promoted + derived_inserted + edges_inserted + covered_archived + duplicates_archived;
        Ok(report)
    }
}
