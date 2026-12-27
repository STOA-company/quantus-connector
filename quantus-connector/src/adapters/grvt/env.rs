//! GRVT environment matrix, address/sub-account/symbol validation, and live-mode kill switch.
use std::time::Duration;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::core::{ConnectorError, Mode};

const MAX_VALID_UNIX_NS: i128 = 253_402_300_799_999_999_999;

/// Default slippage buffer (bps) for protected market IOC limit orders (`LIVE_MAX_SLIPPAGE_BPS`).
pub const DEFAULT_GRVT_MARKET_SLIPPAGE_BPS: u16 = 50;
/// Maximum allowed slippage buffer (bps) for protected market IOC limit orders.
pub const MAX_GRVT_MARKET_SLIPPAGE_BPS: u16 = 1_000;

/// Supported GRVT deployment environments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GrvtEnv {
    Testnet,
    Prod,
}

impl GrvtEnv {
    /// EIP-712 chain ID (`326` for testnet, `325` for prod).
    pub const fn chain_id(self) -> u64 {
        match self {
            Self::Testnet => 326,
            Self::Prod => 325,
        }
    }

    /// Canonical environment name (`"testnet"` or `"prod"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Testnet => "testnet",
            Self::Prod => "prod",
        }
    }

    /// Connect network identifier (`"testnet"` or `"mainnet"`).
    pub const fn network_name(self) -> &'static str {
        match self {
            Self::Testnet => "testnet",
            Self::Prod => "mainnet",
        }
    }

    /// Canonical edge (authentication/authorization) origin.
    pub const fn edge_origin(self) -> &'static str {
        match self {
            Self::Testnet => "https://edge.testnet.grvt.io",
            Self::Prod => "https://edge.grvt.io",
        }
    }

    /// Canonical trades origin.
    pub const fn trades_origin(self) -> &'static str {
        match self {
            Self::Testnet => "https://trades.testnet.grvt.io",
            Self::Prod => "https://trades.grvt.io",
        }
    }

    /// Canonical market-data origin.
    pub const fn market_data_origin(self) -> &'static str {
        match self {
            Self::Testnet => "https://market-data.testnet.grvt.io",
            Self::Prod => "https://market-data.grvt.io",
        }
    }

    /// Allowed production/testnet hostnames for this environment.
    pub const fn allowed_hosts(self) -> [&'static str; 3] {
        match self {
            Self::Testnet => [
                "edge.testnet.grvt.io",
                "trades.testnet.grvt.io",
                "market-data.testnet.grvt.io",
            ],
            Self::Prod => ["edge.grvt.io", "trades.grvt.io", "market-data.grvt.io"],
        }
    }

    /// Checks whether a host string belongs strictly to this GRVT environment.
    pub fn allows_host(self, host: &str) -> bool {
        let bare = host.split(':').next().unwrap_or_default();
        self.allowed_hosts()
            .iter()
            .any(|allowed| bare.eq_ignore_ascii_case(allowed))
    }

    /// Maps an execution [`Mode`] to a non-live GRVT environment, strictly blocking [`Mode::Live`].
    pub fn from_non_live_mode(mode: Mode) -> Result<Self, &'static str> {
        match mode {
            Mode::Live => Err("grvt_live_mode_forbidden"),
            Mode::Demo | Mode::Paper => Ok(Self::Testnet),
        }
    }
}

/// Rejects [`Mode::Live`] or any non-testnet GRVT environment unconditionally.
pub(crate) fn reject_grvt_live_mode(mode: Mode, env: GrvtEnv) -> Result<(), ConnectorError> {
    let mode_env = GrvtEnv::from_non_live_mode(mode).map_err(ConnectorError::unsupported)?;
    if env != GrvtEnv::Testnet || mode_env != env {
        return Err(ConnectorError::unsupported("grvt_live_mode_forbidden"));
    }
    Ok(())
}

/// Validates an Ethereum/GRVT hex address: exact `"0x"` prefix followed by 40 ASCII hex digits.
pub fn grvt_is_valid_address(value: &str) -> bool {
    let Some(hex_body) = value.strip_prefix("0x") else {
        return false;
    };
    hex_body.len() == 40 && hex_body.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates and lowercases a GRVT hex address (`"0x"` + 40 lowercase ASCII hex digits).
pub fn grvt_normalize_address(value: &str) -> Option<String> {
    if !grvt_is_valid_address(value) {
        return None;
    }
    Some(value.to_ascii_lowercase())
}

/// Validates a GRVT numeric sub-account ID (non-empty ASCII digits, `u64`-parseable).
pub fn grvt_is_valid_sub_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 20
        && value.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

/// Validates a GRVT slippage buffer in basis points (`1..=1000`).
pub(crate) fn validate_slippage_bps(bps: u16) -> Result<u16, &'static str> {
    if bps == 0 || bps > MAX_GRVT_MARKET_SLIPPAGE_BPS {
        return Err("grvt_invalid_slippage_bps");
    }
    Ok(bps)
}

