//! Kiwoom environment, 5-layer live/prod blocking guards, and KR/US exchange venue definitions.
use crate::{
    adapters::kiwoom::errors::KiwoomOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Official Kiwoom mock/paper REST API origin.
pub const KIWOOM_MOCK_BASE_URL: &str = "https://mockapi.kiwoom.com";

/// Official Kiwoom production REST API origin (metadata constant only; all I/O strictly blocked).
pub const KIWOOM_PROD_BASE_URL: &str = "https://api.kiwoom.com";

/// Upper bound on Kiwoom `cont-yn` / `next-key` continuation pages before returning `Unknown`.
pub const KIWOOM_MAX_PAGES: usize = 20;

const LIVE_FORBIDDEN_REASON: &str = "kiwoom_live_mode_forbidden";

/// Kiwoom execution environment (`Prod` is structurally blocked across all 5 runtime layers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomEnv {
    Mock,
    Prod,
}

impl KiwoomEnv {
    /// Returns the documented base URL for this environment (metadata only for `Prod`).
    pub fn base_url(self) -> &'static str {
        match self {
            Self::Mock => KIWOOM_MOCK_BASE_URL,
            Self::Prod => KIWOOM_PROD_BASE_URL,
        }
    }

    /// Returns `true` when this environment targets production (`api.kiwoom.com`).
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

/// Supported Kiwoom US equity exchange venues mapped to wire `stex_tp`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomUsVenue {
    Nasdaq,
    Nyse,
    Amex,
}

impl KiwoomUsVenue {
    /// Returns the Kiwoom wire `stex_tp` code (`"ND"`, `"NY"`, `"NA"`).
    pub fn as_stex_tp(self) -> &'static str {
        match self {
            Self::Nasdaq => "ND",
            Self::Nyse => "NY",
            Self::Amex => "NA",
        }
    }

    /// Returns the canonical exchange label (`"NASDAQ"`, `"NYSE"`, `"AMEX"`).
    pub fn as_exchange_str(self) -> &'static str {
        match self {
            Self::Nasdaq => "NASDAQ",
            Self::Nyse => "NYSE",
            Self::Amex => "AMEX",
        }
    }

    /// Parses a canonical US exchange label (`"NASDAQ"`, `"NYSE"`, `"AMEX"`).
    pub fn parse_exchange(exchange: &str) -> Option<Self> {
        match exchange {
            "NASDAQ" => Some(Self::Nasdaq),
            "NYSE" => Some(Self::Nyse),
            "AMEX" => Some(Self::Amex),
            _ => None,
        }
    }
}

/// Returns `true` strictly when `origin` targets an allowlisted mock host
/// (`127.0.0.1`, `localhost`, `[::1]`, or `*.mock.invalid`, without trailing `.`).
pub(crate) fn is_allowed_kiwoom_mock_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some((scheme, authority)) = trimmed.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")) {
        return false;
    }
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\'))
    {
        return false;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inside, rest)) = after_open.split_once(']') else {
            return false;
        };
        let port_ok = rest.is_empty() || rest.strip_prefix(':').is_some_and(is_valid_port);
        return port_ok && inside == "::1";
    }
    if authority.contains('[') || authority.contains(']') {
        return false;
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if port_opt.is_some_and(|p| !is_valid_port(p)) {
        return false;
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "127.0.0.1" || lower == "localhost" {
        return true;
    }
    let Some(prefix) = lower.strip_suffix(".mock.invalid") else {
        return false;
    };
    is_valid_subdomain_prefix(prefix)
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_valid_subdomain_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 63
                && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}

/// Layer 1/2/5 guard: blocks `KiwoomEnv::Prod` with `kiwoom_live_mode_forbidden`.
pub(crate) fn require_mock_env(env: KiwoomEnv) -> Result<(), ConnectorError> {
    match env {
        KiwoomEnv::Mock => Ok(()),
        KiwoomEnv::Prod => Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON)),
    }
}

/// Layer 1/5 guard: blocks any origin outside the strict mock host allowlist.
pub(crate) fn require_allowed_kiwoom_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_kiwoom_mock_origin(origin) {
        return Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON));
    }
    Ok(())
}

/// Returns `true` strictly for the pinned official Kiwoom mock HTTPS origin (`https://mockapi.kiwoom.com`).
pub(crate) fn is_approved_kiwoom_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    authority.eq_ignore_ascii_case("mockapi.kiwoom.com")
}

/// Exact allowlist of Kiwoom read-only POST inquiry paths permitted on `post_read_object`.
/// Write/mutation paths (`/api/dostk/ordr`, `/api/dostk/order`, `/api/us/ordr`, `/oauth2/token`)
/// are structurally excluded and rejected with 0-HTTP before transport dispatch.
pub(crate) const KIWOOM_READ_ONLY_POST_PATHS: &[&str] = &[
    "/api/dostk/stkinfo",
    "/api/dostk/mrkcond",
    "/api/dostk/acnt",
    "/api/us/mrkcond",
    "/api/us/acnt",
];

