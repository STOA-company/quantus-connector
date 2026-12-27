//! OKX OAuth broker token lifecycle types, state machine enums, and pure storage port trait.
use std::{fmt, future::Future};

use qb_types::{time::UtcInstant, Secret};

use crate::{adapters::okx_auth::OkxOAuthCredentials, core::Mode};

/// OKX OAuth access token lifetime (1 hour = 3,600 seconds).
pub const OKX_OAUTH_ACCESS_TTL_SECS: i64 = 3_600;
/// OKX OAuth refresh token lifetime (3 days = 259,200 seconds).
pub const OKX_OAUTH_REFRESH_TTL_SECS: i64 = 259_200;
/// Default OKX OAuth token endpoint relative path.
pub const DEFAULT_OKX_OAUTH_TOKEN_PATH: &str = "/v5/users/oauth/token";

/// Lifecycle state of an OKX OAuth broker connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthConnectionState {
    Active,
    RefreshInProgress,
    RotationUnknown { reason: String },
    ReconsentRequired { reason: String },
    Disconnected { reason: String },
}

impl OAuthConnectionState {
    pub fn allows_new_orders(&self) -> bool {
        matches!(self, Self::Active)
    }
}

/// One-time authorization `state` bound to `(user_id, session_id, environment)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OAuthStateBinding {
    pub state: String,
    pub user_id: String,
    pub session_id: String,
    pub environment: Mode,
}

/// Atomic decision returned by [`OkxOAuthStorePort::consume_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateConsumeDecision {
    Consumed,
    NotFound,
    AlreadyConsumed,
    BindingMismatch { reason: String },
    Expired,
}

/// Redacted OAuth token pair with explicit Unix-second expiry boundaries.
#[derive(Debug)]
pub struct OAuthTokenPair {
    pub access_token: Secret<String>,
    pub refresh_token: Secret<String>,
    pub scope: String,
    pub access_expires_at_unix_secs: i64,
    pub refresh_expires_at_unix_secs: i64,
}

/// Persisted OAuth connection record owned by the storage port.
#[derive(Debug)]
pub struct OAuthConnectionRecord {
    pub connection_id: String,
    pub user_id: String,
    /// Verified trading `account_ref` bound to this OAuth connection (required by order gates).
    pub account_ref: Option<String>,
    pub environment: Mode,
    pub generation: u64,
    pub state: OAuthConnectionState,
    pub tokens: OAuthTokenPair,
    pub last_success_at: Option<UtcInstant>,
    pub consecutive_failures: u32,
}

impl OAuthConnectionRecord {
    /// Binds this connection record to a verified trading `account_ref`.
    pub fn with_account_ref(mut self, account_ref: impl Into<String>) -> Self {
        self.account_ref = Some(account_ref.into());
        self
    }
}

/// Non-identifying connection metadata used solely for operational health monitoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthConnectionMeta {
    pub state: OAuthConnectionState,
    pub access_expires_at_unix_secs: i64,
    pub refresh_expires_at_unix_secs: i64,
    pub last_success_at: Option<UtcInstant>,
    pub consecutive_failures: u32,
}

/// Non-identifying operational health summary for OAuth token refresh monitoring.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthHealthSummary {
    pub expiring_soon_count: usize,
    pub consecutive_failures: u32,
    pub reconsent_required_count: usize,
    pub rotation_unknown_count: usize,
    pub last_success_at: Option<UtcInstant>,
    pub worker_heartbeat_stale: bool,
}

/// Atomic single-refresher lease acquisition decision keyed by `(connection_id, generation)`.
#[derive(Debug)]
pub enum LeaseDecision {
    Acquired { lease_id: u64, generation: u64 },
    AlreadyInProgress,
    GenerationAdvanced(Box<OAuthConnectionRecord>),
    StateBlocked(OAuthConnectionState),
    NotFound,
}

/// Storage error returned by an [`OkxOAuthStorePort`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthStoreError {
    pub reason: String,
}

impl OAuthStoreError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for OAuthStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "okx oauth store error: {}", self.reason)
    }
}

impl std::error::Error for OAuthStoreError {}

