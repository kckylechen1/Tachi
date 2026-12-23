use std::collections::HashMap;
use std::path::Path;

use serde_json::json;

use crate::server_state::MemoryServer;
use crate::status_ops::{DistillOutcome, DistillScan};
use tachi_foundry::{
    build_fallback_user_payload, plan_daily_distill_batches, DISTILL_DAILY_SYSTEM_PROMPT_SINGLE,
};
use tachi_llm::{CompletionStatusV1, Generated, LlmClient, PersistedModelInvocationReceiptV1};

use super::candidates::collect_candidate_groups;
use super::config::{resolve_batch_size, resolve_distill_backend, DistillBackend};
use super::consolidate_prepass::consolidate_duplicate_candidates;
use super::parser::parse_distill_response;
use super::persist::persist_distill_memory_with_receipt;
use super::prompt::{build_batch_prompt, build_batch_user_payload, DISTILL_DAILY_SYSTEM_PROMPT};
use super::types::{CandidateGroup, DistillBatchReport, GroupPayload, SourceManifestEntry};
use super::DistillTarget;

/// Run the explicit daily distill command with its default consolidation policy.
///
/// Distills the daemon's bound project DB **and** every other named-project DB
/// in the manifest, so their `derived_items` populate too — previously only the
/// single bound project was ever scanned, leaving named-project/agent DBs with
/// permanently-empty derived items.
///
/// Runs the #1043 D3 consolidate pre-pass (byte-identical duplicate collapse
/// within each candidate bucket) before selection by default. Callers that
/// need the pre-#1043 behavior (e.g. a `--no-consolidate` escape hatch) use
/// [`run_daily_batch_distill_with_options`].
pub async fn run_daily_batch_distill(server: &MemoryServer) -> Result<DistillBatchReport, String> {
    run_daily_batch_distill_with_options(server, true).await
}

/// Same as [`run_daily_batch_distill`], with the consolidate pre-pass
/// toggleable — `run_consolidate=false` reproduces the pre-#1043 behavior
/// (selection sees the raw, undeduplicated candidate pool).
pub async fn run_daily_batch_distill_with_options(
    server: &MemoryServer,
    run_consolidate: bool,
) -> Result<DistillBatchReport, String> {
    let mut report = DistillBatchReport::default();
    let mut scan = DistillScan::default();
    let mut seen_canonical_dbs = std::collections::HashSet::new();

    let bound_name = server.project_db_path_buf().and_then(|p| {
        if let Ok(canon) = std::fs::canonicalize(&p) {
            seen_canonical_dbs.insert(canon);
        }
        crate::path_utils::named_project_for_db_path_in_home(&p, &server.tachi_home_dir())
    });

    // 1. The daemon's bound project DB (existing behavior).
    if server.has_project_db() {
        report.projects_scanned += 1;
        distill_one_project(
            server,
            DistillTarget::Explicit(None),
            derive_project_label(server.project_db_path_buf().as_deref()),
            run_consolidate,
            &mut report,
            &mut scan,
        )
        .await;
    }

    // 2. Every other named-project DB in the manifest.
    let home_dir = server.tachi_home_dir();
    for (name, current_leaf) in
        crate::path_utils::list_named_projects_for_distill_cli_in_home(&home_dir)
    {
        if name.eq_ignore_ascii_case("wiki") {
            continue; // wiki has its own curation path
        }
        if bound_name
            .as_deref()
            .is_some_and(|bound| bound.eq_ignore_ascii_case(&name))
        {
            continue; // already handled as the bound project above
        }
        if current_leaf.is_some_and(|path| !seen_canonical_dbs.insert(path)) {
            continue;
        }
        report.projects_scanned += 1;
        // Best-effort per project: a failure on one must not abort the rest.
        distill_one_project(
            server,
            DistillTarget::Explicit(Some(&name)),
            name.clone(),
            run_consolidate,
            &mut report,
            &mut scan,
        )
        .await;
    }

    // Opportunistically prune stale foundry-runs subdirs once per run.
    let _ = server.llm_recorder.cleanup_expired();

    Ok(report)
}

