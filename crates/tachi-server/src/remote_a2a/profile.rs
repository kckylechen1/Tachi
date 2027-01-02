//! Closed business input for the remote delegation extension. Parsing never
//! imports a caller's claim as local authority or expands a context reference.

use super::config::identifier;
use memcore::db::a2a::{RemoteTaskTarget, RemoteWorkspaceOperation};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;

pub(super) const MAX_REQUEST_BYTES: usize = 32 * 1024;
// Optional GetTask response projection of the delegation profile. Older peers
// ignore this preference and can still reconcile their lifecycle receipts.
pub(super) const REVIEW_OUTPUT_HEADER: &str = "tachi-include-review-output";
pub(super) const DELEGATION: &str = "urn:tachi:a2a:ext:delegation:v1";
pub(super) const PROVENANCE: &str = "urn:tachi:a2a:ext:provenance-receipt:v1";
pub(super) const WORKSPACE_OUTPUT_HEADER: &str = "tachi-include-workspace-output";
pub(super) const DELEGATION_V2: &str = "urn:tachi:a2a:ext:delegation:v2";
pub(super) const PROVENANCE_V2: &str = "urn:tachi:a2a:ext:provenance-receipt:v2";
pub(super) const EXTENSIONS_V1: &str =
    "urn:tachi:a2a:ext:delegation:v1,urn:tachi:a2a:ext:provenance-receipt:v1";
