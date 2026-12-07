use std::sync::atomic::{AtomicU64, Ordering};

use super::super::LlmClient;
use super::*;

impl LlmClient {
    /// A lane slot's member id names its actual account. Other pools retain
    /// exact logical/member health identity: equal member ids alone never
    /// couple independent pools or rotation prefixes.
    pub(crate) fn provider_member_health_identities<'a>(
        logical_name: &'a str,
        key_id: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a str)> {
        let bound_slot =
            logical_name != key_id && crate::provider_names::is_lane_slot_secret_name(logical_name);
        [
            Some((logical_name, key_id)),
            bound_slot.then_some((key_id, key_id)),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Debug, Clone)]
pub(in crate::llm) struct ProviderHealthSnapshot {
    pub(in crate::llm) availability: KeyAvailability,
    pub(in crate::llm) cooldown_until: Option<Timestamp>,
    pub(in crate::llm) updated_at: Option<Timestamp>,
}

impl ProviderHealthSnapshot {
    pub(in crate::llm) fn from_health(health: &VaultKeyHealth) -> Self {
        Self::from_health_parts(
            health,
            LlmClient::parse_timestamp(&health.updated_at),
            health
                .cooldown_until
                .as_deref()
                .and_then(LlmClient::parse_timestamp),
        )
    }

    pub(in crate::llm) fn from_health_parts(
        health: &VaultKeyHealth,
        updated_at: Option<Timestamp>,
        cooldown_until: Option<Timestamp>,
    ) -> Self {
        let mut snapshot = Self {
            availability: KeyAvailability::Available,
            cooldown_until: None,
            updated_at,
        };

        if health.disabled {
            snapshot.availability = KeyAvailability::Disabled;
            return snapshot;
        }

        if health.auth_failed {
            snapshot.availability = KeyAvailability::AuthFailed;
            return snapshot;
        }

        match LlmClient::status_from_key_health_status(health.status.as_str()) {
            HEALTH_RATE_LIMITED => {
                snapshot.cooldown_until = cooldown_until;
                snapshot.availability = if snapshot.cooldown_until.is_some() {
                    KeyAvailability::Cooldown
                } else {
                    KeyAvailability::Available
                };
            }
            HEALTH_EXHAUSTED => {
                snapshot.availability = KeyAvailability::Exhausted;
            }
            HEALTH_AUTH_FAILED => {
                snapshot.availability = KeyAvailability::AuthFailed;
            }
            HEALTH_DISABLED => {
                snapshot.availability = KeyAvailability::Disabled;
            }
            _ => {}
        }

        snapshot
    }

    pub(in crate::llm) fn availability_at(&self, now: Timestamp) -> (KeyAvailability, Option<i64>) {
        if self.availability == KeyAvailability::AuthFailed {
            if let Some(updated_at) = self.updated_at {
                if memcore::time_compat::whole_seconds_between(now, updated_at)
                    >= AUTH_FAILED_RETRY_TTL_SECS
                {
                    return (KeyAvailability::Available, None);
                }
            }
        }

        if self.availability == KeyAvailability::Cooldown {
            if let Some(until) = self.cooldown_until {
                let remaining_seconds =
                    memcore::time_compat::whole_seconds_between(until, now).max(0);
                if until > now {
                    return (KeyAvailability::Cooldown, Some(remaining_seconds));
                }
            }
            return (KeyAvailability::Available, None);
        }

        (self.availability, None)
    }
}

#[derive(Default)]
pub(in crate::llm) struct ProviderState {
    pub(in crate::llm) secrets: HashMap<String, Vec<ProviderSecret>>,
    pub(in crate::llm) vault_epoch: Option<crate::ProviderVaultEpoch>,
    /// Set on a per-member probe client: it reports on its scanned credential
    /// only, so selection never falls back to the process environment.
    pub(in crate::llm) probe_pinned: bool,
    /// Opaque generation of the durable source that supplied `secrets`.
    /// Consumers compare it with the durable rows' opaque revision, including
    /// ciphertext and nonce. Plaintext never participates in generation checks.
    pub(in crate::llm) source_generation: Option<u64>,
    pub(in crate::llm) listed_drops: HashMap<String, crate::AliasSkipClass>,
    /// Vault-sourced lane URL/model overrides share the same state lock as
    /// provider pools so one materialization publication has one linearization
    /// point for both runtime surfaces.
    pub(in crate::llm) lane_config_overlay: LaneConfigOverlay,
    /// Ephemeral cooldowns use the same exact identity as persisted health:
    /// logical provider name plus member key id. Member ids may legitimately
    /// collide across independent logical pools.
    pub(in crate::llm) cooldowns: HashMap<String, HashMap<String, Instant>>,
    pub(in crate::llm) indices: HashMap<String, usize>,
    pub(in crate::llm) health: HashMap<String, HashMap<String, VaultKeyHealth>>,
    pub(in crate::llm) health_snapshots: HashMap<String, HashMap<String, ProviderHealthSnapshot>>,
}