pub(crate) async fn run_background_batch_distill(
    server: &MemoryServer,
) -> Result<(DistillBatchReport, DistillScan), String> {
    // The pinned store also reloads manifest policy at the point of use,
    // including after each asynchronous model call. Keep those checks and
    // the writes they authorize together on the blocking worker.
    let server = server.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(distill_background_targets(&server)))
        .await
        .map_err(|e| format!("daily distill worker failed: {e}"))?
}

async fn distill_background_targets(
    server: &MemoryServer,
) -> Result<(DistillBatchReport, DistillScan), String> {
    let round = crate::server_methods::BackgroundRound::for_server(server)?;
    let mut report = DistillBatchReport::default();
    let mut scan = DistillScan::default();
    let mut targets = Vec::new();
    if let Some(path) = server.project_db_path_buf() {
        let selected = round.configured(&path).and_then(|mut binding| {
            round.reverse_named(&mut binding)?;
            Ok(binding)
        });
        targets.push((derive_project_label(Some(&path)), selected));
    }
    for name in crate::path_utils::background_named_project_names(&round.paths) {
        if name.eq_ignore_ascii_case("wiki") {
            continue;
        }
        match round.named(&name) {
            Ok(Some(binding)) => targets.push((name, Ok(binding))),
            Ok(None) => (),
            Err(error) => report.errors.push(format!("{name}: {error}")),
        }
    }
    let mut seen = std::collections::HashSet::new();
    for (label, result) in targets {
        match result {
            Ok(binding) if seen.insert(binding.db.identity.clone()) => {
                report.projects_scanned += 1;
                distill_one_project(
                    server,
                    DistillTarget::Background(&binding),
                    label,
                    true,
                    &mut report,
                    &mut scan,
                )
                .await;
            }
            Ok(_) => (),
            Err(error) => report.errors.push(format!("{label}: {error}")),
        }
    }
    let _ = server.llm_recorder.cleanup_expired();
    Ok((report, scan))
}

impl DistillScan {
    pub(crate) fn marker(&self, report: &DistillBatchReport) -> serde_json::Value {
        let outcome = match (report.errors.is_empty(), report.groups_distilled) {
            (false, 0) => DistillOutcome::Error,
            (false, _) => DistillOutcome::Partial,
            (true, 0) if report.projects_scanned == 0 => DistillOutcome::NoTargets,
            (true, 0) if self.eligible_groups == 0 => DistillOutcome::NoEligibleGroups,
            (true, 0) => DistillOutcome::Skipped,
            (true, _) => DistillOutcome::Distilled,
        };
        json!({
            "ts": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            "outcome": outcome,
            "projects_scanned": report.projects_scanned,
            "batches_dispatched": report.batches_dispatched,
            "scan": self,
            "groups_distilled": report.groups_distilled,
            "groups_skipped": report.groups_skipped,
            "fallback_used": report.fallback_used,
            "errors": report.errors.len(),
        })
    }
}

