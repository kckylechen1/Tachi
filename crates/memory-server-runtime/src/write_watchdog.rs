use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

/// issue #1588 FIX-B: a writer entry-point hold (store mutex acquired ->
/// closure returned) longer than this threshold emits a `tracing::warn!`
/// with wait/hold forensics. // provisional (dispatch clause 9): calibrate
/// from telemetry
pub(crate) const WRITE_HOLD_WARN_THRESHOLD: Duration = Duration::from_secs(2);

/// issue #1588 FIX-B test override: millis below the default threshold,
/// visible to the crate's tests so they can shrink it. `0` (the default)
/// means "no override". Only compiled into test builds.
#[cfg(test)]
pub(crate) static WRITE_HOLD_WARN_THRESHOLD_OVERRIDE_MILLIS: AtomicU64 = AtomicU64::new(0);
/// issue #1588 FIX-B test observer: bumped once per warn emission, so tests
/// can assert exact warn counts without installing a subscriber. Only
/// compiled into test builds.
#[cfg(test)]
pub(crate) static WRITE_HOLD_WARN_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
pub(crate) static WRITE_HOLD_WATCHDOG_THREAD_SPAWNS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_hold_warn_threshold() -> Duration {
    #[cfg(test)]
    {
        let millis = WRITE_HOLD_WARN_THRESHOLD_OVERRIDE_MILLIS.load(Ordering::Relaxed);
        if millis != 0 {
            return Duration::from_millis(millis);
        }
    }
    WRITE_HOLD_WARN_THRESHOLD
}

/// issue #1588 FIX-B: emit one write-hold forensics warn past the threshold.
/// `still_held` distinguishes the two phases: `true` is the in-hold watchdog
/// tier (the closure had NOT returned when the threshold elapsed — the lock
/// may be held for far longer, up to forever), `false` is the post-hold Drop
/// tier (the hold returned and the store+gate guards have been released).
/// The tiers share the payload; the post-hold tier's `held_ms` is the final
/// total, the in-hold tier's is the elapsed so far (≈ threshold).
pub(crate) fn emit_write_hold_warn(
    label: &str,
    gate_wait: Duration,
    store_wait: Duration,
    held: Duration,
    still_held: bool,
) {
    #[cfg(test)]
    WRITE_HOLD_WARN_COUNT.fetch_add(1, Ordering::Relaxed);
    tracing::warn!(
        label = %label,
        wait_ms = gate_wait.as_millis() as u64,
        lock_ms = store_wait.as_millis() as u64,
        held_ms = held.as_millis() as u64,
        still_held = still_held,
        "write hold exceeded threshold",
    );
}

/// issue #1588 FIX-B: emit the write-hold forensics warn when `held`
/// (store-lock acquired -> store+gate guards released) exceeds the threshold.
/// `label` is the lock/store name at the call site (e.g. "global_store",
/// "project_store", or the caller-declared named label). `gate_wait` is the
/// time spent acquiring the write gate; `store_wait` the time spent acquiring
/// the store mutex. Timing + warn only — deliberately no recorder framework.
pub(crate) fn warn_if_write_hold_exceeds_threshold(
    label: &str,
    gate_wait: Duration,
    store_wait: Duration,
    held: Duration,
) {
    if held <= write_hold_warn_threshold() {
        return;
    }
    emit_write_hold_warn(label, gate_wait, store_wait, held, false);
}

/// issue #1588 FIX-B (W1): one shared timer worker owns all in-hold watchdogs.
/// Registering a write adds a unique deadline entry; Drop removes it through
/// the same scheduler lock. The worker wakes for the earliest deadline and
/// claims due entries before logging outside the lock, so short writes do not
/// create an OS thread and a cancelled hold cannot fire after disarm.
pub(crate) struct WriteHoldWatchdog {
    pub(crate) id: u64,
}

#[derive(Clone)]
pub(crate) struct SharedWriteHoldWatchdog {
    shared: Arc<WatchdogShared>,
    pub(crate) worker_available: Arc<AtomicBool>,
}

struct WatchdogShared {
    state: StdMutex<WatchdogState>,
    wake: Condvar,
}

#[derive(Default)]
struct WatchdogState {
    next_id: u64,
    entries: BTreeMap<u64, WatchdogEntry>,
}

struct WatchdogEntry {
    started: Instant,
    deadline: Instant,
    label: String,
    gate_wait: Duration,
    store_wait: Duration,
}

