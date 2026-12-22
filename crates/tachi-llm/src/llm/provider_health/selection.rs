use super::*;

/// Runs once while a per-member probe holds its admission fence.
#[cfg(any(test, feature = "test-support"))]
static PROBE_ADMISSION_HOOK: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>> =
    std::sync::Mutex::new(None);

impl super::super::LlmClient {
    /// Install a hook that runs once, while a per-member probe holds the
    /// admission fence on its Vault.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_probe_admission_hook_for_tests(hook: impl FnOnce() + Send + 'static) {
        *PROBE_ADMISSION_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Box::new(hook));
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn run_probe_admission_hook_for_tests(&self) {}

    #[cfg(any(test, feature = "test-support"))]
    fn run_probe_admission_hook_for_tests(&self) {
        let hook = PROBE_ADMISSION_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// The custody epoch of a per-member probe, or `None` for every other client.
    fn probe_epoch(&self) -> Option<crate::ProviderVaultEpoch> {
        let state = self
            .provider_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .probe_pinned
            .then(|| state.vault_epoch.clone())
            .flatten()
    }

    /// A per-member probe hands its scanned credential to an attempt only under
    /// a write fence on the Vault that supplied it. This lock is not held while
    /// the fence is taken: publication takes the Vault fence first, then this lock.
    fn select_under_probe_fence<T>(
        &self,
        probe_epoch: crate::ProviderVaultEpoch,
        select: impl FnOnce(&mut ProviderState) -> Option<T>,
    ) -> Option<T> {
        let _fence = probe_epoch.fence().ok()?;
        self.run_probe_admission_hook_for_tests();
        let mut state = self
            .provider_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.vault_epoch.as_ref() != Some(&probe_epoch) {
            return None;
        }
        select(&mut state)
    }

    fn select_secret(&self, keys: &[&str]) -> Option<SelectedProviderSecret> {
        let now = Instant::now();
        let now_utc = Self::now_utc();
        if let Some(probe_epoch) = self.probe_epoch() {
            return self.select_under_probe_fence(probe_epoch, |state| {
                self.select_secret_from_state(keys, state, now, now_utc)
            });
        }
        let mut state = self
            .provider_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.select_secret_from_state(keys, &mut state, now, now_utc)
    }

    fn select_secret_from_state(
        &self,
        keys: &[&str],
        state: &mut ProviderState,
        now: Instant,
        now_utc: Timestamp,
    ) -> Option<SelectedProviderSecret> {
        state.check_vault_access().ok()?;
        state.prune_expired_cooldowns(now);

        let vault_value = keys.iter().find_map(|key| {
            let entries = state.secrets.get(*key)?;
            if entries.is_empty() {
                return None;
            }
            let start = *state.indices.get(*key).unwrap_or(&0);
            let mut selected: Option<(usize, usize, ProviderSecret)> = None;
            for offset in 0..entries.len() {
                let idx = (start + offset) % entries.len();
                let entry = &entries[idx];
                if state.is_cooling_down(key, &entry.key_id) {
                    continue;
                }

                let (availability, remaining_seconds) =
                    Self::key_health_blocked_in_state(state, key, &entry.key_id, now_utc);
                let unusable = match availability {
                    KeyAvailability::AuthFailed
                    | KeyAvailability::Disabled
                    | KeyAvailability::Exhausted => true,
                    KeyAvailability::Cooldown => remaining_seconds.unwrap_or(0) > 0,
                    KeyAvailability::Available => false,
                };
                if !unusable {
                    selected = Some((idx, entries.len(), entry.clone()));
                    break;
                }
            }

            selected
                .map(|(idx, entries_len, entry)| {
                    state
                        .indices
                        .insert((*key).to_string(), (idx + 1) % entries_len);
                    SelectedProviderSecret {
                        logical_name: (*key).to_string(),
                        key_id: entry.key_id,
                        value: entry.value.trim().to_string(),
                        credential_generation: state.source_generation,
                    }
                })
                .filter(|entry| !entry.value.is_empty())
        });
        // A per-member probe reports on its scanned credential only.
        if state.probe_pinned {
            return vault_value;
        }

        vault_value.or_else(|| {
            keys.iter().find_map(|key| {
                let (availability, remaining_seconds) =
                    Self::key_health_blocked_in_state(state, key, key, now_utc);
                let unusable = match availability {
                    KeyAvailability::AuthFailed
                    | KeyAvailability::Disabled
                    | KeyAvailability::Exhausted => true,
                    KeyAvailability::Cooldown => remaining_seconds.unwrap_or(0) > 0,
                    KeyAvailability::Available => false,
                };

                if unusable || state.is_cooling_down(key, key) {
                    return None;
                }
                Self::first_env(&[*key])
                    .filter(|value| !crate::provider_names::is_vault_alias(value))
                    .map(|value| SelectedProviderSecret {
                        logical_name: (*key).to_string(),
                        key_id: (*key).to_string(),
                        value,
                        credential_generation: None,
                    })
            })
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn first_secret(&self, keys: &[&str]) -> Option<String> {
        self.select_secret(keys).map(|selected| selected.value)
    }

    #[cfg(test)]
    pub(in crate::llm) fn required_secret(&self, keys: &[&str]) -> Result<String, String> {
        self.first_secret(keys)
            .ok_or_else(|| self.provider_secret_unavailable_error(keys))
    }

    fn required_selected_secret(&self, keys: &[&str]) -> Result<SelectedProviderSecret, String> {
        self.select_secret(keys)
            .ok_or_else(|| self.provider_secret_unavailable_error(keys))
    }

    /// Read one **named** pool member's value: no selection, no round-robin,
    /// and deliberately **no availability filter** (#1680 D6).
    ///
    /// `selected_secret_readonly` answers "which key would the lane use", so
    /// it must skip members the health table calls unusable. A per-member
    /// probe asks the opposite question — "what does the provider say about
    /// *this* credential" — and re-examining a key that is currently
    /// auth-failed or cooling down is the whole point of asking. Filtering
    /// here would make a wrongly-condemned key permanently unverifiable.
    ///
    /// Falls back to the process env under the member id that equals the
    /// logical name, matching how the env path models a one-member pool.
    pub(in crate::llm) fn member_secret_readonly(
        &self,
        logical_name: &str,
        key_id: &str,
    ) -> Option<SelectedProviderSecret> {
        if let Some(probe_epoch) = self.probe_epoch() {
            return self.select_under_probe_fence(probe_epoch, |state| {
                self.member_secret_from_state(logical_name, key_id, state)
            });
        }
        let state = self
            .provider_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.check_vault_access().ok()?;
        let pool_value = self.member_secret_from_state(logical_name, key_id, &state);
        drop(state);

        pool_value.or_else(|| {
            (key_id == logical_name)
                .then(|| Self::first_env(&[logical_name]))
                .flatten()
                .filter(|value| !crate::provider_names::is_vault_alias(value))
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(|value| SelectedProviderSecret {
                    logical_name: logical_name.to_string(),
                    key_id: key_id.to_string(),
                    value,
                    credential_generation: None,
                })
        })
    }

    /// The named pool member, without the environment fallback.
    fn member_secret_from_state(
        &self,
        logical_name: &str,
        key_id: &str,
        state: &ProviderState,
    ) -> Option<SelectedProviderSecret> {
        state.check_vault_access().ok()?;
        state
            .secrets
            .get(logical_name)
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry.key_id == key_id)
                    .map(|entry| SelectedProviderSecret {
                        logical_name: logical_name.to_string(),
                        key_id: key_id.to_string(),
                        value: entry.value.trim().to_string(),
                        credential_generation: state.source_generation,
                    })
            })
            .filter(|selected| !selected.value.is_empty())
    }

    fn selected_secret_readonly_from_state(
        keys: &[&str],
        state: &ProviderState,
        now: Instant,
        now_utc: Timestamp,
    ) -> Option<SelectedProviderSecret> {
        state.check_vault_access().ok()?;
        let vault_value = keys.iter().find_map(|key| {
            let entries = state.secrets.get(*key)?;
            if entries.is_empty() {
                return None;
            }
            let start = *state.indices.get(*key).unwrap_or(&0);
            (0..entries.len()).find_map(|offset| {
                let entry = &entries[(start + offset) % entries.len()];
                let in_active_cooldown = state
                    .cooldown_until(key, &entry.key_id)
                    .is_some_and(|until| *until > now);
                let (availability, remaining_seconds) =
                    Self::key_health_blocked_in_state(state, key, &entry.key_id, now_utc);
                (!entry.value.trim().is_empty()
                    && !in_active_cooldown
                    && !Self::availability_is_unusable(availability, remaining_seconds))
                .then(|| SelectedProviderSecret {
                    logical_name: (*key).to_string(),
                    key_id: entry.key_id.clone(),
                    value: entry.value.trim().to_string(),
                    credential_generation: state.source_generation,
                })
            })
        });

        vault_value.or_else(|| {
            keys.iter().find_map(|key| {
                // Env-fallback path: the logical key IS its own member id.
                let in_active_cooldown = state
                    .cooldown_until(key, key)
                    .is_some_and(|until| *until > now);
                let (availability, remaining_seconds) =
                    Self::key_health_blocked_in_state(state, key, key, now_utc);
                if in_active_cooldown
                    || Self::availability_is_unusable(availability, remaining_seconds)
                {
                    return None;
                }
                Self::first_env(&[*key])
                    .filter(|value| !crate::provider_names::is_vault_alias(value))
                    .map(|value| SelectedProviderSecret {
                        logical_name: (*key).to_string(),
                        key_id: (*key).to_string(),
                        value,
                        credential_generation: None,
                    })
            })
        })
    }

    pub(in crate::llm) fn lane_and_selected_secret_readonly(
        &self,
        lane: ChatLane,
    ) -> (
        ChatLaneConfig,
        LaneAuthority,
        Option<SelectedProviderSecret>,
    ) {
        let now = Instant::now();
        let now_utc = Self::now_utc();
        let state = self
            .provider_state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (config, authority) =
            self.lane_with_overlay_and_authority(lane, &state.lane_config_overlay);
        let selected =
            Self::selected_secret_readonly_from_state(&config.api_key_envs, &state, now, now_utc);
        let selected = selected.filter(|member| {
            self.permits_foundry_account(
                lane,
                &state.lane_config_overlay,
                &config.api_key_envs,
                &member.key_id,
            )
        });
        (config, authority, selected)
    }

    pub fn has_configured_secret(&self, keys: &[&str]) -> bool {
        self.select_secret(keys).is_some()
    }

    /// Read-only "is there still a usable key" check — unlike
    /// `has_configured_secret` (which calls the real `select_secret` and, as
    /// a side effect, advances the round-robin selection index even though
    /// the returned secret is discarded), this never mutates the round-robin
    /// `state.indices` (the only mutation is the routine expired-cooldown
    /// prune every selection path already does). Used inside the
    /// attempt-retry loop (#1197 BUG-1) to decide "does the primary pool
    /// have another key to try" without skewing which key actually gets
    /// picked next.
    ///
    /// Mirrors `select_secret`'s real two-pass structure (codex round-2
    /// review: a first version of this probe checked each key's vault pool
    /// *or* its env value, never both — so a key with a bad vault entry but
    /// a good env-var secret was under-reported as unusable, even though
    /// `select_secret` itself would have found it via the env fallback
    /// pass). Pass 1 scans every key's vault pool; only if *none* of them
    /// have a usable entry does pass 2 scan every key's plain env value —
    /// exactly the `vault_value.or_else(...)` shape below.
    pub fn has_usable_secret_readonly(&self, keys: &[&str]) -> bool {
        let now = Instant::now();
        let now_utc = Self::now_utc();
        let mut state = self
            .provider_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.check_vault_access().is_err() {
            return false;
        }
        state.prune_expired_cooldowns(now);

        let vault_usable = keys.iter().any(|key| {
            state.secrets.get(*key).is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| Self::entry_is_usable(&state, key, entry, now_utc))
            })
        });
        if vault_usable {
            return true;
        }

        keys.iter().any(|key| {
            let has_env_value = Self::first_env(&[*key])
                .filter(|value| !value.trim().is_empty())
                .filter(|value| !crate::provider_names::is_vault_alias(value))
                .is_some();
            if !has_env_value {
                return false;
            }
            if state.is_cooling_down(key, key) {
                return false;
            }
            let (availability, remaining_seconds) =
                Self::key_health_blocked_in_state(&state, key, key, now_utc);
            !Self::availability_is_unusable(availability, remaining_seconds)
        })
    }

    fn entry_is_usable(
        state: &ProviderState,
        logical_key: &str,
        entry: &ProviderSecret,
        now_utc: Timestamp,
    ) -> bool {
        if entry.value.trim().is_empty() {
            return false;
        }
        if state.is_cooling_down(logical_key, &entry.key_id) {
            return false;
        }
        let (availability, remaining_seconds) =
            Self::key_health_blocked_in_state(state, logical_key, &entry.key_id, now_utc);
        !Self::availability_is_unusable(availability, remaining_seconds)
    }

    fn availability_is_unusable(
        availability: KeyAvailability,
        remaining_seconds: Option<i64>,
    ) -> bool {
        match availability {
            KeyAvailability::AuthFailed
            | KeyAvailability::Disabled
            | KeyAvailability::Exhausted => true,
            KeyAvailability::Cooldown => remaining_seconds.unwrap_or(0) > 0,
            KeyAvailability::Available => false,
        }
    }

    fn provider_secret_unavailable_error(&self, keys: &[&str]) -> String {
        let now = Instant::now();
        let now_utc = Self::now_utc();
        let mut state = self
            .provider_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = state.check_vault_access() {
            return error;
        }
        state.prune_expired_cooldowns(now);

        let mut configured = 0usize;
        let mut empty = 0usize;
        let mut status_counts: HashMap<&'static str, usize> = HashMap::new();
        let mut retry_after = None;

        for key in keys {
            if let Some(entries) = state.secrets.get(*key) {
                for entry in entries {
                    if entry.value.trim().is_empty() {
                        empty += 1;
                        continue;
                    }
                    configured += 1;
                    if let Some(until) = state
                        .cooldown_until(key, &entry.key_id)
                        .filter(|until| **until > now)
                    {
                        Self::remember_min_retry_delay(
                            &mut retry_after,
                            until.saturating_duration_since(now),
                        );
                        *status_counts.entry("cooldown").or_default() += 1;
                        continue;
                    }
                    let (availability, remaining_seconds) =
                        Self::key_health_blocked_in_state(&state, key, &entry.key_id, now_utc);
                    if availability == KeyAvailability::Cooldown {
                        let delay =
                            Duration::from_secs(remaining_seconds.unwrap_or(1).max(1) as u64);
                        Self::remember_min_retry_delay(&mut retry_after, delay);
                    }
                    *status_counts.entry(availability.label()).or_default() += 1;
                }
            }

            if let Some(value) = Self::first_env(&[*key])
                .filter(|value| !value.trim().is_empty())
                .filter(|value| !crate::provider_names::is_vault_alias(value))
            {
                if value.trim().is_empty() {
                    empty += 1;
                    continue;
                }
                configured += 1;
                if let Some(until) = state.cooldown_until(key, key).filter(|until| **until > now) {
                    Self::remember_min_retry_delay(
                        &mut retry_after,
                        until.saturating_duration_since(now),
                    );
                    *status_counts.entry("cooldown").or_default() += 1;
                    continue;
                }
                let (availability, remaining_seconds) =
                    Self::key_health_blocked_in_state(&state, key, key, now_utc);
                if availability == KeyAvailability::Cooldown {
                    let delay = Duration::from_secs(remaining_seconds.unwrap_or(1).max(1) as u64);
                    Self::remember_min_retry_delay(&mut retry_after, delay);
                }
                *status_counts.entry(availability.label()).or_default() += 1;
            }
        }

        if configured == 0 {
            return "Missing API key. Add one to Tachi Vault or set the appropriate env var."
                .to_string();
        }

        let names = keys.join(", ");
        if let Some(delay) = retry_after {
            return format!(
                "API key unavailable for [{names}]: all configured provider keys are temporarily unavailable; retry after about {}s",
                delay.as_secs().max(1)
            );
        }

        let mut reasons = status_counts
            .into_iter()
            .filter(|(status, _)| *status != "available")
            .map(|(status, count)| format!("{status}: {count}"))
            .collect::<Vec<_>>();
        if empty > 0 {
            reasons.push(format!("empty: {empty}"));
        }
        reasons.sort();
        let reason = if reasons.is_empty() {
            "no usable configured key was selected".to_string()
        } else {
            reasons.join(", ")
        };
        format!("API key unavailable for [{names}]: all configured provider keys are unusable ({reason})")
    }

    fn remember_min_retry_delay(slot: &mut Option<Duration>, delay: Duration) {
        if delay.is_zero() {
            return;
        }
        match slot {
            Some(existing) if *existing <= delay => {}
            _ => *slot = Some(delay),
        }
    }

    fn key_retry_status(
        &self,
        logical_name: &str,
        key_id: &str,
        now: Instant,
        now_utc: Timestamp,
        state: &ProviderState,
    ) -> KeyRetryStatus {
        let mut retry_after = None;
        if let Some(until) = state
            .cooldown_until(logical_name, key_id)
            .filter(|until| **until > now)
        {
            Self::remember_min_retry_delay(&mut retry_after, until.saturating_duration_since(now));
        }

        let (availability, remaining_seconds) =
            Self::key_health_blocked_in_state(state, logical_name, key_id, now_utc);
        match availability {
            KeyAvailability::Available => match retry_after {
                Some(delay) => KeyRetryStatus::RetryAfter(delay),
                None => KeyRetryStatus::Available,
            },
            KeyAvailability::Cooldown => {
                let remaining_seconds = remaining_seconds.unwrap_or(1).max(1) as u64;
                Self::remember_min_retry_delay(
                    &mut retry_after,
                    Duration::from_secs(remaining_seconds),
                );
                retry_after
                    .map(KeyRetryStatus::RetryAfter)
                    .unwrap_or(KeyRetryStatus::Unavailable)
            }
            KeyAvailability::AuthFailed
            | KeyAvailability::Disabled
            | KeyAvailability::Exhausted => KeyRetryStatus::Unavailable,
        }
    }

    pub(in crate::llm) fn selected_secret_retry_delay(&self, keys: &[&str]) -> Option<Duration> {
        let now = Instant::now();
        let now_utc = Self::now_utc();
        let mut state = self
            .provider_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.prune_expired_cooldowns(now);

        let mut saw_configured_key = false;
        let mut retry_after = None;

        for key in keys {
            if let Some(entries) = state.secrets.get(*key) {
                for entry in entries
                    .iter()
                    .filter(|entry| !entry.value.trim().is_empty())
                {
                    saw_configured_key = true;
                    match self.key_retry_status(key, &entry.key_id, now, now_utc, &state) {
                        KeyRetryStatus::Available => return None,
                        KeyRetryStatus::RetryAfter(delay) => {
                            Self::remember_min_retry_delay(&mut retry_after, delay);
                        }
                        KeyRetryStatus::Unavailable => {}
                    }
                }
            }

            if Self::first_env(&[*key])
                .filter(|value| !value.trim().is_empty())
                .is_some_and(|value| !crate::provider_names::is_vault_alias(&value))
            {
                saw_configured_key = true;
                match self.key_retry_status(key, key, now, now_utc, &state) {
                    KeyRetryStatus::Available => return None,
                    KeyRetryStatus::RetryAfter(delay) => {
                        Self::remember_min_retry_delay(&mut retry_after, delay);
                    }
                    KeyRetryStatus::Unavailable => {}
                }
            }
        }

        if saw_configured_key {
            retry_after
        } else {
            None
        }
    }

    pub(in crate::llm) async fn required_selected_secret_or_wait(
        &self,
        keys: &[&str],
        attempt: usize,
        context: &str,
    ) -> Result<Option<SelectedProviderSecret>, String> {
        self.refresh_key_health_from_db_if_stale().await;
        match self.required_selected_secret(keys) {
            Ok(selected) => Ok(Some(selected)),
            Err(err) => {
                if attempt < Self::MAX_ATTEMPTS {
                    if let Some(retry_after) = self.selected_secret_retry_delay(keys) {
                        let wait = retry_after.min(Self::retry_delay(attempt));
                        tracing::warn!(
                            "[provider] {context} keys are temporarily unavailable; retrying selection in {}ms",
                            wait.as_millis()
                        );
                        tokio::time::sleep(wait).await;
                        return Ok(None);
                    }
                }
                Err(err)
            }
        }
    }

    pub(in crate::llm) async fn required_lane_secret_or_wait(
        &self,
        lane: ChatLane,
        attempt: usize,
        context: &str,
    ) -> Result<Option<(ChatLaneConfig, LaneAuthority, SelectedProviderSecret)>, String> {
        self.refresh_key_health_from_db_if_stale().await;
        let (config, authority, selected) = self.select_lane_secret(lane);
        if let Some(selected) = selected {
            return Ok(Some((config, authority, selected)));
        }
        let keys = config.api_key_envs.clone();
        let err = self.provider_secret_unavailable_error(&keys);
        if attempt < Self::MAX_ATTEMPTS {
            if let Some(retry_after) = self.selected_secret_retry_delay(&keys) {
                let wait = retry_after.min(Self::retry_delay(attempt));
                tracing::warn!(
                    "[provider] {context} keys are temporarily unavailable; retrying selection in {}ms",
                    wait.as_millis()
                );
                tokio::time::sleep(wait).await;
                return Ok(None);
            }
        }
        Err(err)
    }

    fn select_lane_secret(
        &self,
        lane: ChatLane,
    ) -> (
        ChatLaneConfig,
        LaneAuthority,
        Option<SelectedProviderSecret>,
    ) {
        let now = Instant::now();
        let now_utc = Self::now_utc();
        if let Some(probe_epoch) = self.probe_epoch() {
            let selected = self.select_under_probe_fence(probe_epoch, |state| {
                self.lane_secret_from_state(lane, state, now, now_utc).2
            });
            let state = self
                .provider_state
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (config, authority) =
                self.lane_with_overlay_and_authority(lane, &state.lane_config_overlay);
            return (config, authority, selected);
        }
        let mut state = self
            .provider_state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lane_secret_from_state(lane, &mut state, now, now_utc)
    }

    fn lane_secret_from_state(
        &self,
        lane: ChatLane,
        state: &mut ProviderState,
        now: Instant,
        now_utc: Timestamp,
    ) -> (
        ChatLaneConfig,
        LaneAuthority,
        Option<SelectedProviderSecret>,
    ) {
        let (config, authority) =
            self.lane_with_overlay_and_authority(lane, &state.lane_config_overlay);
        let keys = config.api_key_envs.clone();
        let selected = self.select_secret_from_state(&keys, state, now, now_utc);
        let selected = selected.filter(|member| {
            self.permits_foundry_account(
                lane,
                &state.lane_config_overlay,
                &config.api_key_envs,
                &member.key_id,
            )
        });
        (config, authority, selected)
    }

    #[cfg(test)]
    pub(in crate::llm) fn lane_secret_generation_for_tests(
        &self,
        lane: ChatLane,
    ) -> Option<(String, String, String)> {
        let (config, _, selected) = self.select_lane_secret(lane);
        selected.map(|selected| {
            (
                config.base_url.clone(),
                config.model.clone(),
                selected.value,
            )
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn provider_key_id_for_tests(&self, keys: &[&str]) -> Option<String> {
        self.select_secret(keys).map(|selected| selected.key_id)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn provider_secret_for_tests(&self, keys: &[&str]) -> Option<String> {
        self.first_secret(keys)
    }

    /// The distill lane's resolved api-key chain — primary tier followed by
    /// the cross-provider fallback tier when one is configured.
    ///
    /// Exposed for consumer-crate tests (kckylechen1/tachi#1605) so a test can
    /// assert that a materialized Vault secret is reachable through the chain
    /// the distill lane actually consults, instead of hardcoding that chain a
    /// second time where it would silently drift from `config.rs`.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn distill_api_key_envs_for_tests(&self) -> Vec<&'static str> {
        let mut envs = self.distill.api_key_envs.clone();
        if let Some(fallback) = self.distill_fallback.as_ref() {
            envs.extend(fallback.api_key_envs.iter().copied());
        }
        envs
    }
}
