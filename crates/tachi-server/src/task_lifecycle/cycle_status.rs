use super::*;

const AUTHORITY_ORDER: &[&str] = &[
    "github_active_state",
    "linked_docs_specs",
    "verification_evidence",
    "runtime_artifacts",
    "memory_checkpoints",
    "wiki_distillation",
];

pub(crate) async fn handle_task_cycle_status(
    server: &MemoryServer,
    params: &TachiTaskParams,
) -> Result<String, String> {
    let params = &{
        let mut p = params.clone();
        p.flow_id = ownership::normalize_flow_id(p.flow_id.as_deref());
        p
    };
    if let Some(section) = scoped_work_read_section(server, params) {
        // A project-bound reader must never fall back into the legacy reader.
        // When the exact target exists on disk as a LEGACY run directory —
        // present, not sealed, and not bound to any canonical project — the
        // legacy path would serve it; the scoped path refuses instead of
        // returning an empty partial view (#2161: outsider status on a
        // legacy flow must be UNAVAILABLE, while sealed other-project flows
        // keep the empty parity view and absent flows stay empty).
        if let Some(flow_id) = params
            .flow_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if !ownership::legacy_flow_hidden(server, Some(flow_id))? {
                if let Ok(dir) = crate::task_lifecycle::run_dir_for_flow_id(flow_id) {
                    if dir.is_dir() && ownership::seal_exists(&dir) == Some(false) {
                        return Err(ownership::UNAVAILABLE_MESSAGE.to_string());
                    }
                }
            }
        }
        return serde_json::to_string(&json!({"work_read_model":section,"flow_id":params.flow_id,
            "authority_order":AUTHORITY_ORDER,"runtime_artifacts":{"state":"unavailable"}}))
        .map_err(|e| e.to_string());
    }
    let started = std::time::Instant::now();
    let requested_issue_ref = normalize_optional_issue_ref(params.issue_ref.as_deref());
    let requested_pr_ref = normalize_optional_pr_ref(params.pr_ref.as_deref());
    let flow_id = params
        .flow_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .or_else(|| {
            find_flow_by_refs(requested_issue_ref.as_deref(), requested_pr_ref.as_deref()).ok()
        });
    if flow_id.is_none() && requested_issue_ref.is_none() && requested_pr_ref.is_none() {
        return Err(
            "status lifecycle view requires flow_id, issue_ref='owner/repo#123', or pr_ref='owner/repo#123' / GitHub PR URL"
                .to_string(),
        );
    }

    let run_dir = flow_id.as_deref().map(run_dir_for_flow_id).transpose()?;
    let mut hidden = ownership::legacy_flow_hidden(server, flow_id.as_deref())?;
    let status = if hidden {
        None
    } else {
        match run_dir
            .as_ref()
            .map(|dir| read_json_file(&dir.join("status.json")))
            .transpose()
        {
            Err(error) if error == crate::claims_ops::project_ownership::UNAVAILABLE => {
                hidden = true;
                None
            }
            other => other?.flatten(),
        }
    }
    .unwrap_or_else(|| json!({}));
    let readable_dir = run_dir.as_ref().filter(|_| !hidden);
    let after_local = started.elapsed();
    let verification = flow_id
        .as_deref()
        .filter(|_| !hidden)
        .map(crate::verify_ops::read_verification_ledger)
        .transpose()?
        .flatten();
    let verification_snapshot =
        verification_snapshot(server, flow_id.as_deref(), verification.as_ref())?;
    let verification_verdict = verification_snapshot
        .as_ref()
        .map(|gate| gate.verdict.as_str());
    let close_loop = readable_dir
        .map(|dir| read_json_file(&dir.join("close_loop.json")))
        .transpose()?
        .flatten();
    let release_note_present = readable_dir.is_some_and(|dir| dir.join("release_note.md").exists());
    let events = readable_dir
        .map(|dir| read_events(&dir.join("events.jsonl")))
        .transpose()?
        .unwrap_or_default();

    let issue_ref = status_issue_ref(&status).or(requested_issue_ref.clone());
    let pr_ref = status_pr_ref(&status).or(requested_pr_ref.clone());
    // #1693: the shared CurrentTruth→WorkReadModel projection over the
    // EXACT requested work identity — the resolved issue/pr refs (flow
    // record refs first, caller refs second, the pre-existing status
    // resolution) under the existing status auth policy. The projection
    // renders only those work items (plus an admitted explicit link), so
    // unrelated same-repo or foreign work never appears.
    let projection_read_at = memcore::time_compat::micros_utc_offset(jiff::Timestamp::now());
    let work_read_model = task_work_read_section(
        server,
        &status_bound_work(issue_ref.as_deref(), pr_ref.as_deref()),
        &projection_read_at,
    );
    let (issue_snapshot, issue_warning) = maybe_issue_snapshot(
        server,
        params,
        flow_id.as_deref(),
        issue_ref.as_deref(),
        &status,
    )
    .await;
    let live_pr_ref = pr_live_read_ref(
        flow_id.as_deref(),
        pr_ref.as_deref(),
        requested_pr_ref.as_deref(),
    );
    let (pr_snapshot, pr_warning) = maybe_pr_snapshot(server, live_pr_ref, &status).await;
    let pr_read_live = live_pr_ref.is_some() && pr_warning.is_none();
    let after_github = started.elapsed();

    let mut linked_docs = params.doc_paths.clone();
    let mut linked_specs = params.spec_paths.clone();
    linked_docs.extend(string_array_field(&status, "doc_paths"));
    linked_specs.extend(string_array_field(&status, "spec_paths"));
    if let Some(github) = status.get("github") {
        linked_docs.extend(string_array_field(github, "doc_paths"));
        linked_specs.extend(string_array_field(github, "spec_paths"));
    }
    if let Some(issue) = issue_snapshot.as_ref() {
        linked_docs.extend(string_array_field(issue, "doc_paths"));
        linked_specs.extend(string_array_field(issue, "spec_paths"));
    }
    dedupe_strings(&mut linked_docs);
    dedupe_strings(&mut linked_specs);

    let artifacts = artifacts_json(
        run_dir.as_ref(),
        verification.as_ref(),
        close_loop.as_ref(),
        hidden,
    );
    let verification_head = verification_snapshot
        .as_ref()
        .and_then(|gate| gate.expected_head.as_deref());
    // A live read supersedes the cached flow snapshot: nothing refreshes that
    // cache since `link_pr`/`pr_status` were removed.
    let pr_head = if pr_read_live {
        pr_snapshot
            .as_ref()
            .and_then(|pr| pr.get("head_sha"))
            .and_then(Value::as_str)
    } else {
        status_github_str(&status, "head_sha")
    };
    let merge_state = if pr_read_live {
        pr_snapshot
            .as_ref()
            .and_then(|pr| live_merge_state(pr, verification_head))
    } else {
        // A recorded merge is terminal. Readiness can change after a push or
        // check update, so a cached ready gate cannot authorize current work.
        status_github_string(&status, "merge_state")
            .or_else(|| {
                pr_snapshot
                    .as_ref()
                    .and_then(|pr| live_merge_state(pr, verification_head))
            })
            .filter(|state| state == "merged")
    };
    let stage = infer_cycle_stage(
        &status,
        issue_ref.as_deref(),
        pr_ref.as_deref(),
        verification_verdict,
        release_note_present,
        close_loop.as_ref(),
    );
    let drift = spec_drift(
        flow_id.as_deref(),
        requested_issue_ref.as_deref(),
        requested_pr_ref.as_deref(),
        issue_ref.as_deref(),
        pr_ref.as_deref(),
        &linked_docs,
        &linked_specs,
        verification_verdict,
        verification_head,
        pr_head,
        verification.as_ref(),
        release_note_present,
        close_loop.as_ref(),
        merge_state.as_deref(),
    );
    let warnings = [issue_warning, pr_warning]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let next_action = next_action(
        issue_ref.as_deref(),
        pr_ref.as_deref(),
        &linked_docs,
        &linked_specs,
        verification_verdict,
        merge_state.as_deref(),
    );
    let github_read_attempted = (flow_id.is_none()
        && (params.issue_ref.is_some() || params.pr_ref.is_some()))
        || (flow_id.is_some() && live_pr_ref.is_some());

    let response = json!({
        "ok": true,
        "action": "status",
        "cycle_id": flow_id.clone(),
        "flow_id": flow_id.clone(),
        "stage": stage,
        "state": status.get("state").cloned().unwrap_or(Value::Null),
        "issue_ref": issue_ref.clone(),
        "pr_ref": pr_ref.clone(),
        "linked_docs": linked_docs.clone(),
        "linked_specs": linked_specs.clone(),
        "contract_refs": {
            "docs": linked_docs.clone(),
            "specs": linked_specs.clone(),
            "authority": "linked_docs_specs",
        },
        "authority_order": AUTHORITY_ORDER,
        "github": {
            "cached": status.get("github").cloned().unwrap_or(Value::Null),
            "issue_snapshot": issue_snapshot,
            "pr_snapshot": pr_snapshot,
            "merge_state": merge_state,
        },
        "verification": verification,
        "verification_verdict": verification_verdict,
        "artifacts": artifacts,
        "events": events,
        "spec_drift": drift,
        "warnings": warnings,
        "next_action": next_action,
        // #1693 Phase 1: the shared CurrentTruth projection. Its production
        // refresh path was retired with `gh_ops`, so it reports only facts
        // recorded before that removal; the derived fields above come from
        // flow artifacts plus the live read-only GitHub snapshot.
        "work_read_model": work_read_model,
        "legacy_heuristics": {
            "authority": "derived_non_authoritative",
            "fields": ["stage", "spec_drift", "next_action"],
            "work_read_model_refresh": "retired_with_gh_ops",
        },
        "source": {
            "flow_artifacts": run_dir.as_ref().map(|dir| dir.display().to_string()),
            "read_only": true,
            "github_read": github_read_attempted,
        },
        // #925: phase timings so agents can tell local ledger vs GitHub enrichment cost.
        "timing_ms": {
            "local_artifacts": after_local.as_millis() as u64,
            "github_enrichment": after_github.saturating_sub(after_local).as_millis() as u64,
            "total": started.elapsed().as_millis() as u64,
        },
    });
    // #1693 compact status: `compact=true` keeps the whitelisted presence
    // assertions (identifiers, revision/freshness, state, blockers,
    // evidence references) and omits whole content — GitHub snapshot
    // bodies and the raw event replay are dropped whole, never truncated.
    // `compact=false` or omitted keeps the existing full shape.
    let response = if params.compact.unwrap_or(false) {
        compact_status_receipt(response)
    } else {
        response
    };
    serde_json::to_string(&response).map_err(|e| format!("serialize status lifecycle view: {e}"))
}

