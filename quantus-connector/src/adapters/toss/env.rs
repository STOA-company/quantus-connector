//! Toss Securities environment matrix, 5-layer live-mode kill switch, and symbol/lock validators.
use crate::core::{ConnectorError, Market, Mode};

/// Supported Toss Securities execution environments (`Prod` is unconditionally blocked).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TossEnv {
    Mock,
    Prod,
}

impl TossEnv {
    /// Canonical environment name (`"mock"` or `"prod"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mock => "mock",
            Self::Prod => "prod",
        }
    }

    /// Maps an execution [`Mode`] to a non-live Toss environment, strictly blocking [`Mode::Live`].
    pub fn from_non_live_mode(mode: Mode) -> Result<Self, &'static str> {
        match mode {
            Mode::Live => Err("toss_live_mode_forbidden"),
            Mode::Demo | Mode::Paper => Ok(Self::Mock),
        }
    }
}

/// Rejects `TossEnv::Prod` at construction layers (HTTP client, adapter, order client).
pub(crate) fn reject_toss_prod_env(env: TossEnv) -> Result<(), ConnectorError> {
    if env != TossEnv::Mock {
        return Err(ConnectorError::invalid_config("toss_live_mode_forbidden"));
    }
    Ok(())
}

/// Returns `true` strictly when `origin` targets an allowlisted mock host
/// (`127.0.0.1`, `localhost`, `[::1]`, or `*.mock.invalid`, without trailing `.`).
pub(crate) fn is_allowed_toss_mock_origin(origin: &str) -> bool {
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

/// Enforces the strict `TossEnv::Mock` origin host allowlist before any HTTP I/O.
pub(crate) fn require_allowed_toss_mock_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_toss_mock_origin(origin) {
        return Err(ConnectorError::invalid_config("toss_forbidden_origin_host"));
    }
    Ok(())
}

/// Returns `true` strictly for the pinned official Toss HTTPS origin (`https://openapi.tossinvest.com`).
pub(crate) fn is_approved_toss_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    authority.eq_ignore_ascii_case("openapi.tossinvest.com")
}

/// Enforces the read-only Toss origin allowlist, honoring external HTTPS opt-in under `TossEnv::Mock`.
pub(crate) fn require_allowed_toss_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_toss_external_read_origin(origin) {
        return Ok(());
    }
    require_allowed_toss_mock_origin(origin)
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

/// Rejects [`Mode::Live`] or any non-mock Toss environment at send and scope layers.
pub(crate) fn reject_toss_live_mode(mode: Mode, env: TossEnv) -> Result<(), ConnectorError> {
    let mode_env = TossEnv::from_non_live_mode(mode).map_err(ConnectorError::unsupported)?;
    if env != TossEnv::Mock || mode_env != env {
        return Err(ConnectorError::unsupported("toss_live_mode_forbidden"));
    }
    Ok(())
}

/// Validates that `account_seq` is a strictly positive integer (`> 0`).
pub fn toss_validate_account_seq(account_seq: u64) -> Result<u64, ConnectorError> {
    if account_seq == 0 {
        return Err(ConnectorError::invalid_config("toss_invalid_account_seq"));
    }
    Ok(account_seq)
}

/// Validates a KRX 6-digit numeric equity symbol (e.g. `"005930"`).
pub fn toss_is_valid_kr_symbol(symbol: &str) -> bool {
    symbol.len() == 6 && symbol.bytes().all(|b| b.is_ascii_digit())
}

/// Validates a US equity ticker matching `[A-Z][A-Z0-9.]{0,9}` (1 to 10 characters).
pub fn toss_is_valid_us_symbol(symbol: &str) -> bool {
    let bytes = symbol.as_bytes();
    if bytes.len() > 10 {
        return false;
    }
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    rest.iter()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'.')
}

/// Validates a Toss equity symbol strictly against the target [`Market`].
pub(crate) fn validate_toss_symbol(market: Market, raw: &str) -> Result<String, ConnectorError> {
    match market {
        Market::Kr => {
            if !toss_is_valid_kr_symbol(raw) {
                return Err(ConnectorError::unsupported("toss_invalid_kr_symbol"));
            }
            Ok(raw.to_owned())
        }
        Market::Us => {
            if !toss_is_valid_us_symbol(raw) {
                return Err(ConnectorError::unsupported("toss_invalid_us_symbol"));
            }
            Ok(raw.to_owned())
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

/// Enforces the default US pilot lock (`allow_us_pilot == false` blocks all US reads and writes).
pub(crate) fn validate_toss_market_locks(
    market: Market,
    allow_us_pilot: bool,
) -> Result<(), ConnectorError> {
    match market {
        Market::Kr => Ok(()),
        Market::Us => {
            if !allow_us_pilot {
                return Err(ConnectorError::unsupported("toss_us_pilot_disabled"));
            }
            Ok(())
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) fn market_currency_str(market: Market) -> Result<&'static str, ConnectorError> {
    match market {
        Market::Kr => Ok("KRW"),
        Market::Us => Ok("USD"),
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) fn market_country_str(market: Market) -> Result<&'static str, ConnectorError> {
    match market {
        Market::Kr => Ok("KR"),
        Market::Us => Ok("US"),
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}
