//! NH Securities (`NH PLUG` / `N2 PLUG`) environment, brand, loopback host allowlist, and 5-layer guards.
use crate::{
    adapters::nh::errors::NhOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Official NH PLUG production API/auth origin (metadata constant only; all I/O blocked).
pub const NH_API_BASE_URL: &str = "https://api.nhplug.com:8443";

/// Official NH PLUG mock origin (metadata constant only; all external I/O blocked).
pub const NH_MOCK_BASE_URL: &str = "https://moapi.nhplug.com:8443";

/// Official N2 PLUG production API/auth origin (metadata constant only; all I/O blocked).
pub const NH_N2_API_BASE_URL: &str = "https://api.n2plug.com:8443";

/// Official N2 PLUG mock origin (metadata constant only; all external I/O blocked).
pub const NH_N2_MOCK_BASE_URL: &str = "https://moapi.n2plug.com:8443";

/// Upper bound on NH `cts_flag`/`cts` continuation pages before failing closed (`Observed::Unknown`).
pub const NH_MAX_BALANCE_PAGES: usize = 100;

/// Mandatory NH mock account type code (`03` only in mock mode).
pub const NH_MOCK_ACCT_TYPE: &str = "03";

/// Official NH production account type codes (`01`, `02`); anything else is refused at construction.
pub const NH_PROD_ACCT_TYPES: &[&str] = &["01", "02"];

const LIVE_FORBIDDEN_REASON: &str = "nh_live_mode_forbidden";
const PROD_HOST_FORBIDDEN_REASON: &str = "nh_prod_host_forbidden";
const HOST_NOT_ALLOWLISTED_REASON: &str = "nh_mock_host_not_allowlisted";

/// NH Securities API brand (`NhPlug` = 나무, `N2Plug` = N2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NhBrand {
    NhPlug,
    N2Plug,
}

impl NhBrand {
    /// Canonical lowercase wire brand label (`"nhplug"` or `"n2plug"`).
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::NhPlug => "nhplug",
            Self::N2Plug => "n2plug",
        }
    }

    /// Official production auth/API base URL metadata constant (never dialed by offline runtime).
    pub fn prod_api_base_url(self) -> &'static str {
        match self {
            Self::NhPlug => NH_API_BASE_URL,
            Self::N2Plug => NH_N2_API_BASE_URL,
        }
    }

    /// Official mock base URL metadata constant (never dialed by offline runtime).
    pub fn mock_order_base_url(self) -> &'static str {
        match self {
            Self::NhPlug => NH_MOCK_BASE_URL,
            Self::N2Plug => NH_N2_MOCK_BASE_URL,
        }
    }
}

/// NH Securities execution environment (`Prod` is structurally blocked across all 5 runtime layers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NhEnv {
    Mock,
    Prod,
}

impl NhEnv {
    /// Returns `true` when this environment targets production.
    pub fn is_prod(self) -> bool {
        matches!(self, Self::Prod)
    }
}

/// Supported NH KR domestic venue codes (`KRX`, `NXT`, `UNT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NhKrVenue {
    Krx,
    Nxt,
    Unt,
}

impl NhKrVenue {
    /// Returns whether the KR venue supports cash orders and cancellation.
    pub fn supports_orders(self) -> bool {
        matches!(self, Self::Krx | Self::Nxt)
    }

    /// Canonical uppercase NH wire venue code (`"KRX"`, `"NXT"`, `"UNT"`).
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Krx => "KRX",
            Self::Nxt => "NXT",
            Self::Unt => "UNT",
        }
    }

    /// Parses `"KRX"`, `"NXT"`, or `"UNT"`.
    pub fn parse_wire(raw: &str) -> Option<Self> {
        if raw.chars().any(char::is_control) {
            return None;
        }
        match raw.trim() {
            "KRX" => Some(Self::Krx),
            "NXT" => Some(Self::Nxt),
            "UNT" => Some(Self::Unt),
            _ => None,
        }
    }
}

/// Exact allowlist of NH read-only POST paths permitted on `Broker<ReadOnly>`.
pub(crate) const NH_READ_ONLY_POST_PATHS: &[&str] = &[
    "/n2/acctinfo",
    "/krstock/quote/v1/currentPrice",
    "/gbstock/quote/v1/current",
    "/krstock/inquiry/v1/balance",
    "/krstock/inquiry/v1/sellableQuantity",
    "/krstock/inquiry/v1/buyableQuantity",
    "/krstock/inquiry/v1/dailyOrderExecution",
    "/gbstock/inquiry/v1/balance",
    "/gbstock/inquiry/v1/margin",
    "/gbstock/inquiry/v1/buyableAmount",
    "/gbstock/inquiry/v1/unexecuted",
];

/// Returns `true` strictly when `path` is one of NH's pinned read-only inquiry POST paths.
pub(crate) fn is_allowed_nh_read_post_path(path: &str) -> bool {
    NH_READ_ONLY_POST_PATHS.contains(&path)
}

/// Layer 1/3/4 guard: blocks `NhEnv::Prod` with `nh_live_mode_forbidden` (0 HTTP calls).
pub(crate) fn require_mock_env(env: NhEnv) -> Result<(), ConnectorError> {
    match env {
        NhEnv::Mock => Ok(()),
        NhEnv::Prod => Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON)),
    }
}