/// #1693 compact status receipt: derive the compact shape from the full
/// response (single source of truth). Whitelist classes kept: identifiers
/// (`flow_id`/`issue_ref`/`pr_ref`/snapshot identity), revision/freshness
/// (`work_read_model` revisions + posture, `verification_verdict`), state
/// (`stage`/`state`/`merge_state`/`github.cached`), blockers
/// (`spec_drift`/`warnings`), and evidence references (`artifacts` paths,
/// `verification` item ids). Omitted WHOLE (never truncated): GitHub
/// snapshot `body`/comment content and the raw `events` replay. The
/// canonical `work_read_model` section and the derived-heuristic markers
/// stay so compact output cannot masquerade as unmarked authority.
fn compact_status_receipt(full: Value) -> Value {
    let mut compact = full;
    if let Some(github) = compact.get_mut("github").and_then(Value::as_object_mut) {
        // Null (no snapshot) stays null exactly; a missing key stays
        // missing; a malformed non-object shape renders typed unknown.
        if let Some(issue) = github.remove("issue_snapshot") {
            github.insert(
                "issue_snapshot".to_string(),
                compact_issue_snapshot_value(&issue),
            );
        }
        if let Some(pr) = github.remove("pr_snapshot") {
            github.insert("pr_snapshot".to_string(), compact_pr_snapshot_value(&pr));
        }
        // The cached flow `status.json` GitHub block is whitelisted to its
        // wired decision fields — the intake-persisted automation plan's
        // body-derived risk `evidence` snippets are omitted WHOLE.
        if let Some(cached) = github.remove("cached") {
            github.insert("cached".to_string(), compact_cached_github_value(&cached));
        }
    }
    if let Some(object) = compact.as_object_mut() {
        // The raw event replay is whole content, not a presence
        // assertion — omitted entirely, never truncated.
        object.remove("events");
    }
    compact
}

