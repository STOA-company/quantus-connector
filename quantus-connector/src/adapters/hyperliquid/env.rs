//! Hyperliquid environment matrix, builder fee config, address/cloid/coin validation, and fail-closed gates.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        account::{verify_not_future_or_stale, HL_MAX_CATALOG_AGE_SECS},
        errors::{HlError, HlErrorKind},
        sub_builder::{hl_validate_sub_builders, HlSubBuilderSlot},
    },
    core::{is_clean_text, ConnectorError, Mode},
};

/// Default Hyperliquid perpetual symbols (`BTC/ETH/SOL/BNB/DOGE/XRP`).
pub const HL_DEFAULT_COINS: [&str; 6] = ["BTC", "ETH", "SOL", "BNB", "DOGE", "XRP"];

/// Hyperliquid perpetual builder fee hard cap: `100` tenths of a bp = `10 bp` = `0.1%`.
pub const HL_MAX_PERP_BUILDER_FEE_TENTHS_BP: u32 = 100;

/// Default slippage buffer (bps) for protected IOC orders when caller passes `None`.
pub const DEFAULT_HL_MARKET_SLIPPAGE_BPS: u16 = 50;

/// Maximum allowed slippage buffer (bps) for protected IOC orders.
pub const MAX_HL_MARKET_SLIPPAGE_BPS: u16 = 1_000;

/// Maximum signed L1 `expiresAfter` validity window (ms) added onto dispatch time (60 seconds).
pub const HL_MAX_ACTION_EXPIRY_MS: u64 = 60_000;

/// Hyperliquid EIP-712 L1 Exchange domain chain ID (`1337`).
pub const HL_L1_DOMAIN_CHAIN_ID: u64 = 1_337;

/// Hyperliquid EIP-712 user-signed `signatureChainId` (`0x66eee` = `421614`, Arbitrum Sepolia).
pub const HL_USER_SIGNED_CHAIN_ID: u64 = 0x66eee;

/// Canonical hex string for `signatureChainId` in user-signed actions.
pub const HL_USER_SIGNED_CHAIN_ID_HEX: &str = "0x66eee";

/// Supported Hyperliquid environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HlEnv {
    Testnet,
    Mainnet,
}

impl HlEnv {
    /// Canonical REST origin (`https://api.hyperliquid-testnet.xyz` or `https://api.hyperliquid.xyz`).
    pub const fn api_origin(self) -> &'static str {
        match self {
            Self::Testnet => "https://api.hyperliquid-testnet.xyz",
            Self::Mainnet => "https://api.hyperliquid.xyz",
        }
    }

    /// Allowed hostname for this environment.
    pub const fn allowed_host(self) -> &'static str {
        match self {
            Self::Testnet => "api.hyperliquid-testnet.xyz",
            Self::Mainnet => "api.hyperliquid.xyz",
        }
    }

    /// Phantom agent `source` tag (`"a"` for Mainnet, `"b"` for Testnet).
    pub const fn phantom_source(self) -> &'static str {
        match self {
            Self::Testnet => "b",
            Self::Mainnet => "a",
        }
    }

    /// User-signed `hyperliquidChain` string (`"Mainnet"` or `"Testnet"`).
    pub const fn chain_name(self) -> &'static str {
        match self {
            Self::Testnet => "Testnet",
            Self::Mainnet => "Mainnet",
        }
    }

    /// Canonical lowercase environment label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Testnet => "testnet",
            Self::Mainnet => "mainnet",
        }
    }
}

/// Fail-closed feature & live-execution safety gate (`hl_adapter_enabled` and `allow_real_orders` default `false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HlFeatureGate {
    pub hl_adapter_enabled: bool,
    pub allow_real_orders: bool,
    pub allow_mainnet_live: bool,
}

impl HlFeatureGate {
    /// Fail-closed default: adapter OFF, real orders OFF, mainnet live OFF.
    pub const fn disabled() -> Self {
        Self {
            hl_adapter_enabled: false,
            allow_real_orders: false,
            allow_mainnet_live: false,
        }
    }

    /// Read-only testnet or mock-enabled gate (orders remain strictly disabled).
    pub const fn read_only_enabled() -> Self {
        Self {
            hl_adapter_enabled: true,
            allow_real_orders: false,
            allow_mainnet_live: false,
        }
    }

