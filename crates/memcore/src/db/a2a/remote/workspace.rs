//! Workspace results share the envelope retention window. Stage changes are
//! local recovery markers, not new peer-visible delivery receipts.
use super::*;

pub const MAX_REMOTE_WORKSPACE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWorkspaceOutput {
    pub output: String,
    pub result_digest: String,
    pub post_apply_digest: Option<String>,
    pub changed_files: Vec<String>,
}

impl RemoteWorkspaceOutput {
    pub fn new(
        output: String,
        post_apply_digest: Option<String>,
        changed_files: Vec<String>,
    ) -> Self {
        Self {
            result_digest: format!("{:x}", Sha256::digest(output.as_bytes())),
            output,
            post_apply_digest,
            changed_files,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteWorkspaceOutcome {
    Completed,
    Conflict,
    Failed,
}

fn store_output(
    conn: &Connection,
    id: &str,
    result: &RemoteWorkspaceOutput,
    applied: bool,
) -> Result<(), MemoryError> {
    if result.output.len() > MAX_REMOTE_WORKSPACE_BYTES
        || result.result_digest != format!("{:x}", Sha256::digest(result.output.as_bytes()))
    {
        return Err(invalid(
            "workspace output exceeds 64 KiB or has an invalid digest",
        ));
    }
    if let Some(digest) = &result.post_apply_digest {
        if !applied {
            return Err(invalid("post-apply digest requires a successful apply"));
        }
        validate_digest_64(digest)?;
    }
    let files = serde_json::to_string(&result.changed_files)?;
    if files.len() > 16384 {
        return Err(invalid("workspace changed files exceed 16 KiB"));
    }
    let changed = conn.execute(
        "INSERT INTO a2a_remote_workspace_results(envelope_id,output,result_digest,post_apply_digest,changed_files_json)
         SELECT envelope_id,?2,?3,?4,?5 FROM a2a_envelopes
         WHERE envelope_id=?1 AND kind='tachi.remote_job/v2' AND body IS NOT NULL
         ON CONFLICT(envelope_id) DO UPDATE SET output=excluded.output,result_digest=excluded.result_digest,
            post_apply_digest=excluded.post_apply_digest,changed_files_json=excluded.changed_files_json",
        params![id,result.output,result.result_digest,result.post_apply_digest,files],
    )?;
    if changed != 1 {
        return Err(invalid("workspace body retention has elapsed"));
    }
    Ok(())
}

pub fn record_remote_workspace_stage(
    conn: &Connection,
    gateway: &A2aTransitionActor,
    envelope_id: &str,
    stage: RemoteWorkspaceApplyState,
    staged: Option<&RemoteWorkspaceOutput>,
) -> Result<RemoteTaskRun, MemoryError> {
    use RemoteWorkspaceApplyState::*;
    let previous = match stage {
        Prepared => Pending,
        Applying => Prepared,
        _ => return Err(invalid("invalid intermediate workspace stage")),
    };
    with_composable_write(conn, |conn| {
        resolve_current_local_admission(conn, &gateway.agent_identity_id, &gateway.connection_id)?
            .ok_or_else(|| invalid("gateway is not the exact current local admission"))?;
        let (now, _) = sqlite_now_ts(conn)?;
        let changed = conn.execute(
            "UPDATE a2a_remote_runs AS r SET apply_state=?2,updated_at=?3
             WHERE envelope_id=?1 AND job='workspace_agent' AND apply_state=?4
               AND (workspace_operation='apply_edit' OR (workspace_operation='prepare_edit' AND ?2='prepared'))
               AND lifecycle_state IN ('started','cancel_requested')
               AND EXISTS(SELECT 1 FROM a2a_envelopes WHERE envelope_id=?1 AND recipient_agent_identity_id=?5
                          AND kind='tachi.remote_job/v2' AND body IS NOT NULL)
               AND EXISTS(SELECT 1 FROM a2a_delivery_receipts WHERE envelope_id=?1 AND state='remote_started')
               AND EXISTS(SELECT 1 FROM session_claims c WHERE c.claim_id=r.local_claim_id
                          AND c.transition_version=r.local_claim_version AND c.agent_identity_id=?5
                          AND c.canonical_project=r.canonical_project AND c.state='active'
                          AND julianday(c.lease_expires_at)>julianday(?3))",
            params![envelope_id,stage.as_str(),now,previous.as_str(),gateway.agent_identity_id],
        )?;
        if changed != 1 {
            return Err(invalid(
                "workspace stage requires the active owned run and prior stage",
            ));
        }
        if let Some(output) = staged {
            store_output(conn, envelope_id, output, false)?;
        }
        read_run_row(conn, envelope_id)?.ok_or_else(|| invalid("workspace run disappeared"))
    })
}

pub fn complete_remote_workspace_task(
    conn: &Connection,
    gateway: &A2aTransitionActor,
    envelope_id: &str,
    outcome: RemoteWorkspaceOutcome,
    result: &RemoteWorkspaceOutput,
) -> Result<RemoteTerminalTransition, MemoryError> {
    let (terminal, error) = match outcome {
        RemoteWorkspaceOutcome::Completed => (RemoteTerminalOutcome::Completed, None),
        RemoteWorkspaceOutcome::Conflict => {
            (RemoteTerminalOutcome::Failed, Some("workspace_conflict"))
        }
        RemoteWorkspaceOutcome::Failed => (RemoteTerminalOutcome::Failed, Some("workspace_failed")),
    };
    record_terminal(
        conn,
        gateway,
        envelope_id,
        TerminalRecord {
            outcome: terminal,
            summary_digest: Some(&result.result_digest),
            error_class: error,
            external_ref: None,
            workspace_result: Some((outcome, result)),
        },
    )
}

/// Called inside the terminal transaction after gateway and start checks.
pub(super) fn finish(
    conn: &Connection,
    id: &str,
    run: &RemoteTaskRun,
    outcome: RemoteWorkspaceOutcome,
    result: &RemoteWorkspaceOutput,
) -> Result<(), MemoryError> {
    use RemoteWorkspaceApplyState::*;
    use RemoteWorkspaceOperation::*;
    let RemoteTaskTarget::WorkspaceAgent {
        workspace_operation,
        ..
    } = &run.target
    else {
        return Err(invalid("workspace output requires workspace_agent"));
    };
    let next = match (*workspace_operation, run.apply_state, outcome) {
        // v49 reserves the conflict state for apply_edit. The terminal
        // receipt carries workspace_conflict for all baseline mismatches.
        (Inspect, None, _) => None,
        (PrepareEdit, Some(Pending), RemoteWorkspaceOutcome::Conflict) => Some(Failed),
        (PrepareEdit, Some(Prepared), RemoteWorkspaceOutcome::Completed) => Some(Prepared),
        (ApplyEdit, Some(Applying), RemoteWorkspaceOutcome::Completed) => Some(Applied),
        (ApplyEdit, Some(Pending | Prepared | Applying), RemoteWorkspaceOutcome::Conflict) => {
            Some(Conflict)
        }
        (
            PrepareEdit | ApplyEdit,
            Some(Pending | Prepared | Applying),
            RemoteWorkspaceOutcome::Failed,
        ) => Some(Failed),
        _ => {
            return Err(invalid(
                "workspace outcome does not match operation or stage",
            ))
        }
    };
    store_output(conn, id, result, next == Some(Applied))?;
    conn.execute(
        "UPDATE a2a_remote_runs SET apply_state=?2 WHERE envelope_id=?1",
        params![id, next.map(RemoteWorkspaceApplyState::as_str)],
    )?;
    Ok(())
}

pub fn read_authorized_remote_workspace_output(
    conn: &Connection,
    binding: &VerifiedAdmissionBinding,
    access: &RemoteTaskAccess,
    envelope_id: &str,
) -> Result<Option<RemoteWorkspaceOutput>, MemoryError> {
    require_mtls(binding)?;
    let grants = validate_access(access)?;
    with_current_verified_admission_write(conn, binding, |conn| {
        Ok(conn.query_row(
            &format!("SELECT r.output,r.result_digest,r.post_apply_digest,r.changed_files_json
             FROM a2a_envelopes e JOIN a2a_remote_workspace_results r USING(envelope_id)
             WHERE {SCOPE} AND e.kind='tachi.remote_job/v2' AND e.envelope_id=?6 AND e.body IS NOT NULL"),
            params![binding.agent_identity_id,binding.trust_domain,access.destination_agent_identity_id,access.destination_host_id,grants,envelope_id],
            |row| Ok(RemoteWorkspaceOutput {
                output: row.get(0)?,
                result_digest: row.get(1)?,
                post_apply_digest: row.get(2)?,
                changed_files: serde_json::from_str(&row.get::<_,String>(3)?).map_err(|e| rusqlite::Error::FromSqlConversionFailure(3,rusqlite::types::Type::Text,Box::new(e)))?,
            })
        ).optional()?)
    })
}
