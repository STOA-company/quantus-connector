//! DB Securities (`dbfi`) environment, host allowlist, venue mapping, and 5-layer live/prod guards.
use crate::{
    adapters::dbfi::errors::DbfiOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Official DB Securities production REST API origin (metadata constant only; all I/O blocked).
pub const DBFI_PROD_BASE_URL: &str = "https://openapi.dbsec.co.kr:8443";

/// Default upper bound on DBFI `cont_yn`/`cont_key` continuation pages before returning `Unknown`.
pub const DEFAULT_DBFI_MAX_PAGES: usize = 20;

/// Maximum permitted configurable page limit for DBFI pagination.
pub const MAX_DBFI_CONFIG_PAGES: usize = 100;

const LIVE_FORBIDDEN_REASON: &str = "dbfi_live_mode_forbidden";
const PROD_HOST_FORBIDDEN_REASON: &str = "dbfi_prod_host_forbidden";
const HOST_NOT_ALLOWLISTED_REASON: &str = "dbfi_mock_host_not_allowlisted";

/// DB Securities execution environment (`Prod` is structurally blocked across all 5 runtime layers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbfiEnv {
    Mock,
    Prod,
}

impl DbfiEnv {
    /// Returns `true` when this environment targets production.
    pub fn is_prod(self) -> bool {
        matches!(self, Self::Prod)
    }
}

/// Supported DBFI US equity exchange venues (`NASD`, `NYSE`, `AMEX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbfiUsVenue {
    Nasd,
    Nyse,
    Amex,
}

impl DbfiUsVenue {
    /// Canonical venue code (`"NASD"`, `"NYSE"`, `"AMEX"`).
    pub fn as_venue_code(self) -> &'static str {
        match self {
            Self::Nasd => "NASD",
            Self::Nyse => "NYSE",
            Self::Amex => "AMEX",
        }
    }

    /// DBFI quote/orderbook `InputCondMrktDivCode` (`"FN"`, `"FY"`, `"FA"`).
    pub fn as_quote_market_code(self) -> &'static str {
        match self {
            Self::Nasd => "FN",
            Self::Nyse => "FY",
            Self::Amex => "FA",
        }
    }

    /// Parses `"NASD"` (or `"NASDAQ"`), `"NYSE"`, or `"AMEX"`.
    pub fn parse_exchange(exchange: &str) -> Option<Self> {
        match exchange {
            "NASD" | "NASDAQ" => Some(Self::Nasd),
            "NYSE" => Some(Self::Nyse),
            "AMEX" => Some(Self::Amex),
            _ => None,
        }
    }
}

/// Supported DBFI domestic KR execution venue (`Nxt` is rejected on mock/demo write paths).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbfiKrVenue {
    Krx,
    Nxt,
}

impl DbfiKrVenue {
    pub fn as_venue_code(self) -> &'static str {
        match self {
            Self::Krx => "KRX",
            Self::Nxt => "NXT",
        }
    }
}

/// Layer 1/3 guard: blocks `DbfiEnv::Prod` with `dbfi_live_mode_forbidden`.
pub(crate) fn require_mock_env(env: DbfiEnv) -> Result<(), ConnectorError> {
    match env {
        DbfiEnv::Mock => Ok(()),
        DbfiEnv::Prod => Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON)),
    }
}

/// Layer 1/2/3 host allowlist guard for `DbfiEnv::Mock`:
/// - Explicitly blocks DB Securities production hosts (`openapi.dbsec.co.kr`, `*.dbsec.co.kr`, `*.db-fi.com`).
/// - Allows ONLY loopback (`127.0.0.1`, `localhost`, `[::1]`) or explicit mock suffixes
///   (`*.mock.invalid`).
pub(crate) fn validate_mock_origin_host(origin: &str) -> Result<(), ConnectorError> {
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| ConnectorError::invalid_config("invalid_base_url_origin"))?;
    if is_prod_dbfi_host(&host) {
        return Err(ConnectorError::unsupported(PROD_HOST_FORBIDDEN_REASON));
    }
    if is_allowlisted_mock_host(&host) {
        return Ok(());
    }
    Err(ConnectorError::invalid_config(HOST_NOT_ALLOWLISTED_REASON))
}

/// Returns `true` strictly for the pinned official DBFI HTTPS origin (`https://openapi.dbsec.co.kr:8443`).
pub(crate) fn is_approved_dbfi_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    authority.eq_ignore_ascii_case("openapi.dbsec.co.kr:8443")
}

/// Exact allowlist of DBFI read-only POST inquiry paths permitted on `post_read_object`.
/// Write/mutation paths (`/order`, `/order-cancel`, token endpoints, traversal, or query strings)
/// are structurally excluded and rejected with 0-HTTP before transport dispatch.
pub(crate) const DBFI_READ_ONLY_POST_PATHS: &[&str] = &[
    "/api/v1/quote/kr-stock/inquiry/price",
    "/api/v1/quote/overseas-stock/inquiry/price",
    "/api/v1/quote/kr-stock/inquiry/orderbook",
    "/api/v1/quote/overseas-stock/inquiry/orderbook",
    "/api/v1/trading/kr-stock/inquiry/balance",
    "/api/v1/trading/kr-stock/inquiry/acnt-deposit",
    "/api/v1/trading/overseas-stock/inquiry/balance-margin",
    "/api/v1/trading/kr-stock/inquiry/able-orderqty",
    "/api/v1/trading/overseas-stock/inquiry/able-orderqty",
    "/api/v1/trading/kr-stock/inquiry/transaction-history",
    "/api/v1/trading/overseas-stock/inquiry/transaction-history",
];