    /// Constructs a gate from raw environment string values (`"true"` only; anything else -> `false`).
    pub fn from_flag_values(
        hl_adapter_enabled: Option<&str>,
        allow_real_orders: Option<&str>,
        allow_mainnet_live: Option<&str>,
    ) -> Self {
        Self {
            hl_adapter_enabled: hl_parse_bool_flag(hl_adapter_enabled),
            allow_real_orders: hl_parse_bool_flag(allow_real_orders),
            allow_mainnet_live: hl_parse_bool_flag(allow_mainnet_live),
        }
    }

    pub const fn with_adapter_enabled(mut self, enabled: bool) -> Self {
        self.hl_adapter_enabled = enabled;
        self
    }

    pub const fn with_allow_real_orders(mut self, allow: bool) -> Self {
        self.allow_real_orders = allow;
        self
    }

    pub const fn with_allow_mainnet_live(mut self, allow: bool) -> Self {
        self.allow_mainnet_live = allow;
        self
    }

    /// Validates whether read operations may proceed under `(env, mode)`.
    pub fn check_read_allowed(self, env: HlEnv, mode: Mode) -> Result<(), HlError> {
        if !self.hl_adapter_enabled {
            return Err(HlError::feature_disabled("hl_adapter_disabled"));
        }
        if env == HlEnv::Mainnet && mode == Mode::Live && !self.allow_mainnet_live {
            return Err(HlError::live_mode_forbidden("hl_mainnet_live_forbidden"));
        }
        Ok(())
    }

    /// Validates whether order write operations may proceed under `(env, mode)`.
    pub fn check_write_allowed(
        self,
        env: HlEnv,
        mode: Mode,
        builder: Option<&HlBuilderConfig>,
    ) -> Result<(), HlError> {
        if !self.hl_adapter_enabled {
            return Err(HlError::feature_disabled("hl_adapter_disabled"));
        }
        if !self.allow_real_orders {
            return Err(HlError::live_mode_forbidden("hl_allow_real_orders_false"));
        }
        match (env, mode) {
            (HlEnv::Testnet, Mode::Live) => {
                Err(HlError::live_mode_forbidden("hl_testnet_rejects_live_mode"))
            }
            (HlEnv::Mainnet, Mode::Paper | Mode::Demo) => Err(HlError::live_mode_forbidden(
                "hl_mainnet_requires_live_mode",
            )),
            (HlEnv::Mainnet, Mode::Live) => {
                if !self.allow_mainnet_live {
                    return Err(HlError::live_mode_forbidden("hl_mainnet_live_forbidden"));
                }
                let Some(cfg) = builder else {
                    return Err(HlError::builder_not_configured("hl_builder_required_live"));
                };
                cfg.validate_for_mode(Mode::Live)?;
                Ok(())
            }
            (HlEnv::Testnet, Mode::Paper | Mode::Demo) => {
                if let Some(cfg) = builder {
                    cfg.validate_for_mode(mode)?;
                }
                Ok(())
            }
        }
    }
}

/// Environment-, user-, builder-, and observation-time-bound evidence from `/info maxBuilderFee`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlBuilderApprovalEvidence {
    pub env: HlEnv,
    pub user_address: String,
    pub builder_address: String,
    pub max_fee_tenths_bp: u32,
    pub observed_at: UtcInstant,
}

impl HlBuilderApprovalEvidence {
    pub fn new(
        env: HlEnv,
        user_address: &str,
        builder_address: &str,
        max_fee_tenths_bp: u32,
        observed_at: UtcInstant,
    ) -> Result<Self, HlError> {
        let user = hl_normalize_address(user_address)?;
        let builder = hl_normalize_address(builder_address)?;
        let zero = "0x0000000000000000000000000000000000000000";
        if user == zero || builder == zero {
            return Err(HlError::builder_not_configured(
                "hl_builder_approval_zero_address",
            ));
        }
        Ok(Self {
            env,
            user_address: user,
            builder_address: builder,
            max_fee_tenths_bp,
            observed_at,
        })
    }

    pub fn expires_at(&self) -> Result<UtcInstant, HlError> {
        self.observed_at
            .checked_sub_secs(-HL_MAX_CATALOG_AGE_SECS)
            .ok_or_else(|| HlError::new(HlErrorKind::ClockFailure, "hl_builder_expiry_overflow"))
    }
}

