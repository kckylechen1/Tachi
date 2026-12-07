//! Discriminating tests for the build broker (#894 S2c).
//!
//! Each of these fails if the property it names is broken — they are not
//! smoke tests. In particular `diverged_source_never_bare_reuses_the_resident_target`
//! is THE poisoning defense: delete the divergence branch in `plan_target` and
//! it goes red.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use memcore::MemoryStore;

use super::runner::{BuildOutcome, BuildRun, BuildRunner};
use super::target::{
    plan_target, LineageOracle, TargetGeneration, TargetSlotKind, TargetSlotState,
};
use super::ticket::{
    submit_ticket, BuildCommand, BuildTicket, CancelOutcome, SourceIdentity, TicketState,
    MAX_TICKET_ATTEMPTS,
};
use super::{
    abandon_stale_slot, cancel_queued_ticket, execute_ticket, load_receipt, pending_tickets,
    run_next, slot, ExecutorSeat, LEFT_QUEUE,
};

const MAIN_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const DESCENDANT_SHA: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const FORK_SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";
const REPO: &str = "/repo";

// ─── fakes ──────────────────────────────────────────────────────────────────

/// Lineage answers from an explicit list of same-line pairs — so one test can
/// have "resident diverged, scratch on-lineage" without a git repo.
struct FakeLineage {
    same_pairs: Vec<(String, String)>,
}

impl FakeLineage {
    fn none() -> Self {
        FakeLineage {
            same_pairs: Vec::new(),
        }
    }
    fn with(pairs: &[(&str, &str)]) -> Self {
        FakeLineage {
            same_pairs: pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
        }
    }
}

impl LineageOracle for FakeLineage {
    fn same_lineage(&self, _repo_root: &str, a: &str, b: &str) -> Result<bool, String> {
        Ok(self
            .same_pairs
            .iter()
            .any(|(x, y)| (x == a && y == b) || (x == b && y == a)))
    }
}

/// A runner that never touches git or cargo, but records what the broker asked
/// it to do — and, crucially, measures how many builds are in flight at once.
struct FakeRunner {
    outcome: BuildOutcome,
    run_error: Option<&'static str>,
    /// Held for this long inside `run`, so an overlap would actually be observed.
    hold: std::time::Duration,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    cleared: Mutex<Vec<String>>,
    ran_on: Mutex<Vec<(String, String)>>,
}

impl FakeRunner {
    fn new(outcome: BuildOutcome) -> Self {
        FakeRunner {
            outcome,
            run_error: None,
            hold: std::time::Duration::from_millis(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            cleared: Mutex::new(Vec::new()),
            ran_on: Mutex::new(Vec::new()),
        }
    }
    fn holding(outcome: BuildOutcome, hold: std::time::Duration) -> Self {
        let mut r = FakeRunner::new(outcome);
        r.hold = hold;
        r
    }
    fn cleared_targets(&self) -> Vec<String> {
        self.cleared.lock().unwrap().clone()
    }
    fn targets_built_on(&self) -> Vec<String> {
        self.ran_on
            .lock()
            .unwrap()
            .iter()
            .map(|(_, t)| t.clone())
            .collect()
    }
}

/// A runner whose checkout step refuses one specific sha — the shape of every
/// real reason a ticket can never run (a dirty seat, a sha git cannot resolve, a
/// corrupt object). Everything else builds fine.
struct RefusingRunner {
    refuse_sha: String,
    ran: Mutex<Vec<String>>,
}

impl RefusingRunner {
    fn new(refuse_sha: &str) -> Self {
        RefusingRunner {
            refuse_sha: refuse_sha.to_string(),
            ran: Mutex::new(Vec::new()),
        }
    }
    fn ran_tickets(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }
}

impl BuildRunner for RefusingRunner {
    fn prepare_checkout(&self, _checkout: &Path, source: &SourceIdentity) -> Result<(), String> {
        if source.head_sha == self.refuse_sha {
            return Err(format!(
                "executor seat checkout is dirty; refusing to check out {} over it",
                source.head_sha
            ));
        }
        Ok(())
    }

    fn run(
        &self,
        ticket: &BuildTicket,
        _checkout: &Path,
        _target_dir: &Path,
    ) -> Result<BuildRun, String> {
        self.ran.lock().unwrap().push(ticket.ticket_id.clone());
        Ok(BuildRun {
            outcome: BuildOutcome::Success,
            exit_code: Some(0),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
        })
    }

    fn clear_target(&self, _target_dir: &Path) -> Result<i64, String> {
        Ok(0)
    }
}

impl BuildRunner for FakeRunner {
    fn prepare_checkout(&self, _checkout: &Path, _source: &SourceIdentity) -> Result<(), String> {
        Ok(())
    }

    fn run(
        &self,
        ticket: &BuildTicket,
        _checkout: &Path,
        target_dir: &Path,
    ) -> Result<BuildRun, String> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        self.ran_on
            .lock()
            .unwrap()
            .push((ticket.ticket_id.clone(), target_dir.display().to_string()));
        if !self.hold.is_zero() {
            std::thread::sleep(self.hold);
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if let Some(error) = self.run_error {
            return Err(error.to_string());
        }
        Ok(BuildRun {
            outcome: self.outcome,
            exit_code: match self.outcome {
                BuildOutcome::Success => Some(0),
                BuildOutcome::Failed => Some(101),
                BuildOutcome::Interrupted => None,
            },
            stdout_tail: String::new(),
            stderr_tail: String::new(),
        })
    }