pub(super) const EXTENSIONS_V2: &str = "urn:tachi:a2a:ext:delegation:v1,urn:tachi:a2a:ext:provenance-receipt:v1,urn:tachi:a2a:ext:delegation:v2,urn:tachi:a2a:ext:provenance-receipt:v2";
pub(super) const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub(super) enum JobKind {
    ReviewRevision,
    VerifyPr,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReviewRevision => "review_revision",
            Self::VerifyPr => "verify_pr",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RpcRequest {
    pub jsonrpc: String,
    pub id: Value,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct SendMessage {
    pub message: Message,
    pub configuration: SendConfiguration,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Message {
    pub message_id: String,
    pub role: String,
    pub parts: Vec<DataPart>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DataPart {
    pub data: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct SendConfiguration {
    pub return_immediately: bool,
    #[serde(default)]
    pub history_length: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct GetTask {
    #[serde(default, deserialize_with = "present")]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub history_length: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskId {
    pub id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct ListTasks {
    #[serde(default = "default_page_size")]
    pub page_size: usize,
    #[serde(default, deserialize_with = "present")]
    pub page_token: Option<String>,
    #[serde(default)]
    pub history_length: u32,
    #[serde(default)]
    pub include_artifacts: bool,
}

fn default_page_size() -> usize {
    20
}

// An omitted optional field and an explicitly null field are different wire
// inputs. This profile accepts only the former, so no authority bytes vanish
// while producing the immutable digest.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OriginClaim {
    pub claim_id: String,
    pub transition_version: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StaticContext {
    pub source_ref: String,
    pub source_revision: String,
    pub text: String,
    pub sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct RemoteJob {
    pub sender: String,
    pub recipient: String,
    pub trust_domain: String,
    pub idempotency_key: String,
    pub nonce: String,
    pub issued_at: String,
    pub expires_at: String,
    pub origin_claim: OriginClaim,
    // Each variant rejects every remaining key outside its own schema.
    #[serde(flatten)]
    pub payload: RemoteJobPayload,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind")]
pub(super) enum RemoteJobPayload {
    #[serde(rename = "tachi.remote_job/v1")]
    Git(GitJob),
    #[serde(rename = "tachi.remote_job/v2")]
    Workspace(WorkspaceJob),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitJob {
    pub repository: String,
    pub head_sha: String,
    pub job: JobKind,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub pull_request: Option<u32>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub question: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub context: Option<StaticContext>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspaceJob {
    job: String,
    pub workspace_id: String,
    pub enrollment_revision: u64,
    pub workspace_operation: RemoteWorkspaceOperation,
    pub prompt: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub baseline_digest: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub target_paths: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub context: Option<StaticContext>,
}

pub(super) fn workspace_id(value: &str) -> bool {
    value.len() <= 128 && identifier(value)
}

pub(super) fn relative_paths(paths: &[String], max: usize) -> bool {
    let mut seen = std::collections::HashSet::new();
    (1..=max).contains(&paths.len())
        && paths.iter().all(|path| {
            path.len() <= 4096
                && !path.contains(['\\', ':', '\0', '*', '?', '[', ']'])
                && path.split('/').all(|part| {
                    !part.is_empty()
                        && !part.ends_with(['.', ' '])
                        && !part.eq_ignore_ascii_case(".git")
                })
                && seen.insert(path)
        })
}

impl RemoteJobPayload {
    pub fn target(&self) -> RemoteTaskTarget {
        match self {
            Self::Git(job) => match job.job {
                JobKind::ReviewRevision => RemoteTaskTarget::ReviewRevision {
                    repository: job.repository.clone(),
                    head_sha: job.head_sha.clone(),
                },
                JobKind::VerifyPr => RemoteTaskTarget::VerifyPr {
                    repository: job.repository.clone(),
                    head_sha: job.head_sha.clone(),
                    pull_request: job.pull_request.map(i64::from),
                },
            },
            Self::Workspace(job) => RemoteTaskTarget::WorkspaceAgent {
                workspace_id: job.workspace_id.clone(),
                enrollment_revision: job.enrollment_revision as i64,
                workspace_operation: job.workspace_operation,
                baseline_digest: job.baseline_digest.clone(),
            },
        }
    }
}

pub(super) fn opaque_token(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
        && !tachi_runtime_core::secret_scan::contains_secret_like(value)
}

pub(super) fn repository_id(value: &str) -> bool {
    let Some((owner, name)) = value.split_once('/') else {
        return false;
    };
    value.len() <= 256
        && [owner, name].into_iter().all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        && !tachi_runtime_core::secret_scan::contains_secret_like(value)
}

fn lower_hex(value: &str, lengths: &[usize]) -> bool {
    lengths.contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn valid_workspace_output(
    output: &memcore::db::a2a::RemoteWorkspaceOutput,
    task: &Value,
) -> bool {
    let provenance = &task["metadata"][PROVENANCE_V2];
    output.output.len() <= memcore::db::a2a::MAX_REMOTE_WORKSPACE_BYTES
        && output.result_digest == format!("{:x}", Sha256::digest(output.output.as_bytes()))
        && output
            .post_apply_digest
            .as_ref()
            .is_none_or(|digest| provenance["apply_state"] == "applied" && lower_hex(digest, &[64]))
        && serde_json::to_vec(&output.changed_files).is_ok_and(|files| files.len() <= 16384)
        && (output.changed_files.is_empty() || relative_paths(&output.changed_files, 128))
        && provenance["receipts"].as_array().is_some_and(|receipts| {
            receipts.iter().any(|receipt| {
                matches!(receipt["fact"].as_str(), Some("completed" | "failed"))
                    && receipt["detail"]["summary_digest"] == output.result_digest
            })
        })
}

pub(super) fn safe_text(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !tachi_runtime_core::secret_scan::contains_secret_like(value)
        && crate::memory_search_ops::scrub_think_tags(value) == value.trim()
        && ![
            "<think",
            "</think",
            "<analysis",
            "</analysis",
            "<|im_start|>",
            "<|im_sep|>",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
}

impl RemoteJob {
    /// Validate immutable content without applying the first-submission clock
    /// check. Storage does that after replay lookup in its admission transaction.
    pub fn validate(&self) -> Result<(), ()> {
        if ![&self.sender, &self.recipient, &self.trust_domain]
            .into_iter()
            .all(|value| identifier(value))
            || !opaque_token(&self.idempotency_key, 128)
            || !opaque_token(&self.nonce, 128)
            || self.idempotency_key == self.nonce
            || !opaque_token(&self.origin_claim.claim_id, 256)
            || self.origin_claim.transition_version > MAX_SAFE_INTEGER
        {
            return Err(());
        }
        let timestamp = |text: &str| -> Result<jiff::Timestamp, ()> {
            if text.len() > 40 || !text.ends_with('Z') || !text.contains('T') {
                return Err(());
            }
            text.parse().map_err(|_| ())
        };
        let issued = timestamp(&self.issued_at)?;
        let expires = timestamp(&self.expires_at)?;
        if expires <= issued || expires - issued > jiff::SignedDuration::from_mins(15) {
            return Err(());
        }
        let context = match &self.payload {
            RemoteJobPayload::Git(job) => {
                if !repository_id(&job.repository) || !lower_hex(&job.head_sha, &[40, 64]) {
                    return Err(());
                }
                let valid = match job.job {
                    JobKind::VerifyPr => {
                        job.pull_request.is_some_and(|n| n > 0)
                            && job.question.is_none()
                            && job.context.is_none()
                    }
                    JobKind::ReviewRevision => {
                        job.pull_request.is_none()
                            && job
                                .question
                                .as_ref()
                                .is_none_or(|text| text.len() <= 4096 && safe_text(text))
                    }
                };
                if !valid {
                    return Err(());
                }
                &job.context
            }
            RemoteJobPayload::Workspace(job) => {
                if job.job != "workspace_agent"
                    || !workspace_id(&job.workspace_id)
                    || !(1..=MAX_SAFE_INTEGER).contains(&job.enrollment_revision)
                    || job.prompt.trim().is_empty()
                    || job.prompt.len() > 16384
                    || !safe_text(&job.prompt)
                    || job
                        .baseline_digest
                        .as_deref()
                        .is_some_and(|digest| !lower_hex(digest, &[64]))
                    || job
                        .target_paths
                        .as_ref()
                        .is_some_and(|paths| !relative_paths(paths, 64))
                {
                    return Err(());
                }
                &job.context
            }
        };
        if let Some(context) = context {
            if !opaque_token(&context.source_ref, 256)
                || !opaque_token(&context.source_revision, 256)
                || !lower_hex(&context.sha256, &[64])
                || context.sha256 != format!("{:x}", Sha256::digest(context.text.as_bytes()))
                || !safe_text(&context.text)
                || serde_json::to_vec(context).map_err(|_| ())?.len() > 16 * 1024
            {
                return Err(());
            }
        }
        Ok(())
    }

    pub fn canonical_body(&self) -> Result<String, ()> {
        // This closed type has only fixed ASCII object keys, Unicode strings,
        // and nonnegative integers <= 2^53-1. Sorted-key JSON matches RFC 8785
        // for this domain; it is not a general-purpose JCS implementation.
        let mut value = serde_json::to_value(self).map_err(|_| ())?;
        value.sort_all_objects();
        let body = serde_json::to_string(&value).map_err(|_| ())?;
        if body.len() > MAX_REQUEST_BYTES {
            return Err(());
        }
        Ok(body)
    }
}

/// Preserve duplicate-key rejection before converting to typed objects. A
/// normal serde_json::Value would silently replace an earlier authority field.
struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON with unique object keys")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut object = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if object.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate JSON key"));
                    }
                    object.insert(key, map.next_value::<UniqueValue>()?.0);
                }
                Ok(UniqueValue(Value::Object(object)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<UniqueValue>()? {
                    values.push(value.0);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(value)))
            }
            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(value.into())))
            }
            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(value.into())))
            }
            fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(|number| UniqueValue(Value::Number(number)))
                    .ok_or_else(|| E::custom("invalid number"))
            }
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value.into())))
            }
            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

