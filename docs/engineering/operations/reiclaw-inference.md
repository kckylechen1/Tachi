# ReiClaw inference pilot

Tachi can serve enrolled text and function-tool profiles to ReiClaw over an owner-local Unix socket. The daemon creates the socket only when launched with `--daemon --inference-broker`. The production endpoint is fixed at `https://api.openai.com/v1/responses`. A local fixture exercises the protocol without paid traffic.

## Operator setup

Use the existing Vault workflow to enroll a model-API account for OpenAI, review its reconciliation plan, and apply it. The account must have an active API-key entry or pool usable by the `reiclaw` recipient. Obtain the exact served model ID, maximum context and upper input/output rates for the owner's account. Rates are positive integer micro-US dollars per million tokens. Include applicable pricing tiers in the upper rates.

```sh
tachi broker enroll-responses --account-id "$account_id" --model "$served_model" \
  --context-tokens "$maximum_context" --prompt-micros-per-mtok "$input_rate" \
  --completion-micros-per-mtok "$output_rate"
```

For a discounted cached-input price, add `--cached-prompt-micros-per-mtok "$cached_rate"` at enrollment. It accepts zero through the regular prompt rate. Omitting it preserves the regular price for all input, including on older snapshots. The broker discounts at most the reported input count, adds output cost and rounds up once. Usage includes `cached_input_tokens` and `reasoning_tokens` only when the provider reports those details. Both are subsets of the respective input and output totals.

Enrollment creates the initial `openai.default` binding in the existing catalog. Repeating identical enrollment is safe. Conflicting bindings are refused. The daemon checks the catalog revision, current account, recipient, Vault lock, pool health and ACL before each send. The caller has no Vault-admin verb. The owner can use `tachi vault lock` to refuse new leases. Calls that already hold a credential may finish.

## Wire version 1

Connect to `$TACHI_HOME/inference/v1.sock`. Its directory has mode 0700, the socket has mode 0600, and the daemon checks the peer's effective UID. Processes running as the owner share that local principal. Use one connection per operation. Send one UTF-8 JSON object followed by LF and leave the invoking connection open for replies. A minimal discovery request is:

```json
{"v":1,"request":{"op":"hello"}}
```

1. Check that discovery advertises `uncapped_calls`. An older daemon requires a per-call monetary limit. Upgrade the daemon before using this client. Read `epoch` and the monotonic seconds counter `tick` from discovery. Mint an invocation ID as `<epoch>.<tick>.<fresh-v4-uuid>`. Set `scope` to `{"agent":"default","purpose":"chat","conversation":"<uuid>","turn":"<uuid>"}`.
2. Send `admit` with `id`, `scope`, `alias:"openai.default"` and the complete `call`. The admission receipt supplies the opaque `binding`, model, revisions and rates. Persist the correlation ID on the body side before opening the invocation.
3. Send `invoke` with the same `id`, `scope`, `binding` and `call`. The body contains Responses input items and an output token limit and a deadline. A minimal call follows.
4. Read newline-delimited output frames followed by the receipt. Live `event` frames are provisional deltas. The `output` frame is the final text/refusal/function snapshot. Replace the provisional output with that snapshot. Execute tools in ReiClaw only after the invoking turn's terminal policy permits it. Repeated invocation returns the existing state or receipt. It cannot reconstruct lost content. Discard an unterminated final line after a disconnect and use the scoped receipt operation.
5. Send `receipt` or `cancel` on another connection with the same `id`, `scope` and `binding`. A cancel reply may still report `running` while the invoking handler drops the provider socket. Closing the invoking socket abandons that provider call. Detaching a phone subscriber should leave its conversation's invoking socket open.

```json
{"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"Hello"}]}],"stream":false,"max_output_tokens":128,"deadline_ms":10000}
```

Calls can include `instructions`, `temperature`, user and assistant text, `function_call` and `function_call_output` history and function tools with `name`, `description`, `parameters` and `strict`. Tachi supplies the model, authentication and `store:false`. Tool definitions enable automatic tool choice and parallel calls. Vision, reasoning-history items, hosted tools, OAuth and caller-selected providers require separate acceptance.

### Per-call reasoning

Check for `reasoning` in `hello.capabilities` and use an enrolled model that supports the effort. Add `"reasoning":{"effort":"medium"}` to both copies of the call. Valid efforts are `low`, `medium` and `high`. Omit `temperature`. The broker passes the effort upstream with `store:false` and discards opaque reasoning items. It never returns them as conversation history. Without the opt-in, a reasoning output item still produces `protocol_error` with `unsupported_output`.

| Call | Maximum output tokens | Maximum deadline | Upstream idle timeout |
| --- | ---: | ---: | ---: |
| Default | 8,192 | 60,000 ms | 15 s |
| With reasoning (`hello.reasoning_limits`) | 32,768 | 300,000 ms | 120 s |