    fn clear_target(&self, target_dir: &Path) -> Result<i64, String> {
        self.cleared
            .lock()
            .unwrap()
            .push(target_dir.display().to_string());
        Ok(1_024)
    }
}

// ─── fixtures ───────────────────────────────────────────────────────────────

fn seat() -> ExecutorSeat {
    ExecutorSeat {
        checkout: PathBuf::from("/seat/checkout"),
        resident_target: PathBuf::from("/seat/target-resident"),
        scratch_target: PathBuf::from("/seat/target-scratch"),
    }
}

fn source(head: &str) -> SourceIdentity {
    source_in(REPO, head)
}

fn source_in(repo: &str, head: &str) -> SourceIdentity {
    SourceIdentity {
        repo_root: repo.to_string(),
        base_sha: MAIN_SHA.to_string(),
        head_sha: head.to_string(),
    }
}

fn ticket(id: &str, head: &str) -> BuildTicket {
    ticket_in(REPO, id, head)
}

fn ticket_in(repo: &str, id: &str, head: &str) -> BuildTicket {
    BuildTicket::new(
        id,
        source_in(repo, head),
        BuildCommand {
            program: "cargo".to_string(),
            args: vec!["build".to_string()],
            features: vec![],
        },
        Some("env-1".to_string()),
        None,
    )
    .expect("valid ticket")
}

fn generation(head: &str, ticket_id: &str) -> TargetGeneration {
    TargetGeneration {
        repo_root: "/repo".to_string(),
        head_sha: head.to_string(),
        ticket_id: ticket_id.to_string(),
        stamped_at: "2026-07-13T00:00:00Z".to_string(),
    }
}

fn slot_state(path: &str, gen: Option<TargetGeneration>, quarantined: bool) -> TargetSlotState {
    TargetSlotState {
        path: path.to_string(),
        generation: gen,
        quarantined,
    }
}

fn store() -> MemoryStore {
    MemoryStore::open_in_memory().expect("in-memory store")
}

/// #1342 follow-up: every `hard_state` row this subsystem writes must carry
/// a real (roughly 90-day-out) `expires_at`, never the `""` a pre-#1342 row
/// would decode to.
fn assert_ninety_day_ttl(expires_at: &str) {
    let parsed = expires_at
        .parse::<jiff::Timestamp>()
        .unwrap_or_else(|e| panic!("expires_at '{expires_at}' must be valid RFC3339: {e}"));
    let lower_bound = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(89 * 86_400);
    assert!(
        parsed > lower_bound,
        "expires_at ({parsed}) must be roughly 90 days out"
    );
}

// ─── ③ the poisoning defense (the load-bearing one) ─────────────────────────

#[test]
fn diverged_source_never_bare_reuses_the_resident_target() {
    // The resident target was last driven by MAIN. This ticket builds FORK,
    // which has diverged from MAIN (the oracle says: not on one line).
    let resident = slot_state(
        "/seat/target-resident",
        Some(generation(MAIN_SHA, "t-main")),
        false,
    );
    let scratch = slot_state("/seat/target-scratch", None, false);

    let plan = plan_target(&source(FORK_SHA), &resident, &scratch, &FakeLineage::none())
        .expect("plan resolves");

    // THE invariant: a diverged source must not land on the resident target.
    assert_eq!(
        plan.slot,
        TargetSlotKind::Scratch,
        "a forked source must go to the scratch target, never reuse the resident one — that \
         reuse is exactly the phantom-compile-error bug (#894 S2c). Plan was: {plan:?}"
    );
    assert_eq!(plan.path, "/seat/target-scratch");
    // Virgin scratch dir: nothing to wipe.
    assert!(!plan.clear_first);
}

#[test]
fn diverged_source_clears_a_scratch_target_that_holds_another_generation() {
    // Resident on MAIN; scratch still holds a THIRD tree's artifacts.
    let resident = slot_state(
        "/seat/target-resident",
        Some(generation(MAIN_SHA, "t-main")),
        false,
    );
    let scratch = slot_state(
        "/seat/target-scratch",
        Some(generation(DESCENDANT_SHA, "t-other")),
        false,
    );

    let plan = plan_target(&source(FORK_SHA), &resident, &scratch, &FakeLineage::none()).unwrap();

    assert_eq!(plan.slot, TargetSlotKind::Scratch);
    assert!(
        plan.clear_first,
        "a scratch target holding a foreign generation must be wiped before reuse, not built \
         into on top of someone else's fingerprints"
    );
}

#[test]
fn same_lineage_source_reuses_the_resident_target_without_clearing() {
    // The positive control — without this, "always use scratch, always clear"
    // would pass the test above and the broker would be useless (it would never
    // get an incremental build).
    let resident = slot_state(
        "/seat/target-resident",
        Some(generation(MAIN_SHA, "t-main")),
        false,
    );
    let scratch = slot_state("/seat/target-scratch", None, false);
    let lineage = FakeLineage::with(&[(MAIN_SHA, DESCENDANT_SHA)]);

    let plan = plan_target(&source(DESCENDANT_SHA), &resident, &scratch, &lineage).unwrap();

    assert_eq!(plan.slot, TargetSlotKind::Resident);
    assert!(
        !plan.clear_first,
        "a fast-forward on the same lineage must reuse the resident target as-is"
    );
}

#[test]
fn a_target_driven_by_another_repo_is_never_compatible() {
    let mut foreign = generation(MAIN_SHA, "t-other-repo");
    foreign.repo_root = "/some/other/repo".to_string();
    let resident = slot_state("/seat/target-resident", Some(foreign), false);
    let scratch = slot_state("/seat/target-scratch", None, false);

    // Even with an oracle that would call these shas one lineage, a different
    // repo is a different repo.
    let plan = plan_target(
        &source(MAIN_SHA),
        &resident,
        &scratch,
        &FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]),
    )
    .unwrap();
    assert_eq!(plan.slot, TargetSlotKind::Scratch);
}

#[test]
fn a_quarantined_resident_target_is_never_reused_without_clearing() {
    // On-lineage, but quarantined: reuse is allowed only WITH a wipe.
    let resident = slot_state(
        "/seat/target-resident",
        Some(generation(MAIN_SHA, "t-main")),
        true,
    );
    let scratch = slot_state("/seat/target-scratch", None, false);

    let plan = plan_target(&source(MAIN_SHA), &resident, &scratch, &FakeLineage::none()).unwrap();

    assert_eq!(plan.slot, TargetSlotKind::Resident);
    assert!(
        plan.clear_first,
        "an interrupted (quarantined) target must be cleared before a retry touches it"
    );
}

