//! The job tag selects the retained target. Flattening keeps v1 metadata
//! readable, including v46 verify_pr refusals without a pull request number.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteWorkspaceOperation {
    Inspect,
    PrepareEdit,
    ApplyEdit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteWorkspaceApplyState {
    Pending,
    Prepared,
    Applying,
    Applied,
    Conflict,
    Failed,
}

impl RemoteWorkspaceApplyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Prepared => "prepared",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Conflict => "conflict",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteWorkspaceGrant {
    pub workspace_id: String,
    pub operations: Vec<RemoteWorkspaceOperation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "job", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteTaskTarget {
    ReviewRevision {
        repository: String,
        head_sha: String,
    },
    VerifyPr {
        repository: String,
        head_sha: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pull_request: Option<i64>,
    },
    WorkspaceAgent {
        workspace_id: String,
        enrollment_revision: i64,
        workspace_operation: RemoteWorkspaceOperation,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        baseline_digest: Option<String>,
    },
}

impl RemoteTaskTarget {
    pub fn job(&self) -> &'static str {
        match self {
            Self::ReviewRevision { .. } => "review_revision",
            Self::VerifyPr { .. } => "verify_pr",
            Self::WorkspaceAgent { .. } => "workspace_agent",
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::WorkspaceAgent { .. } => A2A_REMOTE_JOB_V2_KIND,
            _ => A2A_REMOTE_JOB_KIND,
        }
    }

    pub fn git(&self) -> Option<(&str, &str)> {
        match self {
            Self::ReviewRevision {
                repository,
                head_sha,
            }
            | Self::VerifyPr {
                repository,
                head_sha,
                ..
            } => Some((repository, head_sha)),
            Self::WorkspaceAgent { .. } => None,
        }
    }

    pub(super) fn project(&self) -> String {
        match self {
            Self::ReviewRevision { repository, .. } | Self::VerifyPr { repository, .. } => {
                format!("remote:{repository}")
            }
            Self::WorkspaceAgent { workspace_id, .. } => format!("remote_workspace:{workspace_id}"),
        }
    }

    /// Grant predicate shared by RPC preflight and the admission transaction.
    /// The database separately verifies the mTLS principal and destination.
    pub fn authorized(&self, access: &RemoteTaskAccess) -> bool {
        match self {
            Self::WorkspaceAgent {
                workspace_id,
                workspace_operation,
                ..
            } => access.workspace_grants.iter().any(|grant| {
                grant.workspace_id == *workspace_id
                    && grant.operations.contains(workspace_operation)
            }),
            Self::ReviewRevision { repository, .. } | Self::VerifyPr { repository, .. } => access
                .grants
                .iter()
                .any(|grant| grant.repository == *repository && grant.job == self.job()),
        }
    }

    pub(in crate::db::a2a) fn validate_body(
        &self,
        body: &serde_json::Value,
    ) -> Result<(), MemoryError> {
        let target = serde_json::to_value(self)?;
        // A missing optional field must not hide a different target in the body.
        for key in [
            "job",
            "repository",
            "head_sha",
            "pull_request",
            "workspace_id",
            "enrollment_revision",
            "workspace_operation",
            "baseline_digest",
        ] {
            if body.get(key) != target.get(key) {
                return Err(invalid(
                    "body does not match its admission or retained header",
                ));
            }
        }
        if let Some((repository, head_sha)) = self.git() {
            refuse_blank("remote repository", repository)?;
            refuse_blank("remote head SHA", head_sha)?;
        }
        match self {
            Self::VerifyPr { pull_request, .. }
                if pull_request.is_none_or(|pr| !(1..=i64::from(u32::MAX)).contains(&pr)) =>
            {
                return Err(invalid(
                    "verify_pr requires a matching positive pull_request",
                ));
            }
            Self::WorkspaceAgent {
                workspace_id,
                enrollment_revision,
                baseline_digest,
                ..
            } => {
                refuse_blank("remote workspace", workspace_id)?;
                if !(1..=MAX_SAFE_INTEGER).contains(enrollment_revision) {
                    return Err(invalid("invalid workspace enrollment revision"));
                }
                if let Some(digest) = baseline_digest {
                    validate_digest_64(digest)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn adapter(&self, writable: bool) -> Result<RemoteAdapterKind, MemoryError> {
        Ok(match self {
            Self::ReviewRevision { .. } => RemoteAdapterKind::NativeReview,
            Self::VerifyPr { .. } => RemoteAdapterKind::Dgx2VerifyPr,
            Self::WorkspaceAgent {
                workspace_operation,
                ..
            } => {
                if writable != (*workspace_operation == RemoteWorkspaceOperation::ApplyEdit) {
                    return Err(invalid("workspace operation and claim mode disagree"));
                }
                RemoteAdapterKind::NativeWorkspace
            }
        })
    }

    pub(in crate::db::a2a) fn claim_fields(&self) -> (String, String, &'static str, &'static str) {
        match self {
            Self::ReviewRevision {
                repository,
                head_sha,
            } => (
                repository.clone(),
                head_sha.clone(),
                "remote_review",
                "readonly:remote_job",
            ),
            Self::VerifyPr {
                repository,
                head_sha,
                ..
            } => (
                repository.clone(),
                head_sha.clone(),
                "remote_verify",
                "readonly:remote_job",
            ),
            Self::WorkspaceAgent {
                workspace_id,
                enrollment_revision,
                workspace_operation,
                ..
            } => (
                format!("workspace:{workspace_id}"),
                format!("workspace:{workspace_id}@rev:{enrollment_revision}"),
                "remote_workspace",
                if *workspace_operation == RemoteWorkspaceOperation::ApplyEdit {
                    "workspace:apply_edit"
                } else {
                    "readonly:remote_workspace"
                },
            ),
        }
    }
}
