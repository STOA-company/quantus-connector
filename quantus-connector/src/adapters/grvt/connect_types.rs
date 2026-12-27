//! GRVT Builder Connect lifecycle types, link record, config, and storage/cipher ports.
use std::{fmt, future::Future};

use qb_types::{time::UtcInstant, Secret};

use crate::{
    adapters::grvt::{
        env::{grvt_normalize_address, GrvtEnv},
        errors::GrvtApiError,
        http::GrvtEndpointOverrides,
        signing::{SIGNATURE_MAX_SECS, WALLET_LOGIN_MAX_SECS},
    },
    core::Mode,
};

/// Default HMAC state token lifetime (`15 minutes = 900 seconds`).
pub const GRVT_CONNECT_STATE_TTL_SECS: i64 = 15 * 60;
/// Renewal warning window (`3 days = 259,200 seconds`) before key expiration.
pub const GRVT_LINK_RENEW_NOTICE_SECS: i64 = 3 * 24 * 3600;
/// Default `WalletLogin` challenge lifetime (`240 seconds`, <= 300s).
pub const GRVT_DEFAULT_WALLET_LOGIN_SECS: i64 = 240;
/// Default `AddAccountSignerWithBuilder` lifetime (`30 days - 1 hour`).
pub const GRVT_DEFAULT_SIGNER_AUTH_SECS: i64 = SIGNATURE_MAX_SECS - 3600;

/// Lifecycle state of a customer GRVT Builder link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtLinkStatus {
    Connected,
    Expiring,
    Expired,
    Disconnected,
    AuthorizationUnknown,
}

/// Natural identity key for a GRVT Builder link (`uid`, `env`, `main_account_id`, `sub_account_id`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GrvtLinkIdentity {
    pub uid: String,
    pub env: GrvtEnv,
    pub main_account_id: String,
    pub sub_account_id: String,
}

/// Persisted GRVT Builder link record with encrypted-only credential references.
#[derive(Debug)]
pub struct GrvtLinkRecord {
    pub account_ref: String,
    pub uid: String,
    pub mode: Mode,
    pub env: GrvtEnv,
    pub main_account_id: String,
    pub sub_account_id: String,
    pub signer_address: String,
    pub builder_account_id: String,
    pub permissions: String,
    pub max_futures_fee_rate: u32,
    pub max_spot_fee_rate: u32,
    pub api_key_enc: Secret<Vec<u8>>,
    pub signer_key_enc: Secret<Vec<u8>>,
    pub key_expires_at: UtcInstant,
    pub status: GrvtLinkStatus,
}

impl GrvtLinkRecord {
    /// Computes the customer-visible effective status at `now` (`Expiring` within 3 days).
    pub fn effective_status(&self, now: UtcInstant) -> GrvtLinkStatus {
        match self.status {
            GrvtLinkStatus::AuthorizationUnknown => GrvtLinkStatus::AuthorizationUnknown,
            GrvtLinkStatus::Disconnected => GrvtLinkStatus::Disconnected,
            GrvtLinkStatus::Expired => GrvtLinkStatus::Expired,
            GrvtLinkStatus::Connected | GrvtLinkStatus::Expiring => {
                let remaining =
                    self.key_expires_at.utc().unix_timestamp() - now.utc().unix_timestamp();
                if remaining <= 0 {
                    GrvtLinkStatus::Expired
                } else if remaining <= GRVT_LINK_RENEW_NOTICE_SECS {
                    GrvtLinkStatus::Expiring
                } else {
                    GrvtLinkStatus::Connected
                }
            }
        }
    }
}

/// Secret-free summary returned by `GrvtConnectService::list_links`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtLinkSummary {
    pub account_ref: String,
    pub sub_account_tail: String,
    pub network: String,
    pub key_expires_at_unix_secs: i64,
    pub status: GrvtLinkStatus,
}

/// Storage error returned by [`GrvtLinkStorePort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtLinkStoreError {
    pub reason: String,
}

impl GrvtLinkStoreError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for GrvtLinkStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "grvt link store error: {}", self.reason)
    }
}

impl std::error::Error for GrvtLinkStoreError {}

/// Pure encryption/key-generation port injected into [`crate::GrvtConnectService`].
pub trait GrvtSecretCipherPort: Send + Sync {
    fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, String>;
    fn decrypt(&self, ciphertext: &[u8]) -> Result<String, String>;
    fn generate_signer_keypair(&self) -> Result<(String, String), String>;
    fn derive_signer_address(&self, plaintext_key: &str) -> Result<String, String>;
}

/// Pure durable storage port for GRVT Builder connection links.
pub trait GrvtLinkStorePort: Send + Sync {
    fn load_link<'a>(
        &'a self,
        account_ref: &'a str,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a;

    fn load_link_by_identity<'a>(
        &'a self,
        identity: &'a GrvtLinkIdentity,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a;

    fn save_link<'a>(
        &'a self,
        record: &'a GrvtLinkRecord,
    ) -> impl Future<Output = Result<GrvtLinkRecord, GrvtLinkStoreError>> + Send + 'a;

    fn mark_authorization_unknown<'a>(
        &'a self,
        identity: &'a GrvtLinkIdentity,
        reason: &'a str,
        observed_at: UtcInstant,
    ) -> impl Future<Output = Result<(), GrvtLinkStoreError>> + Send + 'a;

    fn list_links_for_user<'a>(
        &'a self,
        uid: &'a str,
    ) -> impl Future<Output = Result<Vec<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a;
}