/// Validated Hyperliquid Builder Code fee configuration (`builder: { b: address, f: tenths_of_bp }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlBuilderConfig {
    pub builder_address: String,
    /// Fee in tenths of a basis point (`10` = `1 bp` = `0.01%`; max `100` = `0.1%` for perpetuals).
    pub fee_tenths_bp: u32,
    /// User-, builder-, env-, and freshness-bound on-chain `maxBuilderFee` approval evidence
    /// (required in `Mode::Live` whenever `fee_tenths_bp > 0`).
    pub approval_evidence: Option<HlBuilderApprovalEvidence>,
    /// Sub-builders sharing `fee_tenths_bp` (`builder.s`); empty means `s` is omitted on the wire.
    pub sub_builders: Vec<HlSubBuilderSlot>,
}

impl HlBuilderConfig {
    pub fn new(builder_address: impl Into<String>, fee_tenths_bp: u32) -> Result<Self, HlError> {
        let normalized = hl_normalize_address(&builder_address.into())?;
        let cfg = Self {
            builder_address: normalized,
            fee_tenths_bp,
            approval_evidence: None,
            sub_builders: Vec::new(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn with_approval_evidence(
        mut self,
        evidence: HlBuilderApprovalEvidence,
    ) -> Result<Self, HlError> {
        self.approval_evidence = Some(evidence);
        self.validate()?;
        Ok(self)
    }

    /// Validates builder address (non-zero 20-byte hex), bounded perp fee (`<= 100` tenths of bp),
    /// and internal consistency of any attached approval evidence.
    pub fn validate(&self) -> Result<(), HlError> {
        let normalized = hl_normalize_address(&self.builder_address)?;
        if normalized == "0x0000000000000000000000000000000000000000" {
            return Err(HlError::builder_not_configured("hl_builder_zero_address"));
        }
        if self.builder_address != normalized {
            return Err(HlError::builder_not_configured(
                "hl_builder_address_not_normalized",
            ));
        }
        if self.fee_tenths_bp > HL_MAX_PERP_BUILDER_FEE_TENTHS_BP {
            return Err(HlError::builder_not_configured(
                "hl_builder_fee_exceeds_perp_cap",
            ));
        }
        hl_validate_sub_builders(
            &self.builder_address,
            self.fee_tenths_bp,
            &self.sub_builders,
        )?;
        if let Some(ev) = &self.approval_evidence {
            if hl_normalize_address(&ev.builder_address)? != self.builder_address {
                return Err(HlError::builder_not_configured(
                    "hl_builder_approval_builder_mismatch",
                ));
            }
            if self.fee_tenths_bp > ev.max_fee_tenths_bp {
                return Err(HlError::builder_not_configured(
                    "hl_builder_fee_exceeds_user_approval",
                ));
            }
        }
        Ok(())
    }

    /// Mode-aware structural check: `Mode::Live` with a positive fee requires approval evidence.
    pub fn validate_for_mode(&self, mode: Mode) -> Result<(), HlError> {
        self.validate()?;
        if mode == Mode::Live && self.fee_tenths_bp > 0 && self.approval_evidence.is_none() {
            return Err(HlError::builder_not_configured(
                "hl_builder_live_approval_evidence_required",
            ));
        }
        Ok(())
    }

    /// Context-aware validation checking env, master user address, builder address, fee cap, and
    /// observation freshness (`<= HL_MAX_CATALOG_AGE_SECS`). Returns evidence expiry if present.
    pub fn validate_for_context(
        &self,
        env: HlEnv,
        mode: Mode,
        master_address: &str,
        now: UtcInstant,
    ) -> Result<Option<UtcInstant>, HlError> {
        self.validate_for_mode(mode)?;
        let Some(ev) = &self.approval_evidence else {
            return Ok(None);
        };
        if ev.env != env {
            return Err(HlError::builder_not_configured(
                "hl_builder_approval_env_mismatch",
            ));
        }
        let norm_user = hl_normalize_address(&ev.user_address)?;
        let norm_master = hl_normalize_address(master_address)?;
        if norm_user != norm_master {
            return Err(HlError::builder_not_configured(
                "hl_builder_approval_user_mismatch",
            ));
        }
        verify_not_future_or_stale(
            ev.observed_at,
            now,
            HL_MAX_CATALOG_AGE_SECS,
            "hl_builder_approval_in_future",
            "hl_builder_approval_stale",
        )?;
        Ok(Some(ev.expires_at()?))
    }

    /// Formats `fee_tenths_bp` into Hyperliquid `ApproveBuilderFee` `maxFeeRate` percent string.
    pub fn max_fee_rate_percent_str(&self) -> String {
        let percent = Decimal::from(self.fee_tenths_bp) / Decimal::from(1_000_u32);
        format!("{}%", percent.normalize())
    }
}

/// Configuration for the read-only Hyperliquid [`crate::Broker`] adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlConfig {
    pub env: HlEnv,
    pub feature_gate: HlFeatureGate,
    pub user_address: Option<String>,
    pub base_url_override: Option<String>,
    pub allow_approved_external_read_hosts: bool,
}

impl HlConfig {
    /// Creates a fail-closed read-only Hyperliquid config (`hl_adapter_enabled = false` by default).
    pub fn new(env: HlEnv) -> Self {
        Self {
            env,
            feature_gate: HlFeatureGate::disabled(),
            user_address: None,
            base_url_override: None,
            allow_approved_external_read_hosts: false,
        }
    }

    pub const fn with_feature_gate(mut self, gate: HlFeatureGate) -> Self {
        self.feature_gate = gate;
        self
    }

    pub const fn with_adapter_enabled(mut self, enabled: bool) -> Self {
        self.feature_gate.hl_adapter_enabled = enabled;
        self
    }

    pub fn with_user_address(mut self, address: impl Into<String>) -> Self {
        self.user_address = Some(address.into());
        self
    }

    pub fn with_base_url_override(mut self, origin: impl Into<String>) -> Self {
        self.base_url_override = Some(origin.into());
        self
    }

    pub const fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }

    pub(crate) fn normalized_user_address(&self) -> Result<Option<String>, ConnectorError> {
        match self.user_address.as_deref() {
            None => Ok(None),
            Some(raw) => hl_normalize_address(raw)
                .map(Some)
                .map_err(HlError::into_connector_error),
        }
    }
}

/// Strict fail-closed boolean flag parser: only exact `"true"` (case-insensitive) enables a flag.
pub fn hl_parse_bool_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Normalizes and validates a 20-byte EVM hex address into lowercase `0x` + 40 hex chars.
pub fn hl_normalize_address(raw: &str) -> Result<String, HlError> {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .ok_or_else(|| HlError::new(HlErrorKind::InvalidAddress, "hl_address_missing_0x"))?;
    if body.len() != 40 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HlError::new(
            HlErrorKind::InvalidAddress,
            "hl_address_invalid_hex_len",
        ));
    }
    Ok(format!("0x{}", body.to_ascii_lowercase()))
}

