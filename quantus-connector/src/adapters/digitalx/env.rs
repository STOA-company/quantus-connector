//! DigitalX Open API v2 origin allowlist and shared origin/base-path validation helpers.
use crate::core::ConnectorError;

/// Official DigitalX Open API v2 HTTPS origin (formerly Korbit).
pub const DIGITALX_PROD_BASE_URL: &str = "https://api.digitalx.miraeasset.com";

const APPROVED_DIGITALX_EXTERNAL_READ_AUTHORITIES: [&str; 1] = ["api.digitalx.miraeasset.com"];

/// Splits `base_url` into `(origin, base_path)` rejecting control chars, userinfo, query, fragment.
pub(crate) fn split_origin_and_base_path(
    base_url: &str,
    allowed_base_paths: &[&str],
    err_code: &str,
) -> Result<(String, String), ConnectorError> {
    let trimmed = base_url.trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(ConnectorError::invalid_config(err_code));
    };
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")) {
        return Err(ConnectorError::invalid_config(err_code));
    }
    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'?' | b'#' | b'@' | b'\\'))
    {
        return Err(ConnectorError::invalid_config(err_code));
    }
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => {
            let auth = rest
                .get(..idx)
                .ok_or_else(|| ConnectorError::invalid_config(err_code))?;
            let path = rest
                .get(idx..)
                .ok_or_else(|| ConnectorError::invalid_config(err_code))?;
            (auth, path)
        }
        None => (rest, ""),
    };
    if authority.is_empty() || !allowed_base_paths.contains(&base_path) {
        return Err(ConnectorError::invalid_config(err_code));
    }
    Ok((
        format!("{}://{authority}", scheme.to_ascii_lowercase()),
        base_path.to_owned(),
    ))
}

/// Returns `true` strictly when `origin` targets an allowlisted non-production host
/// (`127.0.0.1`, `localhost`, `[::1]`, or `*.mock.invalid`, without trailing `.`).
pub(crate) fn is_allowed_loopback_or_mock_origin(origin: &str) -> bool {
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
    !prefix.is_empty() && prefix.split('.').all(is_valid_dns_label)
}

fn is_valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

pub(crate) fn is_approved_https_authority(origin: &str, allowed: &[&str]) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    allowed
        .iter()
        .any(|host| authority.eq_ignore_ascii_case(host))
}

/// Validates a DigitalX mock/loopback origin (used unconditionally for writes and default reads).
pub fn digitalx_is_allowed_mock_origin(origin: &str) -> bool {
    is_allowed_loopback_or_mock_origin(origin)
}

pub(crate) fn require_allowed_digitalx_write_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_loopback_or_mock_origin(origin) {
        return Err(ConnectorError::invalid_config(
            "digitalx_forbidden_origin_host",
        ));
    }
    Ok(())
}

pub(crate) fn require_allowed_digitalx_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts
        && is_approved_https_authority(origin, &APPROVED_DIGITALX_EXTERNAL_READ_AUTHORITIES)
    {
        return Ok(());
    }
    require_allowed_digitalx_write_origin(origin)
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}