/// Exact allowlist of Kiwoom read-only `(path, api-id)` pairs permitted on `post_read_object`.
/// Rejects write TR codes (`kt10000`/`kt10001`/`kt10003`/`ust20000`/`ust20001`/`ust20003`)
/// even if paired with an allowlisted read path.
pub(crate) const KIWOOM_READ_ONLY_POST_ENDPOINTS: &[(&str, &str)] = &[
    ("/api/dostk/stkinfo", "ka10001"),
    ("/api/dostk/mrkcond", "ka10004"),
    ("/api/dostk/acnt", "kt00001"),
    ("/api/dostk/acnt", "ka00001"),
    ("/api/dostk/acnt", "kt00018"),
    ("/api/dostk/acnt", "ka10075"),
    ("/api/dostk/acnt", "kt00007"),
    ("/api/us/mrkcond", "usa20100"),
    ("/api/us/mrkcond", "usa20101"),
    ("/api/us/acnt", "ust21110"),
    ("/api/us/acnt", "ust21070"),
    ("/api/us/acnt", "ust21050"),
    ("/api/us/acnt", "ust21150"),
];

/// Returns `true` strictly when `path` is one of Kiwoom's pinned read-only inquiry POST paths.
pub(crate) fn is_allowed_kiwoom_read_post_path(path: &str) -> bool {
    KIWOOM_READ_ONLY_POST_PATHS.contains(&path)
}

/// Returns `true` strictly when `(path, api_id)` is a pinned Kiwoom read-only inquiry pair.
pub(crate) fn is_allowed_kiwoom_read_post_endpoint(path: &str, api_id: &str) -> bool {
    is_allowed_kiwoom_read_post_path(path)
        && KIWOOM_READ_ONLY_POST_ENDPOINTS.contains(&(path, api_id))
}

/// Read-only origin predicate: allows mock hosts, plus the pinned external HTTPS mock host when opted in.
pub(crate) fn is_allowed_kiwoom_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> bool {
    is_allowed_kiwoom_mock_origin(origin)
        || (allow_approved_external_read_hosts && is_approved_kiwoom_external_read_origin(origin))
}

/// Layer 1/2/5 read-only origin guard honoring explicit `Broker<ReadOnly>` external-host opt-in.
pub(crate) fn require_allowed_kiwoom_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if !is_allowed_kiwoom_read_origin(origin, allow_approved_external_read_hosts) {
        return Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON));
    }
    Ok(())
}

/// Layer 2/5 guard for `KiwoomOrderClient`: blocks `Prod` env or non-allowlisted origins.
pub(crate) fn require_mock_env_for_write(
    env: KiwoomEnv,
    origin: &str,
) -> Result<(), KiwoomOrderError> {
    if env.is_prod() || !is_allowed_kiwoom_mock_origin(origin) {
        return Err(KiwoomOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    Ok(())
}

/// Layer 3 guard for read-only operations: blocks `Mode::Live`, verifies `Venue::Kiwoom` & `Spot`.
pub(crate) fn validate_kiwoom_read_scope(scope: &Scope) -> Result<(), ConnectorError> {
    if scope.mode == Mode::Live {
        return Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON));
    }
    if scope.venue != Venue::Kiwoom {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if !matches!(scope.market, Market::Kr | Market::Us) {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    Ok(())
}

/// Layer 3 guard for write operations: blocks `Mode::Live`, verifies `Venue::Kiwoom`, `Kr|Us`, `Spot`.
pub(crate) fn validate_kiwoom_write_scope(scope: &Scope) -> Result<(), KiwoomOrderError> {
    if scope.mode == Mode::Live {
        return Err(KiwoomOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    if scope.venue != Venue::Kiwoom {
        return Err(KiwoomOrderError::pre_send_rejected("venue_mismatch"));
    }
    if !matches!(scope.market, Market::Kr | Market::Us) {
        return Err(KiwoomOrderError::pre_send_rejected("unsupported_market"));
    }
    if scope.product != Product::Spot {
        return Err(KiwoomOrderError::pre_send_rejected("unsupported_product"));
    }
    Ok(())
}

/// Resolves a US venue from configured and requested values, rejecting missing or mismatched venues.
pub(crate) fn resolve_us_venue(
    configured: Option<KiwoomUsVenue>,
    requested: Option<KiwoomUsVenue>,
) -> Result<KiwoomUsVenue, ConnectorError> {
    match (configured, requested) {
        (Some(cfg), Some(req)) if cfg != req => {
            Err(ConnectorError::unsupported("kiwoom_us_venue_mismatch"))
        }
        (Some(cfg), Some(_)) => Ok(cfg),
        (Some(cfg), None) => Ok(cfg),
        (None, Some(req)) => Ok(req),
        (None, None) => Err(ConnectorError::unsupported("kiwoom_us_venue_required")),
    }
}

/// Validates that a KR exchange label is strictly `"KRX"`.
pub(crate) fn validate_kr_exchange(exchange: &str) -> Result<(), ConnectorError> {
    if exchange != "KRX" {
        return Err(ConnectorError::unsupported("kiwoom_kr_requires_krx_only"));
    }
    Ok(())
}

/// Read-only origin guard for both environments.
///
/// `Prod` opens only for the pinned official origin on a handle built with operator approval.
/// The older mock-host opt-in never opens it. Write guards do not use this function.
pub(crate) fn validate_kiwoom_read_origin(
    env: KiwoomEnv,
    origin: &str,
    allow_approved_external_read_hosts: bool,
    approved: bool,
) -> Result<(), ConnectorError> {
    if env.is_prod() {
        return if approved && origin == KIWOOM_PROD_BASE_URL {
            Ok(())
        } else {
            Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON))
        };
    }
    require_allowed_kiwoom_read_origin(origin, allow_approved_external_read_hosts)
}