/// Validates and normalizes a Hyperliquid 128-bit client order ID (`0x` + 32 lowercase hex chars).
pub fn hl_normalize_cloid(raw: &str) -> Result<String, HlError> {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .ok_or_else(|| HlError::new(HlErrorKind::InvalidCloid, "hl_cloid_missing_0x"))?;
    if body.len() != 32 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(HlError::new(
            HlErrorKind::InvalidCloid,
            "hl_cloid_invalid_hex_len",
        ));
    }
    Ok(format!("0x{}", body.to_ascii_lowercase()))
}

/// Normalizes a perpetual coin ticker (`"BTC"`, `"BTCUSDT"`, `"BTC-USD"`, `"BTC-PERP"` -> `"BTC"`).
pub fn hl_normalize_coin(raw: &str) -> Result<String, HlError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !is_clean_text(trimmed) {
        return Err(HlError::invalid_order("hl_invalid_coin"));
    }
    let upper = trimmed.to_ascii_uppercase();
    let base = upper
        .strip_suffix("-PERP")
        .or_else(|| upper.strip_suffix("_PERP"))
        .or_else(|| upper.strip_suffix("-USDT-SWAP"))
        .or_else(|| upper.strip_suffix("-USDC"))
        .or_else(|| upper.strip_suffix("-USDT"))
        .or_else(|| upper.strip_suffix("-USD"))
        .or_else(|| upper.strip_suffix("USDC"))
        .or_else(|| upper.strip_suffix("USDT"))
        .unwrap_or(&upper);
    if base.is_empty()
        || base.len() > 16
        || !base
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err(HlError::invalid_order("hl_invalid_coin_symbol"));
    }
    Ok(base.to_owned())
}