impl ProviderState {
    pub(in crate::llm) fn check_vault_access(&self) -> Result<(), String> {
        self.vault_epoch
            .as_ref()
            .map_or(Ok(()), |epoch| epoch.check())
    }
}

#[derive(Debug, Clone)]
pub(in crate::llm) struct ProviderHealthReloadState {
    pub(in crate::llm) source_of_truth: &'static str,
    pub(in crate::llm) last_attempt: Option<Instant>,
    pub(in crate::llm) last_attempt_at: Option<String>,
    pub(in crate::llm) last_success: Option<Instant>,
    pub(in crate::llm) last_success_at: Option<String>,
    pub(in crate::llm) last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(in crate::llm) struct ProviderHealthPersistState {
    pub(in crate::llm) last_attempt_at: Option<String>,
    pub(in crate::llm) last_success: Option<Instant>,
    pub(in crate::llm) last_success_at: Option<String>,
    pub(in crate::llm) last_error: Option<String>,
    tracker: Arc<ProviderHealthPersistTracker>,
}

#[derive(Debug, Default)]
pub(in crate::llm) struct ProviderHealthPersistTracker {
    pending: std::sync::atomic::AtomicUsize,
    terminal: tokio::sync::Notify,
    /// A terminal failure is a phase fact, not a one-consumer message. Every
    /// waiter joining the same persistence boundary must see it; taking this
    /// value would let the first waiter authorize a later waiter incorrectly.
    first_terminal_error: std::sync::Mutex<Option<String>>,
}

pub(in crate::llm) struct ProviderHealthPersistCompletion {
    tracker: Arc<ProviderHealthPersistTracker>,
}

impl Drop for ProviderHealthPersistCompletion {
    fn drop(&mut self) {
        self.tracker.complete();
    }
}

impl ProviderHealthReloadState {
    pub(in crate::llm) fn memory_only() -> Self {
        Self {
            source_of_truth: "memory_only",
            last_attempt: None,
            last_attempt_at: None,
            last_success: None,
            last_success_at: None,
            last_error: None,
        }
    }

    pub(in crate::llm) fn vault_db_attempt(now: Instant, now_utc: String) -> Self {
        Self {
            source_of_truth: "vault_db",
            last_attempt: Some(now),
            last_attempt_at: Some(now_utc),
            last_success: None,
            last_success_at: None,
            last_error: None,
        }
    }

    pub(in crate::llm) fn mark_success(&mut self, now: Instant, now_utc: String) {
        self.last_attempt = Some(now);
        self.last_attempt_at = Some(now_utc.clone());
        self.last_success = Some(now);
        self.last_success_at = Some(now_utc);
        self.last_error = None;
    }

    pub(in crate::llm) fn mark_error(&mut self, now: Instant, now_utc: String, error: String) {
        self.last_attempt = Some(now);
        self.last_attempt_at = Some(now_utc);
        self.last_error = Some(error);
    }
}

impl ProviderHealthPersistState {
    pub(in crate::llm) fn tracker(&self) -> Arc<ProviderHealthPersistTracker> {
        Arc::clone(&self.tracker)
    }

    pub(in crate::llm) fn mark_success(&mut self, now: Instant, now_utc: String) {
        self.last_attempt_at = Some(now_utc.clone());
        self.last_success = Some(now);
        self.last_success_at = Some(now_utc);
        self.last_error = None;
    }

    pub(in crate::llm) fn mark_error(&mut self, now_utc: String, error: String) {
        self.last_attempt_at = Some(now_utc);
        self.last_error = Some(error);
    }
}

impl ProviderHealthPersistTracker {
    pub(in crate::llm) fn track(self: &Arc<Self>) -> ProviderHealthPersistCompletion {
        self.begin();
        ProviderHealthPersistCompletion {
            tracker: Arc::clone(self),
        }
    }

