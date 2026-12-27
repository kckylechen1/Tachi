# CI applicability and PR scheduling

This document allocates CI execution. Review, acceptance and authority are
defined in [`dispatch-lifecycle.md`](../architecture/dispatch-lifecycle.md).

## Execution seats

Required PR and main workflows use standard GitHub-hosted VMs. Full CI's
Rust workspace runs on `macos-15` (Darwin arm64), or on the owner's Mac while
`MACOS_RUST_RUNNER` is set (see [Local macOS seat](#local-macos-seat)); its
setup, secret scan and acceptance jobs run on `ubuntu-24.04`. The Windows observation matrix
continues on `windows-latest`. Owner/event admission, scope profiles and
same-run job requirements remain unchanged.

The TypeScript CLI and OpenClaw plugin are retired. Their dedicated `node` job
family and `node_cache` applicability profile are removed. The native Node
bindings package (`crates/memory-node`) and its manual build/publish workflow
were retired 2026-11-18 (owner adjudication; #2143).

Since 2026-10-22 (owner decision) the main ruleset requires only `acceptance`,
and the former `Linux acceptance` check and its self-hosted seat
(`tachi-conformance`) are retired. Observational Linux Rust checks run in the
standalone `.github/workflows/rust-linux.yml` workflow.

Each Rust job owns its workspace target. Hosted jobs use two build jobs and
four test threads. Dev/test debug symbols are disabled to fit standard runner storage;
debug assertions, test inventory and feature checks remain enabled.  The VM
owns cleanup.

On hosted `macos-15` (`vars.MACOS_RUST_RUNNER == ''`), the macOS Rust job caches
Cargo registry/git sources and `target/debug`, excluding incremental state. When
running on the disposable local macOS VM (`MACOS_RUST_RUNNER` set), Actions
cloud cache restore and save are skipped. It does not cache Cargo
credentials/configuration, installed tools, JUnit reports or acceptance
receipts. Cache keys separate runner OS, architecture, VM image version, pinned
toolchain, manifests/lockfile, Cargo configuration and the owning workflow/setup
action. A source-SHA suffix records each saved build. Fallback stays within the
same build inputs. Cargo still checks source freshness. Only a successful main
job saves a cache. A cache hit cannot authorize test reuse. Windows jobs keep
isolated cold builds.

A public repository can use these standard hosted runners without consuming
private-repository minutes. Larger paid runners are not selected. A runner
image, tool download, capacity or storage failure remains a failed or blocked
check; it never reduces coverage or accepts missing evidence.

The Windows `physical-db-identity-windows` matrix is observational (owner
adjudication 2026-09-23): all three crate legs run in the standalone
`.github/workflows/windows-identity.yml` workflow on `windows-latest` under the
same owner admission and applicability as `rust`, so `Full CI`'s `acceptance`
job does not wait on Windows runner duration. Windows releases remain
prohibited until #1963 is fixed.

The tachi-server leg also builds a native debug binary and runs the loopback
MCP smoke tests. In the Actions run, download the
`tachi-windows-smoke-<tested-commit-sha>` artifact and extract `tachi.exe`.
Check `tachi.exe --version` against the tested commit (for a PR, typically the
CI merge commit), then run the matching checkout's scenarios in PowerShell:

```powershell
python scripts/dogfood_e2e.py --tachi C:\path\to\tachi.exe --only headerless_connector_learns_what_is_missing,save_get_and_miss
```

The script uses disposable data and a loopback daemon. The artifact and these
observational checks are not a Windows release or evidence of native Staff,
cross-host execution, or ext4 certification.

The Linux `rust-linux` job is observational as well. It runs in the standalone
`.github/workflows/rust-linux.yml` workflow on `ubuntu-24.04` under the same
owner admission and applicability as `rust`; the macOS `rust` job remains the
gate, and `Full CI`'s `acceptance` job does not wait on Linux runner duration.

## Optional admission for an external Lander

`scripts/tachi_ci_queue.py` plans one pass for a single repository and its
`main` branch on the Lander host (Linux, Python 3.10+, local flock). It runs
no candidate code and has no GitHub client. The Tachi repository's own
Actions runners, required checks and deployment process are unchanged.

The trusted poller provides a complete open-PR snapshot on stdin. Each row
contains seven space-separated fields in this order.

```text
PR HEAD_SHA SOURCE_REF TARGET_REF DRAFT MERGE_ELIGIBLE COMPARISON_SHA
```

Use lowercase `true`/`false` and full Git object IDs. The poller checks
pagination and derives eligibility from current repository policy. A confirmed
empty list produces no rows. The live main tip must come from an independent
ref lookup. A PR's comparison point can lag main.

```bash
python3 -I scripts/tachi_ci_queue.py --repo "$repo" --base "$main_tip" \
  --slots 2 --docs-lane 0 < "$snapshot"
```

Preview prints `tachi.ci.queue.v1` JSON without saving it. A compatible
poller holds `~/accept-poller/lock` on fd 8 across `--publish`, validation
and worker reservation. This mode atomically replaces
`~/accept-poller/tachi-queue.json` and prints only `PR HEAD_SHA final|verify`
assignments. Failed planning must stop dispatch. A successful empty answer
also launches nothing.

- `items` keys work by repository, target, PR and full head. Use the attempt
  when consuming a handoff. Read `owner` to route review and code findings
  to the author, or infrastructure failures and ambiguous evidence to the
  operator. Terminal review receipts remain blocked. Repair and retry
  budgets stay with the worker.
- `active` reports held PR locks, including jobs absent from the current
  snapshot. `retired` reports replaced and missing heads since the previous
  publication. No worker is killed. A lock with unknown metadata reserves a
  final lane. Real CI slot locks also reduce the available capacity.
- `dispatch` caps all workers at the configured slot count and allows at most
  one final candidate. An outstanding merge reserves that lane until
  reconciled. Other lanes can verify held or otherwise ineligible-to-merge
  work. A worker must never promote a verify assignment to merge.
- Reuse candidates on current main take priority. Otherwise the first observed
  eligible time wins, with retries behind untouched work on a tie. A main
  change preserves queue age. A new head starts over. The view is advisory
  and bounded to one snapshot and its immediate retirements. Recovery
  recomputes eligibility from GitHub, held locks and per-head receipts in
  `~/hv-receipts`.

The worker still has to verify the exact head, base, tree and required
review, recheck live authorization, and serialize any merge itself.
A receipt can wake the poller. Pass `--wake` on these calls to reconcile
the full snapshot and fill available slots without consuming environment,
review or merge retries before the next regular pass. A receipt never
grants permission to merge.

## CI applicability

The required job inventory remains closed. `.github/acceptance-plan.json`
(schema 4) records which job families may be inapplicable, and
`.github/scripts/ci_scope.py` derives the profile from immutable Git objects.
Labels, PR descriptions and caller-written path lists never select a profile.

| Profile | Eligibility | Execution retained |
| --- | --- | --- |
| `full` | Default; every unclassified or mixed change, Rust-embedded or governance-locked docs (`RUST_OR_GOVERNANCE_LOCKED_DOCS`), non-Markdown fixtures, shared/build/security paths, unproven/non-merge pushes and all manual events | Complete matrix. Main requires full workspace evidence and fresh `portable-kernel` boundary checks. Manual runs execute both. |
| `docs_prose` | PRs that only add, modify, delete, or rename regular non-executable, non-symlink `.md` files under `docs/**/*.md`, `wiki/**/*.md`, or `cards/**/*.md` outside `RUST_OR_GOVERNANCE_LOCKED_DOCS` | Setup policy, applicability/acceptance/crate-scope tests, release-version checks, secret scan, unconditional observational Windows matrix; no Rust job |
| `archive_prose`, `operational_prose` | Retained schema-4 prose profiles (also exclude only `rust`) | Same retained checks as `docs_prose`; no Rust job |

The retired `node_presentation` and `node_cache` profiles are rejected. Changes
at former plugin/CLI paths or workflow cache settings receive the conservative
`full` profile.

Rust-embedded docs (`README.md`, `README.zh-CN.md`, `README.classical.md`,
`docs/INSTALL.md`, `docs/engineering/architecture/portable-kernel-split.md`,
`docs/engineering/architecture/downstream-sync-surface.md`), contract-test-read
docs listed in `memory-action-contract-v1.fixture.json`, governance docs
(`AGENTS.md`, `CLAUDE.md`, `docs/engineering/architecture/dispatch-lifecycle.md`,
`docs/engineering/architecture/issue-portfolio-governance.md`,
`docs/engineering/operations/ci-scheduling.md`), and any non-Markdown file
(such as `docs/**/*.json` fixtures) remain
`full`. Native Node, transport, daemon, credentials/config, protocol and
package/build inputs remain full. Executable-mode or symlink changes, dirty
source, missing/shallow ancestry and invalid inputs never reduce coverage.
Workflow, shell/YAML, tool pin, version, hook and classifier edits stay full.
Expanding prose eligibility requires source review of consumers, enforced by a
dynamic `include_str!`/`include_bytes!` `.md` guard in `test_ci_scope.py`.

The retired-tool prose scanner has been removed under the repository cleanup
scope. A word in documentation is not a tool invocation: native tool names and
facade actions have different namespaces. CI continues to verify retired
routes against the actual router and removed actions against the typed wire
parser. Documentation accuracy is reviewed with the affected behavior; source
text cannot grant itself a CI exemption.

When `rust` runs on `pull_request`, `.github/scripts/ci_affected_crates.py`
computes the fail-closed reverse-dependency closure from `cargo metadata`
(`normal`, `dev`, and `build` dependencies), explicit cross-crate
`include_str!` source edges (`portable-server`, `memcore`, and
`memory-server-runtime` -> `tachi-server`), and `tachi-contract-tests`.
Ordinary non-locked `.md` edits alongside crate changes do not force
`--workspace`, whereas any change outside workspace member directories (root
manifests, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/**`, `.config/**`,
`.github/**`, `scripts/**`, locked docs, or non-Markdown docs/fixtures), any
symlink/structural change, or any git/metadata ambiguity fails closed to
`--workspace`. `Verify portable-kernel feature boundary` runs on `pull_request`
only when `portable-kernel` is in the affected crate set (or on `--workspace`
fallback), and always runs on `push` to `main` and `workflow_dispatch`. Clippy,
formatting, `cargo-audit`, and doc tests continue to run whenever `rust` runs.
Release-version validation and its tests run once in the required setup job.

If an exempted prose document gains a build, runtime or test consumer, add it
to `RUST_OR_GOVERNANCE_LOCKED_DOCS` in `.github/scripts/ci_scope.py` in that
same change. Classifier, acceptance-plan, workflow and scheduling-policy
changes themselves stay full.

The setup job publishes the profile and checkout tree; acceptance independently
recomputes the profile from its checkout and always requires a matching
successful producer, including when the recomputed profile is `full`.
Non-full profiles also require the same valid checkout-tree identity; two
missing identities cannot match. Manual runs always execute the full suite.
A permitted skipped job is reported as
`not_applicable`, with the profile and Git identity, never as a test PASS.
Failures, cancellations, unknown outcomes, or missing/extra job rows still
refuse acceptance. Windows remains unconditional and observational with its
original raw outcome reporting and release restriction.

The protected `acceptance` check remains in place. Build and validation policy
changes themselves take `full`; the classifier never exempts its own edits.

## Main validates merged results (owner decision 2026-10-31)

This replaces the 2026-10-08 PR-authoritative scheduling (strict up-to-date
PRs plus a lightweight `post_merge` profile on main).

- A PR's current head must pass `acceptance` before merge. A PR is **not**
  required to be up to date with `main`, so another merge advancing the base
  does not force a rebuild of every open PR.
- Every push to `main` runs the full job matrix. A merge that changes the
  tested tree always runs the workspace tests again. This covers interactions
  between PRs that were each green on their own base. There is no
  `post_merge` profile.
- A red `main` is fixed or reverted promptly. CI cancels superseded PR runs;
  main runs finish their own integration checks and save successful caches.
- The main ruleset keeps requiring pull requests and `acceptance` from GitHub
  Actions (app 15368) with no bypass actors, and keeps deletion and
  non-fast-forward protection. The strict up-to-date requirement is turned
  off. No additional human review count is imposed; the independent review
  requirements in `dispatch-lifecycle.md` remain in force.

### Reusing a full workspace test on main

The first main run can reuse the `nextest run --workspace --locked --profile ci`
step independently on macOS and Linux. The setup job reads GitHub's commit,
workflow run and job records for a single merged, same-repository owner PR.
The PR must have passed `acceptance` and its platform job, including an actual
workspace run followed by a successful `Full nextest v1` marker. A scoped
`-p` selection cannot emit that marker. The marker binds the PR number and head,
the checked-out merge tree, the runner image and architecture, the Rust and
nextest tools, the test profile settings and, on Linux, bubblewrap.

GitHub may report a failed workflow despite a successful `acceptance`.
Reuse then requires every non-successful job to be a completed failure
of an identified observer in the acceptance plan. A failed Linux observer
cannot supply a Linux result. Raw failures remain visible. A cancelled
or unexplained failure forces fresh tests.

Each main job compares its own clean checkout and tools to that evidence.
A match links the source run in the job summary. No PR cache, log or test
artifact is imported. A reused step produces no new JUnit timings. On a
cold cache the other builds still seed a main cache. A reuse hit preserves
an existing warm cache. The other jobs and acceptance checks run normally.
Missing, ambiguous or stale evidence and API errors select fresh execution.
Re-run the main workflow or use `workflow_dispatch` to force fresh tests.
Deployment and release verification obligations are unchanged.

## Hand off a PR to a local observer

`scripts/tachi_ci_handoff.py` runs on macOS or Linux with Python 3.10+
and an authenticated GitHub CLI (tested with 2.107). It reads same-repository
GitHub.com PRs using Tachi's `main`, `ci.yml` and `acceptance` profile.
It writes only to a private local state directory. The existing repair
sidecar and merge owner keep their roles.

From the repository root, register the PR number, full head SHA and any
upstream PR numbers. Omit `--after` for a root PR. The submitting agent
can exit once the coordinator has the submission.

```sh
state="$HOME/.tachi-ci"
repo=kckylechen1/Tachi
tachi_ci_handoff() {
  python3 scripts/tachi_ci_handoff.py --state "$state" --repo "$repo" --pr "$pr" "$@"
}
tachi_ci_handoff submit --head "$head" --after "$parent"
tachi_ci_handoff status
```

On the coordinator, use the same variables and function to consume IDs
from the [GitHub CLI event stream](https://cli.github.com/manual/gh_event_listen).
The pipeline runs in the foreground. No service is installed.

```sh
gh event listen --resource "https://github.com/$repo/pull/$pr" --follow \
  --event com.github.pull_request.head.changed.v1,com.github.pull_request.state.changed.v1,com.github.pull_request.check_suite.status.changed.v1 \
  --jq '.id' | tachi_ci_handoff notify github
```

Run `tachi_ci_handoff reconcile` once after attachment or reconnection to cover the
gap before events start. Refresh dependent PRs after an upstream merge.
Omit `--pr` on the underlying script for a repository-wide offline `status`
or a single `reconcile` pass over unfinished submissions. Output is one JSON
object per PR. A nonzero exit means the input or readback needs attention.

A producer can also report a push or CI attempt using its saved receipt.
The existing DGX2 sidecar does not emit these commands yet.

```sh
tachi_ci_handoff notify pi --receipt "$repair_id" --previous-head "$head" --head "$new_head"
tachi_ci_handoff notify ci --receipt "$delivery_id" --head "$new_head" --run "$run" --attempt "$attempt"
```

- A receipt only wakes a registered PR. Reusing an ID with different fields
  from the same source fails. Replays reuse the last completed observation
  unless a readback was interrupted. Each source can record 4,096 IDs per PR.
  Reconcile explicitly if the limit is reached.
- `observed.pr_base` is the PR comparison point and `observed.base` is the
  open target branch tip. On success, `observed.ci.base`, checkout and tree
  come from the acceptance job's `candidate_identity.py` record. A workflow
  link can change after a push or retarget. Missing identity, ambiguous jobs
  and incomplete pages leave no positive decision.
- `needs_triage` distinguishes a runner acquisition failure and a timeout
  using the required job's annotations. A red observer can coexist with a
  passing `acceptance`. Any matching attempt in progress returns to
  `waiting_ci`, including a rerun of an older workflow. When several
  runs finish, the latest GitHub Actions check must identify one job
  in a matching suite.
- After independent review, run
  `tachi_ci_handoff review --head "$reviewed_head" --base "$reviewed_main"`.
  This records the exact pair locally. A change invalidates the marker.
  Review the integration delta when main moves past the tested base.
  A tested base outside main's history requires applicable CI even if
  the current pair has been reviewed.
- `needs_authorization` and `auto_merge_observed` describe the handoff.
  The observer cannot authorize a repair, approve, merge or deploy. Only a
  merged PR into main with a merge SHA yields `merged_observed`. Record the
  review evidence in the PR as usual.

## Local macOS seat

Owner decision, 2026-12-24: hosted macOS runners were often not acquired, which
left finished PRs without their required check. The macOS Rust job may run on
the owner's Mac instead, only inside a disposable VM. No other job may.

- **Switch.** The repository variable `MACOS_RUST_RUNNER` holds the runner label
  `tachi-macos-vm`. Delete the variable to return to `macos-15`. While set, the
  `rust` job skips GitHub Actions cloud cache restore/save. If the Mac is
  off while it is set, the job waits; switch back and rerun.
- **One job per VM.** `scripts/macos_ci_runner.py serve` clones the stopped base
  VM, registers the clone as a single-job runner, and deletes it afterwards.
  launchd repeats it. `gh` and its credentials stay on the host.
  After 30 minutes without a job the host asks GitHub to remove the runner and
  replaces the VM. A job gets 70 minutes. If GitHub does not answer, a VM
  without a job is replaced after 70 more minutes.
- **Boundary.** No host directory is shared. Softnet blocks the host and private
  networks. The guest reaches one host port, a relay that opens only GitHub,
  crates.io, static.rust-lang.org and the Actions storage hosts. `prepare`
  refuses a base VM that fails this check.
- **Who can use it.** The job keeps its owner-only, same-repository condition.
  Keep Actions approval at "all external contributors": an outside PR can edit
  its own workflow, so approval is what stops it from naming this label.
- **Platform.** The VM runs the base image's macOS release, not `macos-15`.
  Release binaries are still built on hosted runners.

Set up a Mac once. Tart, the Softnet helper, the runner archive and the
PowerShell archive live in `~/Library/Application Support/TachiCI`. macOS runs
at most two macOS VMs at a time, so other VM runners on the same Mac count.

```bash
tart clone ghcr.io/cirruslabs/macos-tahoe-base:latest tachi-ci-base
tart set tachi-ci-base --cpu 16 --memory 32768 --disk-size 120
# unpack the GitHub runner into /Users/admin/actions-runner and install rustup
"$HOME/Library/Application Support/TachiCI/bin/macos_ci_runner.py" prepare
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/local.tachi.macos-ci-runner.plist
```

Install a reviewed copy of the script into that directory. Never point launchd
at a checkout. The agent needs `KeepAlive` and an `ExitTimeOut` of 400 seconds, so
that a stopped service can delete its VM. Run `prepare` again after the pinned Rust version changes.

## Earlier self-hosted seats

The self-hosted seats existed while the repository was private, to save
hosted minutes. Once the repository went public, standard hosted runners cost
nothing. The `tachi-conformance` seat was retired on 2026-10-22. On
2026-11-08 the last registered runner was deregistered and its service
disabled, and the shared-host Cargo gate snapshot, runner hygiene scripts,
and runbook were deleted. Apart from the
macOS seat above, do not route PR code to a self-hosted runner on this public
repository.