// ─── ② strict serialization of the executor slot ────────────────────────────

#[test]
fn two_tickets_cannot_hold_the_executor_slot_at_once() {
    let mut store = store();
    assert_eq!(
        slot::claim_for_execution(&mut store, "t-1").unwrap(),
        slot::Claim::Held
    );
    match slot::claim_for_execution(&mut store, "t-2").unwrap() {
        slot::Claim::Busy { holder } => assert_eq!(holder.ticket_id, "t-1"),
        claim => panic!("two tickets must never both hold the executor slot: {claim:?}"),
    }
    // A non-holder cannot release the slot out from under the holder.
    assert!(slot::release_slot(&store, "t-2").is_err());
    assert!(slot::release_slot(&store, "t-1").unwrap());
    // Now it is free again.
    assert_eq!(
        slot::claim_for_execution(&mut store, "t-2").unwrap(),
        slot::Claim::Held
    );
}

#[test]
fn concurrent_builds_are_strictly_serialized_never_overlapping() {
    // Four threads, four tickets, one machine. The runner measures how many
    // builds are inside `run` simultaneously; if the slot leaked, max would be
    // >1 and this reds.
    let tmp = crate::test_support::non_skipped_fixture_tempdir("build-broker-");
    let db = tmp.path().join("global").join("memory.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let db_str = db.to_str().unwrap().to_string();

    let setup = MemoryStore::open(&db_str).expect("open store");
    let tickets: Vec<BuildTicket> = (0..4)
        .map(|i| {
            let t = ticket(&format!("t-{i}"), MAIN_SHA);
            submit_ticket(&setup, &t).expect("submit");
            t
        })
        .collect();
    drop(setup);

    let runner = Arc::new(FakeRunner::holding(
        BuildOutcome::Success,
        std::time::Duration::from_millis(25),
    ));
    let seat = seat();

    let handles: Vec<_> = tickets
        .into_iter()
        .map(|t| {
            let db_str = db_str.clone();
            let runner = Arc::clone(&runner);
            let seat = seat.clone();
            std::thread::spawn(move || {
                let mut store = MemoryStore::open(&db_str).expect("open store");
                let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
                // Retry while the slot is busy — that is the queue.
                for _ in 0..400 {
                    match execute_ticket(&mut store, &seat, &t, runner.as_ref(), &lineage) {
                        Ok(receipt) => return receipt,
                        Err(err) if err.starts_with("executor slot busy") => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(err) => panic!("unexpected broker error: {err}"),
                    }
                }
                panic!("ticket {} never got the executor slot", t.ticket_id);
            })
        })
        .collect();

    let receipts: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();

    assert_eq!(receipts.len(), 4);
    assert_eq!(
        runner.max_in_flight.load(Ordering::SeqCst),
        1,
        "two cargos ran at once: the machine's executor slot is not mutually exclusive (#894 S2c)"
    );
    for receipt in &receipts {
        assert_eq!(receipt.outcome, BuildOutcome::Success);
    }
    // And the slot is free afterwards — no build wedged the machine.
    let store = MemoryStore::open(&db_str).unwrap();
    assert!(slot::current_holder(&store).unwrap().is_none());
}

// ─── ④ interruption → quarantine → no bare reuse on retry ───────────────────

#[test]
fn a_runner_error_quarantines_before_slot_release_and_retry_clears_the_target() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, DESCENDANT_SHA)]);
    let previous = generation(MAIN_SHA, "previous-build");
    super::target::stamp_generation(&store, "/seat/target-resident", &previous).unwrap();
    let ticket = ticket("capture-failed", DESCENDANT_SHA);
    submit_ticket(&store, &ticket).unwrap();
    let mut failed = FakeRunner::new(BuildOutcome::Success);
    failed.run_error = Some("read build stderr: injected capture failure");

    let error = execute_ticket(&mut store, &seat, &ticket, &failed, &lineage).unwrap_err();
    assert_eq!(error, "read build stderr: injected capture failure");
    assert!(load_receipt(&store, &ticket.ticket_id).unwrap().is_none());
    assert!(slot::current_holder(&store).unwrap().is_none());
    assert_eq!(
        super::target::read_generation(&store, "/seat/target-resident").unwrap(),
        Some(previous),
        "a runner error must not stamp the partially built generation"
    );
    let resource = memcore::find_resource_by_path(
        store.connection(),
        "/seat/target-resident",
        memcore::ResourceKind::BuildTarget,
    )
    .unwrap()
    .unwrap();
    assert_eq!(resource.state, memcore::ResourceState::Quarantined);

    let retry = FakeRunner::new(BuildOutcome::Success);
    let receipt = execute_ticket(&mut store, &seat, &ticket, &retry, &lineage).unwrap();
    assert!(receipt.cleared_target);
    assert_eq!(retry.cleared_targets(), vec!["/seat/target-resident"]);
    assert_eq!(receipt.outcome, BuildOutcome::Success);
    assert_eq!(
        memcore::get_resource(store.connection(), &resource.resource_id)
            .unwrap()
            .unwrap()
            .state,
        memcore::ResourceState::Active
    );
}

