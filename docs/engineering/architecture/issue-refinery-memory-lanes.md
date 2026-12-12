# Issue Refinery and Memory Knowledge Lanes

**Status:** retained evidence/recall contracts with historical July 2026 proposals
**Product-boundary reconciliation:** 2026-11-21

**Original design references:** [#1002](https://github.com/kckylechen1/tachi/issues/1002), [#1043](https://github.com/kckylechen1/tachi/issues/1043), [#1059](https://github.com/kckylechen1/tachi/issues/1059), [#950](https://github.com/kckylechen1/tachi/issues/950)

**Related:** [`project-cycle-memory-spine.md`](./project-cycle-memory-spine.md), [`dispatch-lifecycle.md`](./dispatch-lifecycle.md), [`recall-quality-architecture.md`](./recall-quality-architecture.md)

The original direction was owner-approved on 2026-07-13. The evidence envelope,
field ownership, and recall/knowledge-delivery contracts below remain relevant
to their admitted consumers. The original delivery sequence is not a current
backlog: §8 and §10 record the later retirement of lesson forge and #950's
establishment/overturn path. This update does not change persisted vocabulary
or claim that every target `V1` shape has shipped.

## 1. Decision

Issue refinement and long-term memory use one evidence lifecycle, but they do not
share authority.

| Evidence input | Reviewed output | Authority boundary |
|---|---|---|
| GitHub issue/PR snapshot | Work disposition | Issue/PR state and the required owner decision |
| Repository doc/spec at a blob SHA | Accepted design or principle | Reviewed versioned repository document |
| Code revision and verification | Implementation evidence | The observed revision and verification receipt |
| Evidence bundle and refutation | Wiki/guide or lesson/precedent candidate | Advisory projection; no automatic establishment |

The durable rule is:

- issue/PR owns current work state and priority;
- a repo doc/spec at an immutable revision reachable from an owner-controlled,
  adjudicated ref owns accepted design, API, and invariants;
- a commit plus verification receipt owns implementation evidence; delivery state
  is `implemented_unmerged | merged | released`, and `shipped` additionally
  requires reachability from an owner-controlled main/release ref;
- memory owns atomic evidence and working context;
- wiki owns reviewed, human-readable knowledge projections;
- guides own reusable playbooks;
- reviewed, versioned repository docs/specs own accepted principles; #950's
  establishment/overturn workflow is retired, and captured candidates stay
  advisory.

Memory, wiki, model output, and GitHub merged/closed state cannot promote
themselves into a higher authority class.

## 2. Why lane names do not establish authority

The original `Extract`, `Reasoning`, `Distill`, and `Summary` lane model mixed
three unrelated concerns:

1. provider/model configuration;
2. authority to make a judgment;
3. the shape of the output.

The names therefore promise separation that the runtime does not provide. A
distill configuration may resolve to the same endpoint/model as extract;
`generate_distill` may use the summary route; reasoning may fall back to a
different HTTP lane; and a lane label does not prove which engine actually ran.

The static chat-lane names may remain as compatibility aliases during migration,
but no product contract may use them as an authority boundary.

### 2.1 Replacement capability seats

| Seat | Responsibility | May not |
|---|---|---|
| **Evidence compiler** | Resolve immutable sources, atomize claims, preserve spans/hashes, build typed relations | decide whether a claim is true, truncate a source, or supersede raw evidence |
| **Proposal reasoner** | Produce a disposition, lesson, or doc-delta proposal from an evidence bundle | establish truth, claim HEAD verification without tools, or apply a write |
| **Independent verifier** | Try to refute claims and proposals against source/code/tests; report missing checks | share the proposal seat's effective engine when independence is required, or self-apply findings |
| **Projection renderer** | Deterministically render approved records into comments, labels, wiki, guides, or briefing views | change claims, disposition, authority, or approval state |

`Summary` is an output format of the renderer, not a seat. Model-assisted prose is
allowed, but the renderer must preserve the approved typed fields exactly.

### 2.2 Parser first, model second

The evidence compiler uses deterministic parsers for issue refs, file anchors,
SHAs, test names, relation markers, and source spans. A model may propose
additional atoms, but every atom carries source coverage and the compiler reports
uncovered input. No issue workflow may reuse the daily distill behavior that
truncates each source or drops an over-budget tail.

## 3. One typed evidence envelope

Every downstream object uses the same envelope and a discriminated payload.
All `V1` shapes in this document are target contracts, not callable runtime
schemas, until their named leaf lands.

```text
SourceKindV1 = issue | comment | pr | commit | canonical_doc |
               episodic_memory | wiki | guide | precedent | eval | runtime

EvidenceEnvelopeV1<T> {
  schema_version
  packet_id
  payload_kind
  authority_class: current_work | canonical | verification | advisory | playbook | precedent
  adjudication_status: observation | proposal | approved | established
  evidence_refs: EvidenceRefV1[]
  source_bundle_hash
  observed_at
  repo_revisions: RepoRevisionV1[]
  engine_receipt?
  review_receipt?
  payload: T
}

EvidenceRefV1 {
  relation: derived_from | supports | contradicts | supersedes | applies_to
  target_kind: SourceKindV1
  ref
  immutable_revision:
    issue_snapshot_hash | issue_body_hash |
    { comment_id, updated_at, body_hash } |
    pr_snapshot_hash | pr_head_sha | blob_sha | memory_revision
  section_or_span?
  captured_at
}

RepoRevisionV1 {
  repo
  ref
  commit_sha
  verified_at
}

CanonicalDocRefV1 {
  repo
  trusted_ref
  commit_sha
  path
  blob_sha
  section
  authority_receipt
  verified_reachable_at
}

ApprovalReceiptV1 {
  packet_id
  proposal_hash
  source_bundle_hash
  approver
  decision
  decided_at
  source_snapshot_hashes: String[]
  repo_revisions: RepoRevisionV1[]
}

FreezeReceiptV1 {
  issue_ref
  issue_body_hash
  issue_snapshot_hash
  canonical_doc_ref: CanonicalDocRefV1
  derived_source_revisions: EvidenceRefV1[]
  captured_at
}
```

> Status note (2026-08-03): the approver-authority leaf defining ApprovalReceiptV1 was deleted (#1583). This passage remains the normative target shape for any future implementation, to be built against the tree as it stands then.

`SourceKindV1` is the one source-artifact vocabulary used by refs and recall.
`authority_class` is deliberately separate: it describes what a source may
decide, not what kind of source it is.

Current-work snapshot hashes cover semantic state, not only prose or code:
`IssueSnapshotV1` includes body, state, labels, milestone, dependency refs,
selected comment revisions, and `updated_at`; `PullRequestSnapshotV1` includes
body, state, head/base SHAs, reviews, checks, merge state, and `updated_at`.
`pr_head_sha` remains a code revision, not a PR-state revision.

The allowed authority/adjudication combinations are closed, not free-form:

| authority class | allowed adjudication status |
|---|---|
| current_work | observation |
| canonical | approved |
| verification | observation, approved |
| advisory | observation, proposal, approved; never established |
| playbook | proposal, approved; never established |
| precedent | proposal; historical `established` vocabulary remains readable, but there is no active #950 establishment writer |

These stored labels do not grant current authority. Retained precedent
candidates expose `effective_authority_complete=false`; even a historical raw
`authority_complete=true` is not an establishment receipt. See §8 for the
current S4 boundary.

An `EngineReceiptV1` records requested role, effective provider, effective model
and version, fallback chain, degraded state, latency, and tool access. Unknown
identity, an undeclared fallback, provider timeout, or missing tool access makes
the result preview-only. A lane name is not an engine receipt.

## 4. Issue Refinery (#1002)

Issue Refinery is a manually triggered, read-only semantic refinement workflow.
It is not a resident curator agent and it does not invent another execution
backend.

### 4.1 Input order

1. immutable issue body and selected comment snapshots;
2. linked canonical doc/spec sections at an owner-controlled trusted commit and
   blob SHA;
3. repository HEAD and verification evidence;
4. related issue/PR state;
5. advisory memory/wiki expansion.

If a requested issue/PR/doc anchor cannot be resolved, the packet is
`grounding_status=missing_anchor`; neither reasoning nor the number of advisory
hits may upgrade it to high confidence.

### 4.2 Packet payloads

```text
IssueEvidenceV1 {
  issue_ref
  issue_body_hash
  issue_snapshot_hash
  issue_updated_at
  claims: ClaimV1[] { claim_id, text, source_span, anchors: AnchorV1[], verification }
  relations: IssueRelationV1[] {
    kind: blocks | depends_on | duplicate_of | supersedes | parent_of | related
    target_ref
    evidence_refs: EvidenceRefV1[]
  }
  linked_specs: CanonicalDocRefV1[]
  coverage { source_bytes, covered_bytes, omitted_spans: SourceSpanV1[] }
}

IssueDispositionProposalV1 {
  issue_ref
  based_on_repo_revisions: RepoRevisionV1[]
  based_on_issue_snapshot_hash
  disposition
  evidence_refs: EvidenceRefV1[]
  contradictions: ContradictionV1[]
  proposed_comment?
  proposed_labels: String[]
  proposed_doc_deltas: DocDeltaProposalV1[] { path, blob_sha, section, reason, summary }
}
```

The disposition vocabulary is:

```text
KEEP | NARROW | ROUTER | DORMANT | BLOCKED | MERGE_CANDIDATE |
CLOSE_FIXED | CLOSE_SUPERSEDED | HISTORICAL | DECISION_REQUIRED
```

This vocabulary covers the failure classes observed in the 2026-07-13 manual
cleanup: stale bodies, child-state drift, scope collision, superseded-but-not-
shipped work, protected routers, missing prerequisites, and incomplete dispatch
packets. A proposal may include a close action, but only an explicit approval
receipt authorizes the existing GitHub write surface to apply it. Apply rechecks
the proposal hash, source bundle hash, issue/PR snapshot hashes, trusted doc
revision, and repository revision; a stale approval cannot be replayed.

### 4.3 Safety boundary

The refinery never, by itself:

- closes or reopens an issue;
- edits an issue body or canonical doc;
- establishes a precedent;
- treats an issue attachment or external download as evidence;
- treats a model-only opinion as repository verification;
- runs from a campaign/umbrella body as a dispatch packet.

The first version is on-demand only. Cron and resident-service scheduling remain
out of scope until manual batches have measured accuracy, cost, owner overturn
rate, and failure recovery.

## 5. Issue-to-doc contract

A frozen leaf issue contains three pins once the #1002 source-resolver and
`FreezeReceiptV1` slice lands:

```text
Spec-Ref: owner/repo:docs/path.md@<commit_sha>/<blob_sha>#<section>
Derived-From: <owner ruling/comment ids@body_hash>
Freeze-Receipt: <FreezeReceiptV1 artifact id>
```

The append-only receipt contains `{issue_ref, issue_body_hash,
issue_snapshot_hash, canonical_doc_ref, derived_source_revisions, captured_at}`.
The body-hash basis
is SHA-256 over the exact UTF-8 issue body after CRLF is normalized to LF and any
line beginning exactly `Freeze-Receipt:` is removed, preserving all other bytes.
This makes the hash reproducible without making the body self-referential. The
resolver verifies that the doc commit was reachable from the named owner-controlled
trusted ref at capture time; a SHA alone does not grant canonical authority.
The semantic snapshot hash is SHA-256 over canonical JSON with lexicographically
sorted object keys, array order preserved, and all string line endings normalized
to LF.

Migration window: before that slice lands, the leader freezes the exact issue body
and linked doc revision in the dispatch run artifact and records the computed hash
in the packet. `Spec-Ref` and `Derived-From` are recommended immediately;
`Freeze-Receipt` becomes mandatory only when the typed receipt store and resolver
are available. Existing leaves are not retroactively invalidated.

The issue freezes a bounded delivery packet; it does not copy the entire
architecture. The canonical doc owns durable invariants. A proposed doc delta is
an ordinary reviewed PR, never a memory/wiki write. A changed blob SHA or issue
body hash makes the packet stale and requires explicit re-freezing.

Field ownership matters more than a single global precedence rule:

| Field | Owner |
|---|---|
| active priority, status, dependency | issue/PR snapshot |
| accepted architecture/API/invariant | repo doc/spec at a trusted commit + blob SHA + authority receipt |
| implementation evidence | commit + verification receipt |
| delivery state | reachability from owner-controlled main/release ref + release evidence |
| explanatory lesson/runbook | reviewed wiki/guide projection |
| accepted principle or rule revision | reviewed versioned repo doc/spec; historical precedent candidates do not establish or overturn it |

## 6. Recall and ask are evidence composition

The current physical table may remain shared, but retrieval eligibility must be
typed before scoring. Memory, wiki, guide, eval, runtime state, kanban, recall
cache, and generated distills do not compete in one undifferentiated top-k.

### 6.1 Retrieval order

1. exact resolver for issue/PR refs, paths, ids, SHAs, and titles;
2. task-intent and required-authority plan;
3. independent candidate budgets per artifact kind;
4. lifecycle and scope filters;
5. lexical/vector/graph ranking within each eligible partition;
6. optional rerank;
7. evidence-pack assembly with coverage and contradictions.

Each result exposes both the raw retrieval score and an evidence confidence.
Normalizing the best result in each section to `1.0` must not be presented as
confidence.

### 6.2 Evidence envelope for recall

```text
RecallEvidenceV1 {
  kind: SourceKindV1
  authority
  lifecycle
  source_ref
  source_revision
  valid_at
  retrieval_score
  claim_coverage
  contradictions: ContradictionV1[]
}
```

Generic memory search excludes drafts, eval rows, runtime state, cache rows, and
compound foundry distills unless the query plan asks for them. Old compound
distills may support exploration; they cannot crowd out an exact current-work
anchor.

`ask` composes evidence packs; answer synthesis belongs to the host model. The
`synthesize=true` ask input is retired. Required-anchor coverage, authority, and
contradiction state still constrain evidence confidence, and historical evidence
is not promoted to verified-current fact. The response preserves source refs,
conflicts, timestamps, and unresolved anchors without prescribing a reasoning plan.

Feature briefing with an issue ref must resolve the issue snapshot or return
`ref_only/missing_anchor` without a dispatch recommendation. It must not infer a
feature from token overlap with unrelated memory, wiki, guide, or eval rows.

## 7. Wiki is a reviewed projection

Wiki is valuable for durable explanations, architecture rationale, lessons, and
runbooks. It is advisory project knowledge, not a project truth store.

```text
KnowledgeArtifactV1 {
  artifact_kind: draft | wiki | guide
  authority: advisory | playbook
  lifecycle: candidate | pending_review | active | stale | superseded | rejected
  scope
  valid_from?
  valid_until?
  source_bundle_hash
  engine_receipt?
  review_receipt?
}
```

Required behavior:

- default search returns `active` artifacts only; drafts have a separate scope;
- exact path/title/id resolution precedes semantic search;
- read/search expose authority, lifecycle, revision, source refs, typed evidence
  refs, and review
  receipt;
- browse facets are derived from real paths, not a hard-coded category list;
- filtering happens before top-k, or the search refills after filtering;
- semantic/applicability drift is separate from retention age;
- permanent retention does not exempt content from semantic staleness;
- source revision drift, `supersedes`/`contradicts` relations, and applicability
  windows can mark an artifact stale;
- wiki evolution and closure synthesis produce `ClosureProposalV1` candidates;
  an independent review and approval receipt are required before invoking
  `close_loop`, writing active wiki, or posting GitHub writeback.

`ClosureProposalV1` names a required payload, not a type that currently exists:
a draft of it landed in `tachi-params` ahead of the surface that would call it,
never acquired a production caller, and was deleted in #1564. The requirement
above is unaffected and still owned by this document — an implementation
defines the payload against the code as it stands then, rather than restoring
the deleted draft.

A wiki entry can explain a canonical doc. It cannot replace the doc, approve a
deviation, close an issue, or establish precedent.

### 7.1 Operator review CLI: local preview then explicit apply

The review/approval seam required above is implemented as a local operator
CLI, not a facade action: `tachi wiki review`. Ordinary facades cannot
approve — `tachi_memory(action="save", kind="wiki")` and generic
`tachi_memory` saves onto `/wiki/...` paths strip caller-supplied review
authority and stamp `pending_review`; only this CLI mints an advisory
approval receipt, and it is never reachable from an MCP tool call.

Contract:

- **Preview (default, read-only)** — `tachi wiki review --id <id>
  --project <name> --source-manifest <path>`. Resolves the named Wiki
  store without creating or migrating anything, rereads the entry, and
  verifies the source manifest. Reports the entry's exact revision and a
  canonical `review_digest` binding: target library identity
  (project + resolved store path), id/revision/text/summary/scope/path,
  the derived effective applicability, the canonical reference list, and
  the verified source bundle hash.
- **Apply (explicit)** — adds `--apply --approver <name>
  --expected-revision <N> --review-digest <hex>`. Revalidates the
  manifest and snapshot bytes, rereads the row inside the
  identity-checked store closure, matches both the expected revision and
  the recomputed digest, and only then writes through the store's
  verified-write primitive (`update_with_revision_if_expected_state`):
  revision increments, the recall-cache generation invalidates, and body,
  summary, references, and unrelated metadata are preserved byte-for-byte.
  Approval sets lifecycle/status `active`, review `approved`, authority
  `advisory` (never playbook), with the bound receipt fields nested in
  `review_receipt` (`approver`, `decision`, `decided_at`, plus optional
  `review_digest` / `source_bundle_hash` / `expected_revision` / `store`).
  Compatibility with legacy receipts is field-shape compatibility: the
  optional fields add no keys to a legacy receipt's serialized form, but
  no raw-byte transport guarantee is claimed.
- **Source manifest** — `{"version":1,"sources":[{"ref":...,
  "snapshot":...,"sha256":...}]}`. Rows must cover the entry's references
  exactly: nonempty, no missing, no duplicate, no unmatched rows. Every
  manifest and snapshot open goes through one verified open: the path is
  stat-checked (regular, non-symlink), opened with `O_NOFOLLOW |
  O_NONBLOCK` so a symlink or blocking FIFO substituted in the stat->open
  gap is refused at open, and the OPENED HANDLE is fstat'd to prove it is
  a regular file with the same (dev, ino) identity that was checked (a
  regular->regular substitution in that gap is refused). On platforms
  without a symlink-safe open, review filesystem validation fails CLOSED
  with a precise error — it never pretends to have validated a file.
- **Reference shapes** — each entry reference is classified, and
  unsupported shapes are refused precisely rather than folded into a
  remote catch-all:
  - a local absolute path must map to the referenced file itself (the
    hashed handle's inode identity must equal the referenced file's);
  - a repo-relative `docs/...` / `skill/...` reference requires
    `--source-root <path>` naming the owning repository root; the
    referenced file under that root must be hashed itself (`..`
    components, and symlinks resolving outside the root, are refused);
  - an `http(s)://` URL or GitHub shorthand may map to an explicit local
    archived snapshot — an **operator-attested mapping** whose bytes are
    verified against the manifest hash, NOT live upstream verification;
  - anything else (including `file://` URIs) is refused as unsupported.
  No network fetch happens anywhere in this flow. The
  `source_bundle_hash` is derived from the canonical ref + verified
  snapshot digest records, never taken from caller input.
- **Approval invalidation** — an ordinary dedicated Wiki write
  (`tachi_wiki(action="write")` and its internal callers) that updates an
  already-approved row removes the inherited `review_receipt` and
  `source_bundle_hash` in the same projection transaction and returns the
  row to `pending_review` / `advisory`: an ordinary write is never an
  approval. Public generic saves already strip both. Wiki ingest does not
  use the projection seam, so trusted ingest semantics are unchanged.
  Weekly REM clustering and model-generated draft production are retired;
  the daemon's existing Sunday maintenance pass only recovers historical
  `pending_sources` operations and their cross-store source claims. Existing
  drafts retain their review and read behavior.
- **Effective-applicability gate** — apply refuses before any mutation
  when the approved row would not derive `active` (for example shared
  scope without bounded applicability and typed origins), so an approved
  row genuinely reaches default read/search instead of silently demoting
  back to `pending_review`.
- **Read locator** — every Wiki save response (and the compact
  `tachi_memory(action="save", kind="wiki")` receipt, which
  preserves it) carries a deterministic `read` locator:
  `{"action":"get","id":...,"project":...}` naming the resolved store the
  row actually landed in, so a caller can read the entry back through the
  real facade without reverse-engineering write routing.

Honesty boundary: validation observes snapshot bytes at validation time.
The manifest, the snapshots, and the SQLite write are separate objects;
no cross-filesystem atomicity is claimed between them.

### 7.2 Reference compatibility and closure state

The existing wiki metadata contract keeps `source_refs: Vec<String>`. Typed refs
land in a separate versioned `evidence_refs_v1` field. Writers dual-write the
human-readable string refs and typed refs; readers prefer typed refs and fall back
to strings; exporters render the typed `ref` field when present. Do not change the
type of `source_refs` in place.

For an ordinary memory, a receiving agent can use a compact `search` hit,
`ask.thinking.key_evidence` or `briefing.memories` to locate historical
evidence. Keep the library and project binding together with `id`, `revision`
and any validity window. The optional `references` array preserves the first
eight whole links that fit a 1,024-byte UTF-8 prefix budget. When
`references_truncated` is true, use `get` in the same store to read the full
metadata, including `evidence_refs_v1`. Compare the returned revision before
reusing a decision. A changed revision invalidates the old reading. Matching
revisions alone cannot establish metadata freshness or current task state.
Check the source and the live task separately.

`close_loop` remains the final apply action. Candidate generation does not write
`close_loop.json` and does not call `mark_task_close_loop`. The target proposal
lifecycle is `closure_candidate → pending_approval → applied`; only the applied
transition writes the closure artifact, active wiki projection, and optional
GitHub comment. Apply renders only the approved proposal hash; it must not reread
mutable `result.md` or notes and synthesize different content. Until that lifecycle
lands, candidate producers must not call the current `close_loop` action.

### 7.3 Wiki / Guide delivery into an agent context

Tachi-owned Wiki and Guide records are the runtime source of reusable knowledge.
Wiki provides explanations and evidence; Guide provides applicable procedures.
A native Skill can project a Guide and carry scripts/templates, but a Markdown
export or symlink is not a prerequisite for reading its knowledge. Reading a
Guide neither executes it nor records successful use, and does not grant the
Guide authority over canonical specs or the current user's instructions.

The existing `tachi_memory(action="briefing")` accepts an opt-in
`metadata.knowledge_context` object. This uses the existing metadata slot to
keep the public discovery surface bounded. `save` keeps its arbitrary metadata
semantics; briefing strictly parses only this namespace. Omission preserves
the existing briefing response. A malformed namespace is an error, not a
fallback to a non-incremental briefing.

```json
{
  "action": "briefing",
  "query": "review a Rust database migration",
  "domain": "rust",
  "metadata": {
    "knowledge_context": {
      "context_epoch": "conversation-42-context-1",
      "unit": "body",
      "task_type": "fix_request",
      "stage": "review"
    }
  }
}
```

`context_epoch` identifies a particular retained model context, not an agent
name. Generate a new value for a new conversation, and after compaction or
restore unless the host can positively identify the units still retained.
The required epoch is nonempty and at most 128 bytes. Optional `repo`,
`task_type`, `profile`, and `stage` strings (at most 256 bytes) constrain Guide
applicability; `profile` is a knowledge applicability tag, not a tool-profile
or authorization switch. Project and domain use the existing facade fields.
Unknown applicability does not satisfy a restricted Guide.

The `knowledge` response uses protocol `wiki-guide-context-v1`:

| Field | Meaning |
| --- | --- |
| `units` | Complete delivered units, each with `version` and `content`. `body` includes the full stored text; `summary` does not. Both include authority, lifecycle, provenance, and revision. |
| `unchanged` | Selected versions that the caller confirmed it retains and the server revalidated. Their content is omitted. |
| `withdrawn` | Previously retained versions confirmed changed or no longer retrievable. Stop relying on those versions. Query/top-k changes alone do not withdraw a unit. |
| `unverified` | Retained versions whose store could not be read/validated. Suspend reliance and retry; this is not evidence of deletion. |
| `body_deferred` | Requested bodies not delivered because of the content budget. Any fallback is explicitly a summary unit. |
| `manifest` | Candidate receipt containing the current epoch, server-computed scope, and delivered or revalidated versions. This is not proof that the caller received or retained it. |
| `reset_reason` | `no_manifest`, `context_epoch_changed`, `scope_changed`, or null. A reset ignores the previous manifest and rebuilds current relevant content. |
| `incomplete`, `warnings` | Explicit retrieval/read failures or budget deferral. |

After receiving the response, the host or agent may pass `knowledge.manifest`
back as `metadata.knowledge_context.retained`, **after removing any units it
no longer retains**. Dropped responses cannot advance server-side knowledge:
there is no write to `agent_known_state`. No retained manifest means content
is delivered again. An old manifest paired with a new epoch or project scope
cannot suppress content. A host should keep unverified versions separately
for retry and must not treat their absence from the new manifest as confirmed
withdrawal. The protocol cannot erase text from model history; the host must
apply withdrawals/resets and restore relevant current content as needed.

The scope fingerprint covers library binding, the explicit reading plan, and
the effective role. Query, selection prefix, domain, repo, task type, profile,
and stage changes do not reset the receipt window. They select this turn's
content and revalidate applicability individually; unchanged general knowledge
can stay retained while a Guide for a previous stage is withdrawn. Selection
prefix `/` means both knowledge roots, and trailing slashes are normalized.

A version is `(store, id, unit, revision, digest)`. Store identity is scoped
by the server-computed binding fingerprint; clients cannot authorize extra
libraries through a receipt. Summary and body have separate fingerprints of
their actual delivered content. Even an edit that fails to bump a database
revision is detected by its changed digest. Digests and scope are opaque
64-character SHA-256 strings to echo, not values a caller should invent.
Receipt envelopes require the original epoch, scope, and entries, with at
most 64 unique `(store, id, unit)` entries and a total request namespace of
64 KiB. The receipt window prefers newly delivered units; forgetting a
receipt only causes a later reload.

Wiki uses the existing project/shared search plan. Both Wiki and Guide use
bounded indexed query candidates, filter current validity using one request
time, and apply applicability before the briefing's final top-k. Guide also
uses the existing Guide scoring rules. Neither scans only recent records.
Every held unit is also read by exact `(store, id)`, independently of the
query, with identity-checked storage access, current lifecycle/validity,
supersession, applicability, and role sandbox checks. A failed store read is
reported as incomplete, never converted into a confirmed withdrawal. This
mode supports current active knowledge; historical flags and `scope=memory`
are rejected.

The first version delivers whole units, without paragraph patches. Serialized
unit payloads have a 32 KiB aggregate budget. A body that does not fit can fall
back to a summary of at most 600 Unicode characters; only the summary version
enters the manifest. If provenance plus summary still does not fit, that unit
is deferred explicitly. Metadata/receipts are separate from this content
budget. JSON and Markdown serialize the same complete knowledge packet, and
the old Wiki summary section does not repeat its content in this mode.

This is a request/receipt contract. Automatic host compaction hooks, native
Skill installation/symlink reconciliation, and Guide execution feedback are
separate integrations; this delivery path does not claim those capabilities.

## 8. Retained capture and retired distill/precedent paths

The July D2 forge, D4 re-forge, and D5 decoration sequence is historical, not a
current campaign. [PR #2333](https://github.com/kckylechen1/Tachi/pull/2333)
removed the lesson-forge pipeline. The old 50-row D2 pilot, bulk #1059 ingestion,
and re-forge expansion are not unfinished delivery gates for that retired path.
Any retained post-rank explanation remains advisory; it does not grant authority
or reopen the campaign.

The owner retired [#950](https://github.com/kckylechen1/Tachi/issues/950)'s
pending-to-established promotion, veto/overturn, and adjudication-time recall
work, including #1077 and #1078. Accepted principles belong in reviewed,
versioned repository docs/specs. There is no current establishment writer to
complete under the old sequence.

Completion-time precedent candidate capture still exists. It is separate from
lesson forge: candidates remain pending/advisory and do not gain authority by
being captured, recalled, or attached to a merged PR. The S4 read boundary
under [#2012](https://github.com/kckylechen1/Tachi/issues/2012), including
[PR #2374](https://github.com/kckylechen1/Tachi/pull/2374), exposes
`effective_authority_complete=false`. A raw historical
`authority_complete=true` records source shape, not a trusted adjudication
receipt. A positive authority producer/consumer would require a separate
current contract; its absence is not permission to revive #950.

Session source capture, explicit host-owned outcome labels, typed events,
continuity projections, and daily batch distillation remain supported.
[PR #2382](https://github.com/kckylechen1/Tachi/pull/2382) retired automatic
label/advice producers and the old per-capture distill worker; it did not retire
those retained paths. The source, evidence, recall, and knowledge-delivery
contracts elsewhere in this document apply to their current consumers without
reinstating the removed producers.

## 9. Evaluation surface and the native/Tachi line

Tachi needs a first-class evaluation intake for work it did not dispatch. This
is already frozen in #1066 as an extension of `tachi_agent_eval`; do not create a
second ledger or a parallel `tachi_task` verb:

```text
EvalPacketV1 {
  eval_run_id
  frozen_contract_ref
  execution_origin
  native_child_id?
  artifacts: ArtifactRefV1[]
  tests_run: TestRunV1[]
  producer_engine_receipt?
  verifier_engine_receipt?
  claims: ClaimV1[]
  verdicts: VerdictV1[]
  not_checked: NotCheckedV1[]
}
```

The #1066 `register → observe → adjudicate → get` lifecycle records carrier facts
separately from leader/reviewer judgment. `tachi_task(action="complete")` may
project referenced `eval_run_ids` into the existing append-only eval path. The
surface does not invent a pass when a native host cannot expose its model
identity. Evaluation receipts do not reinstate automatic card evolution or
routing advice, retired by [PR #2336](https://github.com/kckylechen1/Tachi/pull/2336)
and [PR #2382](https://github.com/kckylechen1/Tachi/pull/2382).

Use the host's native subagent by default for ordinary local delegation. Staff
start requires an admitted profile and an explicit `staffing_reason`:
`explicit_user_request`, `durable_cross_session`, `cross_device_remote`, or
`native_subagent_unavailable`. Tachi supervises managed native sessions through
the installed harness protocol. A requested profile/model is not proof of the
effective engine; an unknown native model is not an independent cross-model
verification seat.

Evaluation is by capability and artifact, not legacy lane name:

- evidence compiler: source coverage, atom precision/recall, provenance loss;
- proposal reasoner: grounding, contradiction handling, disposition accuracy;
- verifier: refutation catch rate, independence receipt, false-pass rate;
- renderer: typed-field fidelity and deterministic rebuild;
- recall: exact-anchor hit, authority precision, claim coverage, MRR/recall;
- historical D2/D4/D5 proposals used cold-start behavior change, usefulness
  feedback, and no ranking mutation by D5; those measures do not reopen the
  retired campaign.

## 10. Current delivery disposition

| Area | Current disposition |
|---|---|
| Evidence envelopes, source grounding, field ownership, recall and knowledge delivery | Retained contracts for admitted consumers; use current code and leaf evidence for implementation status |
| Recall quality | [#2113](https://github.com/kckylechen1/Tachi/issues/2113) needs reviewed real queries and measured outcomes; the old example corpus below is not that evidence |
| Lesson forge, D2 pilot, bulk ingestion, re-forge campaign | Retired under PR #2333; no revival through the old delivery sequence |
| #950 / #1077 / #1078 establishment, overturn, adjudication recall | Owner-retired; accepted principles remain in versioned repo docs/specs |
| Completion candidate capture and S4 reads | Retained advisory path; positive authority work needs its own current producer/consumer contract |
| Native/external evaluation receipts | Preserve carrier facts and reviewed outcomes without restoring retired routing/card advice |

### 10.1 Historical recall discriminators

These were the original failure examples. They remain useful review questions,
but this table does not assert that each case is RED on current `main`. Current
work needs a reproduced failure or the reviewed real-query evidence in #2113.

| Case | Historical failure | Required behavior |
|---|---|---|
| exact `#1002` current-work query | advisory memories/wiki rank without a #1002 snapshot while confidence is high | resolved #1002 snapshot is present; advisory rows cannot outrank the required anchor |
| missing issue/doc anchor | high confidence or a dispatch recommendation is still possible | `grounding_status=missing_anchor`, confidence is not high, no dispatch recommendation |
| old compound distill crowding | an old multi-topic distill wins over an exact current-work ref | current-work partition wins; distill remains advisory expansion |
| same candidate ids, wrong authority | ask/search parity passes despite no required-authority source | claim coverage fails and response reports the missing authority |
| synthesis provider timeout/fallback | top-level remains `completed` while nested synthesis timed out; effective engine and degraded state are absent | evidence survives, but overall result is `partial/preview-only` with timeout/fallback receipt and unchanged evidence confidence |
| truncated synthesis | `completed/high/gaps=[]` | `partial`, explicit truncation gap, unchanged evidence confidence |

The old D2 pilot and its expansion gates are retired with the producer. Captured
leader rulings remain advisory evidence; #950 is not an alternative authority
path around that retirement.

Explicitly abandoned:

- reopening PR #1005;
- redoing landed D1/D3 or reviving #552 as a separate campaign;
- automatic issue close/body edit/doc edit;
- free-text substring verdict classifiers;
- `/gh/...` as a second GitHub truth store;
- closed/merged implying established precedent;
- Summary participating in judgment, ranking, or authority;
- D5 changing retrieval;
- a cron/resident curator before bounded manual evidence exists.
