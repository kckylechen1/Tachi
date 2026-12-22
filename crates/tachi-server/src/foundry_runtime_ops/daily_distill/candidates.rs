use crate::server_state::MemoryServer;
use crate::status_ops::DistillScan;
use memcore::{MemoryEntry, MemoryStore};
use tachi_foundry::{
    build_daily_distill_candidate_groups, should_skip_daily_distill_candidate, CandidateGroup,
};

use crate::foundry_runtime_ops::FOUNDRY_DISTILL_SOURCE;

use super::config::{resolve_candidate_scan_limit, resolve_processed_scan_limit};

fn is_wiki_project_db(server: &MemoryServer) -> bool {
    server
        .project_db_path_buf()
        .and_then(|path| {
            crate::path_utils::named_project_for_db_path_in_home(&path, &server.tachi_home_dir())
        })
        .is_some_and(|name| name.eq_ignore_ascii_case("wiki"))
}

/// Read + filter distill candidate memories from one already-open store. Pure
/// store logic, identical for the bound project and any named-project DB.
fn scan_distill_inputs(
    store: &mut MemoryStore,
    processed_scan_limit: i64,
    candidate_scan_limit: i64,
    wiki_project: bool,
    scan: &mut DistillScan,
) -> Result<Vec<MemoryEntry>, String> {
    let processed_ids = store
        .distill_processed_source_ids(FOUNDRY_DISTILL_SOURCE, processed_scan_limit)
        .map_err(|e| format!("query distill metadata rows: {e}"))?;
    let candidates = store
        .distill_candidate_entries(FOUNDRY_DISTILL_SOURCE, candidate_scan_limit)
        .map_err(|e| format!("query candidate rows: {e}"))?;
    scan.candidates_scanned += candidates.len();
    Ok(candidates
        .into_iter()
        .filter(|entry| {
            if processed_ids.contains(&entry.id) {
                scan.already_processed += 1;
                false
            } else if should_skip_daily_distill_candidate(entry, wiki_project) {
                scan.filtered += 1;
                false
            } else {
                true
            }
        })
        .collect())
}

/// Collect distill candidate groups for either the bound project DB
/// (`project = None`) or a specific named-project DB (`project = Some(name)`).
pub(crate) fn collect_candidate_groups<'a>(
    server: &MemoryServer,
    project: impl Into<super::DistillTarget<'a>>,
    scan: &mut DistillScan,
) -> Result<Vec<CandidateGroup>, String> {
    let processed_scan_limit = resolve_processed_scan_limit() as i64;
    let candidate_scan_limit = resolve_candidate_scan_limit() as i64;
    let project = project.into();
    let wiki_project = match project {
        super::DistillTarget::Background(binding) => binding
            .store_label()
            .is_some_and(|s| s.eq_ignore_ascii_case("wiki")),
        super::DistillTarget::Explicit(Some(name)) => name.eq_ignore_ascii_case("wiki"),
        super::DistillTarget::Explicit(None) => is_wiki_project_db(server),
    };
    let candidate_entries = project.with_store(server, true, |store| {
        scan_distill_inputs(
            store,
            processed_scan_limit,
            candidate_scan_limit,
            wiki_project,
            scan,
        )
    })?;

    if candidate_entries.is_empty() {
        return Ok(Vec::new());
    }

    scan.eligible_entries += candidate_entries.len();
    let groups = build_daily_distill_candidate_groups(candidate_entries);
    scan.eligible_groups += groups.len();
    Ok(groups)
}