#[test]
fn an_interrupted_build_quarantines_its_target_and_the_retry_must_clear_it() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);

    let t1 = ticket("t-interrupted", MAIN_SHA);
    submit_ticket(&store, &t1).unwrap();
    let killed = FakeRunner::new(BuildOutcome::Interrupted);
    let receipt = execute_ticket(&mut store, &seat, &t1, &killed, &lineage).unwrap();

    assert_eq!(receipt.outcome, BuildOutcome::Interrupted);
    assert_eq!(
        receipt.quarantined_target.as_deref(),
        Some("/seat/target-resident"),
        "an interrupted cargo must quarantine the target dir it was writing into"
    );

    // The ledger agrees: that target is fenced off.
    let res = memcore::find_resource_by_path(
        store.connection(),
        "/seat/target-resident",
        memcore::ResourceKind::BuildTarget,
    )
    .unwrap()
    .expect("target registered");
    assert_eq!(res.state, memcore::ResourceState::Quarantined);

    // No generation was stamped: we do not know what state the dir reached, and
    // claiming it is "at" MAIN would be a lie the next compatibility check would
    // believe.
    assert!(
        super::target::read_generation(&store, "/seat/target-resident")
            .unwrap()
            .is_none(),
        "an interrupted build must not stamp a generation"
    );

    // Retry the same source. The target is on-lineage, so the plan may reuse it
    // — but ONLY after a wipe.
    let t2 = ticket("t-retry", MAIN_SHA);
    submit_ticket(&store, &t2).unwrap();
    let retry = FakeRunner::new(BuildOutcome::Success);
    let receipt2 = execute_ticket(&mut store, &seat, &t2, &retry, &lineage).unwrap();

    assert!(
        receipt2.cleared_target,
        "the retry reused a quarantined target WITHOUT clearing it (#894 S2c item 4)"
    );
    assert_eq!(
        retry.cleared_targets(),
        vec!["/seat/target-resident".to_string()],
        "the retry must actually wipe the poisoned dir, not just flip a DB row"
    );
    assert_eq!(receipt2.outcome, BuildOutcome::Success);

    // And the quarantine is lifted only now that the bytes are gone.
    let res = memcore::get_resource(store.connection(), &res.resource_id)
        .unwrap()
        .unwrap();
    assert_eq!(res.state, memcore::ResourceState::Active);
}

#[test]
fn abandoning_a_stale_slot_quarantines_the_dead_builds_target_before_releasing() {
    let mut store = store();

    // Simulate a daemon that died mid-build: slot held, target recorded, no
    // receipt, no release.
    slot::claim_for_execution(&mut store, "t-dead").unwrap();
    slot::record_slot_target(&store, "t-dead", "/seat/target-resident").unwrap();

    assert!(abandon_stale_slot(&mut store, "daemon killed").unwrap());

    let res = memcore::find_resource_by_path(
        store.connection(),
        "/seat/target-resident",
        memcore::ResourceKind::BuildTarget,
    )
    .unwrap()
    .expect("target registered by the recovery path");
    assert_eq!(
        res.state,
        memcore::ResourceState::Quarantined,
        "crash recovery must fence off the dead build's target BEFORE freeing the slot"
    );
    assert!(slot::current_holder(&store).unwrap().is_none());
}

// ─── ticket immutability + queue ────────────────────────────────────────────

#[test]
fn a_submitted_ticket_cannot_be_rewritten() {
    let store = store();
    let original = ticket("t-1", MAIN_SHA);
    submit_ticket(&store, &original).unwrap();

    // Re-submitting the identical ticket is an idempotent no-op (retries are fine).
    submit_ticket(&store, &original).expect("identical re-submit is idempotent");

    // Re-pointing the same ticket id at a different source is refused: the
    // executor may already have chosen a target dir for the OLD identity.
    let mut tampered = original.clone();
    tampered.source.head_sha = FORK_SHA.to_string();
    let err = submit_ticket(&store, &tampered).unwrap_err();
    assert!(err.contains("immutable"), "got: {err}");

    let stored = super::ticket::load_ticket(&store, "t-1").unwrap().unwrap();
    assert_eq!(
        stored.source.head_sha, MAIN_SHA,
        "the stored ticket must be untouched by the rejected rewrite"
    );
}

/// ⑤ (round-2) THE idempotency bug: `BuildTicket::new` stamps `created_at =
/// now`, so round-1's whole-struct equality check meant a re-submit of the very
/// same command could never be equal to the stored ticket. The idempotent branch
/// was unreachable in production — every retry of `tachi build submit
/// --ticket-id X ...` hit "already exists with a different payload".
///
/// Identity is (ticket_id, source, command). Two tickets built a few
/// milliseconds apart from the same arguments are the same request.
#[test]
fn resubmitting_the_same_request_is_idempotent_across_a_fresh_created_at() {
    let store = store();
    let first = ticket("t-idem", MAIN_SHA);
    submit_ticket(&store, &first).unwrap();

    // A retrying caller (a new process, a re-run of the same command) builds the
    // ticket fresh — same arguments, new wall clock.
    std::thread::sleep(std::time::Duration::from_millis(5));
    let retry = ticket("t-idem", MAIN_SHA);
    assert_ne!(
        retry.created_at, first.created_at,
        "fixture must actually re-stamp created_at, or this test proves nothing"
    );

    submit_ticket(&store, &retry).expect(
        "re-submitting the SAME request must be an idempotent no-op — comparing created_at made \
         this unreachable (#894 S2c round-2)",
    );

    // Still one ticket, and it is the original (write-once).
    assert_eq!(pending_tickets(&store, Some(REPO)).unwrap().len(), 1);
    let stored = super::ticket::load_ticket(&store, "t-idem")
        .unwrap()
        .unwrap();
    assert_eq!(stored.created_at, first.created_at);

    // A different REQUEST under the same id is still refused.
    let mut different = ticket("t-idem", FORK_SHA);
    different.created_at = first.created_at.clone();
    let err = submit_ticket(&store, &different).unwrap_err();
    assert!(err.contains("DIFFERENT request"), "got: {err}");
}