The enrolled context limit also applies. The request cap is 256 KiB, with 128 history items, 64 tools and 64 KiB of tool schemas. The cap per SSE data event is 64 KiB. The cap on the whole upstream response is 1 MiB. The broker admits four active invocations and 32 socket handlers. When all 256 reservation slots are occupied, the oldest settled call makes room for a new admission. Active calls and unused reservations retain their slots. Connect timeout is 5 seconds and consumer write timeout is 3 seconds. The same scope and binding still retrieve an evicted receipt until five minutes from the ID tick. A restart rotates the epoch. Old bindings get `binding_denied` and old IDs get `expired_id` on admission. Production uses one POST with proxying, redirects and retries disabled.

A client that sends the retired `call.budget_micros` field receives `call_budget_retired` before admission or upstream transmission. Upgrade the client to use this protocol. The terminal receipt records cost using the returned token counts and the enrolled rates, rounded up to the next microdollar. Unknown usage or cost is JSON null. A decoded terminal response retains its provider state, model and usage even when output validation or local delivery fails. The delivery field distinguishes a pending, written or interrupted final output frame. Count a receipt once using its invocation and attempt ID. A 401/403, 429 or 5xx is identified by `detail`. Transport loss, a missing terminal event, a deadline after transmission, and incomplete delivery may leave the outcome unknown. Keep any permitted partial output. Never automatically replay an uncertain invocation or switch to a direct provider. A cancellation after transmission does not establish upstream billing.

## Local settlements and activity

The daemon appends terminal receipts and delivery updates to the private, single-link `$TACHI_HOME/inference/settlements.jsonl` (0600 on Unix). The sibling `.settlements.lock` serializes writers. The ledger includes correlation IDs, scope, alias, model, timestamps, a call digest and public receipt data. It excludes prompts, instructions, tool schemas, arguments and results, completions, raw provider errors and Vault identifiers. Keep the ledger private. A disk write failure is logged and the current daemon retains its live receipt.

Inspect retained history across daemon restarts with the read-only command below. It uses the latest complete line for each ID and ignores a torn final line. Above 4 MiB the broker atomically compacts to the latest 5,000 distinct IDs. Disk history cannot authorize another invocation.

```sh
tachi broker settlements --agent default --purpose chat --alias openai.default --limit 50 --json
```

Filters are optional and match exactly. Totals cover all retained matches before the newest-first display limit (default 50). Use `--limit 0` for totals alone. Counts include all settlements and the subset in state `completed`. Token and cost totals sum known values only. Omit `--json` for text.

ReiClaw activity is disabled by default. Enable it locally to expose conversation metadata to authorized harness activity readers.

```sh
tachi harness activity --enable reiclaw
tachi harness activity --harness reiclaw
tachi harness activity --disable reiclaw
```

The view groups settlements by conversation UUID, keeps the 512 most recently active conversations and shows a sanitized `agent/purpose (alias)` title, first admission, latest settlement and `reiclaw://conversation/<uuid>`. A missing or unreadable ledger reports `reiclaw_unavailable`.

## Owner rollback

Create `$TACHI_HOME/inference/paused` in the broker's private directory. Wait for `hello` to report `paused:true` and `active:0`. While draining, query the receipts of known in-flight turns, allow them to finish or explicitly cancel them. The pause also fences unused existing admissions and survives restart. Once outstanding outcomes have been accounted for, the owner can restore the verified direct ReiClaw profile at a turn boundary. Rollback restores the ReiClaw client configuration. Keep a Tachi version that understands the enrolled Responses catalog row. Older readers can fail to list aliases on that database. Remove the pause file only to explicitly resume broker routing.

The broker holds an exclusive lock on `$TACHI_HOME/inference/v1.lock` (single-link regular file) across all databases in that home and records its PID together with the owned `v1.sock` device and inode. Clean shutdown removes the owned socket and clears the lock record before releasing the lock. After a crash, the next lock holder automatically removes an orphan `v1.sock` only if `v1.lock` recorded that exact `(dev, ino)`, a non-blocking connection probe returns `ECONNREFUSED`, and a second metadata check confirms the same owner, device and inode. An active listener, an unmanaged legacy socket without matching lock ownership, a non-socket path (including a symlink), a foreign owner or any other probe error stops startup without unlinking the path.

The operator's account-event audit records the attempt ID and an opaque credential version at lease time. A lease alone does not prove a POST. Public receipts omit Vault identifiers. Prompts, tool arguments/results, completions and raw upstream errors do not go through the Tachi LLM recorder. Run `python3 scripts/dogfood_e2e.py --tachi /path/to/tachi --only inference` for local CLI enrollment, locked-Vault refusal, rollback status and restart checks. This pilot leaves the ReiClaw client, installed-pair comparison and live-default cutover as separate milestones.
