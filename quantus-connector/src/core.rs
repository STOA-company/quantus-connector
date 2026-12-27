//! Core domain types, read-only/write-capable typestate markers, and shared parsing helpers.
use std::fmt;

use qb_types::{time::UtcInstant, Currency, Money, Price};

pub(crate) use crate::core_helpers::{
    classify_http_error, is_clean_text, is_safe_identifier, normalize_origin, parse_strict_decimal,
    read_body_bounded,
};
use crate::order::{IntentKey, PayloadFingerprint};

pub(crate) const MAX_RESPONSE_BYTES: usize = 1_048_576;

/// Supported external broker or exchange venues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Venue {
    Dbfi,
    Binance,
    Bitget,
    Bybit,
    Okx,
    Grvt,
    Hyperliquid,
    Kis,
    Kiwoom,
    Toss,
    Nh,
    Ls,
    Kb,
    Meritz,
}

impl Venue {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Dbfi => "dbfi",
            Self::Binance => "binance",
            Self::Bitget => "bitget",
            Self::Bybit => "bybit",
            Self::Okx => "okx",
            Self::Grvt => "grvt",
            Self::Hyperliquid => "hyperliquid",
            Self::Kis => "kis",
            Self::Kiwoom => "kiwoom",
            Self::Toss => "toss",
            Self::Nh => "nh",
            Self::Ls => "ls",
            Self::Kb => "kb",
            Self::Meritz => "meritz",
        }
    }
}

/// Supported market jurisdictions / asset venues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Market {
    Kr,
    Us,
    Crypto,
}

impl Market {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Kr => "kr",
            Self::Us => "us",
            Self::Crypto => "crypto",
        }
    }
}

/// Financial product category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Product {
    Spot,
    Linear,
    Future,
    Option,
}

impl Product {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Spot => "spot",
            Self::Linear => "linear",
            Self::Future => "future",
            Self::Option => "option",
        }
    }
}

/// Broad asset class for an instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssetClass {
    Equity,
    Index,
    Commodity,
    Fx,
    Crypto,
}

/// Execution environment profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    Paper,
    Demo,
    Live,
}

impl Mode {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Paper => "PAPER",
            Self::Demo => "DEMO",
            Self::Live => "LIVE",
        }
    }
}

/// Request scope tying venue, account reference, market, product, mode, and trace ID together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    pub venue: Venue,
    pub account_ref: String,
    pub market: Market,
    pub product: Product,
    pub mode: Mode,
    pub request_id: String,
}

/// Canonical instrument descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instrument {
    pub asset_class: AssetClass,
    pub product: Product,
    pub market: Market,
    pub symbol: String,
    pub exchange: String,
    pub currency: Currency,
}

/// Observed current price quote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quote {
    pub provider: Venue,
    pub market: Market,
    pub product: Product,
    pub symbol: String,
    pub price: Price,
    pub observed_at: UtcInstant,
}

/// Explicit contract stating what an exchange's available/free balance guarantees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvailableBalanceSemantics {
    /// Exchange-reported free/available amount; does not guarantee exclusion of unsettled funds.
    ExchangeFreeNotSettlementGuaranteed,
    /// Explicitly verified settlement-available balance (e.g., measured OKX `availBal`).
    SettlementVerified,
}

/// Per-asset free and locked amounts in exact decimal `Money`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetBalance {
    pub asset: Currency,
    pub free: Money,
    pub locked: Money,
}

/// Observed account balance snapshot with explicit settlement semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub product: Product,
    pub entries: Vec<AssetBalance>,
    pub available_semantics: AvailableBalanceSemantics,
    pub observed_at: UtcInstant,
}

/// Explicit connector rejection before or outside wire observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectorError {
    Unsupported { reason: String },
    InvalidConfig { reason: String },
    ClockFailure,
    WriteDisabled { reason: String },
}

