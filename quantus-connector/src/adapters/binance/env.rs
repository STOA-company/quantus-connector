//! Binance execution environment, 5-layer live/prod blocking guards, and strict Mock host allowlist.
use std::net::Ipv6Addr;

use crate::{
    adapters::binance::order_outcomes::BinanceOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Default Binance signed-request `recvWindow` in milliseconds (`5000`).
pub const DEFAULT_BINANCE_RECV_WINDOW_MS: u64 = 5_000;

/// Maximum Binance signed-request `recvWindow` in milliseconds (`60000`).
pub const MAX_BINANCE_RECV_WINDOW_MS: u64 = 60_000;

/// Default maximum pagination depth for Binance paginated read/reconcile endpoints (`20`).
pub const DEFAULT_BINANCE_MAX_PAGES: usize = 20;

const LIVE_MODE_FORBIDDEN_REASON: &str = "binance_live_mode_forbidden";
const LIVE_HOST_FORBIDDEN_REASON: &str = "binance_live_host_forbidden";
const MOCK_HOST_NOT_ALLOWED_REASON: &str = "binance_mock_host_not_allowed";

const LIVE_BINANCE_DOMAINS: [&str; 4] = [
    "binance.com",
    "binance.us",
    "binance.vision",
    "binancefuture.com",
];

const APPROVED_BINANCE_EXTERNAL_READ_AUTHORITIES: [&str; 3] = [
    "testnet.binance.vision",
    "demo-fapi.binance.com",
    "api.binance.com",
];

/// Binance execution environment (`Prod` is strictly blocked across all 5 runtime layers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceEnv {
    Mock,
    Prod,
}

impl BinanceEnv {
    /// Returns `true` when this environment targets production Binance hosts.
    pub const fn is_prod(self) -> bool {
        matches!(self, Self::Prod)
    }

    pub(crate) const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Mock => "MOCK",
            Self::Prod => "PROD",
        }
    }
}

/// Validates that an origin URL is strictly allowed under `BinanceEnv::Mock`.
///
/// Explicitly blocks live Binance domains (`api.binance.com`, `fapi.binance.com`,
/// `*.binance.com`, `*.binance.us`, `*.binance.vision`, `*.binancefuture.com`)
/// and only permits loopback (`127.0.0.1`, `localhost`, `[::1]`) or explicit
/// mock test domains (`*.mock.invalid`).
pub fn binance_validate_mock_origin(origin: &str) -> Result<(), ConnectorError> {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(ConnectorError::invalid_config("invalid_binance_base_url"));
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(ConnectorError::invalid_config("invalid_binance_scheme"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(ConnectorError::invalid_config("invalid_binance_authority"));
    }
    let host = extract_normalized_host(authority)?;
    if is_live_binance_host(&host) {
        return Err(ConnectorError::unsupported(LIVE_HOST_FORBIDDEN_REASON));
    }
    if is_allowed_mock_host(&host) {
        return Ok(());
    }
    Err(ConnectorError::invalid_config(MOCK_HOST_NOT_ALLOWED_REASON))
}

fn extract_normalized_host(authority: &str) -> Result<String, ConnectorError> {
    if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((v6_inner, tail)) = after_bracket.split_once(']') else {
            return Err(ConnectorError::invalid_config("invalid_binance_ipv6_host"));
        };
        if !tail.is_empty() {
            let Some(port_str) = tail.strip_prefix(':') else {
                return Err(ConnectorError::invalid_config("invalid_binance_port"));
            };
            validate_port(port_str)?;
        }
        let parsed = v6_inner
            .parse::<Ipv6Addr>()
            .map_err(|_| ConnectorError::invalid_config("invalid_binance_ipv6_host"))?;
        return Ok(format!("[{parsed}]"));
    }
    let (raw_host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port_str) = port_opt {
        validate_port(port_str)?;
    }
    let normalized = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized.contains(':') {
        return Err(ConnectorError::invalid_config("invalid_binance_host"));
    }
    Ok(normalized)
}

fn validate_port(port_str: &str) -> Result<(), ConnectorError> {
    if port_str.is_empty()
        || !port_str.bytes().all(|b| b.is_ascii_digit())
        || port_str.parse::<u16>().is_err()
    {
        return Err(ConnectorError::invalid_config("invalid_binance_port"));
    }
    Ok(())
}

