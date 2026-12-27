use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use qb_types::{time::UtcInstant, Secret};
use quantus_connector::{
    LeaseDecision, Mode, OAuthConnectionMeta, OAuthConnectionRecord, OAuthConnectionState,
    OAuthStateBinding, OAuthStoreError, OAuthTokenPair, OkxOAuthStorePort, StateConsumeDecision,
};

struct StoredState {
    binding: OAuthStateBinding,
    expires_at_unix_secs: i64,
    consumed: bool,
}

struct StoredConnection {
    connection_id: String,
    user_id: String,
    environment: Mode,
    generation: u64,
    state: OAuthConnectionState,
    access_token: String,
    refresh_token: String,
    scope: String,
    access_expires_at_unix_secs: i64,
    refresh_expires_at_unix_secs: i64,
    last_success_at: Option<UtcInstant>,
    consecutive_failures: u32,
    active_lease_id: Option<u64>,
}

impl StoredConnection {
    fn to_record(&self) -> OAuthConnectionRecord {
        let effective_state = if self.active_lease_id.is_some()
            && matches!(self.state, OAuthConnectionState::Active)
        {
            OAuthConnectionState::RefreshInProgress
        } else {
            self.state.clone()
        };
        OAuthConnectionRecord {
            connection_id: self.connection_id.clone(),
            user_id: self.user_id.clone(),
            account_ref: None,
            environment: self.environment,
            generation: self.generation,
            state: effective_state,
            tokens: OAuthTokenPair {
                access_token: Secret::new(self.access_token.clone()),
                refresh_token: Secret::new(self.refresh_token.clone()),
                scope: self.scope.clone(),
                access_expires_at_unix_secs: self.access_expires_at_unix_secs,
                refresh_expires_at_unix_secs: self.refresh_expires_at_unix_secs,
            },
            last_success_at: self.last_success_at,
            consecutive_failures: self.consecutive_failures,
        }
    }

    fn to_meta(&self) -> OAuthConnectionMeta {
        OAuthConnectionMeta {
            state: self.state.clone(),
            access_expires_at_unix_secs: self.access_expires_at_unix_secs,
            refresh_expires_at_unix_secs: self.refresh_expires_at_unix_secs,
            last_success_at: self.last_success_at,
            consecutive_failures: self.consecutive_failures,
        }
    }
}

#[derive(Default)]
struct InnerState {
    states: BTreeMap<String, StoredState>,
    connections: BTreeMap<String, StoredConnection>,
    next_lease_id: u64,
    fail_next_commit_reason: Option<String>,
    fail_next_mark_rotation_unknown_reason: Option<String>,
    fail_next_mark_reconsent_reason: Option<String>,
    worker_heartbeat: Option<UtcInstant>,
}

#[derive(Clone, Default)]
pub struct InMemoryOAuthStore {
    inner: Arc<Mutex<InnerState>>,
}

impl InMemoryOAuthStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_state(&self, binding: OAuthStateBinding, expires_at_unix_secs: i64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.states.insert(
                binding.state.clone(),
                StoredState {
                    binding,
                    expires_at_unix_secs,
                    consumed: false,
                },
            );
        }
    }

    pub fn fail_next_commit(&self, reason: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_commit_reason = Some(reason.into());
        }
    }
    pub fn fail_next_mark_rotation_unknown(&self, reason: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_mark_rotation_unknown_reason = Some(reason.into());
        }
    }
    pub fn fail_next_mark_reconsent_required(&self, reason: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_mark_reconsent_reason = Some(reason.into());
        }
    }
    pub fn set_worker_heartbeat(&self, ts: Option<UtcInstant>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.worker_heartbeat = ts;
        }
    }
    pub fn inspect_state(&self, connection_id: &str) -> Option<(u64, OAuthConnectionState, u32)> {
        let guard = self.inner.lock().ok()?;
        let row = guard.connections.get(connection_id)?;
        Some((row.generation, row.state.clone(), row.consecutive_failures))
    }

    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, InnerState>, OAuthStoreError> {
        self.inner
            .lock()
            .map_err(|_| OAuthStoreError::new("store_lock_poisoned"))
    }
}

impl OkxOAuthStorePort for InMemoryOAuthStore {
    async fn consume_state(
        &self,
        binding: &OAuthStateBinding,
        now: UtcInstant,
    ) -> Result<StateConsumeDecision, OAuthStoreError> {
        let mut guard = self.lock_state()?;
        let Some(stored) = guard.states.get_mut(&binding.state) else {
            return Ok(StateConsumeDecision::NotFound);
        };
        if stored.consumed {
            return Ok(StateConsumeDecision::AlreadyConsumed);
        }
        if now.utc().unix_timestamp() > stored.expires_at_unix_secs {
            return Ok(StateConsumeDecision::Expired);
        }
        for (mismatch, reason) in [
            (
                stored.binding.user_id != binding.user_id,
                "oauth_state_user_mismatch",
            ),
            (
                stored.binding.session_id != binding.session_id,
                "oauth_state_session_mismatch",
            ),
            (
                stored.binding.environment != binding.environment,
                "oauth_state_environment_mismatch",
            ),
        ] {
            if mismatch {
                return Ok(StateConsumeDecision::BindingMismatch {
                    reason: reason.to_owned(),
                });
            }
        }
        stored.consumed = true;
        Ok(StateConsumeDecision::Consumed)
    }

