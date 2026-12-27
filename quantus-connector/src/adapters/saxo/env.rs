//! Saxo OpenAPI origin/gateway allowlist and documented unverified assumptions.
use crate::{
    adapters::digitalx::env::{
        is_allowed_loopback_or_mock_origin, is_approved_https_authority, split_origin_and_base_path,
    },
    core::{ConnectorError, Mode},
};

pub const SAXO_SIM_BASE_URL: &str = "https://gateway.saxobank.com/sim/openapi";
pub const SAXO_LIVE_BASE_URL: &str = "https://gateway.saxobank.com/openapi";
pub const SAXO_SIM_TOKEN_URL: &str = "https://sim.logonvalidation.net/token";
pub const SAXO_LIVE_TOKEN_URL: &str = "https://live.logonvalidation.net/token";

const APPROVED_SAXO_GATEWAY_HOSTS: [&str; 1] = ["gateway.saxobank.com"];
const APPROVED_SAXO_SIM_TOKEN_HOSTS: [&str; 1] = ["sim.logonvalidation.net"];
const APPROVED_SAXO_LIVE_TOKEN_HOSTS: [&str; 1] = ["live.logonvalidation.net"];
const ALLOWED_GATEWAY_PATHS: [&str; 3] = ["", "/sim/openapi", "/openapi"];
const ALLOWED_TOKEN_PATHS: [&str; 4] = [
    "/token",
    "/sim/openapi/token",
    "/openapi/token",
    "/oauth/token",
];

/// Exact 14 public-doc assumptions unsettled prior to live SIM walk.
pub const SAXO_UNVERIFIED_ASSUMPTIONS: [&str; 14] = [
    "StopLimit: OrderPrice = limit price, StopLimitPrice = stop trigger; Stop: OrderPrice = stop trigger",
    "OrderDuration.DurationType names: DayOrder GoodTillCancel GoodTillDate(+ExpirationDateTime) ImmediateOrCancel FillOrKill",
    "GET /port/v1/orders/me?Status=All may omit filled/cancelled orders: listed row decides, absence requires last activity",
    "202 with OrderId and no ErrorInfo reads as accepted (202 with TradeNotCompleted ErrorInfo stays unknown)",
    "Amend reads FilledAmount before PATCH; a fill racing between read and PATCH grows total by that fill",
    "PATCH Amount = new TOTAL order amount (filled + remaining)",
    "PATCH carries the order's existing OrderDuration unless request names one",
    "Cancel acknowledged + order absent from /port/v1/orders/me is NOT proof; closed only by /cs/v1/audit/orderactivities EntryType=Last",
    "Order activity row: FinalFill/Cancelled/Expired + SubStatus Confirmed is final; missing FilledAmount on cancel stays unknown",
    "Token host sim.logonvalidation.net / live.logonvalidation.net (loopback mock serves /token on gateway base)",
    "Account identifier holds opaque Saxo AccountKey, not AccountId",
    "Balance.position_value = max(TotalValue - CashBalance, 0)",
    "Short positions (negative PositionBase.Amount) are refused",
    "Instrument (Uic, AssetType) comes from injected symbol_map; /ref/v1/instruments lookup is not built",
];

pub(crate) fn parse_saxo_read_base(
    mode: Mode,
    base_url: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(String, String), ConnectorError> {
    reject_saxo_live_mode(mode)?;
    let (origin, path) =
        split_origin_and_base_path(base_url, &ALLOWED_GATEWAY_PATHS, "saxo_invalid_base_url")?;
    if allow_approved_external_read_hosts
        && is_approved_https_authority(&origin, &APPROVED_SAXO_GATEWAY_HOSTS)
        && (path == "/sim/openapi" || path == "/openapi")
    {
        return Ok((origin, path));
    }
    if !is_allowed_loopback_or_mock_origin(&origin) {
        return Err(ConnectorError::invalid_config("saxo_forbidden_origin_host"));
    }
    Ok((origin, path))
}

pub(crate) fn parse_saxo_write_base(
    mode: Mode,
    base_url: &str,
) -> Result<(String, String), ConnectorError> {
    reject_saxo_live_mode(mode)?;
    let (origin, path) =
        split_origin_and_base_path(base_url, &ALLOWED_GATEWAY_PATHS, "saxo_invalid_base_url")?;
    if !is_allowed_loopback_or_mock_origin(&origin) {
        return Err(ConnectorError::invalid_config("saxo_forbidden_origin_host"));
    }
    Ok((origin, path))
}

pub(crate) fn parse_saxo_token_url(
    token_url: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(String, String), ConnectorError> {
    let (origin, path) =
        split_origin_and_base_path(token_url, &ALLOWED_TOKEN_PATHS, "saxo_invalid_token_url")?;
    if allow_approved_external_read_hosts
        && path == "/token"
        && (is_approved_https_authority(&origin, &APPROVED_SAXO_SIM_TOKEN_HOSTS)
            || is_approved_https_authority(&origin, &APPROVED_SAXO_LIVE_TOKEN_HOSTS))
    {
        return Ok((origin, path));
    }
    if !is_allowed_loopback_or_mock_origin(&origin) {
        return Err(ConnectorError::invalid_config(
            "saxo_forbidden_token_origin_host",
        ));
    }
    Ok((origin, path))
}

pub(crate) fn reject_saxo_live_mode(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::write_disabled("saxo_live_mode_forbidden"));
    }
    Ok(())
}

pub(crate) fn reject_saxo_paper_network(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Paper {
        return Err(ConnectorError::unsupported(
            "saxo_paper_mode_never_calls_gateway",
        ));
    }
    Ok(())
}

pub(crate) fn require_saxo_loopback_origin(
    origin: &str,
    reason: &'static str,
) -> Result<(), ConnectorError> {
    if !is_allowed_loopback_or_mock_origin(origin) {
        return Err(ConnectorError::unsupported(reason));
    }
    Ok(())
}