/// Configuration for [`crate::GrvtConnectService`].
#[derive(Debug)]
pub struct GrvtConnectConfig {
    pub connect_enabled: bool,
    pub builder_account_id: Option<String>,
    pub state_hmac_key: Secret<Vec<u8>>,
    pub endpoint_overrides: Option<GrvtEndpointOverrides>,
    pub state_ttl_secs: i64,
    pub wallet_login_ttl_secs: i64,
    pub signer_auth_ttl_secs: i64,
}

impl GrvtConnectConfig {
    pub fn new(
        connect_enabled: bool,
        builder_account_id: Option<String>,
        state_hmac_key: Secret<Vec<u8>>,
    ) -> Self {
        Self {
            connect_enabled,
            builder_account_id,
            state_hmac_key,
            endpoint_overrides: None,
            state_ttl_secs: GRVT_CONNECT_STATE_TTL_SECS,
            wallet_login_ttl_secs: GRVT_DEFAULT_WALLET_LOGIN_SECS,
            signer_auth_ttl_secs: GRVT_DEFAULT_SIGNER_AUTH_SECS,
        }
    }

    pub fn with_endpoint_overrides(mut self, overrides: GrvtEndpointOverrides) -> Self {
        self.endpoint_overrides = Some(overrides);
        self
    }

    pub(crate) fn validate_basic(&self) -> Result<(), GrvtConnectError> {
        if self.state_hmac_key.expose().len() < 32 {
            return Err(GrvtConnectError::InvalidConfig("state_hmac_key_too_short"));
        }
        if self.state_ttl_secs <= 0 || self.state_ttl_secs > GRVT_CONNECT_STATE_TTL_SECS {
            return Err(GrvtConnectError::InvalidConfig("invalid_state_ttl_secs"));
        }
        if self.wallet_login_ttl_secs <= 0 || self.wallet_login_ttl_secs > WALLET_LOGIN_MAX_SECS {
            return Err(GrvtConnectError::InvalidConfig(
                "invalid_wallet_login_ttl_secs",
            ));
        }
        if self.signer_auth_ttl_secs <= 0 || self.signer_auth_ttl_secs > SIGNATURE_MAX_SECS {
            return Err(GrvtConnectError::InvalidConfig(
                "invalid_signer_auth_ttl_secs",
            ));
        }
        if let Some(overrides) = &self.endpoint_overrides {
            overrides
                .normalize()
                .map_err(|_| GrvtConnectError::InvalidConfig("invalid_endpoint_overrides"))?;
        }
        Ok(())
    }

    pub(crate) fn require_open_builder(&self) -> Result<String, GrvtConnectError> {
        if !self.connect_enabled {
            return Err(GrvtConnectError::FeatureDisabled);
        }
        let raw = self
            .builder_account_id
            .as_deref()
            .ok_or(GrvtConnectError::BuilderNotConfigured)?;
        grvt_normalize_address(raw).ok_or(GrvtConnectError::BuilderNotConfigured)
    }
}

/// Explicit, secret-free error returned by [`crate::GrvtConnectService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtConnectError {
    InvalidConfig(&'static str),
    FeatureDisabled,
    BuilderNotConfigured,
    LiveModeForbidden,
    NetworkUnknown,
    WalletInvalid,
    InvalidUid,
    TypedDataMismatch,
    SignatureInvalid,
    SignatureExpired,
    SignatureMismatch,
    WalletNotRegistered,
    StateInvalid,
    StateExpired,
    StateMismatch,
    SubAccountInvalid,
    SubAccountNotVisible,
    AuthorizationUnknownLocked,
    CipherFailure,
    StoreUnavailable(String),
    ExchangeRejected(GrvtApiError),
    Unknown { reason: String },
    ClockFailure,
}

impl fmt::Display for GrvtConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(r) => write!(f, "grvt_connect_invalid_config:{r}"),
            Self::FeatureDisabled => f.write_str("grvt_connect_feature_disabled"),
            Self::BuilderNotConfigured => f.write_str("grvt_connect_builder_not_configured"),
            Self::LiveModeForbidden => f.write_str("grvt_live_mode_forbidden"),
            Self::NetworkUnknown => f.write_str("grvt_connect_network_unknown"),
            Self::WalletInvalid => f.write_str("grvt_connect_wallet_invalid"),
            Self::InvalidUid => f.write_str("grvt_connect_invalid_uid"),
            Self::TypedDataMismatch => f.write_str("grvt_connect_typed_data_mismatch"),
            Self::SignatureInvalid => f.write_str("grvt_connect_signature_invalid"),
            Self::SignatureExpired => f.write_str("grvt_connect_signature_expired"),
            Self::SignatureMismatch => f.write_str("grvt_connect_signature_mismatch"),
            Self::WalletNotRegistered => f.write_str("grvt_wallet_not_registered"),
            Self::StateInvalid => f.write_str("grvt_connect_state_invalid"),
            Self::StateExpired => f.write_str("grvt_connect_state_expired"),
            Self::StateMismatch => f.write_str("grvt_connect_state_mismatch"),
            Self::SubAccountInvalid => f.write_str("grvt_connect_sub_account_invalid"),
            Self::SubAccountNotVisible => f.write_str("grvt_connect_sub_account_not_visible"),
            Self::AuthorizationUnknownLocked => {
                f.write_str("grvt_connect_authorization_unknown_locked")
            }
            Self::CipherFailure => f.write_str("grvt_connect_cipher_failure"),
            Self::StoreUnavailable(r) => write!(f, "grvt_connect_store_unavailable:{r}"),
            Self::ExchangeRejected(api) => write!(f, "grvt_connect_exchange_rejected:{api}"),
            Self::Unknown { reason } => write!(f, "grvt_connect_unknown:{reason}"),
            Self::ClockFailure => f.write_str("grvt_connect_clock_failure"),
        }
    }
}

impl std::error::Error for GrvtConnectError {}