/// Returns `true` strictly when `path` is one of DBFI's pinned read-only inquiry POST paths.
pub(crate) fn is_allowed_dbfi_read_post_path(path: &str) -> bool {
    DBFI_READ_ONLY_POST_PATHS.contains(&path)
}

/// Layer 1/2/3 read-only host guard: permits pinned DBFI HTTPS origin only when explicitly opted in.
pub(crate) fn validate_read_origin_host(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_dbfi_external_read_origin(origin) {
        return Ok(());
    }
    validate_mock_origin_host(origin)
}

/// Layer 4 guard for `DbfiOrderClient::new` and write entrypoints.
pub(crate) fn require_mock_env_and_host_for_write(
    env: DbfiEnv,
    origin: &str,
) -> Result<(), DbfiOrderError> {
    if env.is_prod() {
        return Err(DbfiOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| DbfiOrderError::invalid_config("invalid_base_url_origin"))?;
    if is_prod_dbfi_host(&host) {
        return Err(DbfiOrderError::pre_send_rejected(
            PROD_HOST_FORBIDDEN_REASON,
        ));
    }
    if !is_allowlisted_mock_host(&host) {
        return Err(DbfiOrderError::invalid_config(HOST_NOT_ALLOWLISTED_REASON));
    }
    Ok(())
}

/// Layer 5 guard for read-only operations: blocks `Mode::Live`, verifies `Venue::Dbfi`, `Spot`,
/// and `allow_overseas` when `Market::Us`.
pub(crate) fn validate_dbfi_read_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Dbfi {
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
                return Err(ConnectorError::unsupported("dbfi_overseas_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

/// Layer 5 guard for write operations: blocks `Mode::Live`, verifies `Venue::Dbfi`, `Spot`,
/// and `allow_overseas` when `Market::Us`.
pub(crate) fn validate_dbfi_write_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), DbfiOrderError> {
    if scope.venue != Venue::Dbfi {
        return Err(DbfiOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.mode == Mode::Live {
        return Err(DbfiOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    if scope.product != Product::Spot {
        return Err(DbfiOrderError::pre_send_rejected("unsupported_product"));
    }
    match scope.market {
        Market::Kr => Ok(()),
        Market::Us => {
            if !allow_overseas {
                return Err(DbfiOrderError::pre_send_rejected("dbfi_overseas_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    }
}

/// Resolves a US exchange venue from configured and requested values, rejecting missing/mismatched.
pub(crate) fn resolve_us_venue(
    configured: Option<DbfiUsVenue>,
    requested: Option<DbfiUsVenue>,
) -> Result<DbfiUsVenue, ConnectorError> {
    match (configured, requested) {
        (Some(cfg), Some(req)) if cfg != req => {
            Err(ConnectorError::unsupported("dbfi_us_venue_mismatch"))
        }
        (Some(cfg), Some(_) | None) => Ok(cfg),
        (None, Some(req)) => Ok(req),
        (None, None) => Err(ConnectorError::unsupported("dbfi_us_venue_required")),
    }
}

fn extract_host_lowercase(origin: &str) -> Option<String> {
    let (_, after_scheme) = origin.split_once("://")?;
    let authority = after_scheme.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, tail) = rest.split_once(']')?;
        if !tail.is_empty() {
            let port = tail.strip_prefix(':')?;
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        return Some(format!("[{}]", ipv6.to_ascii_lowercase()));
    }
    let mut parts = authority.split(':');
    let raw_host = parts.next()?;
    if let Some(port) = parts.next() {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    if parts.next().is_some() || raw_host.is_empty() {
        return None;
    }
    Some(raw_host.trim_end_matches('.').to_ascii_lowercase())
}

fn is_prod_dbfi_host(lower: &str) -> bool {
    lower == "openapi.dbsec.co.kr"
        || lower == "dbsec.co.kr"
        || lower.ends_with(".dbsec.co.kr")
        || lower == "db-fi.com"
        || lower.ends_with(".db-fi.com")
}

fn is_allowlisted_mock_host(lower: &str) -> bool {
    if matches!(lower, "127.0.0.1" | "localhost" | "[::1]") {
        return true;
    }
    lower
        .strip_suffix(".mock.invalid")
        .is_some_and(is_valid_dns_prefix)
}

fn is_valid_dns_prefix(prefix: &str) -> bool {
    if prefix.is_empty() {
        return false;
    }
    prefix.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && label
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric())
            && label
                .bytes()
                .last()
                .is_some_and(|b| b.is_ascii_alphanumeric())
    })
}