fn normalize_optional_issue_ref(raw: Option<&str>) -> Option<String> {
    raw.and_then(|value| parse_issue_ref(value, None))
        .map(|target| format!("{}#{}", target.repo, target.number))
}

fn normalize_optional_pr_ref(raw: Option<&str>) -> Option<String> {
    raw.and_then(parse_pr_ref)
        .map(|target| format!("{}#{}", target.repo, target.number))
}

fn find_flow_by_refs(issue_ref: Option<&str>, pr_ref: Option<&str>) -> Result<String, String> {
    let runs_root = crate::task_lifecycle::flow_runs_root();
    let read_dir = std::fs::read_dir(&runs_root)
        .map_err(|e| format!("read runs root {}: {e}", runs_root.display()))?;
    let mut matches = Vec::new();
    for entry in read_dir.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if !ownership::legacy_read_allowed(&dir) {
            continue;
        }
        let Some(status) = read_json_file(&dir.join("status.json"))? else {
            continue;
        };
        let status_issue = status_issue_ref(&status);
        let status_pr = status_pr_ref(&status);
        let issue_matches = issue_ref
            .zip(status_issue.as_deref())
            .is_some_and(|(requested, current)| requested == current);
        let pr_matches = pr_ref
            .zip(status_pr.as_deref())
            .is_some_and(|(requested, current)| requested == current);
        if !issue_matches && !pr_matches {
            continue;
        }
        let modified = dir
            .join("status.json")
            .metadata()
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        matches.push((modified, entry.file_name().to_string_lossy().to_string()));
    }
    matches.sort_by_key(|b| std::cmp::Reverse(b.0));
    matches
        .into_iter()
        .next()
        .map(|(_, flow_id)| flow_id)
        .ok_or_else(|| "no matching local flow".to_string())
}