/// ③ (round-2) A ticket that can never run must not block the queue behind it.
///
/// Round-1's `run_next` always took the oldest pending ticket and propagated any
/// non-slot-busy error with that ticket still pending — so a ticket the seat
/// refuses (dirty checkout, unresolvable sha) sat at the head of the FIFO
/// forever and starved everything behind it. Delete the dead-letter path and
/// this test hangs on `t-doomed` instead of ever reaching `t-good`.
#[test]
fn a_doomed_ticket_is_dead_lettered_and_never_blocks_the_tickets_behind_it() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
    // FORK_SHA can never be checked out; MAIN_SHA is fine.
    let runner = RefusingRunner::new(FORK_SHA);

    let doomed = ticket("t-doomed", FORK_SHA);
    submit_ticket(&store, &doomed).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let good = ticket("t-good", MAIN_SHA);
    submit_ticket(&store, &good).unwrap();

    // ONE drain step: it must step over the doomed head-of-line ticket and
    // actually build the one behind it.
    let step = run_next(&mut store, &seat, REPO, &runner, &lineage).unwrap();
    let receipt = step
        .receipt
        .expect("the ticket behind a doomed one must still get built (#894 S2c round-2)");
    assert_eq!(receipt.ticket_id, "t-good");
    assert_eq!(runner.ran_tickets(), vec!["t-good".to_string()]);
    assert_eq!(step.failures.len(), 1);
    assert_eq!(step.failures[0].ticket_id, "t-doomed");
    assert_eq!(step.failures[0].attempts, 1);
    assert!(
        step.failures[0]
            .last_error
            .as_deref()
            .unwrap()
            .contains("dirty"),
        "the booked failure must carry WHY: {:?}",
        step.failures[0].last_error
    );

    // The doomed ticket is still retryable (bounded), not silently dropped.
    assert_eq!(
        super::ticket::load_status(&store, "t-doomed")
            .unwrap()
            .unwrap()
            .state,
        TicketState::Queued
    );

    // Burn the remaining attempts: each drain re-takes it (nothing else is
    // runnable), fails it, and books it. At MAX it becomes a dead letter.
    for _ in 1..MAX_TICKET_ATTEMPTS {
        let step = run_next(&mut store, &seat, REPO, &runner, &lineage).unwrap();
        assert!(step.receipt.is_none(), "nothing left to build");
        assert_eq!(step.failures.len(), 1);
    }
    assert_eq!(
        super::ticket::load_status(&store, "t-doomed")
            .unwrap()
            .unwrap()
            .state,
        TicketState::Failed,
        "after {MAX_TICKET_ATTEMPTS} failed attempts the ticket must be DEAD-LETTERED"
    );

    // Terminal = out of the queue for good: it is no longer pending, no longer
    // attempted, and it shows up in the dead-letter view with its reason.
    assert!(pending_tickets(&store, Some(REPO)).unwrap().is_empty());
    let step = run_next(&mut store, &seat, REPO, &runner, &lineage).unwrap();
    assert!(step.receipt.is_none());
    assert!(
        step.failures.is_empty(),
        "a dead-lettered ticket must not be attempted again"
    );
    let dead = super::ticket::terminal_tickets(&store, Some(REPO)).unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0].0.ticket_id, "t-doomed");
    assert_eq!(dead[0].1.attempts, MAX_TICKET_ATTEMPTS);
}

/// ③b (round-2) Cancel: an operator can take a queued ticket out of the queue,
/// and cannot use cancel to lie about a build that already ran or is running.
#[test]
fn cancel_removes_a_queued_ticket_and_refuses_a_running_or_finished_one() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
    let runner = FakeRunner::new(BuildOutcome::Success);

    let queued = ticket("t-cancel", MAIN_SHA);
    submit_ticket(&store, &queued).unwrap();
    assert_eq!(pending_tickets(&store, Some(REPO)).unwrap().len(), 1);

    assert_eq!(
        cancel_queued_ticket(&mut store, "t-cancel", "superseded").unwrap(),
        CancelOutcome::Cancelled
    );
    assert!(
        pending_tickets(&store, Some(REPO)).unwrap().is_empty(),
        "a cancelled ticket must leave the queue"
    );
    assert!(
        run_next(&mut store, &seat, REPO, &runner, &lineage)
            .unwrap()
            .receipt
            .is_none(),
        "the executor must never pick up a cancelled ticket"
    );
    // Idempotent.
    assert_eq!(
        cancel_queued_ticket(&mut store, "t-cancel", "again").unwrap(),
        CancelOutcome::AlreadyTerminal {
            state: TicketState::Cancelled
        }
    );
    assert_eq!(
        cancel_queued_ticket(&mut store, "t-nope", "x").unwrap(),
        CancelOutcome::NotFound
    );

    // A ticket that already ran cannot be "cancelled" — that would put a
    // cancelled marker on a real result.
    let built = ticket("t-built", MAIN_SHA);
    submit_ticket(&store, &built).unwrap();
    execute_ticket(&mut store, &seat, &built, &runner, &lineage).unwrap();
    let err = cancel_queued_ticket(&mut store, "t-built", "too late").unwrap_err();
    assert!(err.contains("already has a receipt"), "got: {err}");

    // Nor can a ticket whose cargo may be alive right now: that is `build
    // abandon`'s job, and only once the process is dead.
    let running = ticket("t-running", MAIN_SHA);
    submit_ticket(&store, &running).unwrap();
    slot::claim_for_execution(&mut store, "t-running").unwrap();
    let err = cancel_queued_ticket(&mut store, "t-running", "kill it").unwrap_err();
    assert!(err.contains("holding the executor slot"), "got: {err}");
    assert!(err.contains("build abandon"), "got: {err}");
}

// The executor lists the queue, then claims a ticket from that list. An
// operator's cancel can land in between: the build must then not run, or the
// cancelled marker ends up on a real build.
#[test]
fn a_ticket_cancelled_after_the_queue_was_listed_is_never_built() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
    let runner = FakeRunner::new(BuildOutcome::Success);

    let queued = ticket("t-late-cancel", MAIN_SHA);
    submit_ticket(&store, &queued).unwrap();
    let listed = pending_tickets(&store, Some(REPO)).unwrap().remove(0);
    assert_eq!(
        cancel_queued_ticket(&mut store, "t-late-cancel", "superseded").unwrap(),
        CancelOutcome::Cancelled
    );

    let err = execute_ticket(&mut store, &seat, &listed, &runner, &lineage).unwrap_err();
    assert!(err.starts_with(LEFT_QUEUE), "{err}");
    assert!(
        runner.ran_on.lock().unwrap().is_empty(),
        "a cancelled ticket must never reach the runner"
    );
    assert!(
        load_receipt(&store, "t-late-cancel").unwrap().is_none(),
        "no build ran, so there is no receipt to contradict the cancellation"
    );
    assert!(
        slot::current_holder(&store).unwrap().is_none(),
        "nothing was claimed, so the slot stays free for the next ticket"
    );

    // The queue moves on to the ticket behind it.
    let next = ticket("t-after-cancel", MAIN_SHA);
    submit_ticket(&store, &next).unwrap();
    assert!(run_next(&mut store, &seat, REPO, &runner, &lineage)
        .unwrap()
        .receipt
        .is_some());
    assert_eq!(runner.ran_on.lock().unwrap().len(), 1);
}

