//! Bitget V2/V3 origin allowlist separating strict mock/loopback defaults from approved readonly hosts.
use crate::{core::ConnectorError, mock_origin::is_allowed_mock_origin};

const APPROVED_BITGET_EXTERNAL_READ_AUTHORITIES: [&str; 1] = ["api.bitget.com"];

/// Returns `true` strictly for pinned official Bitget HTTPS hosts approved for `Broker<ReadOnly>`.
pub(crate) fn is_approved_bitget_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    APPROVED_BITGET_EXTERNAL_READ_AUTHORITIES
        .iter()
        .any(|allowed| authority.eq_ignore_ascii_case(allowed))
}

pub(crate) fn require_allowed_bitget_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_mock_origin(origin) {
        return Err(ConnectorError::invalid_config(
            "bitget_forbidden_origin_host",
        ));
    }
    Ok(())
}

pub(crate) fn require_allowed_bitget_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_bitget_external_read_origin(origin) {
        return Ok(());
    }
    require_allowed_bitget_origin(origin)
}