fn status_issue_ref(status: &Value) -> Option<String> {
    status_string(status, "issue_ref")
        .or_else(|| status_github_string(status, "issue_ref"))
        .or_else(|| {
            let github = status.get("github")?;
            let repo = github.get("repo").and_then(Value::as_str)?;
            let number = github.get("issue_number").and_then(Value::as_u64)?;
            Some(format!("{repo}#{number}"))
        })
}

fn status_pr_ref(status: &Value) -> Option<String> {
    status_string(status, "pr_ref")
        .or_else(|| status_github_string(status, "pr_ref"))
        .or_else(|| {
            let github = status.get("github")?;
            let repo = github.get("repo").and_then(Value::as_str)?;
            let number = github.get("pr_number").and_then(Value::as_u64)?;
            Some(format!("{repo}#{number}"))
        })
}

fn status_github_string(status: &Value, key: &str) -> Option<String> {
    status_github_str(status, key).map(str::to_string)
}

fn status_github_str<'a>(status: &'a Value, key: &str) -> Option<&'a str> {
    status
        .get("github")
        .and_then(|github| github.get(key))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

async fn maybe_issue_snapshot(
    server: &MemoryServer,
    params: &TachiTaskParams,
    flow_id: Option<&str>,
    issue_ref: Option<&str>,
    status: &Value,
) -> (Option<Value>, Option<String>) {
    if flow_id.is_some() {
        return (cached_issue_snapshot(status), None);
    }
    let Some(target) = issue_ref.and_then(|value| parse_issue_ref(value, None)) else {
        return (cached_issue_snapshot(status), None);
    };
    match read_issue_snapshot(server, &target, params).await {
        Ok(issue) => (Some(issue_to_json(&issue)), None),
        Err(err) => (
            cached_issue_snapshot(status),
            Some(format!("github_issue_read_failed: {err}")),
        ),
    }
}

