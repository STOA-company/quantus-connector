//! LS Securities (`ls`) environment, loopback host allowlist, US venue mapping, and 5-layer guards.
use qb_http_client::header::HeaderValue;

use crate::{
    adapters::ls::errors::LsOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Official LS Securities production REST API origin (metadata constant only; all I/O blocked).
pub const LS_PROD_BASE_URL: &str = "https://openapi.ls-sec.co.kr:8080";

/// Official upper bound on LS continuation pages before returning `Observed::Unknown`.
pub const LS_MAX_PAGES: usize = 20;

const LIVE_FORBIDDEN_REASON: &str = "ls_live_mode_forbidden";
const PROD_HOST_FORBIDDEN_REASON: &str = "ls_prod_host_forbidden";
const HOST_NOT_ALLOWLISTED_REASON: &str = "ls_mock_host_not_loopback";
pub(crate) const ACCOUNT_REF_MISMATCH_REASON: &str = "ls_account_ref_mismatch";

/// Exact allowlist of LS read-only `(path, tr_cd)` POST pairs permitted on `post_read_object`.
/// Write/order TRs (`CSPAT00601`, `CSPAT00801`, `COSAT00301`) and token endpoints are excluded.
pub(crate) const LS_READ_ONLY_POST_ENDPOINTS: &[(&str, &str)] = &[
    ("/stock/market-data", "t1101"),
    ("/stock/market-data", "t1102"),
    ("/stock/accno", "CSPAQ12200"),
    ("/stock/accno", "t0424"),
    ("/stock/accno", "t0425"),
    ("/overseas-stock/market-data", "g3101"),
    ("/overseas-stock/market-data", "g3104"),
    ("/overseas-stock/accno", "COSOQ00201"),
    ("/overseas-stock/accno", "COSAQ00102"),
    ("/overseas-stock/accno", "COSOQ02701"),
];

/// LS Securities execution environment (`Prod` is structurally blocked across all 5 runtime layers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LsEnv {
    Mock,
    Prod,
}

impl LsEnv {
    /// Returns `true` when this environment targets production.
    pub const fn is_prod(self) -> bool {
        matches!(self, Self::Prod)
    }

    /// Returns the official production origin for `Prod`, or `None` for `Mock` (loopback injected).
    pub const fn prod_metadata_url(self) -> Option<&'static str> {
        match self {
            Self::Mock => None,
            Self::Prod => Some(LS_PROD_BASE_URL),
        }
    }
}

/// Supported LS Securities US equity exchange venues (`NYSE` = `"81"`, `NASDAQ` = `"82"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LsUsVenue {
    Nyse,
    Nasdaq,
}

impl LsUsVenue {
    /// Official LS `exchcd` / `OrdMktCode` (`"81"` NYSE, `"82"` NASDAQ).
    pub const fn as_mkt_code(self) -> &'static str {
        match self {
            Self::Nyse => "81",
            Self::Nasdaq => "82",
        }
    }

    /// Canonical uppercase exchange label (`"NYSE"`, `"NASDAQ"`).
    pub const fn as_venue_code(self) -> &'static str {
        match self {
            Self::Nyse => "NYSE",
            Self::Nasdaq => "NASDAQ",
        }
    }

    /// Parses `"NYSE"` or `"NASDAQ"` (or `"NASD"`).
    pub fn parse_exchange(exchange: &str) -> Option<Self> {
        match exchange {
            "NYSE" => Some(Self::Nyse),
            "NASDAQ" | "NASD" => Some(Self::Nasdaq),
            _ => None,
        }
    }
}

/// Layer 4 allowlist check: returns `true` strictly for pinned LS read-only inquiry pairs.
pub(crate) fn is_allowed_ls_read_endpoint(path: &str, tr_cd: &str) -> bool {
    LS_READ_ONLY_POST_ENDPOINTS.contains(&(path, tr_cd))
}

/// Layer 1/3/4 guard: blocks `LsEnv::Prod` with `ls_live_mode_forbidden`.
pub(crate) fn require_mock_env(env: LsEnv) -> Result<(), ConnectorError> {
    match env {
        LsEnv::Mock => Ok(()),
        LsEnv::Prod => Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON)),
    }
}

/// Layer 1/2/3/4 host guard for `LsEnv::Mock`: permits loopback ONLY (`127.0.0.1`, `localhost`, `[::1]`).
pub(crate) fn validate_mock_loopback_origin(origin: &str) -> Result<(), ConnectorError> {
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| ConnectorError::invalid_config("invalid_base_url_origin"))?;
    if is_prod_ls_host(&host) {
        return Err(ConnectorError::unsupported(PROD_HOST_FORBIDDEN_REASON));
    }
    if is_loopback_host(&host) {
        return Ok(());
    }
    Err(ConnectorError::invalid_config(HOST_NOT_ALLOWLISTED_REASON))
}

pub(crate) fn validate_read_origin(
    env: LsEnv,
    origin: &str,
    approved: bool,
) -> Result<(), ConnectorError> {
    validate_read_origin_with_mock_opt_in(env, origin, approved, false)
}

