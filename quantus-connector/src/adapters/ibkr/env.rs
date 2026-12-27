//! IBKR Client Portal Web API origin allowlist and strict read-only write-blocking guard.
use crate::{
    adapters::digitalx::env::{
        is_allowed_loopback_or_mock_origin, is_approved_https_authority, split_origin_and_base_path,
    },
    core::{ConnectorError, Mode},
};

/// Official IBKR Client Portal Gateway (local loopback) base URL from OpenAPI 2.41.0.
pub const IBKR_GATEWAY_BASE_URL: &str = "https://localhost:5000/v1/api";
/// Official IBKR Production Client Portal Web API base URL from OpenAPI 2.41.0.
pub const IBKR_PROD_BASE_URL: &str = "https://api.ibkr.com/v1/api";
/// Official IBKR Sandbox Client Portal Web API base URL from OpenAPI 2.41.0.
pub const IBKR_SANDBOX_BASE_URL: &str = "https://qa.interactivebrokers.com/v1/api";

const APPROVED_IBKR_EXTERNAL_READ_AUTHORITIES: [&str; 2] =
    ["api.ibkr.com", "qa.interactivebrokers.com"];
const ALLOWED_IBKR_BASE_PATHS: [&str; 2] = ["", "/v1/api"];

pub(crate) fn parse_and_validate_ibkr_read_base(
    base_url: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(String, String), ConnectorError> {
    let (origin, base_path) =
        split_origin_and_base_path(base_url, &ALLOWED_IBKR_BASE_PATHS, "ibkr_invalid_base_url")?;
    if allow_approved_external_read_hosts
        && is_approved_https_authority(&origin, &APPROVED_IBKR_EXTERNAL_READ_AUTHORITIES)
    {
        return Ok((origin, base_path));
    }
    if !is_allowed_loopback_or_mock_origin(&origin) {
        return Err(ConnectorError::invalid_config("ibkr_forbidden_origin_host"));
    }
    Ok((origin, base_path))
}

pub(crate) fn reject_ibkr_live_mode(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::write_disabled("ibkr_live_mode_forbidden"));
    }
    Ok(())
}

/// Fail-closed stub proving IBKR write/order execution is strictly absent and blocked.
///
/// This adapter reads options data only and contains no TWS transport.
pub fn ibkr_write_blocked() -> ConnectorError {
    ConnectorError::write_disabled("ibkr_write_disabled_readonly_options_and_no_tws_sdk")
}
