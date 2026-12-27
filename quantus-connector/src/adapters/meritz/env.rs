//! Meritz Securities (`meritz`) environment, 5-layer prod/live guards, and US venue definitions.
use crate::{
    adapters::meritz::write_errors::MeritzOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Official Meritz OpenAPI origin for explicitly approved reads.
pub const MERITZ_PROD_BASE_URL: &str = "https://openapi.imeritz.com:9443";

/// Upper bound on Meritz `tr_cont` / `tr_cont_key` continuation pages before returning `Unknown`.
pub const MERITZ_MAX_PAGES: usize = 20;

const PROD_ENV_BLOCKED_REASON: &str = "meritz_prod_env_blocked";
const LIVE_MODE_BLOCKED_REASON: &str = "meritz_live_mode_blocked";
const PROD_HOST_FORBIDDEN_REASON: &str = "meritz_prod_host_forbidden";
const LOOPBACK_ONLY_REASON: &str = "meritz_mock_requires_loopback_origin";
const VIRTUAL_UNSUPPORTED_REASON: &str = "meritz_virtual_account_not_supported";

/// Meritz execution environment (`Prod` writes are blocked at every layer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeritzEnv {
    Mock,
    Prod,
}

impl MeritzEnv {
    /// Returns `true` when targeting production (`openapi.imeritz.com:9443`).
    pub fn is_prod(self) -> bool {
        matches!(self, Self::Prod)
    }

    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Mock => "MOCK",
            Self::Prod => "PROD",
        }
    }
}

/// Supported Meritz US equity venues mapping to quote (`mrkt_cls_code`) and order (`ovrs_exch_vndr_idno`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeritzUsVenue {
    Nyse,
    Nasdaq,
    Amex,
}

impl MeritzUsVenue {
    pub fn as_quote_code(self) -> &'static str {
        match self {
            Self::Nyse => "NY",
            Self::Nasdaq => "OQ",
            Self::Amex => "AX",
        }
    }

    pub fn as_order_vendor_code(self) -> &'static str {
        match self {
            Self::Nyse => "0321",
            Self::Nasdaq => "0537",
            Self::Amex => "0066",
        }
    }

    pub fn as_exchange_str(self) -> &'static str {
        match self {
            Self::Nyse => "NYSE",
            Self::Nasdaq => "NASDAQ",
            Self::Amex => "AMEX",
        }
    }

    pub fn parse_exchange(exchange: &str) -> Option<Self> {
        match exchange {
            "NYSE" => Some(Self::Nyse),
            "NASDAQ" => Some(Self::Nasdaq),
            "AMEX" => Some(Self::Amex),
            _ => None,
        }
    }

    pub fn parse_quote_code(code: &str) -> Option<Self> {
        match code {
            "NY" => Some(Self::Nyse),
            "OQ" => Some(Self::Nasdaq),
            "AX" => Some(Self::Amex),
            _ => None,
        }
    }

    pub fn parse_order_vendor_code(code: &str) -> Option<Self> {
        match code {
            "0321" => Some(Self::Nyse),
            "0537" => Some(Self::Nasdaq),
            "0066" => Some(Self::Amex),
            _ => None,
        }
    }
}

/// Venue observation extracted from a US overseas order history row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowUsVenue {
    Known(MeritzUsVenue),
    Unspecified,
    InvalidOrConflicting,
}

/// Venue enforcement policy separating US modify (strict match) from US cancel (explicit conflict only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsChangeVenuePolicy {
    RequireMatch(MeritzUsVenue),
    RejectExplicitConflict(Option<MeritzUsVenue>),
}

impl UsChangeVenuePolicy {
    pub(crate) fn is_satisfied_by(self, observed: RowUsVenue) -> bool {
        match (self, observed) {
            (Self::RequireMatch(expected), RowUsVenue::Known(actual)) => actual == expected,
            (Self::RequireMatch(_), RowUsVenue::Unspecified | RowUsVenue::InvalidOrConflicting) => {
                false
            }
            (Self::RejectExplicitConflict(_), RowUsVenue::InvalidOrConflicting) => false,
            (Self::RejectExplicitConflict(Some(expected)), RowUsVenue::Known(actual)) => {
                actual == expected
            }
            (Self::RejectExplicitConflict(None), RowUsVenue::Known(_))
            | (Self::RejectExplicitConflict(_), RowUsVenue::Unspecified) => true,
        }
    }
}

/// Exact allowlist of Meritz read-only GET paths permitted on `MeritzTransport::get_read_object`.
pub(crate) const MERITZ_READ_ONLY_GET_PATHS: &[&str] = &[
    "/market/v1/prices",
    "/market/v1/orderbook",
    "/accounts/v1/me/deposit",
    "/accounts/v1/me/holdings",
    "/trading/v1/orders/history",
    "/market/v1/overseas/prices",
    "/market/v1/overseas/orderbook",
    "/trading/v1/overseas/orders/estimate",
    "/accounts/v1/me/overseas/holdings",
    "/trading/v1/overseas/orders/history",
];

pub(crate) fn is_allowed_meritz_read_path(path: &str) -> bool {
    MERITZ_READ_ONLY_GET_PATHS.contains(&path)
}

pub(crate) fn reject_virtual_account(virtual_account: bool) -> Result<(), ConnectorError> {
    if virtual_account {
        return Err(ConnectorError::invalid_config(VIRTUAL_UNSUPPORTED_REASON));
    }
    Ok(())
}