pub(crate) fn validate_read_origin_with_mock_opt_in(
    env: LsEnv,
    origin: &str,
    approved: bool,
    allow_official_mock_read_host: bool,
) -> Result<(), ConnectorError> {
    if approved && env == LsEnv::Prod && origin == LS_PROD_BASE_URL {
        return Ok(());
    }
    if allow_official_mock_read_host && env == LsEnv::Mock && origin == LS_PROD_BASE_URL {
        return Ok(());
    }
    require_mock_env(env)?;
    validate_mock_loopback_origin(origin)
}

/// Layer 4 guard for `LsOrderClient::new` and write entrypoints (strictly loopback mock only).
pub(crate) fn require_mock_env_and_host_for_write(
    env: LsEnv,
    origin: &str,
) -> Result<(), LsOrderError> {
    if env.is_prod() {
        return Err(LsOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| LsOrderError::invalid_config("invalid_base_url_origin"))?;
    if is_prod_ls_host(&host) {
        return Err(LsOrderError::pre_send_rejected(PROD_HOST_FORBIDDEN_REASON));
    }
    if !is_loopback_host(&host) {
        return Err(LsOrderError::invalid_config(HOST_NOT_ALLOWLISTED_REASON));
    }
    Ok(())
}

/// Enforces that account-scoped LS reads (`balances`, `ls_positions`, `ls_orders`) match the
/// configured `bound_account` before any HTTP request is issued.
pub(crate) fn verify_ls_account_binding(
    scope: &Scope,
    bound_account: Option<&str>,
) -> Result<(), String> {
    match bound_account {
        Some(bound) if bound == scope.account_ref => Ok(()),
        Some(_) | None => Err(ACCOUNT_REF_MISMATCH_REASON.to_owned()),
    }
}

/// Layer 5 guard for read-only operations: blocks `Mode::Live`, verifies `Venue::Ls`, `Spot`,
/// and `allow_overseas` when `Market::Us`.
pub(crate) fn validate_ls_read_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Ls {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.mode == Mode::Live {
        return Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON));
    }
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    match scope.market {
        Market::Kr => Ok(()),
        Market::Us => {
            if !allow_overseas {
                return Err(ConnectorError::unsupported("ls_overseas_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

/// Layer 5 guard for write operations: blocks `Mode::Live`, verifies `Venue::Ls`, `Spot`,
/// and `allow_overseas` when `Market::Us`.
pub(crate) fn validate_ls_write_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), LsOrderError> {
    if scope.venue != Venue::Ls {
        return Err(LsOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.mode == Mode::Live {
        return Err(LsOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    if scope.product != Product::Spot {
        return Err(LsOrderError::pre_send_rejected("unsupported_product"));
    }
    match scope.market {
        Market::Kr => Ok(()),
        Market::Us => {
            if !allow_overseas {
                return Err(LsOrderError::pre_send_rejected("ls_overseas_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

/// Resolves a US exchange venue from configured and requested values, rejecting missing/mismatched.
pub(crate) fn resolve_us_venue(
    configured: Option<LsUsVenue>,
    requested: Option<LsUsVenue>,
) -> Result<LsUsVenue, ConnectorError> {
    match (configured, requested) {
        (Some(cfg), Some(req)) if cfg != req => {
            Err(ConnectorError::unsupported("ls_us_venue_mismatch"))
        }
        (Some(cfg), Some(_) | None) => Ok(cfg),
        (None, Some(req)) => Ok(req),
        (None, None) => Err(ConnectorError::unsupported("ls_us_venue_required")),
    }
}

/// Validates optional `mac_address` header value (empty or up to 12 printable ASCII chars).
pub(crate) fn validate_mac_address(raw: &str) -> Result<(), ConnectorError> {
    if raw.len() > 12 || raw.bytes().any(|b| !(0x20..0x7f).contains(&b)) {
        return Err(ConnectorError::invalid_config("invalid_ls_mac_address"));
    }
    if HeaderValue::from_str(raw).is_err() {
        return Err(ConnectorError::invalid_config("invalid_ls_mac_address"));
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
    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, tail) = rest.split_once(']')?;
        if !tail.is_empty() {
            let port = tail.strip_prefix(':')?;
            if !is_valid_port(port) {
                return None;
            }
        }
        return Some(format!("[{}]", ipv6.to_ascii_lowercase()));
    }
    if authority.contains('[') || authority.contains(']') {
        return None;
    }
    let mut parts = authority.split(':');
    let raw_host = parts.next()?;
    if let Some(port) = parts.next() {
        if !is_valid_port(port) {
            return None;
        }
    }
    if parts.next().is_some()
        || raw_host.is_empty()
        || raw_host.starts_with('.')
        || raw_host.ends_with('.')
    {
        return None;
    }
    Some(raw_host.to_ascii_lowercase())
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_prod_ls_host(lower: &str) -> bool {
    lower == "openapi.ls-sec.co.kr"
        || lower == "ls-sec.co.kr"
        || lower.ends_with(".ls-sec.co.kr")
        || lower == "ebestsec.co.kr"
        || lower.ends_with(".ebestsec.co.kr")
}

fn is_loopback_host(lower: &str) -> bool {
    matches!(lower, "127.0.0.1" | "localhost" | "[::1]")
}