/// Normalized GRVT USDT perpetual instrument (`BASE_USDT_Perp`) and its base/quote assets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GrvtPerpInstrument {
    pub(crate) native: String,
    pub(crate) base: String,
    pub(crate) quote: String,
}

/// Normalizes `BTC_USDT_Perp`, `BTC-USDT`, `BTC/USDT`, `BTC/USDT:USDT`, or `BTCUSDT`
/// strictly into a GRVT USDT-settled perpetual (`BASE_USDT_Perp`).
pub(crate) fn normalize_grvt_perp_instrument(
    raw: &str,
) -> Result<GrvtPerpInstrument, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("grvt_invalid_instrument");
    }
    if let Some(prefix) = trimmed.strip_suffix("_Perp") {
        return parse_pair_parts(prefix, '_');
    }
    let upper = trimmed.to_ascii_uppercase();
    if let Some((pair, settle)) = upper.split_once(':') {
        if settle != "USDT" {
            return Err("grvt_usdt_perpetual_only");
        }
        return parse_pair_parts(pair, '/');
    }
    if upper.contains('/') {
        return parse_pair_parts(&upper, '/');
    }
    if upper.contains('-') {
        return parse_pair_parts(&upper, '-');
    }
    if let Some(base) = upper.strip_suffix("USDT") {
        return build_perp_instrument(base, "USDT");
    }
    Err("grvt_invalid_instrument")
}

fn parse_pair_parts(pair: &str, sep: char) -> Result<GrvtPerpInstrument, &'static str> {
    let mut parts = pair.split(sep);
    let base = parts.next().unwrap_or_default();
    let quote = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Err("grvt_invalid_instrument");
    }
    build_perp_instrument(&base.to_ascii_uppercase(), &quote.to_ascii_uppercase())
}

fn build_perp_instrument(base: &str, quote: &str) -> Result<GrvtPerpInstrument, &'static str> {
    if quote != "USDT" {
        return Err("grvt_usdt_perpetual_only");
    }
    if base.is_empty()
        || base.len() > 20
        || !base
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return Err("grvt_invalid_instrument");
    }
    Ok(GrvtPerpInstrument {
        native: format!("{base}_USDT_Perp"),
        base: base.to_owned(),
        quote: "USDT".to_owned(),
    })
}

/// Formats a normalized non-negative `Decimal` without `-0` or trailing zeros.
pub(crate) fn format_grvt_decimal(value: Decimal) -> String {
    let norm = value.normalize();
    if norm.is_zero() {
        "0".to_owned()
    } else {
        norm.to_string()
    }
}

/// Validates a non-empty hexadecimal string with `"0x"` prefix (`instrument_hash`, etc.).
pub(crate) fn is_valid_hex_prefixed(value: &str, max_hex_chars: usize) -> bool {
    let Some(body) = value.strip_prefix("0x") else {
        return false;
    };
    !body.is_empty() && body.len() <= max_hex_chars && body.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Converts a positive Unix nanosecond timestamp into an exact `UtcInstant` relative to a valid
/// clock instant without importing `time` directly in production code.
pub(crate) fn unix_ns_to_utc_instant(reference: UtcInstant, unix_ns: i128) -> Option<UtcInstant> {
    if unix_ns <= 0 || unix_ns > MAX_VALID_UNIX_NS {
        return None;
    }
    let ref_dt = reference.utc();
    let ref_ns = ref_dt.unix_timestamp_nanos();
    let shifted = if unix_ns >= ref_ns {
        let diff = u128::try_from(unix_ns.checked_sub(ref_ns)?).ok()?;
        let secs = u64::try_from(diff / 1_000_000_000).ok()?;
        let sub = u32::try_from(diff % 1_000_000_000).ok()?;
        ref_dt + Duration::new(secs, sub)
    } else {
        let diff = u128::try_from(ref_ns.checked_sub(unix_ns)?).ok()?;
        let secs = u64::try_from(diff / 1_000_000_000).ok()?;
        let sub = u32::try_from(diff % 1_000_000_000).ok()?;
        ref_dt - Duration::new(secs, sub)
    };
    UtcInstant::from_offset(shifted).ok()
}