    async fn save_initial_connection(
        &self,
        connection_id: &str,
        user_id: &str,
        environment: Mode,
        tokens: OAuthTokenPair,
        now: UtcInstant,
    ) -> Result<OAuthConnectionRecord, OAuthStoreError> {
        let mut guard = self.lock_state()?;
        let row = StoredConnection {
            connection_id: connection_id.to_owned(),
            user_id: user_id.to_owned(),
            environment,
            generation: 1,
            state: OAuthConnectionState::Active,
            access_token: tokens.access_token.expose().clone(),
            refresh_token: tokens.refresh_token.expose().clone(),
            scope: tokens.scope,
            access_expires_at_unix_secs: tokens.access_expires_at_unix_secs,
            refresh_expires_at_unix_secs: tokens.refresh_expires_at_unix_secs,
            last_success_at: Some(now),
            consecutive_failures: 0,
            active_lease_id: None,
        };
        let record = row.to_record();
        guard.connections.insert(connection_id.to_owned(), row);
        Ok(record)
    }

    async fn load_connection(
        &self,
        connection_id: &str,
    ) -> Result<Option<OAuthConnectionRecord>, OAuthStoreError> {
        Ok(self
            .lock_state()?
            .connections
            .get(connection_id)
            .map(StoredConnection::to_record))
    }

    async fn acquire_refresh_lease(
        &self,
        connection_id: &str,
        expected_generation: u64,
        _now: UtcInstant,
    ) -> Result<LeaseDecision, OAuthStoreError> {
        let mut guard = self.lock_state()?;
        guard.next_lease_id += 1;
        let lease_id = guard.next_lease_id;
        let Some(row) = guard.connections.get_mut(connection_id) else {
            return Ok(LeaseDecision::NotFound);
        };
        if !matches!(row.state, OAuthConnectionState::Active) {
            return Ok(LeaseDecision::StateBlocked(row.state.clone()));
        }
        if row.generation > expected_generation {
            return Ok(LeaseDecision::GenerationAdvanced(Box::new(row.to_record())));
        }
        if row.active_lease_id.is_some() {
            return Ok(LeaseDecision::AlreadyInProgress);
        }
        row.active_lease_id = Some(lease_id);
        Ok(LeaseDecision::Acquired {
            lease_id,
            generation: row.generation,
        })
    }

    async fn commit_rotated_pair(
        &self,
        connection_id: &str,
        lease_id: u64,
        expected_generation: u64,
        new_pair: OAuthTokenPair,
        now: UtcInstant,
    ) -> Result<OAuthConnectionRecord, OAuthStoreError> {
        let mut guard = self.lock_state()?;
        if let Some(reason) = guard.fail_next_commit_reason.take() {
            return Err(OAuthStoreError::new(reason));
        }
        let Some(row) = guard.connections.get_mut(connection_id) else {
            return Err(OAuthStoreError::new("connection_not_found"));
        };
        if row.active_lease_id != Some(lease_id) || row.generation != expected_generation {
            return Err(OAuthStoreError::new("lease_or_generation_mismatch"));
        }
        row.generation += 1;
        row.state = OAuthConnectionState::Active;
        row.access_token = new_pair.access_token.expose().clone();
        row.refresh_token = new_pair.refresh_token.expose().clone();
        row.scope = new_pair.scope;
        row.access_expires_at_unix_secs = new_pair.access_expires_at_unix_secs;
        row.refresh_expires_at_unix_secs = new_pair.refresh_expires_at_unix_secs;
        row.last_success_at = Some(now);
        row.consecutive_failures = 0;
        row.active_lease_id = None;
        Ok(row.to_record())
    }

    async fn mark_rotation_unknown(
        &self,
        connection_id: &str,
        lease_id: u64,
        expected_generation: u64,
        reason: &str,
        _now: UtcInstant,
    ) -> Result<(), OAuthStoreError> {
        let mut guard = self.lock_state()?;
        if let Some(fail_reason) = guard.fail_next_mark_rotation_unknown_reason.take() {
            return Err(OAuthStoreError::new(fail_reason));
        }
        if let Some(row) = guard.connections.get_mut(connection_id) {
            if row.active_lease_id == Some(lease_id) && row.generation == expected_generation {
                row.state = OAuthConnectionState::RotationUnknown {
                    reason: reason.to_owned(),
                };
                row.consecutive_failures = row.consecutive_failures.saturating_add(1);
                row.active_lease_id = None;
            }
        }
        Ok(())
    }

    async fn mark_reconsent_required(
        &self,
        connection_id: &str,
        lease_id: Option<u64>,
        expected_generation: u64,
        reason: &str,
        _now: UtcInstant,
    ) -> Result<(), OAuthStoreError> {
        let mut guard = self.lock_state()?;
        if let Some(fail_reason) = guard.fail_next_mark_reconsent_reason.take() {
            return Err(OAuthStoreError::new(fail_reason));
        }
        if let Some(row) = guard.connections.get_mut(connection_id) {
            let lease_ok = lease_id.is_none() || row.active_lease_id == lease_id;
            if lease_ok && row.generation == expected_generation {
                row.state = OAuthConnectionState::ReconsentRequired {
                    reason: reason.to_owned(),
                };
                row.consecutive_failures = row.consecutive_failures.saturating_add(1);
                row.active_lease_id = None;
            }
        }
        Ok(())
    }

    async fn list_connection_meta(&self) -> Result<Vec<OAuthConnectionMeta>, OAuthStoreError> {
        Ok(self
            .lock_state()?
            .connections
            .values()
            .map(StoredConnection::to_meta)
            .collect())
    }

    async fn last_worker_heartbeat(&self) -> Result<Option<UtcInstant>, OAuthStoreError> {
        Ok(self.lock_state()?.worker_heartbeat)
    }
}
