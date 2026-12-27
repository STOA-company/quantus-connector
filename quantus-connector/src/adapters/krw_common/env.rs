//! Strict origin allowlist and fail-closed `Mode::Live` guard for KRW spot adapters.
//!
//! Write clients unconditionally accept ONLY loopback / mock hosts (`127.0.0.1`, `localhost`,
//! `[::1]`, `*.mock.invalid`) and reject `Mode::Live`.
//! Read-only clients also default to loopback / mock hosts and require explicit opt-in to reach
//! their single pinned official HTTPS authority.
use crate::{
    adapters::krw_common::{KrwScope, KrwVenue},
    core::{is_safe_identifier, ConnectorError, Market, Mode, Product},
};

/// Returns `true` strictly when `origin` targets an allowlisted non-production host
/// (`127.0.0.1`, `localhost`, `[::1]`, or `*.mock.invalid`, without trailing `.`).
pub fn is_allowed_krw_mock_origin(origin: &str) -> bool {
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
    is_mock_suffix_host(&lower)
}

fn is_mock_suffix_host(lower: &str) -> bool {
    let Some(prefix) = lower.strip_suffix(".mock.invalid") else {
        return false;
    };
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

/// Returns `true` strictly for the single pinned official HTTPS host of `venue` (no plain HTTP,
/// no custom port, no cross-venue host).
pub fn is_approved_krw_external_read_origin(venue: KrwVenue, origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    authority.eq_ignore_ascii_case(venue.official_https_authority())
}

pub(crate) fn require_allowed_krw_write_origin(
    venue: KrwVenue,
    origin: &str,
) -> Result<(), ConnectorError> {
    if !is_allowed_krw_mock_origin(origin) {
        return Err(ConnectorError::write_disabled(format!(
            "{}_forbidden_write_origin_host",
            venue.as_wire_str()
        )));
    }
    Ok(())
}

pub(crate) fn require_allowed_krw_read_origin(
    venue: KrwVenue,
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_krw_external_read_origin(venue, origin) {
        return Ok(());
    }
    if !is_allowed_krw_mock_origin(origin) {
        return Err(ConnectorError::invalid_config(format!(
            "{}_forbidden_origin_host",
            venue.as_wire_str()
        )));
    }
    Ok(())
}

/// Fail-closed check blocking `Mode::Live` everywhere in unapproved stages.
pub(crate) fn reject_live_mode(venue: KrwVenue, mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::write_disabled(format!(
            "{}_live_mode_forbidden",
            venue.as_wire_str()
        )));
    }
    Ok(())
}

/// Validates a read-only [`KrwScope`]: exact venue, `Market::Crypto`, `Product::Spot`,
/// non-`Live` mode, and safe `account_ref` / `request_id`.
pub(crate) fn validate_krw_read_scope(
    expected_venue: KrwVenue,
    scope: &KrwScope,
) -> Result<(), ConnectorError> {
    reject_live_mode(expected_venue, scope.mode)?;
    if scope.venue != expected_venue {
        return Err(ConnectorError::unsupported(format!(
            "{}_scope_venue_mismatch",
            expected_venue.as_wire_str()
        )));
    }
    if scope.market != Market::Crypto {
        return Err(ConnectorError::unsupported(format!(
            "{}_unsupported_market",
            expected_venue.as_wire_str()
        )));
    }
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported(format!(
            "{}_spot_only",
            expected_venue.as_wire_str()
        )));
    }
    if !is_safe_identifier(&scope.account_ref) {
        return Err(ConnectorError::invalid_config(format!(
            "{}_invalid_account_ref",
            expected_venue.as_wire_str()
        )));
    }
    if !is_safe_identifier(&scope.request_id) {
        return Err(ConnectorError::invalid_config(format!(
            "{}_invalid_request_id",
            expected_venue.as_wire_str()
        )));
    }
    Ok(())
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}