    fn begin(&self) {
        self.pending
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    pub(in crate::llm) fn record_error(&self, error: String) {
        let mut first_error = self
            .first_terminal_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if first_error.is_none() {
            *first_error = Some(error);
        }
    }

    fn complete(&self) {
        let previous = self
            .pending
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        debug_assert!(previous > 0, "provider-health persist tracker underflow");
        if previous == 1 {
            self.terminal.notify_waiters();
        }
    }

    pub(in crate::llm) async fn wait_until_terminal(&self) -> Result<(), String> {
        loop {
            // Register before reading `pending` so the final completion cannot
            // race between the zero check and waiter registration.
            let notified = self.terminal.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending.load(std::sync::atomic::Ordering::Acquire) == 0 {
                let error = self
                    .first_terminal_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                return error.map_or(Ok(()), Err);
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod persist_tracker_tests {
    use super::*;

    #[test]
    fn completion_drop_returns_the_pending_slot() {
        let tracker = Arc::new(ProviderHealthPersistTracker::default());
        let completion = tracker.track();
        assert_eq!(
            tracker.pending.load(std::sync::atomic::Ordering::Acquire),
            1
        );

        drop(completion);

        assert_eq!(
            tracker.pending.load(std::sync::atomic::Ordering::Acquire),
            0,
            "task cancellation must not strand a persistence waiter"
        );
    }
}

impl ProviderState {
    pub(in crate::llm) fn health_availability(
        &self,
        logical_name: &str,
        key_id: &str,
        now: Timestamp,
    ) -> (KeyAvailability, Option<i64>) {
        LlmClient::provider_member_health_identities(logical_name, key_id)
            .filter_map(|(logical, member)| self.health_snapshots.get(logical)?.get(member))
            .map(|snapshot| snapshot.availability_at(now))
            .find(|(availability, remaining)| {
                *availability != KeyAvailability::Available
                    && (*availability != KeyAvailability::Cooldown || remaining.unwrap_or(0) > 0)
            })
            .unwrap_or((KeyAvailability::Available, None))
    }

    pub(in crate::llm) fn with_health(
        health: HashMap<String, HashMap<String, VaultKeyHealth>>,
    ) -> Self {
        let mut state = Self::default();
        for (logical_name, members) in health {
            for (key_id, health) in members {
                state.set_health_entry(logical_name.clone(), key_id, health);
            }
        }
        state
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::llm) fn get_or_insert_health(
        &mut self,
        logical_name: &str,
        key_id: &str,
    ) -> &mut VaultKeyHealth {
        self.health
            .entry(logical_name.to_string())
            .or_default()
            .entry(key_id.to_string())
            // #1680 D6: the fresh-row shape (including `metadata`) belongs to
            // the single writer, not to a literal repeated per construction
            // site.
            .or_insert_with(|| {
                memcore::vault::health::new_key_health(logical_name, key_id, Timestamp::now())
            })
    }

    fn set_health_entry(&mut self, logical_name: String, key_id: String, health: VaultKeyHealth) {
        let snapshot = ProviderHealthSnapshot::from_health(&health);
        self.set_health_entry_with_snapshot(logical_name, key_id, health, snapshot);
    }

    pub(in crate::llm) fn set_health_entry_with_snapshot(
        &mut self,
        logical_name: String,
        key_id: String,
        health: VaultKeyHealth,
        snapshot: ProviderHealthSnapshot,
    ) {
        self.health
            .entry(logical_name.clone())
            .or_default()
            .insert(key_id.clone(), health);
        self.health_snapshots
            .entry(logical_name)
            .or_default()
            .insert(key_id, snapshot);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::llm) fn set_health_snapshot(
        &mut self,
        logical_name: &str,
        key_id: &str,
        snapshot: ProviderHealthSnapshot,
    ) {
        self.health_snapshots
            .entry(logical_name.to_string())
            .or_default()
            .insert(key_id.to_string(), snapshot);
    }

    pub(in crate::llm) fn prune_expired_cooldowns(&mut self, now: Instant) {
        self.cooldowns.retain(|_, members| {
            members.retain(|_, until| *until > now);
            !members.is_empty()
        });
    }

    pub(in crate::llm) fn cooldown_until(
        &self,
        logical_name: &str,
        key_id: &str,
    ) -> Option<&Instant> {
        LlmClient::provider_member_health_identities(logical_name, key_id)
            .filter_map(|(logical, member)| self.cooldowns.get(logical)?.get(member))
            .max()
    }

    pub(in crate::llm) fn is_cooling_down(&self, logical_name: &str, key_id: &str) -> bool {
        self.cooldown_until(logical_name, key_id).is_some()
    }

    pub(in crate::llm) fn set_cooldown(
        &mut self,
        logical_name: &str,
        key_id: &str,
        until: Instant,
    ) {
        self.cooldowns
            .entry(logical_name.to_string())
            .or_default()
            .insert(key_id.to_string(), until);
    }

    pub(in crate::llm) fn remove_cooldown(&mut self, logical_name: &str, key_id: &str) {
        let remove_logical = self.cooldowns.get_mut(logical_name).is_some_and(|members| {
            members.remove(key_id);
            members.is_empty()
        });
        if remove_logical {
            self.cooldowns.remove(logical_name);
        }
    }
}

/// What the deployment-health seam did with the outcomes it saw
/// (tachi#1681 D4, PR-C item 4).
///
/// Counts only. A deployment id is not log material, and the rows themselves
/// are the record; these answer the one question counts can answer — whether
/// anything is landing at all, and how much of it is being skipped.
///
/// Skips are counted rather than logged per event because the steady state of
/// a fallback-heavy deployment is *many* of them, and a warning per throttled
/// request would bury the one line that matters.
#[derive(Debug, Default)]
pub(in crate::llm) struct DeploymentHealthCounters {
    recorded: AtomicU64,
    skipped_unknown_deployment: AtomicU64,
    skipped_different_request: AtomicU64,
    skipped_stale_observation: AtomicU64,
    skipped_auth_class_status: AtomicU64,
    skipped_no_store: AtomicU64,
    failed: AtomicU64,
}

/// A snapshot of [`DeploymentHealthCounters`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeploymentHealthRecordCounts {
    pub recorded: u64,
    /// Outcomes whose deployment id is not in the catalog — the fail-safe skip
    /// (#1681 D4): a health record with nowhere to land must never make the
    /// lane call that produced it fail.
    pub skipped_unknown_deployment: u64,
    /// Outcomes whose request went somewhere the catalog row does not describe
    /// — a #1197 fallback tier, or a `model_override`.
    pub skipped_different_request: u64,
    /// Outcomes the row had already been overtaken by: health writes are
    /// scheduled off the call path, so a 429's write can land after the retry
    /// that succeeded, and the store keeps the later **observation** rather
    /// than the later write (#1681 CP5).
    pub skipped_stale_observation: u64,
    /// Outcomes carrying a `401`/`403`. Unconstructable through the deployment
    /// vocabulary, so a non-zero count means the type seal has been breached
    /// somewhere and the store door caught it.
    pub skipped_auth_class_status: u64,
    /// Outcomes that named a deployment but had no database to write it to —
    /// a client constructed without a vault path. Counted rather than dropped
    /// silently: "recorded nothing" and "had nowhere to record" are different
    /// states, and only one of them is a bug.
    pub skipped_no_store: u64,
    /// Writes the store refused (locked database, unreadable row).
    pub failed: u64,
}

impl DeploymentHealthCounters {
    pub(in crate::llm) fn snapshot(&self) -> DeploymentHealthRecordCounts {
        DeploymentHealthRecordCounts {
            recorded: self.recorded.load(Ordering::Relaxed),
            skipped_unknown_deployment: self.skipped_unknown_deployment.load(Ordering::Relaxed),
            skipped_different_request: self.skipped_different_request.load(Ordering::Relaxed),
            skipped_stale_observation: self.skipped_stale_observation.load(Ordering::Relaxed),
            skipped_auth_class_status: self.skipped_auth_class_status.load(Ordering::Relaxed),
            skipped_no_store: self.skipped_no_store.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
        }
    }

    pub(in crate::llm) fn note_recorded(&self) {
        self.recorded.fetch_add(1, Ordering::Relaxed);
    }

    pub(in crate::llm) fn note_unknown_deployment(&self) {
        self.skipped_unknown_deployment
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(in crate::llm) fn note_different_request(&self) {
        self.skipped_different_request
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(in crate::llm) fn note_stale_observation(&self) {
        self.skipped_stale_observation
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(in crate::llm) fn note_auth_class_status(&self) {
        self.skipped_auth_class_status
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(in crate::llm) fn note_no_store(&self) {
        self.skipped_no_store.fetch_add(1, Ordering::Relaxed);
    }

    pub(in crate::llm) fn note_failure(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }
}