/// Which PR ref, if any, to read live. Nothing refreshes a bound flow's
/// cached snapshot since `link_pr`/`pr_status` were removed, so a PR the
/// caller names explicitly is read live; the cache is only the fallback when
/// that read fails or no PR was requested. A requested PR that differs from
/// the flow's bound PR is not read: its state must not stand in for the
/// bound PR's gate (`spec_drift` reports the mismatch).
fn pr_live_read_ref<'a>(
    flow_id: Option<&str>,
    pr_ref: Option<&'a str>,
    requested_pr_ref: Option<&'a str>,
) -> Option<&'a str> {
    match flow_id {
        None => pr_ref,
        Some(_) => requested_pr_ref
            .filter(|requested| pr_ref.is_some_and(|bound| same_pr(bound, requested))),
    }
}

fn same_pr(left: &str, right: &str) -> bool {
    match (parse_pr_ref(left), parse_pr_ref(right)) {
        (Some(left), Some(right)) => {
            left.repo.eq_ignore_ascii_case(&right.repo) && left.number == right.number
        }
        _ => left == right,
    }
}

/// Merge state derived from a PR snapshot: merged, or ready when GitHub's
/// complete gate is clean (not a draft, `mergeStateStatus` CLEAN, which covers
/// required reviews and checks) at the head the verification gate checked.
fn live_merge_state(pr: &Value, verification_head: Option<&str>) -> Option<String> {
    let field = |key: &str| pr.get(key).and_then(Value::as_str);
    match field("state")?.to_ascii_uppercase().as_str() {
        "MERGED" => Some("merged".to_string()),
        "OPEN"
            if pr.get("is_draft").and_then(Value::as_bool) == Some(false)
                && field("merge_state_status") == Some("CLEAN")
                && field("mergeable") == Some("MERGEABLE")
                && verification_head.is_none_or(|head| field("head_sha") == Some(head)) =>
        {
            Some("ready".to_string())
        }
        _ => None,
    }
}

async fn maybe_pr_snapshot(
    server: &MemoryServer,
    live_pr_ref: Option<&str>,
    status: &Value,
) -> (Option<Value>, Option<String>) {
    let Some(target) = live_pr_ref.and_then(parse_pr_ref) else {
        return (cached_pr_snapshot(status), None);
    };
    match read_pr_snapshot(server, &target).await {
        Ok(pr) => (Some(pr_to_json(&pr)), None),
        Err(err) => (
            cached_pr_snapshot(status),
            Some(format!("github_pr_read_failed: {err}")),
        ),
    }
}

fn cached_issue_snapshot(status: &Value) -> Option<Value> {
    let github = status.get("github")?;
    let repo = github.get("repo").and_then(Value::as_str)?;
    let number = github.get("issue_number").and_then(Value::as_u64)?;
    Some(json!({
        "repo": repo,
        "number": number,
        "title": github.get("issue_title").cloned().unwrap_or(Value::Null),
        "state": github.get("issue_state").cloned().unwrap_or(Value::Null),
        "url": github.get("issue_url").cloned().unwrap_or_else(|| json!(format!("https://github.com/{repo}/issues/{number}"))),
        "labels": github.get("labels").cloned().unwrap_or_else(|| json!([])),
        "doc_paths": github.get("doc_paths").cloned().unwrap_or_else(|| json!([])),
        "spec_paths": github.get("spec_paths").cloned().unwrap_or_else(|| json!([])),
        "source": "flow_status",
    }))
}

fn cached_pr_snapshot(status: &Value) -> Option<Value> {
    let github = status.get("github")?;
    let repo = github.get("repo").and_then(Value::as_str)?;
    let number = github.get("pr_number").and_then(Value::as_u64)?;
    Some(json!({
        "repo": repo,
        "number": number,
        "title": github.get("pr_title").cloned().unwrap_or(Value::Null),
        "state": github.get("pr_state").cloned().unwrap_or(Value::Null),
        "url": github.get("pr_url").cloned().unwrap_or_else(|| json!(format!("https://github.com/{repo}/pull/{number}"))),
        "head_ref": github.get("head_ref").cloned().unwrap_or(Value::Null),
        "head_sha": github.get("head_sha").cloned().unwrap_or(Value::Null),
        "base_ref": github.get("base_ref").cloned().unwrap_or(Value::Null),
        "review_decision": github
            .get("review")
            .and_then(|review| review.get("state"))
            .cloned()
            .unwrap_or(Value::Null),
        "mergeable": github.get("mergeable").cloned().unwrap_or(Value::Null),
        "source": "flow_status",
    }))
}

