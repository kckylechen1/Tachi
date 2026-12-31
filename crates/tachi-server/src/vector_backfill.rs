//! Shared vector embedding backfill for CLI and daemon sweep.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::time::Duration;

use memcore::vector_backfill::VectorBackfillDocument;
use memcore::{MemoryStore, VectorBackfillScope};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use tachi_llm::LlmClient;

pub(crate) const AUTO_BACKFILL_COVERAGE_THRESHOLD: f64 = 0.99;
const DEFAULT_AUTO_BACKFILL_PENDING_THRESHOLD: usize = 0;
const VECTOR_SWEEP_STATE_TABLE: &str = "vector_sweep_state";
const VECTOR_SWEEP_STATE_NAMESPACE: &str = "vector_sweep_state";
const VECTOR_SWEEP_STATE_KEY: &str = "default";

#[derive(Debug, Clone)]
pub(crate) struct VectorSweepStateUpdate {
    pub(crate) enabled: bool,
    pub(crate) disabled_reason: Option<String>,
    pub(crate) skip_recall_cache: bool,
    pub(crate) embedded_count: usize,
    pub(crate) failed_count: usize,
    pub(crate) last_error: Option<String>,
    pub(crate) last_provider_error: Option<String>,
    pub(crate) interval_secs: Option<u64>,
    /// Keep existing interval_secs/next_run_after when this update leaves them unset.
    pub(crate) preserve_schedule: bool,
    /// Keep existing embedded/failed/error fields (no-op daemon tick).
    pub(crate) preserve_outcome: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct VectorSweepState {
    pub(crate) enabled: bool,
    pub(crate) disabled_reason: Option<String>,
    pub(crate) skip_recall_cache: bool,
    pub(crate) last_run_at: String,
    pub(crate) embedded_count: usize,
    pub(crate) failed_count: usize,
    pub(crate) last_error: Option<String>,
    pub(crate) last_provider_error: Option<String>,
    pub(crate) next_run_after: Option<String>,
    pub(crate) interval_secs: Option<u64>,
    pub(crate) updated_at: String,
    /// Current status-time count using the same predicate as sweep selection.
    pub(crate) current_total_count: usize,
    pub(crate) current_with_vector_count: usize,
    pub(crate) current_pending_count: usize,
    pub(crate) current_pending_threshold: usize,
    pub(crate) current_backfill_needed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredVectorSweepState {
    enabled: bool,
    disabled_reason: Option<String>,
    skip_recall_cache: bool,
    last_run_at: String,
    embedded_count: usize,
    failed_count: usize,
    last_error: Option<String>,
    last_provider_error: Option<String>,
    next_run_after: Option<String>,
    interval_secs: Option<u64>,
    updated_at: String,
}

impl StoredVectorSweepState {
    fn from_update(
        update: VectorSweepStateUpdate,
        previous: Option<&Self>,
        now: jiff::Timestamp,
    ) -> Result<Self, String> {
        let interval_secs = if update.preserve_schedule {
            update
                .interval_secs
                .or_else(|| previous.and_then(|state| state.interval_secs))
        } else {
            update.interval_secs
        };
        let next_run_after = match update.interval_secs {
            Some(secs) => {
                let elapsed = jiff::SignedDuration::try_from(Duration::from_secs(secs))
                    .map_err(|e| format!("invalid vector sweep interval: {e}"))?;
                let next = now
                    .checked_add(elapsed)
                    .map_err(|e| format!("invalid vector sweep schedule: {e}"))?;
                Some(memcore::time_compat::rfc3339_compat(next))
            }
            None if update.preserve_schedule => previous
                .and_then(|state| state.next_run_after.as_deref())
                .filter(|next| {
                    next.parse::<jiff::Timestamp>()
                        .map(|ts| ts > now)
                        .unwrap_or(false)
                })
                .map(str::to_string),
            None => None,
        };
        let preserve_outcome = update.preserve_outcome && previous.is_some();
        let timestamp = memcore::time_compat::rfc3339_compat(now);

        Ok(Self {
            enabled: update.enabled,
            disabled_reason: update.disabled_reason,
            skip_recall_cache: update.skip_recall_cache,
            last_run_at: timestamp.clone(),
            embedded_count: if preserve_outcome {
                previous.expect("checked above").embedded_count
            } else {
                update.embedded_count
            },
            failed_count: if preserve_outcome {
                previous.expect("checked above").failed_count
            } else {
                update.failed_count
            },
            last_error: if preserve_outcome {
                previous.expect("checked above").last_error.clone()
            } else {
                update.last_error
            },
            last_provider_error: if preserve_outcome {
                previous.expect("checked above").last_provider_error.clone()
            } else {
                update.last_provider_error
            },
            next_run_after,
            interval_secs,
            updated_at: timestamp,
        })
    }

    fn into_status(self) -> VectorSweepState {
        VectorSweepState {
            enabled: self.enabled,
            disabled_reason: self.disabled_reason,
            skip_recall_cache: self.skip_recall_cache,
            last_run_at: self.last_run_at,
            embedded_count: self.embedded_count,
            failed_count: self.failed_count,
            last_error: self.last_error,
            last_provider_error: self.last_provider_error,
            next_run_after: self.next_run_after,
            interval_secs: self.interval_secs,
            updated_at: self.updated_at,
            current_total_count: 0,
            current_with_vector_count: 0,
            current_pending_count: 0,
            current_pending_threshold: 0,
            current_backfill_needed: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VectorSweepOutcome {
    pub(crate) embedded_count: usize,
    pub(crate) attempted_count: usize,
    pub(crate) skipped_count: usize,
    pub(crate) failed_count: usize,
    /// Remaining rows from this sweep attempt's selected worklist, not a status read model.
    pub(crate) remaining_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VectorSweepError {
    pub(crate) embedded_count: usize,
    pub(crate) attempted_count: usize,
    pub(crate) skipped_count: usize,
    pub(crate) failed_count: usize,
    /// Remaining rows from this sweep attempt's selected worklist, not a status read model.
    pub(crate) remaining_count: usize,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VectorBatchWriteOutcome {
    pub(crate) written_count: usize,
    pub(crate) skipped_count: usize,
    pub(crate) failed_count: usize,
}

fn backfill_input(doc: &VectorBackfillDocument) -> String {
    crate::enrichment::embedding_input(
        &doc.entry.text,
        &doc.entry.summary,
        &doc.keywords,
        &doc.entities,
        doc.auto_chunked,
        doc.summary_predates_body,
    )
}

/// Load entries missing vectors, optionally skipping ephemeral recall-cache rows.
pub(crate) fn list_missing_vector_entries(
    store: &MemoryStore,
    skip_recall_cache: bool,
    limit: Option<usize>,
) -> Result<Vec<VectorBackfillDocument>, String> {
    store
        .vector_backfill_documents(
            VectorBackfillScope {
                include_cache: !skip_recall_cache,
            },
            limit,
            &memcore::DomainFilter::AllAuthorized,
        )
        .map_err(|e| format!("list missing vectors: {e}"))
}

pub(crate) fn auto_backfill_pending_threshold() -> usize {
    std::env::var("TACHI_VECTOR_SWEEP_PENDING_THRESHOLD")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_AUTO_BACKFILL_PENDING_THRESHOLD)
}

pub(crate) fn auto_backfill_needed(
    total: usize,
    with_vec: usize,
    pending_enrichment: usize,
    pending_threshold: usize,
) -> bool {
    if total == 0 || pending_enrichment == 0 {
        return false;
    }
    let coverage = with_vec as f64 / total as f64;
    pending_enrichment > pending_threshold || coverage < AUTO_BACKFILL_COVERAGE_THRESHOLD
}

fn vector_sweep_state_table_exists(conn: &rusqlite::Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1",
        [VECTOR_SWEEP_STATE_TABLE],
        |_| Ok(()),
    )
    .is_ok()
}

/// Coordinated store route for vector sweep reads/writes (#1096).
///
/// Daemon sweeps must share `MemoryServer`'s `DbRuntime` handles instead of
/// opening uncoordinated `MemoryStore::open` connections to the same physical
/// database files. A background target keeps its discovery-time identity
/// across pool checkouts, provider awaits, and state writes.
#[derive(Clone)]
pub(crate) enum SweepStoreRoute {
    ServerGlobal(
        crate::MemoryServer,
        crate::server_methods::BackgroundBinding,
    ),
    ServerPath(
        crate::MemoryServer,
        crate::server_methods::BackgroundBinding,
    ),
    #[cfg(test)]
    DirectPath(PathBuf),
}

#[derive(Clone, Copy)]
enum SweepAccess {
    Read,
    Write,
}

impl SweepStoreRoute {
    async fn run<T: Send + 'static>(
        &self,
        access: SweepAccess,
        f: impl FnOnce(&mut MemoryStore) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let route = self.clone();
        tokio::task::spawn_blocking(move || {
            let (server, binding) = match &route {
                Self::ServerGlobal(server, db) | Self::ServerPath(server, db) => (server, db),
                #[cfg(test)]
                Self::DirectPath(path) => {
                    let db_str = path
                        .to_str()
                        .ok_or_else(|| format!("non-utf8 path: {}", path.display()))?;
                    let mut store = MemoryStore::open(db_str)
                        .map_err(|e| format!("open {}: {e}", path.display()))?;
                    return f(&mut store);
                }
            };
            binding
                .with_store(server, matches!(access, SweepAccess::Read), f)
                .map_err(|e| format!("vector sweep refused {}: {e}", binding.db.path.display()))
        })
        .await
        .unwrap_or_else(|e| Err(format!("vector sweep join error: {e}")))
    }
}

pub(crate) fn record_vector_sweep_state_on_store(
    store: &MemoryStore,
    update: VectorSweepStateUpdate,
) -> Result<(), String> {
    let now = jiff::Timestamp::now();
    let previous = read_stored_vector_sweep_state(store)?;
    let state = StoredVectorSweepState::from_update(update, previous.as_ref(), now)?;
    let payload =
        serde_json::to_string(&state).map_err(|e| format!("serialize vector sweep state: {e}"))?;
    store
        .set_state(
            VECTOR_SWEEP_STATE_NAMESPACE,
            VECTOR_SWEEP_STATE_KEY,
            &payload,
        )
        .map_err(|e| format!("write vector sweep state: {e}"))?;
    Ok(())
}

pub(crate) async fn record_vector_sweep_state_with_route(
    route: &SweepStoreRoute,
    update: VectorSweepStateUpdate,
) -> Result<(), String> {
    route
        .run(SweepAccess::Write, move |store| {
            record_vector_sweep_state_on_store(store, update)
        })
        .await
}

pub(crate) fn record_vector_sweep_state(
    db_path: &Path,
    update: VectorSweepStateUpdate,
) -> Result<(), String> {
    let db_str = db_path
        .to_str()
        .ok_or_else(|| format!("non-utf8 path: {}", db_path.display()))?;
    let store =
        MemoryStore::open(db_str).map_err(|e| format!("open {}: {e}", db_path.display()))?;
    record_vector_sweep_state_on_store(&store, update)
}

pub(crate) fn read_vector_sweep_state_for_status(
    db_path: &Path,
) -> Result<Option<VectorSweepState>, String> {
    let db_str = db_path
        .to_str()
        .ok_or_else(|| format!("non-utf8 path: {}", db_path.display()))?;
    let store = MemoryStore::open_read_only(db_str)
        .map_err(|e| format!("open {} read-only: {e}", db_path.display()))?;
    let Some(stored) = read_stored_vector_sweep_state(&store)? else {
        return Ok(None);
    };
    let mut state = stored.into_status();
    populate_current_sweep_counts(&store, &mut state)?;
    Ok(Some(state))
}

fn read_stored_vector_sweep_state(
    store: &MemoryStore,
) -> Result<Option<StoredVectorSweepState>, String> {
    if let Some((raw, _)) = store
        .get_state_kv(VECTOR_SWEEP_STATE_NAMESPACE, VECTOR_SWEEP_STATE_KEY)
        .map_err(|e| format!("read vector sweep state: {e}"))?
    {
        return serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| format!("read vector sweep state: decode hard_state payload: {e}"));
    }
    read_legacy_vector_sweep_state(store.connection())
}

fn read_legacy_vector_sweep_state(
    conn: &rusqlite::Connection,
) -> Result<Option<StoredVectorSweepState>, String> {
    if !vector_sweep_state_table_exists(conn) {
        return Ok(None);
    }
    conn.query_row(
        &format!(
            "SELECT enabled, disabled_reason, skip_recall_cache, last_run_at,
                    embedded_count, failed_count, last_error, last_provider_error,
                    next_run_after, interval_secs, updated_at
             FROM {VECTOR_SWEEP_STATE_TABLE}
             WHERE key=?1"
        ),
        [VECTOR_SWEEP_STATE_KEY],
        |row| {
            Ok(StoredVectorSweepState {
                enabled: row.get::<_, bool>(0)?,
                disabled_reason: row.get(1)?,
                skip_recall_cache: row.get::<_, bool>(2)?,
                last_run_at: row.get(3)?,
                embedded_count: row.get::<_, i64>(4)?.max(0) as usize,
                failed_count: row.get::<_, i64>(5)?.max(0) as usize,
                last_error: row.get(6)?,
                last_provider_error: row.get(7)?,
                next_run_after: row.get(8)?,
                interval_secs: row.get::<_, Option<i64>>(9)?.map(|n| n.max(0) as u64),
                updated_at: row.get(10)?,
            })
        },
    )
    .optional()
    .map_err(|e| format!("read vector sweep state: {e}"))
}

fn populate_current_sweep_counts(
    store: &MemoryStore,
    state: &mut VectorSweepState,
) -> Result<(), String> {
    let (total, with_vec) = vector_counts_filtered(store, state.skip_recall_cache)?;
    let pending = total.saturating_sub(with_vec);
    let threshold = auto_backfill_pending_threshold();
    state.current_total_count = total;
    state.current_with_vector_count = with_vec;
    state.current_pending_count = pending;
    state.current_pending_threshold = threshold;
    state.current_backfill_needed = auto_backfill_needed(total, with_vec, pending, threshold);
    Ok(())
}

fn vector_counts_filtered(
    store: &MemoryStore,
    skip_recall_cache: bool,
) -> Result<(usize, usize), String> {
    let counts = store
        .vector_backfill_counts(VectorBackfillScope {
            include_cache: !skip_recall_cache,
        })
        .map_err(|e| format!("vector backfill counts: {e}"))?;
    Ok((counts.total, counts.with_vector))
}

enum PreparedBatchVectors {
    Real(Vec<Vec<f32>>),
    #[cfg(test)]
    TestOutcome(VectorBatchWriteOutcome),
}

async fn prepare_batch_vectors(
    llm: &LlmClient,
    entries: &[VectorBackfillDocument],
) -> Result<PreparedBatchVectors, String> {
    #[cfg(test)]
    if let Some(result) = next_test_embed_batch_result() {
        return result.map(PreparedBatchVectors::TestOutcome);
    }

    let texts: Vec<String> = entries.iter().map(backfill_input).collect();

    let vecs = llm
        .embed_voyage_batch(&texts, "document")
        .await
        .map_err(|e| format!("Voyage embed batch failed: {e}"))?;
    Ok(PreparedBatchVectors::Real(vecs))
}

fn apply_batch_vectors(
    store: &mut MemoryStore,
    entries: &[VectorBackfillDocument],
    prepared: PreparedBatchVectors,
) -> Result<VectorBatchWriteOutcome, String> {
    match prepared {
        #[cfg(test)]
        PreparedBatchVectors::TestOutcome(outcome) => {
            let dummy_vec = vec![0.0_f32; 1024];
            let mut actual = 0usize;
            for doc in entries.iter().take(outcome.written_count) {
                let id = &doc.entry.id;
                let Some(mut entry) = store
                    .get(id)
                    .map_err(|e| format!("test vector read failed: {e}"))?
                else {
                    continue;
                };
                if entry.revision == doc.entry.revision {
                    entry.vector = Some(dummy_vec.clone());
                    store
                        .upsert(&entry)
                        .map_err(|e| format!("test vector write failed: {e}"))?;
                    actual += 1;
                }
            }
            Ok(VectorBatchWriteOutcome {
                written_count: actual,
                skipped_count: outcome.skipped_count,
                failed_count: outcome.failed_count,
            })
        }
        PreparedBatchVectors::Real(vecs) => {
            let mut written = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;
            for (i, doc) in entries.iter().enumerate() {
                let id = &doc.entry.id;
                if i >= vecs.len() {
                    let dropped = entries.len().saturating_sub(i);
                    failed += dropped;
                    tracing::warn!(
                        "[vector-backfill] provider returned {} vector(s) for {} row(s); {dropped} row(s) failed",
                        vecs.len(),
                        entries.len()
                    );
                    break;
                }
                match store.update_enrichment_fields(
                    id,
                    None,
                    Some(&vecs[i]),
                    None,
                    None,
                    doc.entry.revision,
                ) {
                    Ok(true) => written += 1,
                    Ok(false) => {
                        skipped += 1;
                        tracing::debug!("[vector-backfill] revision mismatch for {id}, skipped");
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::warn!("[vector-backfill] DB write failed for {id}: {e}");
                    }
                }
            }
            Ok(VectorBatchWriteOutcome {
                written_count: written,
                skipped_count: skipped,
                failed_count: failed,
            })
        }
    }
}

/// Embed and persist up to `batch_size` rows; partitions written, skipped, and failed rows.
pub(crate) async fn embed_and_write_batch(
    store: &mut MemoryStore,
    llm: &LlmClient,
    entries: &[VectorBackfillDocument],
) -> Result<VectorBatchWriteOutcome, String> {
    if entries.is_empty() {
        return Ok(VectorBatchWriteOutcome {
            written_count: 0,
            skipped_count: 0,
            failed_count: 0,
        });
    }
    let prepared = prepare_batch_vectors(llm, entries).await?;
    apply_batch_vectors(store, entries, prepared)
}

enum SweepPlan {
    NotNeeded { pending: usize },
    Work(Vec<VectorBackfillDocument>),
}

fn empty_sweep_error(message: String) -> VectorSweepError {
    VectorSweepError {
        embedded_count: 0,
        attempted_count: 0,
        skipped_count: 0,
        failed_count: 0,
        remaining_count: 0,
        message,
    }
}

/// Sweep one store via `route`, releasing DB locks around the async embed call.
pub(crate) async fn sweep_vectors_with_route(
    route: &SweepStoreRoute,
    llm: &LlmClient,
    max_entries: usize,
    skip_recall_cache: bool,
) -> Result<VectorSweepOutcome, VectorSweepError> {
    let plan = route
        .run(SweepAccess::Read, move |store| {
            let (total, with_vec) = vector_counts_filtered(store, skip_recall_cache)?;
            let pending = total.saturating_sub(with_vec);
            if !auto_backfill_needed(total, with_vec, pending, auto_backfill_pending_threshold()) {
                return Ok(SweepPlan::NotNeeded { pending });
            }
            let missing = list_missing_vector_entries(store, skip_recall_cache, Some(max_entries))?;
            if missing.is_empty() {
                return Ok(SweepPlan::NotNeeded { pending: 0 });
            }
            Ok(SweepPlan::Work(missing))
        })
        .await
        .map_err(empty_sweep_error)?;

    let missing = match plan {
        SweepPlan::NotNeeded { pending } => {
            return Ok(VectorSweepOutcome {
                embedded_count: 0,
                attempted_count: 0,
                skipped_count: 0,
                failed_count: 0,
                remaining_count: pending,
            });
        }
        SweepPlan::Work(missing) => missing,
    };

    let todo = missing.len();
    let batch_size = 32usize.min(todo.max(1));
    let mut done = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut missing = missing.into_iter();
    while missing.len() > 0 {
        let chunk: Vec<_> = missing.by_ref().take(batch_size).collect();
        let prepared = match prepare_batch_vectors(llm, &chunk).await {
            Ok(prepared) => prepared,
            Err(message) => {
                return Err(VectorSweepError {
                    embedded_count: done,
                    attempted_count: todo,
                    skipped_count: skipped,
                    failed_count: failed + 1,
                    remaining_count: todo.saturating_sub(done),
                    message,
                });
            }
        };
        match route
            .run(SweepAccess::Write, move |store| {
                apply_batch_vectors(store, &chunk, prepared)
            })
            .await
        {
            Ok(outcome) => {
                done += outcome.written_count;
                skipped += outcome.skipped_count;
                failed += outcome.failed_count;
            }
            Err(message) => {
                return Err(VectorSweepError {
                    embedded_count: done,
                    attempted_count: todo,
                    skipped_count: skipped,
                    failed_count: failed + 1,
                    remaining_count: todo.saturating_sub(done),
                    message,
                });
            }
        }
        if done + skipped + failed < todo {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    Ok(VectorSweepOutcome {
        embedded_count: done,
        attempted_count: todo,
        skipped_count: skipped,
        failed_count: failed,
        remaining_count: todo.saturating_sub(done),
    })
}

#[cfg(test)]
static TEST_EMBED_BATCH_RESULTS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::VecDeque<Result<VectorBatchWriteOutcome, String>>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
pub(crate) fn set_test_embed_batch_results(results: Vec<Result<VectorBatchWriteOutcome, String>>) {
    let mut guard = TEST_EMBED_BATCH_RESULTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = results.into();
}

#[cfg(test)]
fn next_test_embed_batch_result() -> Option<Result<VectorBatchWriteOutcome, String>> {
    TEST_EMBED_BATCH_RESULTS
        .get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop_front()
}

#[cfg(test)]
mod tests {
    use super::{
        auto_backfill_needed, list_missing_vector_entries, read_vector_sweep_state_for_status,
        vector_counts_filtered,
    };
    use crate::enrichment::embedding_input;
    use crate::test_support::EnvRestore;
    use memcore::{MemoryEntry, MemoryStore};
    use serde_json::json;

    #[test]
    fn embedding_input_prefers_summary_for_long_text() {
        let long_text = "runtime details ".repeat(60);
        assert!(long_text.chars().count() > 500);

        assert_eq!(
            embedding_input(
                &long_text,
                "compact incident summary",
                &[],
                &[],
                false,
                false
            ),
            "compact incident summary"
        );
    }

    #[test]
    fn embedding_input_keeps_short_text_without_summary() {
        assert_eq!(
            embedding_input("short exact marker", "", &[], &[], false, false),
            "short exact marker"
        );
        assert_eq!(
            embedding_input("tiny", "fallback summary", &[], &[], false, false),
            "fallback summary"
        );
    }

    #[test]
    fn auto_backfill_starts_when_pending_or_coverage_crosses_threshold() {
        assert!(auto_backfill_needed(100, 99, 1, 0));
        assert!(auto_backfill_needed(200, 197, 3, 10));
        assert!(!auto_backfill_needed(100, 100, 0, 0));
        assert!(!auto_backfill_needed(1000, 990, 10, 10));
    }

    fn insert_memory(store: &mut MemoryStore, id: &str, source: &str, topic: &str) {
        let now = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
        store
            .upsert(&MemoryEntry {
                id: id.to_string(),
                path: "/p".to_string(),
                summary: String::new(),
                text: "body".to_string(),
                importance: 0.5,
                timestamp: now.clone(),
                valid_from: now,
                valid_until: None,
                category: "fact".to_string(),
                topic: topic.to_string(),
                keywords: Vec::new(),
                persons: Vec::new(),
                entities: Vec::new(),
                location: String::new(),
                source: source.to_string(),
                scope: "project".to_string(),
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
            })
            .expect("insert typed memory fixture");
    }

    #[test]
    fn accepted_summary_after_embedding_failure_reaches_retry_and_backfill() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let mut entry = crate::tests::make_entry("partial");
        entry.source = "manual".into();
        entry.text = "updated body ".repeat(60);
        entry.summary = "obsolete".into();
        entry.metadata = json!({"provenance":{"summary_predates_body":true, "owner":"kept"}});
        store.upsert(&entry).unwrap();
        store
            .record_enrichment_failure(&entry.id, "embedding", "auth_failed: 401")
            .unwrap();

        assert!(store
            .update_enrichment_fields(
                &entry.id,
                Some("<think>draft</think>"),
                None,
                Some(&["tag".into()]),
                None,
                entry.revision
            )
            .unwrap());
        let docs = list_missing_vector_entries(&store, true, None).unwrap();
        assert!(docs[0].summary_predates_body);
        assert_eq!(super::backfill_input(&docs[0]), entry.text.trim());

        assert!(store
            .update_enrichment_fields(
                &entry.id,
                Some("<think>draft</think> current"),
                None,
                None,
                None,
                entry.revision
            )
            .unwrap());
        let docs = list_missing_vector_entries(&store, true, None).unwrap();
        assert_eq!(super::backfill_input(&docs[0]), "current\ntag");
        let retries = store
            .claim_auth_failed_enrichment_retries_with_provenance(1)
            .unwrap();
        let (candidate, stale) = &retries[0];
        assert!(!stale);
        assert_eq!(candidate.summary, "current");
        assert!(candidate.needs_embedding && !candidate.needs_summary);
        let saved = store.get(&entry.id).unwrap().unwrap();
        assert_eq!(saved.revision, entry.revision);
        assert_eq!(saved.metadata["provenance"], json!({"owner":"kept"}));
    }

    #[test]
    fn missing_vector_documents_preserve_chunk_facts_and_current_context() {
        let dir = tempfile::tempdir().unwrap();
        let mut store =
            MemoryStore::open(dir.path().join("documents.db").to_str().unwrap()).unwrap();
        let body = format!("{}abc", "新".repeat(166));
        for (id, metadata) in [
            ("ordinary", json!({})),
            ("boundary", json!({})),
            ("chunk", json!({"auto_chunked":true})),
            ("legacy", json!({"auto_chunked":1})),
            ("string", json!({"auto_chunked":"1"})),
            ("tiny-chunk", json!({"auto_chunked":true})),
            (
                "edited",
                json!({"provenance":{"summary_predates_body":true}}),
            ),
        ] {
            let mut entry = crate::tests::make_entry(id);
            entry.source = "manual".into();
            entry.text = match id {
                "tiny-chunk" => "子".into(),
                "boundary" => format!(" {} ", &body[..500]),
                _ => body.clone(),
            };
            entry.summary = "parent".into();
            entry.keywords = vec!["first".into(), "second".into()];
            entry.entities = vec!["entity".into()];
            entry.metadata = metadata;
            store.upsert(&entry).unwrap();
        }
        let docs = list_missing_vector_entries(&store, true, None).unwrap();
        let inputs: std::collections::HashMap<_, _> = docs
            .iter()
            .map(|doc| (doc.entry.id.as_str(), super::backfill_input(doc)))
            .collect();
        let context = "parent\nfirst, second\nentity";
        assert_eq!(inputs["boundary"], &body[..500]);
        assert_eq!(inputs["ordinary"], context);
        assert_eq!(inputs["chunk"], format!("{body}\n{context}"));
        assert_eq!(inputs["legacy"], inputs["chunk"]);
        assert_eq!(inputs["string"], context);
        assert_eq!(inputs["tiny-chunk"], "子");
        assert_eq!(inputs["edited"], body);

        let vectors = vec![vec![0.25; 1024]; docs.len()];
        let result = super::apply_batch_vectors(
            &mut store,
            &docs,
            super::PreparedBatchVectors::Real(vectors),
        )
        .unwrap();
        assert_eq!(result.written_count, 7);
        assert!(list_missing_vector_entries(&store, true, None)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn vector_selection_matches_status_recall_cache_predicate() {
        let dir = tempfile::tempdir().expect("tmp");
        let db_path = dir.path().join("selection.db");
        let mut store = MemoryStore::open(db_path.to_str().unwrap()).expect("open store");

        insert_memory(&mut store, "durable-1", "manual", "note");
        insert_memory(&mut store, "cache-topic", "auto", "recall_rerank_cache");

        let (total, with_vec) = vector_counts_filtered(&store, true).expect("counts");
        let selected =
            list_missing_vector_entries(&store, true, None).expect("list missing vectors");
        let selected_ids: Vec<_> = selected.iter().map(|doc| doc.entry.id.as_str()).collect();

        assert_eq!(
            total, 1,
            "count basis must exclude recall-cache-shaped rows"
        );
        assert_eq!(with_vec, 0);
        assert_eq!(
            selected_ids,
            ["durable-1"],
            "selection basis must match the durable count basis"
        );
    }

    /// #744 / #1242: count↔selection membership must include archived rows that
    /// lack vectors. RED against a selection path that adds `archived = 0`
    /// while counts still include archived (pre-review-fix PR state).
    #[test]
    fn vector_selection_includes_archived_missing_vectors_like_counts() {
        let dir = tempfile::tempdir().expect("tmp");
        let db_path = dir.path().join("archived-selection.db");
        let mut store = MemoryStore::open(db_path.to_str().unwrap()).expect("open store");

        insert_memory(&mut store, "active-missing", "manual", "note");
        insert_memory(&mut store, "archived-missing", "manual", "note");
        store
            .archive_memory("archived-missing")
            .expect("archive typed memory fixture");

        let (total, with_vec) = vector_counts_filtered(&store, true).expect("counts");
        let selected =
            list_missing_vector_entries(&store, true, None).expect("list missing vectors");
        let mut selected_ids: Vec<_> = selected.iter().map(|doc| doc.entry.id.as_str()).collect();
        selected_ids.sort();

        assert_eq!(total, 2, "counts include archived rows lacking vectors");
        assert_eq!(with_vec, 0);
        assert_eq!(
            selected_ids,
            ["active-missing", "archived-missing"],
            "selection must include archived missing-vector rows so status pending can clear"
        );
    }

    #[test]
    fn malformed_vector_sweep_state_is_error_not_absent() {
        let dir = tempfile::tempdir().expect("tmp");
        let db_path = dir.path().join("malformed-sweep-state.db");
        let store = MemoryStore::open(db_path.to_str().unwrap()).expect("open store");
        store
            .set_state(
                super::VECTOR_SWEEP_STATE_NAMESPACE,
                super::VECTOR_SWEEP_STATE_KEY,
                r#"{"enabled":"yes"}"#,
            )
            .expect("seed malformed typed state fixture");

        let err = read_vector_sweep_state_for_status(&db_path)
            .expect_err("malformed state must be surfaced");
        assert!(
            err.contains("read vector sweep state"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn status_sweep_state_recomputes_current_pending_after_threshold_change() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _initial_threshold = EnvRestore::set("TACHI_VECTOR_SWEEP_PENDING_THRESHOLD", "10");

        let dir = tempfile::tempdir().expect("tmp");
        let db_path = dir.path().join("threshold-drift.db");
        let mut store = MemoryStore::open(db_path.to_str().unwrap()).expect("open store");
        insert_memory(&mut store, "threshold-pending-1", "manual", "note");
        insert_memory(&mut store, "threshold-pending-2", "manual", "note");
        insert_memory(&mut store, "threshold-pending-3", "manual", "note");
        super::record_vector_sweep_state(
            &db_path,
            super::VectorSweepStateUpdate {
                enabled: true,
                disabled_reason: None,
                skip_recall_cache: true,
                embedded_count: 0,
                failed_count: 0,
                last_error: None,
                last_provider_error: None,
                interval_secs: Some(1800),
                preserve_schedule: false,
                preserve_outcome: false,
            },
        )
        .expect("seed state");
        drop(_initial_threshold);

        let _raised_threshold = EnvRestore::set("TACHI_VECTOR_SWEEP_PENDING_THRESHOLD", "1");
        let state = read_vector_sweep_state_for_status(&db_path)
            .expect("read state")
            .expect("state exists");

        assert_eq!(state.embedded_count, 0, "last attempt count is preserved");
        assert_eq!(
            state.failed_count, 0,
            "last attempt failure count is preserved"
        );
        assert_eq!(state.current_total_count, 3);
        assert_eq!(state.current_with_vector_count, 0);
        assert_eq!(state.current_pending_count, 3);
        assert_eq!(state.current_pending_threshold, 1);
        assert!(
            state.current_backfill_needed,
            "status read model must reflect current threshold, not stale last attempt"
        );
    }

    #[test]
    fn preserve_schedule_clears_expired_next_run_after_and_keeps_future_schedule() {
        let now: jiff::Timestamp = "2026-12-06T12:00:00Z".parse().unwrap();
        let past_prev = super::StoredVectorSweepState {
            enabled: true,
            disabled_reason: None,
            skip_recall_cache: true,
            last_run_at: "2026-07-28T00:00:00Z".to_string(),
            embedded_count: 0,
            failed_count: 0,
            last_error: None,
            last_provider_error: None,
            next_run_after: Some("2026-07-28T00:30:00Z".to_string()),
            interval_secs: Some(1800),
            updated_at: "2026-07-28T00:00:00Z".to_string(),
        };
        let update = super::VectorSweepStateUpdate {
            enabled: true,
            disabled_reason: None,
            skip_recall_cache: true,
            embedded_count: 10,
            failed_count: 0,
            last_error: None,
            last_provider_error: None,
            interval_secs: None,
            preserve_schedule: true,
            preserve_outcome: false,
        };

        let cleared =
            super::StoredVectorSweepState::from_update(update.clone(), Some(&past_prev), now)
                .expect("from_update with expired next_run_after");
        assert_eq!(
            cleared.next_run_after, None,
            "expired next_run_after must be cleared when a manual backfill runs without a schedule interval"
        );

        let future_prev = super::StoredVectorSweepState {
            next_run_after: Some("2026-12-06T12:30:00Z".to_string()),
            ..cleared
        };
        let preserved = super::StoredVectorSweepState::from_update(update, Some(&future_prev), now)
            .expect("from_update with future next_run_after");
        assert_eq!(
            preserved.next_run_after.as_deref(),
            Some("2026-12-06T12:30:00Z"),
            "future daemon schedule must still be preserved when manual backfill runs"
        );
    }
}