pub(super) fn parse_request(bytes: &[u8]) -> Result<RpcRequest, ()> {
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(());
    }
    let unique: UniqueValue = serde_json::from_slice(bytes).map_err(|_| ())?;
    let request: RpcRequest = serde_json::from_value(unique.0).map_err(|_| ())?;
    let valid_id = match &request.id {
        Value::String(value) => opaque_token(value, 128),
        Value::Number(value) => value
            .as_u64()
            .is_some_and(|number| number <= MAX_SAFE_INTEGER),
        _ => false,
    };
    if request.jsonrpc != "2.0" || !valid_id || !opaque_token(&request.method, 64) {
        return Err(());
    }
    Ok(request)
}

pub(super) fn parse_job(bytes: &[u8]) -> Result<RemoteJob, ()> {
    parse_job_value(&parse_unique(bytes)?)
}

pub(super) fn parse_job_value(value: &Value) -> Result<RemoteJob, ()> {
    let job = RemoteJob::deserialize(value).map_err(|_| ())?;
    job.validate()?;
    // Serde also accepts positional structs and alternate enum spellings.
    // Reject v2 inputs that would canonicalize to a different JSON value.
    if matches!(job.payload, RemoteJobPayload::Workspace(_))
        && serde_json::to_value(&job).map_err(|_| ())? != *value
    {
        return Err(());
    }
    Ok(job)
}

