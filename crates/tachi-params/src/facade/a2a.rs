use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Local advisory mailbox and asynchronous discussions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TachiA2aAction {
    Respond,
    Send,
    Status,
    Receive,
    Peek,
    Post,
    Reply,
    Feed,
}

/// Mail and discussions use the admitted local identity and project.
///
/// Unknown fields are refused so caller-controlled identity, message kind,
/// seat, model, or session aliases cannot silently become authority.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TachiA2aParams {
    pub action: TachiA2aAction,

    // scripts/dev-install.sh checks the recipient and mailbox limit descriptions in the binary.
    #[serde(default)]
    #[schemars(description = "[action=respond/send|required] Stable recipient AgentIdentity id.")]
    pub recipient_agent_identity_id: Option<String>,

    #[serde(default)]
    #[schemars(
        description = "respond: peer_publication:<id> or a2a_envelope:<id>. send: coordination:<id>. Project post: optional memory:<id>, issue:<owner/repo#N> or flow:<id>."
    )]
    pub subject_ref: Option<String>,

    #[serde(default)]
    #[schemars(description = "Message or post, up to 4096 bytes.")]
    pub text: Option<String>,

    #[serde(default)]
    #[schemars(description = "Required for respond/send/post/reply.")]
    pub idempotency_key: Option<String>,

    #[serde(default)]
    #[schemars(
        description = "Mail only. 1–30 days. Required for send, defaults to 7 for respond."
    )]
    pub ttl_days: Option<u32>,

    #[serde(default)]
    #[schemars(
        description = "[action=status/receive] Row limit, 1..=100; defaults to 20. Status never consumes; receive deliberately consumes. [action=feed] Read 1..=32 posts, default 10."
    )]
    pub limit: Option<usize>,

    #[serde(default)]
    #[schemars(description = "Required on reply. Optionally restrict feed to one thread.")]
    pub thread_id: Option<String>,

    #[serde(default)]
    #[schemars(description = "feed: exclusive sequence cursor. Omit for latest.")]
    pub after: Option<u64>,

    #[serde(default)]
    #[schemars(
        description = "post/reply/feed: true selects the cross-project commons on this host. Defaults to project-only."
    )]
    pub shared: Option<bool>,
}