/// Record per-store failures so an independent project can still run.
async fn distill_one_project(
    server: &MemoryServer,
    project: DistillTarget<'_>,
    project_label: String,
    run_consolidate: bool,
    report: &mut DistillBatchReport,
    scan: &mut DistillScan,
) {
    let mut candidates = match collect_candidate_groups(server, project, scan) {
        Ok(candidates) => candidates,
        Err(err) => {
            report
                .errors
                .push(format!("collect candidates [{project_label}]: {err}"));
            return;
        }
    };
    if candidates.is_empty() {
        return;
    }

    // Consolidation can archive sources. Reject a whole topic before that
    // mutation or any partitioning could separate a correction from its case.
    let mut manifest: Vec<SourceManifestEntry> = Vec::new();
    let backend = resolve_distill_backend();
    candidates.retain(|group| {
        let Err(reason) = group.validate_evidence() else {
            return true;
        };
        report.groups_skipped += 1;
        // Retained evidence is an intentional skip, not a provider failure.
        tracing::info!(group = %group.group_id, %reason, "Skipping partial evidence");
        manifest.push(SourceManifestEntry {
            group_id: group.group_id.clone(),
            path_prefix: group.path_prefix.clone(),
            coherence_key: group.coherence_key.clone(),
            source_memory_ids: group.entries.iter().map(|e| e.id.clone()).collect(),
            written_memory_id: None,
            backend: backend.as_str(),
            fallback_used: false,
            skip_reason: Some(reason),
        });
        false
    });

    if run_consolidate {
        match consolidate_duplicate_candidates(server, project, &mut candidates) {
            Ok(count) => report.consolidated += count,
            Err(error) => {
                report
                    .errors
                    .push(format!("consolidate [{project_label}]: {error}"));
                return;
            }
        }
    }

    let batch_run_id = format!(
        "{}-{}",
        memcore::time_compat::compact_naked(jiff::Timestamp::now()),
        &uuid::Uuid::new_v4().to_string()[..8]
    );
    let runs_root = server
        .llm_recorder
        .runs_dir()
        .join("distill")
        .join(&project_label)
        .join(&batch_run_id);
    let _ = std::fs::create_dir_all(&runs_root);

    let batch_size = resolve_batch_size();

    let batches = plan_daily_distill_batches(candidates, batch_size);
    for (chunk_idx, chunk) in batches.iter().enumerate() {
        let result = match backend {
            DistillBackend::ClaudeCli => {
                process_claude_batch(
                    server,
                    chunk,
                    chunk_idx,
                    &project_label,
                    &batch_run_id,
                    report,
                    &mut manifest,
                    project,
                )
                .await
            }
            DistillBackend::RawApi => {
                process_api_batch(
                    server,
                    chunk,
                    chunk_idx,
                    report,
                    &mut manifest,
                    &batch_run_id,
                    project,
                )
                .await
            }
        };
        if let Err(error) = result {
            report
                .errors
                .push(format!("distill [{project_label}]: {error}"));
            break;
        }
    }

    // Best-effort: write the audit manifest without failing the distill run.
    let manifest_path = runs_root.join("source_manifest.json");
    match serde_json::to_string_pretty(&json!({
        "batch_run_id": batch_run_id,
        "project": project_label,
        "backend": backend.as_str(),
        "batch_size": batch_size,
        "generated_at": memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
        "report": &*report,
        "groups": manifest,
    })) {
        Ok(body) => {
            if let Err(err) =
                crate::utils::write_owner_only_file_atomic(&manifest_path, body.as_bytes())
            {
                tracing::warn!(
                    "failed to write distill source manifest {}: {err}",
                    manifest_path.display()
                );
            }
        }
        Err(err) => tracing::warn!("failed to serialize distill source manifest: {err}"),
    }
}