/// ④ (round-2) A seat only drains ITS OWN repo's tickets.
///
/// The queue is machine-wide but the seat is per-repo. Round-1's `run_next` took
/// the oldest pending ticket regardless of repo and handed it to whichever seat
/// asked — so repo B's seat would try to check out repo A's sha inside B's
/// checkout: at best an error, at worst (shared history) a build of the wrong
/// tree filed against the wrong repo.
#[test]
fn a_seat_never_drains_another_repos_ticket() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
    let runner = FakeRunner::new(BuildOutcome::Success);

    // The OLDEST ticket belongs to another repo — the one a FIFO drain would
    // grab first if it did not filter.
    let other = ticket_in("/other/repo", "t-other-repo", MAIN_SHA);
    submit_ticket(&store, &other).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mine = ticket("t-mine", MAIN_SHA);
    submit_ticket(&store, &mine).unwrap();

    // This seat's queue is one ticket long, not two.
    let queue = pending_tickets(&store, Some(REPO)).unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].ticket_id, "t-mine");

    let receipt = run_next(&mut store, &seat, REPO, &runner, &lineage)
        .unwrap()
        .receipt
        .expect("this repo's ticket ran");
    assert_eq!(
        receipt.ticket_id, "t-mine",
        "a seat must never build another repo's ticket (#894 S2c round-2)"
    );

    // The other repo's ticket is untouched — still queued, for ITS seat.
    assert!(load_receipt(&store, "t-other-repo").unwrap().is_none());
    assert!(
        super::ticket::load_status(&store, "t-other-repo")
            .unwrap()
            .is_none(),
        "the other repo's ticket must not even be attempted (an attempt would book a failure \
         against a ticket this seat had no business touching)"
    );
    let theirs = pending_tickets(&store, Some("/other/repo")).unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].ticket_id, "t-other-repo");

    // Unfiltered (the machine-wide view), the other repo's ticket is still there
    // — `t-mine` has a receipt now, so it is no longer pending.
    let machine_wide = pending_tickets(&store, None).unwrap();
    assert_eq!(machine_wide.len(), 1);
    assert_eq!(machine_wide[0].ticket_id, "t-other-repo");
}

/// A ticket's repo_root is an identity that git gets invoked with — a relative
/// path is neither.
#[test]
fn a_ticket_repo_root_must_be_absolute() {
    let err = BuildTicket::new(
        "t-rel",
        SourceIdentity {
            repo_root: "relative/repo".to_string(),
            base_sha: MAIN_SHA.to_string(),
            head_sha: MAIN_SHA.to_string(),
        },
        BuildCommand {
            program: "cargo".to_string(),
            args: vec![],
            features: vec![],
        },
        None,
        None,
    )
    .unwrap_err();
    assert!(err.contains("not absolute"), "got: {err}");
}

#[test]
fn a_ticket_source_must_be_an_object_id_not_a_ref_or_a_flag() {
    // The seat feeds head_sha to `git checkout --detach <sha>`; a ref name or a
    // flag there is an injection surface.
    for bad in ["main", "--upload-pack=touch /tmp/pwn", "HEAD", "../etc", ""] {
        let err = BuildTicket::new(
            "t-bad",
            SourceIdentity {
                repo_root: "/repo".to_string(),
                base_sha: MAIN_SHA.to_string(),
                head_sha: bad.to_string(),
            },
            BuildCommand {
                program: "cargo".to_string(),
                args: vec![],
                features: vec![],
            },
            None,
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("not a hex object id"),
            "head_sha '{bad}' must be refused; got: {err}"
        );
    }
}