pub(super) fn parse_unique(bytes: &[u8]) -> Result<Value, ()> {
    parse_unique_bounded(bytes, MAX_REQUEST_BYTES)
}

pub(super) fn parse_unique_bounded(bytes: &[u8], limit: usize) -> Result<Value, ()> {
    if bytes.len() > limit {
        return Err(());
    }
    serde_json::from_slice::<UniqueValue>(bytes)
        .map(|value| value.0)
        .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job() -> Value {
        json!({
            "kind":"tachi.remote_job/v1", "sender":"origin", "recipient":"destination",
            "trust_domain":"owner", "idempotency_key":"request-1", "nonce":"nonce-1",
            "issued_at":"2026-11-22T00:00:00Z", "expires_at":"2026-11-22T00:15:00Z",
            "repository":"owner/repo", "head_sha":"a".repeat(40),
            "origin_claim":{"claim_id":"claim-1","transition_version":2}, "job":"review_revision"
        })
    }

    #[test]
    fn workspace_wire_is_closed_digest_preserving_and_path_bounded() {
        let mut input = job();
        let fields = input.as_object_mut().unwrap();
        fields.remove("repository");
        fields.remove("head_sha");
        input["kind"] = json!("tachi.remote_job/v2");
        input["job"] = json!("workspace_agent");
        input["workspace_id"] = json!("desk");
        input["enrollment_revision"] = json!(7);
        input["workspace_operation"] = json!("apply_edit");
        input["prompt"] = json!("检查配置");
        input["target_paths"] = json!(["dir/FSW_PSW.MAN"]);
        let parsed = parse_job(input.to_string().as_bytes()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&parsed.canonical_body().unwrap()).unwrap(),
            input
        );
        let duplicate = input
            .to_string()
            .replacen('{', r#"{"workspace_id":"other","#, 1);
        assert!(parse_job(duplicate.as_bytes()).is_err());
        for field in [
            "command",
            "argv",
            "cwd",
            "worktree_path",
            "root",
            "env",
            "adapter",
            "model",
            "sandbox",
            "head_sha",
            "question",
        ] {
            let mut changed = input.clone();
            changed[field] = json!("untrusted");
            assert!(
                parse_job(changed.to_string().as_bytes()).is_err(),
                "{field}"
            );
        }
        for (field, value) in [
            ("target_paths", Value::Null),
            ("context", Value::Null),
            ("baseline_digest", Value::Null),
            ("baseline_digest", json!("A".repeat(64))),
            ("enrollment_revision", json!(0)),
            ("enrollment_revision", json!(MAX_SAFE_INTEGER + 1)),
            ("prompt", json!("雪".repeat(5462))),
            ("prompt", json!("<think>private</think>")),
            ("target_paths", json!(["a", "a"])),
            ("job", json!("review_revision")),
            ("workspace_operation", json!("execute")),
            ("workspace_operation", json!({"inspect": null})),
            ("origin_claim", json!(["claim-1", 2])),
        ] {
            let mut changed = input.clone();
            changed[field] = value;
            assert!(
                parse_job(changed.to_string().as_bytes()).is_err(),
                "{field}"
            );
        }
        for path in [
            "../x", "sub/../x", "/x", "x/", "a//b", "a/./b", "C:/x", "a\\b", "a\0b",
        ] {
            input["target_paths"] = json!([path]);
            assert!(parse_job(input.to_string().as_bytes()).is_err(), "{path}");
        }
    }

    #[test]
    fn profile_digest_preserves_authority_and_matches_closed_jcs_domain() {
        let mut input = job();
        input["question"] = json!("Unicode 雪😀, slash /, newline\n, formfeed\u{c}, control\u{f}");
        let parsed: RemoteJob = serde_json::from_value(input.clone()).unwrap();
        parsed.validate().unwrap();
        let canonical = parsed.canonical_body().unwrap();
        assert!(canonical.starts_with("{\"expires_at\":"));
        assert!(
            canonical.contains("Unicode 雪😀, slash /, newline\\n, formfeed\\f, control\\u000f")
        );
        let first_digest = Sha256::digest(canonical.as_bytes());
        input["origin_claim"]["transition_version"] = json!(3);
        let changed: RemoteJob = serde_json::from_value(input).unwrap();
        assert_ne!(
            first_digest,
            Sha256::digest(changed.canonical_body().unwrap().as_bytes())
        );
    }

    #[test]
    fn profile_rejects_duplicate_authority_fields_and_float_revisions() {
        assert!(parse_request(br#"{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"data":{"sender":"a","sender":"b"}}}"#).is_err());
        let mut input = job();
        input["origin_claim"]["transition_version"] = json!(1.0);
        assert!(serde_json::from_value::<RemoteJob>(input).is_err());
    }

    #[test]
    fn dgx_job_cannot_carry_memory_or_worker_selected_commands() {
        let mut input = job();
        input["job"] = json!("verify_pr");
        input["pull_request"] = json!(12);
        serde_json::from_value::<RemoteJob>(input.clone())
            .unwrap()
            .validate()
            .unwrap();
        input["context"] = Value::Null;
        assert!(serde_json::from_value::<RemoteJob>(input.clone()).is_err());
        input.as_object_mut().unwrap().remove("context");
        input["question"] = json!("");
        assert!(serde_json::from_value::<RemoteJob>(input.clone())
            .unwrap()
            .validate()
            .is_err());
        input.as_object_mut().unwrap().remove("question");
        input["command"] = json!("whoami");
        assert!(serde_json::from_value::<RemoteJob>(input).is_err());
    }

    #[test]
    fn review_context_is_bounded_digest_bound_and_secret_negative() {
        let mut input = job();
        let text = "Selected public design notes.";
        input["context"] = json!({"source_ref":"note:design", "source_revision":"v2",
            "text":text, "sha256":format!("{:x}",Sha256::digest(text.as_bytes()))});
        serde_json::from_value::<RemoteJob>(input.clone())
            .unwrap()
            .validate()
            .unwrap();
        input["context"]["text"] = json!("Changed input");
        assert!(serde_json::from_value::<RemoteJob>(input)
            .unwrap()
            .validate()
            .is_err());
        for unsafe_text in [
            "Authorization: Bearer hidden-value",
            "<think>private reasoning</think>",
        ] {
            let mut input = job();
            input["question"] = json!(unsafe_text);
            assert!(serde_json::from_value::<RemoteJob>(input)
                .unwrap()
                .validate()
                .is_err());
        }
    }
}