impl SharedWriteHoldWatchdog {
    pub(crate) fn global() -> &'static Self {
        static REGISTRY: OnceLock<SharedWriteHoldWatchdog> = OnceLock::new();
        REGISTRY.get_or_init(|| {
            let registry = Self {
                shared: Arc::new(WatchdogShared {
                    state: StdMutex::new(WatchdogState {
                        next_id: 1,
                        entries: BTreeMap::new(),
                    }),
                    wake: Condvar::new(),
                }),
                worker_available: Arc::new(AtomicBool::new(false)),
            };
            let worker = registry.clone();
            let worker_available = registry.worker_available.clone();
            match std::thread::Builder::new()
                .name("write-hold-watchdog".to_string())
                .spawn(move || worker.run())
            {
                Ok(_handle) => {
                    worker_available.store(true, Ordering::Release);
                    #[cfg(test)]
                    WRITE_HOLD_WATCHDOG_THREAD_SPAWNS.fetch_add(1, Ordering::Relaxed);
                }
                Err(error) => {
                    tracing::warn!(%error, "shared write-hold watchdog failed to start; only post-hold warnings remain available");
                }
            }
            registry
        })
    }

    fn arm(&self, label: &str, gate_wait: Duration, store_wait: Duration) -> u64 {
        if !self.worker_available.load(Ordering::Acquire) {
            return 0;
        }
        let started = Instant::now();
        let deadline = started + write_hold_warn_threshold();
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = loop {
            let candidate = state.next_id;
            state.next_id = state.next_id.wrapping_add(1);
            if candidate != 0 && !state.entries.contains_key(&candidate) {
                break candidate;
            }
        };
        state.entries.insert(
            id,
            WatchdogEntry {
                started,
                deadline,
                label: label.to_owned(),
                gate_wait,
                store_wait,
            },
        );
        self.shared.wake.notify_one();
        id
    }

    fn disarm(&self, id: u64) {
        if id == 0 {
            return;
        }
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .remove(&id);
        self.shared.wake.notify_one();
    }

    fn run(&self) {
        let mut state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            let now = Instant::now();
            let due = state
                .entries
                .iter()
                .find_map(|(id, entry)| (entry.deadline <= now).then_some(*id));
            if let Some(id) = due {
                let entry = state
                    .entries
                    .remove(&id)
                    .expect("due watchdog entry remains present");
                drop(state);
                // Removal is the claim. A disarm that won the scheduler lock
                // first removed the entry; this firing held at its deadline.
                emit_write_hold_warn(
                    &entry.label,
                    entry.gate_wait,
                    entry.store_wait,
                    entry.started.elapsed(),
                    true,
                );
                state = self
                    .shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            if let Some(next_deadline) = state.entries.values().map(|entry| entry.deadline).min() {
                let wait = next_deadline.saturating_duration_since(Instant::now());
                state = self
                    .shared
                    .wake
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            } else {
                state = self
                    .shared
                    .wake
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
    }
}

impl WriteHoldWatchdog {
    /// Pre-initialize the shared timer worker before acquiring store locks so
    /// one-time OS thread creation never inflates a write hold duration.
    pub(crate) fn ensure_started() {
        let _ = SharedWriteHoldWatchdog::global();
    }

    /// Register with the shared timer worker instead of creating one OS
    /// thread per write. `0` means the worker failed to start.
    pub(crate) fn arm(label: &str, gate_wait: Duration, store_wait: Duration) -> Self {
        Self {
            id: SharedWriteHoldWatchdog::global().arm(label, gate_wait, store_wait),
        }
    }

    pub(crate) fn disarm(&self) {
        SharedWriteHoldWatchdog::global().disarm(self.id);
    }
}

impl Drop for WriteHoldWatchdog {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// issue #1588 FIX-B (R3): emits the write-hold forensics warn from `Drop`,
/// AFTER the store mutex and the write gate have BOTH been released — on the
/// success path and on a panicking closure's unwind.
///
/// Declared BEFORE the gate/store guards at the call site, so Rust's
/// reverse-declaration-order drop runs this guard LAST, after both guards are
/// gone. `arm` is called immediately after the store lock is acquired: it
/// records the gate/store wait times and pins the acquisition instant, so
/// `Drop` measures `held` from store-lock acquisition (not from before it) to
/// store+gate release. A guard that was never armed (store lock never
/// acquired) warns nothing.
///
/// The warn is emitted during unwind for a panicking closure; the payload is
/// plain counters + `tracing::warn!` (no panicking operations), so the Drop
/// cannot double-panic.
///
/// issue #1588 FIX-B (W1): `arm` ALSO arms the in-hold watchdog (same three
/// entry points as the Drop guard). The watchdog fires once at the threshold
/// while the hold is still held (`still_held: true`); this Drop then disarms
/// it and fires the post-hold total (`still_held: false`) for holds that
/// return over-threshold. Two events, distinct phases: a returning over-
/// threshold hold emits both; a sub-threshold hold emits neither; a
/// forever-hold emits only the in-hold tier.
pub(crate) struct WriteHoldWarnGuard<'a> {
    label: &'a str,
    gate_wait: Duration,
    store_wait: Duration,
    acquired: Option<Instant>,
    /// The in-hold watchdog armed at acquisition; disarmed by this guard's
    /// Drop so a hold that returns at or before the threshold never
    /// double-warns.
    watchdog: Option<WriteHoldWatchdog>,
}

impl<'a> WriteHoldWarnGuard<'a> {
    pub(crate) fn new(label: &'a str) -> Self {
        WriteHoldWatchdog::ensure_started();
        Self {
            label,
            gate_wait: Duration::ZERO,
            store_wait: Duration::ZERO,
            acquired: None,
            watchdog: None,
        }
    }

    /// Record the observed waits and pin `acquired` to NOW — called
    /// immediately after `lock_or_recover` returned on the store mutex, so
    /// the hold is measured from store-lock acquisition. Arms the in-hold
    /// watchdog first so registration overhead never inflates `acquired`.
    pub(crate) fn arm(&mut self, gate_wait: Duration, store_wait: Duration) {
        self.gate_wait = gate_wait;
        self.store_wait = store_wait;
        self.watchdog = Some(WriteHoldWatchdog::arm(self.label, gate_wait, store_wait));
        self.acquired = Some(Instant::now());
    }
}

impl Drop for WriteHoldWarnGuard<'_> {
    fn drop(&mut self) {
        // Disarm the in-hold watchdog FIRST: the hold is over (the guards
        // have dropped), so a still-sleeping watchdog must not fire — the
        // post-hold total below is the sole event for the released hold.
        if let Some(watchdog) = &self.watchdog {
            watchdog.disarm();
        }
        let Some(acquired) = self.acquired else {
            return;
        };
        let held = acquired.elapsed();
        warn_if_write_hold_exceeds_threshold(self.label, self.gate_wait, self.store_wait, held);
    }
}