fn read_events(path: &Path) -> Result<Vec<Value>, String> {
    let Some(bytes) =
        ownership::read_legacy_events(path.parent().ok_or("flow directory is missing")?)?
    else {
        return Ok(Vec::new());
    };
    let raw =
        String::from_utf8(bytes).map_err(|_| crate::claims_ops::project_ownership::UNAVAILABLE)?;
    let mut events = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(event) => events.push(event),
            Err(err) => events.push(json!({
                "kind": "event_parse_error",
                "line": idx + 1,
                "error": err.to_string(),
            })),
        }
    }
    let keep_from = events.len().saturating_sub(20);
    Ok(events.into_iter().skip(keep_from).collect())
}

fn artifacts_json(
    run_dir: Option<&PathBuf>,
    verification: Option<&Value>,
    close_loop: Option<&Value>,
    hidden: bool,
) -> Value {
    let Some(run_dir) = run_dir else {
        return json!({
            "run_dir": null,
            "instruction": null,
            "pr_handoff": null,
            "verification": verification,
            "release_note": null,
            "close_loop": close_loop,
        });
    };
    json!({
        "run_dir": run_dir.display().to_string(),
        "instruction": artifact_entry(run_dir, "instruction.md", hidden),
        "pr_handoff": artifact_entry(run_dir, "pr_handoff.md", hidden),
        "verification": artifact_entry(run_dir, "verification.json", hidden),
        "release_note": artifact_entry(run_dir, "release_note.md", hidden),
        "close_loop": artifact_entry(run_dir, "close_loop.json", hidden),
    })
}

fn artifact_entry(run_dir: &Path, file_name: &str, hidden: bool) -> Value {
    let path = run_dir.join(file_name);
    json!({
        "path": path.display().to_string(),
        "exists": !hidden && path.exists(),
    })
}