#[test]
fn queue_order_preserves_offsets_stable_ties_and_invalid_timestamp_placement() {
    let store = store();
    for (id, timestamp) in [
        ("late", "2026-07-13T11:00:00Z"),
        ("tie-utc", "2026-07-13T10:00:00Z"),
        ("invalid-first", "not a timestamp"),
        ("early-offset", "2026-07-13T17:00:00+08:00"),
        ("tie-offset", "2026-07-13T18:00:00+08:00"),
        ("invalid-last", "also invalid"),
    ] {
        let mut ticket = ticket(id, MAIN_SHA);
        ticket.created_at = timestamp.into();
        submit_ticket(&store, &ticket).unwrap();
    }

    // Equal keys keep their order from the canonical store listing, including
    // malformed timestamps, which remain last instead of failing the queue.
    let input = store.list_state(super::ticket::TICKET_NS).unwrap();
    let mut expected = vec!["early-offset".to_string()];
    expected.extend(
        input
            .iter()
            .filter(|row| row.key.starts_with("tie-"))
            .map(|row| row.key.clone()),
    );
    expected.push("late".to_string());
    expected.extend(
        input
            .iter()
            .filter(|row| row.key.starts_with("invalid-"))
            .map(|row| row.key.clone()),
    );
    let actual: Vec<_> = pending_tickets(&store, Some(REPO))
        .unwrap()
        .into_iter()
        .map(|ticket| ticket.ticket_id)
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn pending_queue_decodes_only_the_first_applicable_record_in_fifo_order() {
    use super::ticket::{STATUS_NS, TICKET_NS};
    use super::RECEIPT_NS;

    let mut store = store();
    let built = ticket("built", MAIN_SHA);
    submit_ticket(&store, &built).unwrap();
    run_next(
        &mut store,
        &seat(),
        REPO,
        &FakeRunner::new(BuildOutcome::Success),
        &FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]),
    )
    .unwrap()
    .receipt
    .unwrap();
    store.set_state(STATUS_NS, "built", "{}").unwrap();

    let mut older = ticket("older", MAIN_SHA);
    older.created_at = "2026-07-01T00:00:00Z".into();
    let mut later = ticket("later", MAIN_SHA);
    later.created_at = "2026-07-02T00:00:00Z".into();
    // Historical rows can have a storage key different from their payload ID.
    store
        .set_state(
            TICKET_NS,
            "old-key",
            &serde_json::to_string(&older).unwrap(),
        )
        .unwrap();
    store.set_state(RECEIPT_NS, "old-key", "{}").unwrap();
    submit_ticket(&store, &later).unwrap();
    submit_ticket(&store, &ticket_in("/other/repo", "foreign", MAIN_SHA)).unwrap();
    store.set_state(RECEIPT_NS, "foreign", "{}").unwrap();
    store.set_state(STATUS_NS, "orphan", "{}").unwrap();
    assert_eq!(
        pending_tickets(&store, Some(REPO)).unwrap(),
        vec![older, later]
    );
    assert_eq!(
        pending_tickets(&store, None).unwrap_err(),
        load_receipt(&store, "foreign").unwrap_err()
    );

    store.set_state(STATUS_NS, "older", "{}").unwrap();
    store.set_state(RECEIPT_NS, "later", "{}").unwrap();
    assert_eq!(
        pending_tickets(&store, Some(REPO)).unwrap_err(),
        super::ticket::load_status(&store, "older").unwrap_err()
    );
    store.delete_state(STATUS_NS, "older").unwrap();
    assert_eq!(
        pending_tickets(&store, Some(REPO)).unwrap_err(),
        load_receipt(&store, "later").unwrap_err()
    );
    // All ticket payloads are validated before the first lifecycle lookup.
    store.set_state(TICKET_NS, "bad-ticket", "{}").unwrap();
    assert_eq!(
        pending_tickets(&store, Some(REPO)).unwrap_err(),
        super::ticket::list_tickets(&store, None).unwrap_err()
    );
}

#[test]
fn pending_queue_shares_a_callers_snapshot_and_checks_persisted_versions() {
    use super::ticket::STATUS_NS;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("queue.db");
    let store = MemoryStore::open(path.to_str().unwrap()).unwrap();
    let other = MemoryStore::open(path.to_str().unwrap()).unwrap();
    let t = ticket("snapshot", MAIN_SHA);
    submit_ticket(&store, &t).unwrap();
    let snapshot = store.connection().unchecked_transaction().unwrap();
    assert_eq!(
        pending_tickets(&store, None).unwrap().as_slice(),
        std::slice::from_ref(&t)
    );
    other
        .connection()
        .execute(
            "INSERT INTO hard_state(namespace,key,value_json,version) VALUES (?1,?2,'{}',-1)",
            rusqlite::params![STATUS_NS, t.ticket_id],
        )
        .unwrap();
    assert_eq!(pending_tickets(&store, None).unwrap(), [t]);
    snapshot.commit().unwrap();
    assert_eq!(
        pending_tickets(&store, None).unwrap_err(),
        super::ticket::load_status(&store, "snapshot").unwrap_err()
    );
}

#[test]
fn the_queue_drains_oldest_first_and_a_built_ticket_leaves_it() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
    let runner = FakeRunner::new(BuildOutcome::Success);

    let first = ticket("t-first", MAIN_SHA);
    submit_ticket(&store, &first).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let second = ticket("t-second", MAIN_SHA);
    submit_ticket(&store, &second).unwrap();

    assert_eq!(pending_tickets(&store, Some(REPO)).unwrap().len(), 2);

    let receipt = run_next(&mut store, &seat, REPO, &runner, &lineage)
        .unwrap()
        .receipt
        .expect("a ticket ran");
    assert_eq!(
        receipt.ticket_id, "t-first",
        "the queue is FIFO by submission time"
    );
    assert_eq!(pending_tickets(&store, Some(REPO)).unwrap().len(), 1);

    run_next(&mut store, &seat, REPO, &runner, &lineage)
        .unwrap()
        .receipt
        .expect("second ticket ran");
    assert!(pending_tickets(&store, Some(REPO)).unwrap().is_empty());
    assert!(run_next(&mut store, &seat, REPO, &runner, &lineage)
        .unwrap()
        .receipt
        .is_none());

    // Both built on the resident target (same lineage), and the generation now
    // points at the last one.
    assert_eq!(
        runner.targets_built_on(),
        vec![
            "/seat/target-resident".to_string(),
            "/seat/target-resident".to_string()
        ]
    );
    let gen = super::target::read_generation(&store, "/seat/target-resident")
        .unwrap()
        .expect("generation stamped");
    assert_eq!(gen.head_sha, MAIN_SHA);
    assert_eq!(gen.ticket_id, "t-second");
}

/// #1342 follow-up: a receipt is done being useful the instant it is
/// written, so every new write must carry a 90-day `hard_state` TTL
/// (`memcore::reap_expired_state` owns the actual cleanup off this field).
#[test]
fn a_new_receipt_carries_a_ninety_day_hard_state_ttl() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);
    let runner = FakeRunner::new(BuildOutcome::Success);

    submit_ticket(&store, &ticket("t-ttl", MAIN_SHA)).unwrap();
    let receipt = run_next(&mut store, &seat, REPO, &runner, &lineage)
        .unwrap()
        .receipt
        .expect("a ticket ran");

    assert_ninety_day_ttl(&receipt.expires_at);

    // And the value actually stored in `hard_state` carries it too, not just
    // the in-memory receipt struct.
    let stored = load_receipt(&store, "t-ttl").unwrap().unwrap();
    assert_eq!(stored.expires_at, receipt.expires_at);
}