pub(crate) fn require_mock_env(env: MeritzEnv) -> Result<(), ConnectorError> {
    match env {
        MeritzEnv::Mock => Ok(()),
        MeritzEnv::Prod => Err(ConnectorError::unsupported(PROD_ENV_BLOCKED_REASON)),
    }
}

pub(crate) fn require_loopback_origin(origin: &str) -> Result<(), ConnectorError> {
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| ConnectorError::invalid_config("invalid_base_url_origin"))?;
    if is_prod_meritz_host(&host) {
        return Err(ConnectorError::unsupported(PROD_HOST_FORBIDDEN_REASON));
    }
    if is_loopback_host(&host) {
        return Ok(());
    }
    Err(ConnectorError::invalid_config(LOOPBACK_ONLY_REASON))
}

pub(crate) fn require_mock_loopback_for_write(
    env: MeritzEnv,
    virtual_account: bool,
    origin: &str,
) -> Result<(), MeritzOrderError> {
    if virtual_account {
        return Err(MeritzOrderError::invalid_config(VIRTUAL_UNSUPPORTED_REASON));
    }
    if env.is_prod() {
        return Err(MeritzOrderError::pre_send_rejected(PROD_ENV_BLOCKED_REASON));
    }
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| MeritzOrderError::invalid_config("invalid_base_url_origin"))?;
    if is_prod_meritz_host(&host) {
        return Err(MeritzOrderError::pre_send_rejected(
            PROD_HOST_FORBIDDEN_REASON,
        ));
    }
    if !is_loopback_host(&host) {
        return Err(MeritzOrderError::invalid_config(LOOPBACK_ONLY_REASON));
    }
    Ok(())
}

pub(crate) fn validate_meritz_read_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Meritz {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.mode == Mode::Live {
        return Err(ConnectorError::unsupported(LIVE_MODE_BLOCKED_REASON));
    }
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    match scope.market {
        Market::Kr => Ok(()),
        Market::Us if allow_overseas => Ok(()),
        Market::Us => Err(ConnectorError::unsupported("meritz_overseas_disabled")),
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) fn validate_meritz_write_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), MeritzOrderError> {
    if scope.venue != Venue::Meritz {
        return Err(MeritzOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.mode == Mode::Live {
        return Err(MeritzOrderError::pre_send_rejected(
            LIVE_MODE_BLOCKED_REASON,
        ));
    }
    if scope.product != Product::Spot {
        return Err(MeritzOrderError::pre_send_rejected("unsupported_product"));
    }
    match scope.market {
        Market::Kr => Ok(()),
        Market::Us if allow_overseas => Ok(()),
        Market::Us => Err(MeritzOrderError::pre_send_rejected(
            "meritz_overseas_disabled",
        )),
        Market::Crypto => Err(MeritzOrderError::pre_send_rejected("unsupported_market")),
    }
}

pub(crate) fn resolve_us_venue(
    configured: Option<MeritzUsVenue>,
    requested: Option<MeritzUsVenue>,
) -> Result<MeritzUsVenue, ConnectorError> {
    match (configured, requested) {
        (Some(cfg), Some(req)) if cfg != req => {
            Err(ConnectorError::unsupported("meritz_us_venue_mismatch"))
        }
        (Some(cfg), Some(_) | None) => Ok(cfg),
        (None, Some(req)) => Ok(req),
        (None, None) => Err(ConnectorError::unsupported("meritz_us_venue_required")),
    }
}

pub(crate) fn resolve_optional_us_venue(
    configured: Option<MeritzUsVenue>,
    requested: Option<MeritzUsVenue>,
) -> Result<Option<MeritzUsVenue>, MeritzOrderError> {
    match (configured, requested) {
        (Some(cfg), Some(req)) if cfg != req => Err(MeritzOrderError::pre_send_rejected(
            "meritz_us_venue_mismatch",
        )),
        (Some(cfg), Some(_) | None) => Ok(Some(cfg)),
        (None, Some(req)) => Ok(Some(req)),
        (None, None) => Ok(None),
    }
}

pub(crate) fn validate_kr_exchange(exchange: &str) -> Result<(), ConnectorError> {
    if exchange != "KRX" {
        return Err(ConnectorError::unsupported("meritz_kr_requires_krx_only"));
    }
    Ok(())
}

fn extract_host_lowercase(origin: &str) -> Option<String> {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let (proto, authority) = trimmed.split_once("://")?;
    if !(proto.eq_ignore_ascii_case("https") || proto.eq_ignore_ascii_case("http")) {
        return None;
    }
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\'))
    {
        return None;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let (inside, tail) = after_open.split_once(']')?;
        let port_ok = tail.is_empty() || tail.strip_prefix(':').is_some_and(is_valid_port);
        return port_ok.then(|| format!("[{}]", inside.to_ascii_lowercase()));
    }
    if authority.contains('[') || authority.contains(']') {
        return None;
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if port_opt.is_some_and(|p| !is_valid_port(p)) {
        return None;
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_prod_meritz_host(lower: &str) -> bool {
    lower == "openapi.imeritz.com" || lower == "imeritz.com" || lower.ends_with(".imeritz.com")
}

fn is_loopback_host(lower: &str) -> bool {
    matches!(lower, "127.0.0.1" | "localhost" | "[::1]")
}