/// Validates that `acct_type` strictly matches the NH environment (`"03"` mandatory on `Mock`).
pub(crate) fn validate_acct_type_for_env(
    env: NhEnv,
    acct_type: &str,
) -> Result<(), ConnectorError> {
    require_mock_env(env)?;
    if acct_type != NH_MOCK_ACCT_TYPE {
        return Err(ConnectorError::invalid_config(
            "nh_mock_acct_type_must_be_03",
        ));
    }
    Ok(())
}

/// Validates `acct_type` against the official NH production allowlist (`"01" | "02"`).
pub(crate) fn validate_prod_acct_type(acct_type: &str) -> Result<(), ConnectorError> {
    if NH_PROD_ACCT_TYPES.contains(&acct_type) {
        return Ok(());
    }
    Err(ConnectorError::invalid_config("nh_invalid_acct_type"))
}

/// Layer 1/2/4 loopback-only host allowlist guard for `NhEnv::Mock`:
/// - Explicitly blocks NH vendor hosts (`*.nhplug.com`, `*.n2plug.com`) with `nh_prod_host_forbidden`.
/// - Allows ONLY loopback hosts (`127.0.0.1`, `localhost`, `[::1]`).
pub fn nh_validate_mock_origin(origin: &str) -> Result<(), ConnectorError> {
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| ConnectorError::invalid_config("invalid_base_url_origin"))?;
    if is_nh_vendor_host(&host) {
        return Err(ConnectorError::unsupported(PROD_HOST_FORBIDDEN_REASON));
    }
    if is_loopback_host(&host) {
        return Ok(());
    }
    Err(ConnectorError::invalid_config(HOST_NOT_ALLOWLISTED_REASON))
}

pub(crate) fn validate_read_origin(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    approved: bool,
) -> Result<(), ConnectorError> {
    let pinned = match env {
        NhEnv::Mock => brand.mock_order_base_url(),
        NhEnv::Prod => brand.prod_api_base_url(),
    };
    if approved && origin == pinned {
        return Ok(());
    }
    require_mock_env(env)?;
    nh_validate_mock_origin(origin)
}

pub(crate) fn validate_read_origins(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    auth_origin: &str,
    approved: bool,
) -> Result<(), ConnectorError> {
    validate_read_origin(env, brand, origin, approved)?;
    validate_read_origin(env, brand, auth_origin, approved)?;
    if origin != auth_origin
        && (nh_validate_mock_origin(origin).is_err()
            || nh_validate_mock_origin(auth_origin).is_err())
    {
        return Err(ConnectorError::invalid_config("nh_read_origins_must_match"));
    }
    Ok(())
}

/// Layer 5 guard for read-only operations: blocks `Mode::Live`, verifies `Venue::Nh`, `Spot`,
/// and `allow_overseas` when `Market::Us`.
pub(crate) fn validate_nh_read_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Nh {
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
                return Err(ConnectorError::unsupported("nh_overseas_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

fn extract_host_lowercase(origin: &str) -> Option<String> {
    let (_, after_prefix) = origin.split_once("://")?;
    let authority = after_prefix.split('/').next().unwrap_or("");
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

fn is_nh_vendor_host(lower: &str) -> bool {
    lower == "nhplug.com"
        || lower.ends_with(".nhplug.com")
        || lower == "n2plug.com"
        || lower.ends_with(".n2plug.com")
}

fn is_loopback_host(lower: &str) -> bool {
    matches!(lower, "127.0.0.1" | "localhost" | "[::1]")
}

/// Layer 4 guard for `NhOrderClient::new` and write entrypoints (0 HTTP calls).
pub(crate) fn require_mock_env_and_host_for_write(
    env: NhEnv,
    origin: &str,
) -> Result<(), NhOrderError> {
    if env.is_prod() {
        return Err(NhOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    let host = extract_host_lowercase(origin)
        .ok_or_else(|| NhOrderError::invalid_config("invalid_base_url_origin"))?;
    if is_nh_vendor_host(&host) {
        return Err(NhOrderError::pre_send_rejected(PROD_HOST_FORBIDDEN_REASON));
    }
    if !is_loopback_host(&host) {
        return Err(NhOrderError::invalid_config(HOST_NOT_ALLOWLISTED_REASON));
    }
    Ok(())
}

/// Layer 5 guard for write operations: blocks `Mode::Live`, verifies `Venue::Nh`, `Spot`,
/// and `allow_overseas` when `Market::Us`.
pub(crate) fn validate_nh_write_scope(
    scope: &Scope,
    allow_overseas: bool,
) -> Result<(), NhOrderError> {
    if scope.venue != Venue::Nh {
        return Err(NhOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.mode == Mode::Live {
        return Err(NhOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    if scope.product != Product::Spot {
        return Err(NhOrderError::pre_send_rejected("unsupported_product"));
    }
    match scope.market {
        Market::Kr => Ok(()),
        Market::Us => {
            if !allow_overseas {
                return Err(NhOrderError::pre_send_rejected("nh_overseas_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(NhOrderError::pre_send_rejected("unsupported_market")),
    }
}
