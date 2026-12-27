use std::{collections::BTreeMap, sync::Mutex};

use qb_types::{time::UtcInstant, Secret};
use quantus_connector::{
    LeaseDecision, Mode, OAuthConnectionMeta, OAuthConnectionRecord, OAuthConnectionState,
    OAuthStateBinding, OAuthStoreError, OAuthTokenPair, OkxOAuthConfig, OkxOAuthManager,
    OkxOAuthStorePort, StateConsumeDecision,
};

#[derive(Default)]
pub struct TestOAuthStore {
    states: Mutex<BTreeMap<String, OAuthStateBinding>>,
    connections: Mutex<BTreeMap<String, StoredConn>>,
}

struct StoredConn {
    user_id: String,
    account_ref: Option<String>,
    environment: Mode,
    generation: u64,
    state: OAuthConnectionState,
    access_token: String,
    refresh_token: String,
    scope: String,
    access_exp: i64,
    refresh_exp: i64,
}

impl TestOAuthStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_state(&self, binding: OAuthStateBinding) {
        if let Ok(mut guard) = self.states.lock() {
            guard.insert(binding.state.clone(), binding);
        }
    }

    pub fn set_state(&self, connection_id: &str, state: OAuthConnectionState) {
        if let Ok(mut guard) = self.connections.lock() {
            if let Some(conn) = guard.get_mut(connection_id) {
                conn.state = state;
            }
        }
    }

    pub fn bind_account(&self, connection_id: &str, account_ref: Option<&str>) {
        if let Ok(mut guard) = self.connections.lock() {
            if let Some(conn) = guard.get_mut(connection_id) {
                conn.account_ref = account_ref.map(str::to_owned);
            }
        }
    }

    pub fn set_environment(&self, connection_id: &str, environment: Mode) {
        if let Ok(mut guard) = self.connections.lock() {
            if let Some(conn) = guard.get_mut(connection_id) {
                conn.environment = environment;
            }
        }
    }
}

impl OkxOAuthStorePort for TestOAuthStore {
    async fn consume_state(
        &self,
        binding: &OAuthStateBinding,
        _now: UtcInstant,
    ) -> Result<StateConsumeDecision, OAuthStoreError> {
        let mut guard = self
            .states
            .lock()
            .map_err(|_| OAuthStoreError::new("lock"))?;
        if guard.remove(&binding.state).is_some() {
            Ok(StateConsumeDecision::Consumed)
        } else {
            Ok(StateConsumeDecision::NotFound)
        }
    }

    async fn save_initial_connection(
        &self,
        connection_id: &str,
        user_id: &str,
        environment: Mode,
        tokens: OAuthTokenPair,
        now: UtcInstant,
    ) -> Result<OAuthConnectionRecord, OAuthStoreError> {
        let mut guard = self
            .connections
            .lock()
            .map_err(|_| OAuthStoreError::new("lock"))?;
        guard.insert(
            connection_id.to_owned(),
            StoredConn {
                user_id: user_id.to_owned(),
                account_ref: None,
                environment,
                generation: 1,
                state: OAuthConnectionState::Active,
                access_token: tokens.access_token.expose().clone(),
                refresh_token: tokens.refresh_token.expose().clone(),
                scope: tokens.scope.clone(),
                access_exp: tokens.access_expires_at_unix_secs,
                refresh_exp: tokens.refresh_expires_at_unix_secs,
            },
        );
        Ok(OAuthConnectionRecord {
            connection_id: connection_id.to_owned(),
            user_id: user_id.to_owned(),
            account_ref: None,
            environment,
            generation: 1,
            state: OAuthConnectionState::Active,
            tokens,
            last_success_at: Some(now),
            consecutive_failures: 0,
        })
    }

    async fn load_connection(
        &self,
        connection_id: &str,
    ) -> Result<Option<OAuthConnectionRecord>, OAuthStoreError> {
        let guard = self
            .connections
            .lock()
            .map_err(|_| OAuthStoreError::new("lock"))?;
        Ok(guard.get(connection_id).map(|c| OAuthConnectionRecord {
            connection_id: connection_id.to_owned(),
            user_id: c.user_id.clone(),
            account_ref: c.account_ref.clone(),
            environment: c.environment,
            generation: c.generation,
            state: c.state.clone(),
            tokens: OAuthTokenPair {
                access_token: Secret::new(c.access_token.clone()),
                refresh_token: Secret::new(c.refresh_token.clone()),
                scope: c.scope.clone(),
                access_expires_at_unix_secs: c.access_exp,
                refresh_expires_at_unix_secs: c.refresh_exp,
            },
            last_success_at: None,
            consecutive_failures: 0,
        }))
    }

    async fn acquire_refresh_lease(
        &self,
        _connection_id: &str,
        _expected_generation: u64,
        _now: UtcInstant,
    ) -> Result<LeaseDecision, OAuthStoreError> {
        Ok(LeaseDecision::AlreadyInProgress)
    }

    async fn commit_rotated_pair(
        &self,
        _connection_id: &str,
        _lease_id: u64,
        _expected_generation: u64,
        _new_pair: OAuthTokenPair,
        _now: UtcInstant,
    ) -> Result<OAuthConnectionRecord, OAuthStoreError> {
        Err(OAuthStoreError::new("unused"))
    }

    async fn mark_rotation_unknown(
        &self,
        connection_id: &str,
        _lease_id: u64,
        _expected_generation: u64,
        reason: &str,
        _now: UtcInstant,
    ) -> Result<(), OAuthStoreError> {
        self.set_state(
            connection_id,
            OAuthConnectionState::RotationUnknown {
                reason: reason.to_owned(),
            },
        );
        Ok(())
    }

    async fn mark_reconsent_required(
        &self,
        connection_id: &str,
        _lease_id: Option<u64>,
        _expected_generation: u64,
        reason: &str,
        _now: UtcInstant,
    ) -> Result<(), OAuthStoreError> {
        self.set_state(
            connection_id,
            OAuthConnectionState::ReconsentRequired {
                reason: reason.to_owned(),
            },
        );
        Ok(())
    }

    async fn list_connection_meta(&self) -> Result<Vec<OAuthConnectionMeta>, OAuthStoreError> {
        Ok(Vec::new())
    }

    async fn last_worker_heartbeat(&self) -> Result<Option<UtcInstant>, OAuthStoreError> {
        Ok(None)
    }
}

pub fn oauth_manager(origin: &str) -> Result<OkxOAuthManager, Box<dyn std::error::Error>> {
    let cfg = OkxOAuthConfig::new(
        origin,
        "synth-client",
        Secret::new("synth-client-secret".to_owned()),
        "https://callback.example.invalid/okx",
    );
    Ok(OkxOAuthManager::new(cfg)?)
}
