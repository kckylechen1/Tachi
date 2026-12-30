# Native worker evidence

The host chooses the model and owns the native worker lifecycle. Agent MCP
clients no longer have a `tachi_agent_eval` tool. Refresh cached discovery
and remove explicit evaluation calls. The candidate advisory query and
one-call `record` shortcut have been removed from the implementation.

Use `tachi_task(action="complete")` to attach task evidence. It accepts
`subagents` and existing `eval_run_ids`. It skips unadjudicated runs,
unusable evidence, human overrides and self-evaluations.
Missing or ineligible records do not prevent completion.

The host bridge and internal mirror ledger retain requested and observed
identities separately. Existing records remain readable by internal consumers.
[Session receipts](host-adapter-lifecycle-v1.md), operator reporting and
the routing decision ledger retain their existing authority boundaries.
The local `tachi eval recall` command evaluates memory retrieval separately.