fn is_live_binance_host(host: &str) -> bool {
    LIVE_BINANCE_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

fn is_allowed_mock_host(host: &str) -> bool {
    if host == "127.0.0.1" || host == "localhost" {
        return true;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner
            .parse::<Ipv6Addr>()
            .is_ok_and(|addr| addr == Ipv6Addr::LOCALHOST);
    }
    let Some(prefix) = host.strip_suffix(".mock.invalid") else {
        return false;
    };
    if prefix.is_empty() {
        return false;
    }
    prefix.split('.').all(is_valid_dns_label)
}

fn is_valid_dns_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 63 {
        return false;
    }
    let bytes = label.as_bytes();
    let first_ok = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let last_ok = bytes.last().is_some_and(u8::is_ascii_alphanumeric);
    first_ok
        && last_ok
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

/// Layer 1/2/3 guard: unconditionally blocks `BinanceEnv::Prod`.
pub(crate) fn require_mock_env(env: BinanceEnv) -> Result<(), ConnectorError> {
    match env {
        BinanceEnv::Mock => Ok(()),
        BinanceEnv::Prod => Err(ConnectorError::unsupported(LIVE_MODE_FORBIDDEN_REASON)),
    }
}

/// Layer 1/2/3 guard: validates both optional spot and linear base URLs against Mock allowlist.
pub(crate) fn require_mock_origins(
    spot_url: Option<&str>,
    linear_url: Option<&str>,
) -> Result<(), ConnectorError> {
    if let Some(url) = spot_url {
        binance_validate_mock_origin(url)?;
    }
    if let Some(url) = linear_url {
        binance_validate_mock_origin(url)?;
    }
    Ok(())
}

/// Returns `true` strictly for pinned official Binance HTTPS origins approved for `Broker<ReadOnly>`.
pub(crate) fn is_approved_binance_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    APPROVED_BINANCE_EXTERNAL_READ_AUTHORITIES
        .iter()
        .any(|allowed| authority.eq_ignore_ascii_case(allowed))
}

/// Validates a read-only Binance origin, allowing pinned official HTTPS hosts only when opted in.
pub(crate) fn binance_validate_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_binance_external_read_origin(origin) {
        return Ok(());
    }
    binance_validate_mock_origin(origin)
}

/// Validates optional spot and linear read-only Binance origins against Mock + opted-in pinned hosts.
pub(crate) fn require_read_origins(
    spot_url: Option<&str>,
    linear_url: Option<&str>,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if let Some(url) = spot_url {
        binance_validate_read_origin(url, allow_approved_external_read_hosts)?;
    }
    if let Some(url) = linear_url {
        binance_validate_read_origin(url, allow_approved_external_read_hosts)?;
    }
    Ok(())
}

/// Layer 2/5 guard: blocks `Mode::Live`.
pub(crate) fn reject_live_mode(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::unsupported(LIVE_MODE_FORBIDDEN_REASON));
    }
    Ok(())
}

/// Layer 5 guard for read-only operations: blocks `Mode::Live`, verifies `Binance`, `Crypto`, `Spot|Linear`.
pub(crate) fn validate_binance_read_scope(scope: &Scope) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Binance {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    reject_live_mode(scope.mode)?;
    match scope.product {
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_binance_product"))
        }
    }
}

/// Layer 4 guard for `BinanceOrderClient`: blocks `Prod` env or any disallowed/live Binance host.
pub(crate) fn require_mock_env_for_write(
    env: BinanceEnv,
    spot_url: Option<&str>,
    linear_url: Option<&str>,
) -> Result<(), BinanceOrderError> {
    if env.is_prod() {
        return Err(BinanceOrderError::pre_send_rejected(
            LIVE_MODE_FORBIDDEN_REASON,
        ));
    }
    require_mock_origins(spot_url, linear_url).map_err(|err| match err {
        ConnectorError::Unsupported { reason } => BinanceOrderError::pre_send_rejected(reason),
        ConnectorError::InvalidConfig { reason } => BinanceOrderError::InvalidConfig { reason },
        ConnectorError::WriteDisabled { reason } => BinanceOrderError::policy_rejected(reason),
        ConnectorError::ClockFailure => BinanceOrderError::ClockFailure,
    })
}

/// Layer 5 guard for write operations: blocks `Mode::Live`, verifies `Binance`, `Crypto`, `Spot|Linear`.
pub(crate) fn validate_binance_write_scope(scope: &Scope) -> Result<(), BinanceOrderError> {
    if scope.mode == Mode::Live {
        return Err(BinanceOrderError::policy_rejected(
            LIVE_MODE_FORBIDDEN_REASON,
        ));
    }
    if scope.venue != Venue::Binance {
        return Err(BinanceOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(BinanceOrderError::pre_send_rejected("unsupported_market"));
    }
    match scope.product {
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => Err(BinanceOrderError::pre_send_rejected(
            "unsupported_binance_product",
        )),
    }
}