/// A failure report reads a ticket's status before it writes the new one. A
/// cancel that committed in between was overwritten back to `Queued`, so a
/// ticket its owner had cancelled was built anyway.
#[test]
fn a_cancel_cannot_land_between_a_failure_reports_read_and_its_write() {
    let tmp = crate::test_support::non_skipped_fixture_tempdir("build-broker-cancel-race-");
    let db = tmp.path().join("global").join("memory.db");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let db_str = db.to_str().unwrap().to_string();
    let setup = MemoryStore::open(&db_str).expect("open store");
    submit_ticket(&setup, &ticket("t-cancel-race", MAIN_SHA)).expect("submit");
    drop(setup);

    let mut store = MemoryStore::open(&db_str).expect("open store");
    // Opened ahead of time: opening a store takes the write lock itself.
    let mut other = MemoryStore::open(&db_str).expect("second store");
    let cancel_answer = Arc::new(Mutex::new(None));
    let answer_in_hook = Arc::clone(&cancel_answer);
    super::ticket::set_after_failed_attempt_read(
        "t-cancel-race",
        Box::new(move || {
            *answer_in_hook.lock().unwrap() = Some(
                cancel_queued_ticket(&mut other, "t-cancel-race", "owner cancelled")
                    .map(|outcome| format!("{outcome:?}")),
            );
        }),
    );

    let recorded = super::ticket::record_failed_attempt(&mut store, "t-cancel-race", "boom")
        .expect("the failure is recorded");

    let answer = cancel_answer.lock().unwrap().take();
    match answer {
        Some(Err(error)) => assert!(
            error.contains("locked"),
            "the cancel must fail on the write lock the report holds, got: {error}"
        ),
        other => {
            panic!("a cancel must not commit while the failure is being recorded, got {other:?}")
        }
    }
    assert!(matches!(recorded.state, TicketState::Queued));
    assert_eq!(
        cancel_queued_ticket(&mut store, "t-cancel-race", "owner cancelled").unwrap(),
        CancelOutcome::Cancelled,
        "the cancel lands once the report has committed"
    );
}

/// #1342 follow-up: a submitted ticket (write-once) and every ticket-status
/// write (failed attempt, cancel) must carry a 90-day `hard_state` TTL.
#[test]
fn ticket_and_status_writes_carry_a_ninety_day_hard_state_ttl() {
    let mut store = store();

    let submitted = ticket("t-ttl-ticket", MAIN_SHA);
    submit_ticket(&store, &submitted).unwrap();
    let loaded = super::ticket::load_ticket(&store, "t-ttl-ticket")
        .unwrap()
        .expect("ticket present");
    assert_ninety_day_ttl(&loaded.expires_at);

    let failed_status =
        super::ticket::record_failed_attempt(&mut store, "t-ttl-ticket", "boom").unwrap();
    assert_ninety_day_ttl(&failed_status.expires_at);

    let to_cancel = ticket("t-ttl-cancel", MAIN_SHA);
    submit_ticket(&store, &to_cancel).unwrap();
    cancel_queued_ticket(&mut store, "t-ttl-cancel", "superseded").unwrap();
    let cancelled_status = super::ticket::load_status(&store, "t-ttl-cancel")
        .unwrap()
        .expect("status present");
    assert_ninety_day_ttl(&cancelled_status.expires_at);
}

#[test]
fn a_failed_build_still_stamps_the_generation_and_keeps_its_receipt() {
    let mut store = store();
    let seat = seat();
    let lineage = FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]);

    let t = ticket("t-fail", MAIN_SHA);
    submit_ticket(&store, &t).unwrap();
    let runner = FakeRunner::new(BuildOutcome::Failed);
    let receipt = execute_ticket(&mut store, &seat, &t, &runner, &lineage).unwrap();

    assert_eq!(receipt.outcome, BuildOutcome::Failed);
    assert_eq!(receipt.exit_code, Some(101));
    // A failed cargo still wrote artifacts into the dir — the generation is real.
    let gen = super::target::read_generation(&store, "/seat/target-resident")
        .unwrap()
        .expect("a failed build still defines the target's generation");
    assert_eq!(gen.head_sha, MAIN_SHA);
    // The result is bound to the ticket id.
    let stored = load_receipt(&store, "t-fail").unwrap().unwrap();
    assert_eq!(stored, receipt);
    assert_eq!(stored.env_id.as_deref(), Some("env-1"));
    // And the slot went back.
    assert!(slot::current_holder(&store).unwrap().is_none());
}

#[test]
fn a_forked_ticket_builds_on_scratch_leaving_the_resident_target_intact() {
    // End-to-end version of the poisoning defense: after a MAIN build and a FORK
    // build, the resident target still belongs to MAIN.
    let mut store = store();
    let seat = seat();
    let runner = FakeRunner::new(BuildOutcome::Success);

    let main_ticket = ticket("t-main", MAIN_SHA);
    submit_ticket(&store, &main_ticket).unwrap();
    execute_ticket(
        &mut store,
        &seat,
        &main_ticket,
        &runner,
        &FakeLineage::with(&[(MAIN_SHA, MAIN_SHA)]),
    )
    .unwrap();

    let fork_ticket = ticket("t-fork", FORK_SHA);
    submit_ticket(&store, &fork_ticket).unwrap();
    let fork_receipt = execute_ticket(
        &mut store,
        &seat,
        &fork_ticket,
        &runner,
        // FORK is on nobody's lineage.
        &FakeLineage::none(),
    )
    .unwrap();

    assert_eq!(fork_receipt.target_slot, "scratch");
    assert_eq!(fork_receipt.target_path, "/seat/target-scratch");

    let resident_gen = super::target::read_generation(&store, "/seat/target-resident")
        .unwrap()
        .expect("resident generation");
    assert_eq!(
        resident_gen.head_sha, MAIN_SHA,
        "the fork build must not have touched the resident target's generation"
    );
    let scratch_gen = super::target::read_generation(&store, "/seat/target-scratch")
        .unwrap()
        .expect("scratch generation");
    assert_eq!(scratch_gen.head_sha, FORK_SHA);
}