/// Configuration for [`crate::OkxOAuthManager`].
#[derive(Debug)]
pub struct OkxOAuthConfig {
    pub token_base_url: String,
    pub token_path: String,
    pub client_id: String,
    pub client_secret: Secret<String>,
    pub redirect_uri: String,
    pub refresh_lead_secs: i64,
    pub worker_heartbeat_max_age_secs: i64,
}

impl OkxOAuthConfig {
    pub fn new(
        token_base_url: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: Secret<String>,
        redirect_uri: impl Into<String>,
    ) -> Self {
        Self {
            token_base_url: token_base_url.into(),
            token_path: DEFAULT_OKX_OAUTH_TOKEN_PATH.to_owned(),
            client_id: client_id.into(),
            client_secret,
            redirect_uri: redirect_uri.into(),
            refresh_lead_secs: 300,
            worker_heartbeat_max_age_secs: 120,
        }
    }
    pub fn with_token_path(mut self, token_path: impl Into<String>) -> Self {
        self.token_path = token_path.into();
        self
    }
    pub fn with_refresh_lead_secs(mut self, secs: i64) -> Self {
        self.refresh_lead_secs = secs;
        self
    }
    pub fn with_worker_heartbeat_max_age_secs(mut self, secs: i64) -> Self {
        self.worker_heartbeat_max_age_secs = secs;
        self
    }
    pub(crate) fn validate(&self) -> Result<(), OkxOAuthError> {
        let bad = |reason: &str| {
            Err(OkxOAuthError::InvalidConfig {
                reason: reason.to_owned(),
            })
        };
        if !self.token_path.starts_with('/') || !crate::core::is_clean_text(&self.token_path) {
            return bad("invalid_oauth_token_path");
        }
        if !crate::core::is_clean_text(&self.client_id) {
            return bad("invalid_oauth_client_id");
        }
        if self.client_secret.expose().is_empty() {
            return bad("empty_oauth_client_secret");
        }
        if !crate::core::is_clean_text(&self.redirect_uri) {
            return bad("invalid_oauth_redirect_uri");
        }
        if self.refresh_lead_secs <= 0 || self.refresh_lead_secs >= OKX_OAUTH_ACCESS_TTL_SECS {
            return bad("invalid_oauth_refresh_lead_secs");
        }
        if self.worker_heartbeat_max_age_secs <= 0 {
            return bad("invalid_oauth_heartbeat_max_age");
        }
        Ok(())
    }
}

/// Outcome of checking/refreshing an OAuth connection's access token.
#[derive(Debug)]
pub enum OAuthAccessDecision {
    UseExisting {
        credentials: OkxOAuthCredentials,
        generation: u64,
    },
    Rotated {
        credentials: OkxOAuthCredentials,
        generation: u64,
    },
    RefreshInProgress {
        generation: u64,
    },
}

/// Explicit failure or safety block returned by [`crate::OkxOAuthManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OkxOAuthError {
    InvalidConfig {
        reason: String,
    },
    StateRejected {
        reason: String,
    },
    ExchangeFailed {
        reason: String,
    },
    RotationUnknown {
        reason: String,
    },
    ReconsentRequired {
        reason: String,
    },
    OrdersBlocked {
        state: OAuthConnectionState,
        reason: String,
    },
    ConnectionNotFound,
    StoreUnavailable {
        reason: String,
    },
    ClockFailure,
}

impl fmt::Display for OkxOAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { reason } => write!(f, "invalid okx oauth config: {reason}"),
            Self::StateRejected { reason } => write!(f, "okx oauth state rejected: {reason}"),
            Self::ExchangeFailed { reason } => write!(f, "okx oauth exchange failed: {reason}"),
            Self::RotationUnknown { reason } => {
                write!(f, "okx oauth rotation outcome unknown: {reason}")
            }
            Self::ReconsentRequired { reason } => {
                write!(f, "okx oauth reconsent required: {reason}")
            }
            Self::OrdersBlocked { reason, .. } => write!(f, "okx oauth orders blocked: {reason}"),
            Self::ConnectionNotFound => f.write_str("okx oauth connection not found"),
            Self::StoreUnavailable { reason } => write!(f, "okx oauth store unavailable: {reason}"),
            Self::ClockFailure => f.write_str("okx oauth clock unavailable"),
        }
    }
}