fn infer_cycle_stage(
    status: &Value,
    issue_ref: Option<&str>,
    pr_ref: Option<&str>,
    verification_verdict: Option<&str>,
    release_note_present: bool,
    close_loop: Option<&Value>,
) -> String {
    if close_loop.is_some() {
        return "closed".to_string();
    }
    if release_note_present {
        return "release".to_string();
    }
    if let Some(verdict) = verification_verdict {
        if verdict == "passed" {
            return "verified".to_string();
        }
        return "verify".to_string();
    }
    if pr_ref.is_some() {
        return "review".to_string();
    }
    status_string(status, "stage").unwrap_or_else(|| {
        if issue_ref.is_some() {
            "intake".to_string()
        } else {
            "unbound".to_string()
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn spec_drift(
    flow_id: Option<&str>,
    requested_issue_ref: Option<&str>,
    requested_pr_ref: Option<&str>,
    issue_ref: Option<&str>,
    pr_ref: Option<&str>,
    linked_docs: &[String],
    linked_specs: &[String],
    verification_verdict: Option<&str>,
    verification_head: Option<&str>,
    pr_head: Option<&str>,
    verification: Option<&Value>,
    release_note_present: bool,
    close_loop: Option<&Value>,
    merge_state: Option<&str>,
) -> Vec<Value> {
    let mut drift = Vec::new();
    if flow_id.is_none() {
        drift.push(drift_item(
            "no_local_flow",
            "No local Tachi flow was found for this issue/PR; status is based on refs and live/cached snapshots only.",
            "Run tachi_task(action='intake', issue_ref=...) to bind the work to a lifecycle flow.",
        ));
    }
    if issue_ref.is_none() {
        drift.push(drift_item(
            "missing_issue_ref",
            "Cycle has no linked GitHub issue, so requirements and acceptance criteria are not anchored.",
            "Run tachi_task(action='intake', issue_ref=...) or provide issue_ref.",
        ));
    }
    if let (Some(requested), Some(current)) = (requested_issue_ref, issue_ref) {
        if requested != current {
            drift.push(drift_item(
                "issue_ref_mismatch",
                &format!("Requested issue_ref {requested} differs from flow issue_ref {current}."),
                "Use the flow's issue_ref or start a separate flow for the requested issue.",
            ));
        }
    }
    if let (Some(requested), Some(current)) = (requested_pr_ref, pr_ref) {
        if requested != current {
            drift.push(drift_item(
                "pr_ref_mismatch",
                &format!("Requested pr_ref {requested} differs from flow pr_ref {current}."),
                "Use the flow's pr_ref or start a separate flow for the requested PR.",
            ));
        }
    }
    if linked_docs.is_empty() && linked_specs.is_empty() {
        drift.push(drift_item(
            "missing_docs_specs",
            "This status view has no linked doc_paths or spec_paths; that does not establish whether other design context is available.",
            "Review the referenced issue and applicable design sources; attach doc_paths or spec_paths required by the owning contract.",
        ));
    } else if linked_specs.is_empty() {
        drift.push(drift_item(
            "missing_linked_specs",
            "Cycle has linked docs but no explicit spec refs.",
            "Add spec_paths for contract-level behavior or confirm the linked docs are sufficient.",
        ));
    }
    if pr_ref.is_some() && verification.is_none() {
        drift.push(drift_item(
            "missing_verification",
            "Cycle has a linked PR but no Tachi verification ledger.",
            "Run the required checks and record their evidence before merge.",
        ));
    }
    // #1454 F6: readiness flags follow the authority-aware verdict. A
    // caller-asserted "passed" ledger with no server-run receipts reads
    // `unverified`/`pending` and must surface as drift.
    if verification.is_some() {
        if let Some(verdict) = verification_verdict {
            if verdict != "passed" {
                drift.push(drift_item(
                    "verification_not_passed",
                    &format!("Verification gate state is {verdict}."),
                    "Resolve pending/failed/stale checks before merge.",
                ));
            }
        }
        // An open PR must match the same claim head used by the gate. After
        // merge its historical head does not invalidate an explicit rebind;
        // failed/pending/stale verification still produces drift above.
        if let (Some(v_head), Some(g_head)) = (verification_head, pr_head) {
            if merge_state != Some("merged") && v_head != g_head {
                drift.push(drift_item(
                    "verification_head_mismatch",
                    &format!(
                        "Verification head_sha {v_head} differs from GitHub PR head_sha {g_head}."
                    ),
                    "Re-run required verification on the current PR head.",
                ));
            }
        }
    }
    if close_loop.is_some() && linked_specs.is_empty() {
        drift.push(drift_item(
            "closed_without_specs",
            "Cycle is closed but has no linked spec refs.",
            "Update the canonical docs/spec refs.",
        ));
    }
    if release_note_present && !matches!(merge_state, Some("ready" | "merged")) {
        drift.push(drift_item(
            "release_note_before_ready_pr",
            "Release note exists but PR merge state is not ready or merged.",
            "Resolve the PR gate on GitHub, then re-read status with pr_ref.",
        ));
    }
    drift
}

fn drift_item(kind: &str, detail: &str, action: &str) -> Value {
    json!({
        "kind": kind,
        "detail": detail,
        "action": action,
        "authority": "status",
    })
}

/// Both fields come from one claim-bound gate evaluation. Caller ledger
/// fields are display data and must not determine readiness or head drift.
struct VerificationSnapshot {
    verdict: String,
    expected_head: Option<String>,
}

/// `None` means no flow ledger exists. Invalid claim authority stays unverified
/// and supplies no head for the PR comparison.
fn verification_snapshot(
    server: &MemoryServer,
    flow_id: Option<&str>,
    ledger: Option<&Value>,
) -> Result<Option<VerificationSnapshot>, String> {
    let Some(flow_id) = flow_id else {
        return Ok(None);
    };
    if ledger.is_none() {
        return Ok(None);
    }
    let gate = match crate::verify_ops::evaluate_verification_gate(server, Some(flow_id)) {
        Ok(gate) => gate,
        Err(err) if err.starts_with("verification_claim_") => None,
        Err(err) => return Err(err),
    };
    Ok(Some(VerificationSnapshot {
        verdict: gate
            .as_ref()
            .and_then(|gate| gate.get("overall"))
            .and_then(Value::as_str)
            .unwrap_or("unverified")
            .to_string(),
        expected_head: gate
            .as_ref()
            .and_then(|gate| gate.get("expected_head"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }))
}

fn next_action(
    issue_ref: Option<&str>,
    pr_ref: Option<&str>,
    linked_docs: &[String],
    linked_specs: &[String],
    verification_verdict: Option<&str>,
    merge_state: Option<&str>,
) -> String {
    if issue_ref.is_none() {
        return "Run tachi_task(action='intake', issue_ref=...) to anchor requirements."
            .to_string();
    }
    if linked_docs.is_empty() && linked_specs.is_empty() {
        return "Review the referenced issue and applicable design sources; attach doc_paths/spec_paths where required by the owning contract."
            .to_string();
    }
    if linked_specs.is_empty() {
        return "Attach linked spec refs or confirm docs are the contract source.".to_string();
    }
    if pr_ref.is_none() {
        return "Open the PR on GitHub, then re-read status with pr_ref (GitHub is a read-only source for Tachi)."
            .to_string();
    }
    match verification_verdict {
        None => {
            return "Run the required checks and record their evidence before the PR gate."
                .to_string()
        }
        Some("passed") => {}
        Some(other) => return format!("Resolve verification state `{other}` before PR gate."),
    }
    if !matches!(merge_state, Some("ready" | "merged")) {
        return "Resolve the PR gate on GitHub, then re-read status with pr_ref.".to_string();
    }
    "PR gate is ready or merged; record durable lessons with tachi_memory only if new reusable patterns emerged."
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{live_merge_state, pr_live_read_ref};
    use serde_json::json;

    #[test]
    fn bound_flow_reads_only_its_own_requested_pr_live() {
        let flow = Some("flow_x");
        assert_eq!(
            pr_live_read_ref(flow, Some("o/r#2"), Some("o/r#2")),
            Some("o/r#2")
        );
        assert_eq!(
            pr_live_read_ref(flow, Some("o/r#2"), Some("https://github.com/o/r/pull/2")),
            Some("https://github.com/o/r/pull/2")
        );
        assert_eq!(pr_live_read_ref(flow, Some("o/r#2"), Some("o/r#3")), None);
        assert_eq!(pr_live_read_ref(flow, Some("o/r#2"), None), None);
        assert_eq!(pr_live_read_ref(None, Some("o/r#2"), None), Some("o/r#2"));
    }

    fn pr(state: &str, draft: bool, gate: &str, head: Option<&str>) -> serde_json::Value {
        json!({
            "state": state,
            "is_draft": draft,
            "merge_state_status": gate,
            "mergeable": if gate == "DIRTY" { "CONFLICTING" } else { "MERGEABLE" },
            "head_sha": head,
        })
    }

    #[test]
    fn live_merge_state_requires_the_complete_github_gate() {
        assert_eq!(
            live_merge_state(&pr("MERGED", false, "UNKNOWN", None), None).as_deref(),
            Some("merged")
        );
        assert_eq!(
            live_merge_state(&pr("OPEN", false, "CLEAN", Some("aaa")), None).as_deref(),
            Some("ready")
        );
        for (draft, gate) in [
            (true, "CLEAN"),
            (false, "BLOCKED"),
            (false, "UNSTABLE"),
            (false, "DIRTY"),
        ] {
            assert_eq!(
                live_merge_state(&pr("OPEN", draft, gate, Some("aaa")), None),
                None,
                "draft={draft} gate={gate}"
            );
        }
        assert_eq!(
            live_merge_state(&pr("CLOSED", false, "CLEAN", Some("aaa")), None),
            None
        );
    }

    #[test]
    fn live_merge_state_is_ready_only_at_the_verified_head() {
        assert_eq!(
            live_merge_state(&pr("OPEN", false, "CLEAN", Some("aaa")), Some("aaa")).as_deref(),
            Some("ready")
        );
        assert_eq!(
            live_merge_state(&pr("OPEN", false, "CLEAN", Some("bbb")), Some("aaa")),
            None
        );
        assert_eq!(
            live_merge_state(&pr("OPEN", false, "CLEAN", None), Some("aaa")),
            None
        );
    }
}
