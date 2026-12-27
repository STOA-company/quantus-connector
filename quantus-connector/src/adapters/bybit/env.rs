//! Bybit V5 origin allowlist separating strict mock/loopback defaults from approved readonly hosts.
use crate::core::ConnectorError;

const APPROVED_BYBIT_EXTERNAL_READ_AUTHORITIES: [&str; 3] = [
    "api-testnet.bybit.com",
    "api-demo.bybit.com",
    "api.bybit.com",
];

/// Returns `true` strictly when `origin` targets an allowlisted non-production host
/// (`127.0.0.1`, `localhost`, `[::1]`, or `*.mock.invalid`, without trailing `.`).
pub(crate) fn is_allowed_bybit_mock_origin(origin: &str) -> bool {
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

/// Returns `true` strictly for pinned official Bybit HTTPS hosts approved for `Broker<ReadOnly>`.
pub(crate) fn is_approved_bybit_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    APPROVED_BYBIT_EXTERNAL_READ_AUTHORITIES
        .iter()
        .any(|allowed| authority.eq_ignore_ascii_case(allowed))
}

pub(crate) fn require_allowed_bybit_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_bybit_mock_origin(origin) {
        return Err(ConnectorError::invalid_config(
            "bybit_forbidden_origin_host",
        ));
    }
    Ok(())
}

pub(crate) fn require_allowed_bybit_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_bybit_external_read_origin(origin) {
        return Ok(());
    }
    require_allowed_bybit_origin(origin)
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}