impl ConnectorError {
    pub(crate) fn unsupported(reason: impl Into<String>) -> Self {
        Self::Unsupported {
            reason: reason.into(),
        }
    }

    pub(crate) fn invalid_config(reason: impl Into<String>) -> Self {
        Self::InvalidConfig {
            reason: reason.into(),
        }
    }

    pub(crate) fn write_disabled(reason: impl Into<String>) -> Self {
        Self::WriteDisabled {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported { reason } => write!(f, "unsupported connector operation: {reason}"),
            Self::InvalidConfig { reason } => {
                write!(f, "invalid connector configuration: {reason}")
            }
            Self::ClockFailure => f.write_str("connector clock unavailable"),
            Self::WriteDisabled { reason } => write!(f, "write path disabled: {reason}"),
        }
    }
}

impl std::error::Error for ConnectorError {}

/// Typestate marker for a read-only `Broker`.
pub struct ReadOnly {
    _private: (),
}

/// Typestate marker for a write-capable `Broker` (cannot be constructed via `Broker::read_only`).
pub struct WriteCapable {
    _private: (),
}

/// Single-use, non-cloneable write authorization token.
///
/// Cannot be constructed, cloned, or deserialized outside `quantus-connector`:
///
/// ```compile_fail,E0451
/// use quantus_connector::WritePermit;
/// fn forge() -> WritePermit {
///     WritePermit {}
/// }
/// ```
///
/// ```compile_fail,E0599
/// use quantus_connector::WritePermit;
/// fn clone_permit(permit: WritePermit) -> (WritePermit, WritePermit) {
///     (permit.clone(), permit)
/// }
/// ```
pub struct WritePermit {
    pub(crate) account_id: String,
    pub(crate) venue: Venue,
    pub(crate) market: Market,
    pub(crate) product: Product,
    pub(crate) mode: Mode,
    pub(crate) generation: u64,
}

impl WritePermit {
    pub(crate) fn new_sealed(
        account_id: String,
        venue: Venue,
        market: Market,
        product: Product,
        mode: Mode,
        generation: u64,
    ) -> Self {
        Self {
            account_id,
            venue,
            market,
            product,
            mode,
            generation,
        }
    }
}

impl fmt::Debug for WritePermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WritePermit([SEALED])")
    }
}

/// Approved and verified order intent token.
///
/// Cannot be forged or cloned outside `quantus-connector`:
///
/// ```compile_fail,E0451
/// use quantus_connector::ConfirmedIntent;
/// fn forge() -> ConfirmedIntent {
///     ConfirmedIntent {}
/// }
/// ```
///
/// ```compile_fail,E0599
/// use quantus_connector::ConfirmedIntent;
/// fn clone_intent(intent: ConfirmedIntent) -> (ConfirmedIntent, ConfirmedIntent) {
///     (intent.clone(), intent)
/// }
/// ```
pub struct ConfirmedIntent {
    pub(crate) intent_key: IntentKey,
    pub(crate) fingerprint: PayloadFingerprint,
    pub(crate) generation: u64,
    pub(crate) approval_ref: String,
}

impl ConfirmedIntent {
    pub(crate) fn new_sealed(
        intent_key: IntentKey,
        fingerprint: PayloadFingerprint,
        generation: u64,
        approval_ref: String,
    ) -> Self {
        Self {
            intent_key,
            fingerprint,
            generation,
            approval_ref,
        }
    }
}

impl fmt::Debug for ConfirmedIntent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConfirmedIntent([SEALED])")
    }
}

#[cfg(test)]
mod tests {
    use super::Venue;

    #[test]
    fn equity_venues_map_to_expected_wire_strings() {
        assert_eq!(Venue::Nh.as_wire_str(), "nh");
        assert_eq!(Venue::Ls.as_wire_str(), "ls");
        assert_eq!(Venue::Kb.as_wire_str(), "kb");
        assert_eq!(Venue::Meritz.as_wire_str(), "meritz");
    }
}