impl std::error::Error for OkxOAuthError {}

/// Pure durable storage port for OKX OAuth state bindings, token rotation leases, and health metrics.
///
/// Zero database dependencies exist in `quantus-connector`; production storage is injected by the host application.
pub trait OkxOAuthStorePort: Send + Sync {
    /// Atomically verifies `(user_id, session_id, environment)` and consumes one-time `state`.
    fn consume_state<'a>(
        &'a self,
        binding: &'a OAuthStateBinding,
        now: UtcInstant,
    ) -> impl Future<Output = Result<StateConsumeDecision, OAuthStoreError>> + Send + 'a;

    /// Persists an initial active OAuth token pair after authorization code exchange.
    fn save_initial_connection<'a>(
        &'a self,
        connection_id: &'a str,
        user_id: &'a str,
        environment: Mode,
        tokens: OAuthTokenPair,
        now: UtcInstant,
    ) -> impl Future<Output = Result<OAuthConnectionRecord, OAuthStoreError>> + Send + 'a;

    /// Loads the persisted connection record by connection identifier.
    fn load_connection<'a>(
        &'a self,
        connection_id: &'a str,
    ) -> impl Future<Output = Result<Option<OAuthConnectionRecord>, OAuthStoreError>> + Send + 'a;

    /// Atomically acquires a single-refresher lease if `generation == expected_generation` and state is `Active`.
    ///
    /// # Non-Expiring Lease Contract
    ///
    /// Once acquired, a refresh lease MUST NOT automatically expire or be released by any TTL or
    /// background timeout without an explicit call to [`Self::commit_rotated_pair`],
    /// [`Self::mark_rotation_unknown`], or [`Self::mark_reconsent_required`]. Auto-expiring leases
    /// would allow a subsequent refresher to reuse an already-dispatched single-use refresh token
    /// if both commit and lock persistence failed.
    fn acquire_refresh_lease<'a>(
        &'a self,
        connection_id: &'a str,
        expected_generation: u64,
        now: UtcInstant,
    ) -> impl Future<Output = Result<LeaseDecision, OAuthStoreError>> + Send + 'a;

    /// Atomically swaps in a rotated token pair on matching `(lease_id, expected_generation)` and increments generation.
    fn commit_rotated_pair<'a>(
        &'a self,
        connection_id: &'a str,
        lease_id: u64,
        expected_generation: u64,
        new_pair: OAuthTokenPair,
        now: UtcInstant,
    ) -> impl Future<Output = Result<OAuthConnectionRecord, OAuthStoreError>> + Send + 'a;

    /// Locks the connection into `RotationUnknown`, releasing any held lease and blocking old refresh reuse.
    fn mark_rotation_unknown<'a>(
        &'a self,
        connection_id: &'a str,
        lease_id: u64,
        expected_generation: u64,
        reason: &'a str,
        now: UtcInstant,
    ) -> impl Future<Output = Result<(), OAuthStoreError>> + Send + 'a;

    /// Transitions the connection into `ReconsentRequired`, releasing any held lease and blocking new orders.
    fn mark_reconsent_required<'a>(
        &'a self,
        connection_id: &'a str,
        lease_id: Option<u64>,
        expected_generation: u64,
        reason: &'a str,
        now: UtcInstant,
    ) -> impl Future<Output = Result<(), OAuthStoreError>> + Send + 'a;

    /// Lists non-identifying metadata across all connections for operational monitoring.
    fn list_connection_meta<'a>(
        &'a self,
    ) -> impl Future<Output = Result<Vec<OAuthConnectionMeta>, OAuthStoreError>> + Send + 'a;

    /// Returns the last recorded refresh worker heartbeat timestamp, if any.
    fn last_worker_heartbeat<'a>(
        &'a self,
    ) -> impl Future<Output = Result<Option<UtcInstant>, OAuthStoreError>> + Send + 'a;
}