async fn process_claude_batch(
    server: &MemoryServer,
    chunk: &[CandidateGroup],
    chunk_idx: usize,
    project_label: &str,
    batch_run_id: &str,
    report: &mut DistillBatchReport,
    manifest: &mut Vec<SourceManifestEntry>,
    project: DistillTarget<'_>,
) -> Result<(), String> {
    project.recheck()?;
    report.batches_dispatched += 1;
    let label = format!("distill-{}-b{}", project_label, chunk_idx);
    let call_result = match build_batch_prompt(chunk) {
        Ok(prompt) => call_claude_batch(server, &label, &prompt, chunk).await,
        Err(error) => Err(error),
    };
    match call_result {
        Ok(outcome) if outcome.invocation.completion_status() == CompletionStatusV1::Truncated => {
            report.errors.push(format!(
                "claude batch {chunk_idx}: llm_output_truncated; rejecting incomplete output"
            ));
            for group in chunk {
                fallback_one_group(server, group, batch_run_id, report, manifest, project).await?;
            }
        }
        Ok(outcome) => match parse_distill_response(&outcome.text) {
            Ok(per_group) => {
                apply_parsed_groups(
                    server,
                    chunk,
                    &per_group,
                    &outcome.invocation,
                    batch_run_id,
                    DistillBackend::ClaudeCli,
                    false,
                    report,
                    manifest,
                    project,
                )
                .await?;
            }
            Err(err) => {
                report
                    .errors
                    .push(format!("parse claude batch {chunk_idx}: {err}"));
                for group in chunk {
                    fallback_one_group(server, group, batch_run_id, report, manifest, project)
                        .await?;
                }
            }
        },
        Err(err) => {
            report
                .errors
                .push(format!("claude batch {chunk_idx}: {err}"));
            for group in chunk {
                fallback_one_group(server, group, batch_run_id, report, manifest, project).await?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn process_api_batch<'a>(
    server: &MemoryServer,
    chunk: &[CandidateGroup],
    chunk_idx: usize,
    report: &mut DistillBatchReport,
    manifest: &mut Vec<SourceManifestEntry>,
    batch_run_id: &str,
    project: impl Into<DistillTarget<'a>>,
) -> Result<(), String> {
    let project = project.into();
    let mut pending: Vec<(&[CandidateGroup], usize)> = vec![(chunk, 0)];
    let max_depth = 8;
    while let Some((batch, depth)) = pending.pop() {
        if batch.is_empty() {
            continue;
        }
        project.recheck()?;
        report.batches_dispatched += 1;
        match call_api_batch_distill(&server.llm, batch).await {
            Ok(raw) if raw.invocation.completion_status() == CompletionStatusV1::Truncated => {
                let err = "llm_output_truncated";
                report.errors.push(format!(
                    "api batch {chunk_idx}: {err}; rejecting incomplete output"
                ));
                for group in batch {
                    fallback_one_group(server, group, batch_run_id, report, manifest, project)
                        .await?;
                }
            }
            Ok(raw) => match parse_distill_response(&raw.value) {
                Ok(per_group) => {
                    apply_parsed_groups(
                        server,
                        batch,
                        &per_group,
                        &raw.invocation,
                        batch_run_id,
                        DistillBackend::RawApi,
                        false,
                        report,
                        manifest,
                        project,
                    )
                    .await?;
                }
                Err(err) if batch.len() > 1 && depth < max_depth => {
                    report.errors.push(format!(
                        "parse api batch {chunk_idx} ({} groups): {err}; splitting",
                        batch.len()
                    ));
                    let mid = batch.len() / 2;
                    pending.push((&batch[mid..], depth + 1));
                    pending.push((&batch[..mid], depth + 1));
                }
                Err(err) => {
                    report
                        .errors
                        .push(format!("parse api batch {chunk_idx}: {err}"));
                    for group in batch {
                        fallback_one_group(server, group, batch_run_id, report, manifest, project)
                            .await?;
                    }
                }
            },
            Err(err) if batch.len() > 1 && depth < max_depth => {
                report.errors.push(format!(
                    "api batch {chunk_idx} ({} groups): {err}; splitting",
                    batch.len()
                ));
                let mid = batch.len() / 2;
                pending.push((&batch[mid..], depth + 1));
                pending.push((&batch[..mid], depth + 1));
            }
            Err(err) => {
                report.errors.push(format!("api batch {chunk_idx}: {err}"));
                for group in batch {
                    fallback_one_group(server, group, batch_run_id, report, manifest, project)
                        .await?;
                }
            }
        }
    }
    Ok(())
}

async fn apply_parsed_groups(
    server: &MemoryServer,
    chunk: &[CandidateGroup],
    per_group: &HashMap<String, GroupPayload>,
    invocation: &PersistedModelInvocationReceiptV1,
    batch_run_id: &str,
    backend: DistillBackend,
    fallback_used: bool,
    report: &mut DistillBatchReport,
    manifest: &mut Vec<SourceManifestEntry>,
    project: DistillTarget<'_>,
) -> Result<(), String> {
    let backend_label = backend.as_str();
    for group in chunk {
        let item = per_group.get(&group.group_id);
        match item {
            Some(payload) if !payload.text.trim().is_empty() => {
                match persist_distill_memory_with_receipt(
                    server,
                    group,
                    payload,
                    invocation,
                    batch_run_id,
                    backend_label,
                    fallback_used,
                    project,
                ) {
                    Ok(id) => {
                        report.groups_distilled += 1;
                        if fallback_used {
                            report.fallback_used += 1;
                        }
                        manifest.push(SourceManifestEntry {
                            group_id: group.group_id.clone(),
                            path_prefix: group.path_prefix.clone(),
                            coherence_key: group.coherence_key.clone(),
                            source_memory_ids: group.entries.iter().map(|e| e.id.clone()).collect(),
                            written_memory_id: Some(id),
                            backend: backend_label,
                            fallback_used,
                            skip_reason: None,
                        });
                    }
                    Err(err) => {
                        project.record_store_error(
                            report,
                            format!("persist {}: {err}", group.group_id),
                        )?;
                    }
                }
            }
            Some(payload) => {
                report.groups_skipped += 1;
                manifest.push(SourceManifestEntry {
                    group_id: group.group_id.clone(),
                    path_prefix: group.path_prefix.clone(),
                    coherence_key: group.coherence_key.clone(),
                    source_memory_ids: group.entries.iter().map(|e| e.id.clone()).collect(),
                    written_memory_id: None,
                    backend: backend_label,
                    fallback_used,
                    skip_reason: Some(
                        payload
                            .skip_reason
                            .clone()
                            .unwrap_or_else(|| "empty_text".to_string()),
                    ),
                });
            }
            None => {
                fallback_one_group(server, group, batch_run_id, report, manifest, project).await?;
            }
        }
    }
    Ok(())
}

/// Run the daily distill batch through the API recorder. The run-directory
/// artifact contract (`prompt.md`/`result.md`/`status.json`) is preserved,
/// since the path goes through `LlmCallRecorder::record_call_with_receipt`. The
/// `call_claude_batch` name and `claude_cli` selector are retained for
/// compatibility, but this path invokes `call_distill_llm` only and never a
/// Claude subprocess.
pub(crate) async fn call_claude_batch(
    server: &MemoryServer,
    label: &str,
    prompt: &str,
    chunk: &[CandidateGroup],
) -> Result<tachi_llm::llm_recorder::RecordedCallWithReceipt, String> {
    let llm = server.llm.clone();
    let user_payload = build_batch_user_payload(chunk)?;
    let max_tokens = batch_max_tokens(chunk.len());
    server
        .llm_recorder
        .record_call_with_receipt(label, prompt, move || async move {
            llm.call_distill_llm_with_receipt(
                DISTILL_DAILY_SYSTEM_PROMPT,
                &user_payload,
                None,
                0.3,
                max_tokens,
            )
            .await
        })
        .await
}

async fn call_api_batch_distill(
    llm: &LlmClient,
    groups: &[CandidateGroup],
) -> Result<Generated<String>, String> {
    let user = build_batch_user_payload(groups)?;
    let max_tokens = batch_max_tokens(groups.len());
    llm.call_distill_llm_with_receipt(DISTILL_DAILY_SYSTEM_PROMPT, &user, None, 0.3, max_tokens)
        .await
}

fn batch_max_tokens(group_count: usize) -> u32 {
    let estimated = group_count.saturating_mul(1200).saturating_add(1024);
    estimated.clamp(4096, 8192) as u32
}

async fn fallback_one_group(
    server: &MemoryServer,
    group: &CandidateGroup,
    batch_run_id: &str,
    report: &mut DistillBatchReport,
    manifest: &mut Vec<SourceManifestEntry>,
    project: DistillTarget<'_>,
) -> Result<(), String> {
    project.recheck()?;
    match fallback_distill_with_receipt(&server.llm, group).await {
        Ok(generated) => {
            match persist_distill_memory_with_receipt(
                server,
                group,
                &generated.value,
                &generated.invocation,
                batch_run_id,
                "raw_api",
                true,
                project,
            ) {
                Ok(id) => {
                    report.groups_distilled += 1;
                    report.fallback_used += 1;
                    manifest.push(SourceManifestEntry {
                        group_id: group.group_id.clone(),
                        path_prefix: group.path_prefix.clone(),
                        coherence_key: group.coherence_key.clone(),
                        source_memory_ids: group.entries.iter().map(|e| e.id.clone()).collect(),
                        written_memory_id: Some(id),
                        backend: "raw_api",
                        fallback_used: true,
                        skip_reason: None,
                    });
                }
                Err(err) => {
                    project.record_store_error(
                        report,
                        format!("persist fallback {}: {err}", group.group_id),
                    )?;
                }
            }
        }
        Err(err) => {
            report.groups_skipped += 1;
            report
                .errors
                .push(format!("fallback {}: {err}", group.group_id));
            manifest.push(SourceManifestEntry {
                group_id: group.group_id.clone(),
                path_prefix: group.path_prefix.clone(),
                coherence_key: group.coherence_key.clone(),
                source_memory_ids: group.entries.iter().map(|e| e.id.clone()).collect(),
                written_memory_id: None,
                backend: "raw_api",
                fallback_used: true,
                skip_reason: Some(err),
            });
        }
    }
    Ok(())
}

async fn fallback_distill_with_receipt(
    llm: &LlmClient,
    group: &CandidateGroup,
) -> Result<Generated<GroupPayload>, String> {
    // A shorter fallback envelope cannot override a refused single-group input.
    build_batch_user_payload(std::slice::from_ref(group))?;
    let user = build_fallback_user_payload(group)?;
    let response = llm
        .call_distill_llm_with_receipt(DISTILL_DAILY_SYSTEM_PROMPT_SINGLE, &user, None, 0.4, 2048)
        .await?;
    if response.invocation.completion_status() == CompletionStatusV1::Truncated {
        return Err("llm_output_truncated".to_string());
    }
    let text = response.value.trim().to_string();
    if text.is_empty() {
        return Err("fallback llm returned empty text".to_string());
    }
    let summary: String = text.chars().take(120).collect();
    let mut keywords = Vec::new();
    for entry in &group.entries {
        keywords.extend(
            entry
                .keywords
                .iter()
                .filter(|keyword| !keyword.trim().is_empty())
                .cloned(),
        );
    }
    keywords.sort();
    keywords.dedup();
    keywords.truncate(12);
    Ok(Generated {
        value: GroupPayload {
            summary,
            text,
            keywords,
            skip_reason: None,
        },
        invocation: response.invocation,
    })
}

fn derive_project_label(db_path: Option<&Path>) -> String {
    db_path
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or("project")
        .to_owned()
}

#[cfg(test)]
mod env_drift_tests {
    use super::*;
    use crate::test_support::EnvRestore;

    #[tokio::test]
    // The process-global TACHI_HOME override must remain serialized through
    // the awaited distill operation.
    #[allow(clippy::await_holding_lock)]
    async fn daily_distill_enumerates_server_home_after_environment_drift() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let project_root = crate::utils::find_project_git_root().expect("test project root");
        let project_name = crate::path_utils::plan_c_dir_name_from_root(&project_root)
            .expect("test project identity");
        let (server, _project_db) = crate::tests::make_server_with_project_fixture(&project_name);
        crate::tests::create_named_project_db(&server.tachi_home_dir(), "fixture-distill");
        let ambient_home = tempfile::tempdir().expect("ambient home");
        let ambient_db =
            crate::tests::create_named_project_db(ambient_home.path(), "ambient-distill");
        std::fs::write(&ambient_db, b"not a SQLite database").expect("corrupt ambient project DB");
        let _ambient_home = EnvRestore::set_path("TACHI_HOME", ambient_home.path());

        let report = run_daily_batch_distill_with_options(&server, false)
            .await
            .expect("daily distill after environment drift");

        assert_eq!(report.projects_scanned, 2);
        assert!(
            report.errors.is_empty(),
            "ambient project must not be scanned: {:?}",
            report.errors
        );
    }
}
