//! KB Securities (`B2C REST`) environment, 5-layer live/prod blocking guards, and exchange venues.
use crate::{
    adapters::kb::errors::KbOrderError,
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Official KB Securities B2C REST origin for explicitly approved reads.
pub const KB_PROD_BASE_URL: &str = "https://developer.kbsec.com:32484";

/// Default upper bound on KB `nxt_key` continuation pages before returning `Observed::Unknown`.
pub const DEFAULT_KB_MAX_PAGES: usize = 20;

/// Hard upper bound on KB `nxt_key` continuation pages.
pub const MAX_KB_PAGES: usize = 100;

const LIVE_FORBIDDEN_REASON: &str = "kb_live_mode_forbidden";

/// KB execution environment (`Prod` writes are blocked at every layer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KbEnv {
    Mock,
    Prod,
}

impl KbEnv {
    /// Returns the documented base URL for production (`Mock` requires a loopback URL).
    pub const fn prod_base_url() -> &'static str {
        KB_PROD_BASE_URL
    }

    /// Returns `true` when this environment targets production (`developer.kbsec.com:32484`).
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

/// Supported KB Securities US equity exchange venues mapped to wire `krx_cd` / `frex_ccd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KbUsVenue {
    Nasdaq,
    Nyse,
    Amex,
}

impl KbUsVenue {
    /// Returns the KB wire exchange code (`"NAS"`, `"NYS"`, `"AMX"`).
    pub const fn as_kb_code(self) -> &'static str {
        match self {
            Self::Nasdaq => "NAS",
            Self::Nyse => "NYS",
            Self::Amex => "AMX",
        }
    }

    /// Returns the canonical exchange label (`"NASDAQ"`, `"NYSE"`, `"AMEX"`).
    pub const fn as_exchange_str(self) -> &'static str {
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

    /// Parses a KB wire exchange code (`"NAS"`, `"NYS"`, `"AMX"`).
    pub fn parse_kb_code(code: &str) -> Option<Self> {
        match code {
            "NAS" => Some(Self::Nasdaq),
            "NYS" => Some(Self::Nyse),
            "AMX" => Some(Self::Amex),
            _ => None,
        }
    }
}

/// Returns `true` strictly when `origin` targets a loopback mock host
/// (`127.0.0.1`, `localhost`, or `[::1]` with optional valid TCP port).
pub(crate) fn is_allowed_kb_mock_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some((proto, authority)) = trimmed.split_once("://") else {
        return false;
    };
    if !(proto.eq_ignore_ascii_case("https") || proto.eq_ignore_ascii_case("http")) {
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
    let lower = host.to_ascii_lowercase();
    lower == "127.0.0.1" || lower == "localhost"
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

/// Layer 1/2/5 guard: blocks `KbEnv::Prod` with `kb_live_mode_forbidden`.
pub(crate) fn require_kb_mock_env(env: KbEnv) -> Result<(), ConnectorError> {
    match env {
        KbEnv::Mock => Ok(()),
        KbEnv::Prod => Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON)),
    }
}

/// Layer 1/2/5 guard: blocks any non-loopback origin (including `developer.kbsec.com:32484`).
pub(crate) fn require_allowed_kb_mock_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_kb_mock_origin(origin) {
        return Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON));
    }
    Ok(())
}

/// Read-only origin gate: loopback mock by default; the exact official host only when the
/// operator approval flag is on and the config declares `KbEnv::Prod`.
pub(crate) fn validate_kb_read_origin(
    env: KbEnv,
    origin: &str,
    approved: bool,
) -> Result<(), ConnectorError> {
    if approved && env == KbEnv::Prod && origin == KB_PROD_BASE_URL {
        return Ok(());
    }
    require_kb_mock_env(env)?;
    require_allowed_kb_mock_origin(origin)
}

/// Layer 2/5 guard for `KbOrderClient`: blocks `Prod` env or non-loopback origins.
pub(crate) fn require_kb_mock_env_for_write(env: KbEnv, origin: &str) -> Result<(), KbOrderError> {
    if env.is_prod() || !is_allowed_kb_mock_origin(origin) {
        return Err(KbOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    Ok(())
}

/// Layer 3 guard for read-only operations: blocks `Mode::Live`, verifies `Venue::Kb`,
/// `bound_account`, `Spot`, and `allow_overseas` for `Market::Us`.
pub(crate) fn validate_kb_read_scope(
    scope: &Scope,
    env: KbEnv,
    bound_account: &str,
    allow_overseas: bool,
    approved: bool,
) -> Result<(), ConnectorError> {
    if (env.is_prod() && !approved) || scope.mode == Mode::Live {
        return Err(ConnectorError::unsupported(LIVE_FORBIDDEN_REASON));
    }
    if scope.venue != Venue::Kb {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.account_ref != bound_account {
        return Err(ConnectorError::invalid_config(
            "kb_account_binding_mismatch",
        ));
    }
    match scope.market {
        Market::Kr => {}
        Market::Us => {
            if !allow_overseas {
                return Err(ConnectorError::unsupported("kb_overseas_disabled"));
            }
        }
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    }
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    Ok(())
}

/// Layer 3 guard for write operations: blocks `Mode::Live`, `Prod`, `dry_run`,
/// `bound_account` mismatch, and `allow_overseas == false` for `Market::Us`.
pub(crate) fn validate_kb_write_scope(
    scope: &Scope,
    env: KbEnv,
    bound_account: &str,
    allow_overseas: bool,
    dry_run: bool,
) -> Result<(), KbOrderError> {
    if env.is_prod() || scope.mode == Mode::Live {
        return Err(KbOrderError::pre_send_rejected(LIVE_FORBIDDEN_REASON));
    }
    if scope.venue != Venue::Kb {
        return Err(KbOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.account_ref != bound_account {
        return Err(KbOrderError::pre_send_rejected(
            "kb_account_binding_mismatch",
        ));
    }
    if dry_run {
        return Err(KbOrderError::pre_send_rejected("kb_dry_run_active"));
    }
    match scope.market {
        Market::Kr => {}
        Market::Us => {
            if !allow_overseas {
                return Err(KbOrderError::pre_send_rejected("kb_overseas_disabled"));
            }
        }
        Market::Crypto => return Err(KbOrderError::pre_send_rejected("unsupported_market")),
    }
    if scope.product != Product::Spot {
        return Err(KbOrderError::pre_send_rejected("unsupported_product"));
    }
    Ok(())
}

/// Resolves a US venue from configured and requested values, rejecting missing or mismatched venues.
pub(crate) fn resolve_kb_us_venue(
    configured: Option<KbUsVenue>,
    requested: Option<KbUsVenue>,
) -> Result<KbUsVenue, ConnectorError> {
    match (configured, requested) {
        (Some(cfg), Some(req)) if cfg != req => {
            Err(ConnectorError::unsupported("kb_us_venue_mismatch"))
        }
        (Some(cfg), _) => Ok(cfg),
        (None, Some(req)) => Ok(req),
        (None, None) => Err(ConnectorError::unsupported("kb_us_venue_required")),
    }
}

pub(crate) use crate::adapters::kb::env_parse::{
    is_valid_kb_order_no, kb_ledger_date, normalize_kb_symbol, validate_header_ip,
    validate_header_mac, validate_order_date,
};
