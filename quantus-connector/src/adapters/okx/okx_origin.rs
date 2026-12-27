//! OKX origin allowlist: loopback/mock always, the official host only for simulated-trading reads.
use crate::{
    adapters::okx_order::OkxOrderError, mock_origin::is_allowed_mock_origin, ConnectorError,
};

/// Official OKX origin. Demo reads are sent here with `x-simulated-trading: 1`.
const OKX_DEMO_ORIGIN: &str = "https://www.okx.com";

/// Returns `Ok(true)` for the official host (opt-in only) and `Ok(false)` for loopback/mock.
pub(crate) fn require_allowed_okx_read_origin(
    origin: &str,
    allow_official_demo_host: bool,
) -> Result<bool, ConnectorError> {
    if is_allowed_mock_origin(origin) {
        return Ok(false);
    }
    if allow_official_demo_host && matches_exact_https_origin(origin, OKX_DEMO_ORIGIN) {
        return Ok(true);
    }
    Err(ConnectorError::unsupported("okx_origin_not_allowed"))
}

/// Order clients may only reach loopback/mock origins.
pub(crate) fn require_okx_mock_origin_for_write(origin: &str) -> Result<(), OkxOrderError> {
    if is_allowed_mock_origin(origin) {
        return Ok(());
    }
    Err(OkxOrderError::InvalidConfig {
        reason: "okx_order_origin_not_allowed".to_owned(),
    })
}

fn matches_exact_https_origin(candidate: &str, pinned: &str) -> bool {
    let trimmed = candidate.strip_suffix('/').unwrap_or(candidate);
    let Some(cand_authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    let Some(pin_authority) = pinned.strip_prefix("https://") else {
        return false;
    };
    if cand_authority
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\'))
    {
        return false;
    }
    cand_authority.eq_ignore_ascii_case(pin_authority)
}

#[cfg(test)]
mod tests {
    use super::{require_allowed_okx_read_origin, require_okx_mock_origin_for_write};

    #[test]
    fn official_host_needs_opt_in_and_is_never_writable() {
        let official = "https://www.okx.com";
        assert!(require_allowed_okx_read_origin(official, false).is_err());
        assert_eq!(require_allowed_okx_read_origin(official, true), Ok(true));
        assert!(require_okx_mock_origin_for_write(official).is_err());
        for lookalike in [
            "http://www.okx.com",
            "https://www.okx.com.evil.example",
            "https://user:@www.okx.com",
            "https://www.okx.com/path",
        ] {
            assert!(require_allowed_okx_read_origin(lookalike, true).is_err());
        }
    }
}
