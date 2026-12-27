//! Loads optional Binance, Bybit and Bitget order attribution codes from environment lookups.
//!
//! No code value exists in this crate. A code adds 0% to customer fees: it is an identifier only,
//! and neither the loaders nor the order wires have a fee-rate input or field.
use std::fmt;

use crate::{
    adapters::{
        binance::{order_client::BinanceOrderClient, types::binance_is_valid_client_id},
        bitget::BitgetConfig,
        bybit::BybitConfig,
    },
    core::ConnectorError,
};

/// Environment variable holding the code prefixed to Binance `newClientOrderId`.
pub const BINANCE_BROKER_ID_ENV: &str = "BINANCE_BROKER_ID";
/// Environment variable holding the Bybit referer code.
pub const BYBIT_REFERER_HEADER_ENV: &str = "BYBIT_REFERER_HEADER";
/// Environment variable holding the Bitget `X-CHANNEL-API-CODE` value.
pub const BITGET_CHANNEL_API_CODE_ENV: &str = "BITGET_CHANNEL_API_CODE";

const BINANCE_BROKER_ID_MAX_LEN: usize = 16;
const HEADER_CODE_MAX_LEN: usize = 32;

/// Validated Binance code: `[A-Za-z0-9_-]{1,16}`.
#[derive(Clone, PartialEq, Eq)]
pub struct BinanceBrokerId(String);

/// Validated Bybit referer code: `[A-Za-z0-9_-]{1,32}`.
#[derive(Clone, PartialEq, Eq)]
pub struct BybitRefererCode(String);

/// Validated Bitget channel code: `[A-Za-z0-9_-]{1,32}`.
#[derive(Clone, PartialEq, Eq)]
pub struct BitgetChannelApiCode(String);

impl fmt::Debug for BinanceBrokerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinanceBrokerId").finish_non_exhaustive()
    }
}

impl fmt::Debug for BybitRefererCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BybitRefererCode").finish_non_exhaustive()
    }
}

impl fmt::Debug for BitgetChannelApiCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitgetChannelApiCode")
            .finish_non_exhaustive()
    }
}

/// Reads [`BINANCE_BROKER_ID_ENV`] through `lookup`; unset or empty means no attribution.
///
/// All three loaders reject whitespace and control characters anywhere in a nonempty value.
pub fn load_binance_broker_id(
    lookup: impl FnMut(&str) -> Option<String>,
) -> Result<Option<BinanceBrokerId>, ConnectorError> {
    let code = load_code(
        lookup,
        BINANCE_BROKER_ID_ENV,
        BINANCE_BROKER_ID_MAX_LEN,
        "invalid_binance_broker_id",
    )?;
    Ok(code.map(BinanceBrokerId))
}

/// Reads [`BYBIT_REFERER_HEADER_ENV`] through `lookup`; unset or empty means no attribution.
pub fn load_bybit_referer_code(
    lookup: impl FnMut(&str) -> Option<String>,
) -> Result<Option<BybitRefererCode>, ConnectorError> {
    let code = load_code(
        lookup,
        BYBIT_REFERER_HEADER_ENV,
        HEADER_CODE_MAX_LEN,
        "invalid_bybit_referer_header",
    )?;
    Ok(code.map(BybitRefererCode))
}

/// Reads [`BITGET_CHANNEL_API_CODE_ENV`] through `lookup`; unset or empty means no attribution.
pub fn load_bitget_channel_api_code(
    lookup: impl FnMut(&str) -> Option<String>,
) -> Result<Option<BitgetChannelApiCode>, ConnectorError> {
    let code = load_code(
        lookup,
        BITGET_CHANNEL_API_CODE_ENV,
        HEADER_CODE_MAX_LEN,
        "invalid_bitget_channel_api_code",
    )?;
    Ok(code.map(BitgetChannelApiCode))
}

fn load_code(
    mut lookup: impl FnMut(&str) -> Option<String>,
    name: &str,
    max_len: usize,
    reason: &'static str,
) -> Result<Option<String>, ConnectorError> {
    let Some(raw) = lookup(name).filter(|raw| !raw.is_empty()) else {
        return Ok(None);
    };
    if raw.len() > max_len
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        || raw.chars().any(|c| c.is_control() || c.is_whitespace())
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(ConnectorError::invalid_config(reason));
    }
    Ok(Some(raw))
}

impl BinanceBrokerId {
    /// Prefixes a resolved ID as `x-{code}-{id}`; an ID over 36 characters is an error.
    ///
    /// An ID that already carries this prefix is returned unchanged.
    pub fn attribute_client_order_id(&self, id: &str) -> Result<String, ConnectorError> {
        let prefix = self.prefix();
        let suffix = id.strip_prefix(&prefix).unwrap_or(id);
        let attributed = format!("{prefix}{suffix}");
        if suffix.is_empty() || !binance_is_valid_client_id(&attributed) {
            return Err(ConnectorError::invalid_config(
                "invalid_binance_attributed_client_order_id",
            ));
        }
        Ok(attributed)
    }

    fn prefix(&self) -> String {
        format!("x-{}-", self.0)
    }
}

impl BinanceOrderClient {
    /// Attributes new orders to `code`; `None` keeps the existing client order IDs.
    #[must_use]
    pub fn with_attribution(mut self, code: Option<BinanceBrokerId>) -> Self {
        self.attribution = code;
        self
    }
}

impl BybitRefererCode {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl BybitConfig {
    /// Sets or clears the order-only X-BAPI-REFERER independently of Referer.
    #[must_use]
    pub fn with_attribution(mut self, code: Option<BybitRefererCode>) -> Self {
        self.attribution = code;
        self
    }
}

impl BitgetConfig {
    /// Sets the channel code to `code`; `None` leaves the configuration unchanged.
    #[must_use]
    pub fn with_attribution(self, code: Option<BitgetChannelApiCode>) -> Self {
        match code {
            Some(code) => self.with_broker_id(code.0),
            None => self,
        }
    }
}
