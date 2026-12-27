//! Shared argument, URL host, and settlement parsing helpers for `GrvtTerminalMcpServer`.
use serde_json::{Map, Value};

use crate::{
    adapters::grvt::{
        builder_terminal::GrvtBuilderMarketKind,
        builder_terminal_settlement::{summarize_grvt_daily_settlement, GrvtFillFeeRecord},
        env::{grvt_normalize_address, GrvtEnv},
        http::{is_grvt_loopback_origin, GrvtEndpointOverrides},
    },
    mcp::protocol::McpRpcError,
};

pub(crate) fn parse_optional_settlement(
    args: &Map<String, Value>,
    market_kind: GrvtBuilderMarketKind,
) -> Result<Value, McpRpcError> {
    let Some(raw_fills) = args.get("fills") else {
        return Ok(Value::Null);
    };
    if raw_fills.is_null() {
        return Ok(Value::Null);
    }
    let rows = raw_fills
        .as_array()
        .ok_or_else(|| McpRpcError::invalid_params("invalid_grvt_fills_payload"))?;
    let mut fills = Vec::with_capacity(rows.len());
    for row in rows {
        fills.push(
            GrvtFillFeeRecord::from_json_value(row)
                .map_err(|_| McpRpcError::invalid_params("invalid_grvt_fills_payload"))?,
        );
    }
    let date = match args.get("settled_date_utc").and_then(Value::as_str) {
        Some(d) => d.to_owned(),
        None => match fills.first() {
            Some(first) => first.settled_date_utc.clone(),
            None => return Ok(Value::Null),
        },
    };
    let summary = summarize_grvt_daily_settlement(&date, market_kind, &fills)
        .map_err(|_| McpRpcError::invalid_params("invalid_grvt_settlement_summary"))?;
    Ok(summary.to_json_value())
}

pub(crate) fn parse_preview_env(raw: &str) -> Result<GrvtEnv, McpRpcError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "testnet" => Ok(GrvtEnv::Testnet),
        "prod" | "mainnet" => Ok(GrvtEnv::Prod),
        _ => Err(McpRpcError::invalid_params("invalid_grvt_env")),
    }
}

pub(crate) fn origin_from_url_checked(raw: &str) -> Result<String, McpRpcError> {
    let (scheme, authority) = split_url_authority(raw)?;
    reject_prod_host(raw)?;
    let origin = format!("{}://{authority}", scheme.to_ascii_lowercase());
    if !is_grvt_loopback_origin(&origin) {
        return Err(McpRpcError::policy_rejected(
            "grvt_non_loopback_host_forbidden",
        ));
    }
    Ok(origin)
}

pub(crate) fn validate_all_overrides(ov: &GrvtEndpointOverrides) -> Result<(), McpRpcError> {
    for origin in [&ov.edge, &ov.trades, &ov.market_data] {
        drop(origin_from_url_checked(origin)?);
    }
    Ok(())
}

pub(crate) fn require_pinned_origin_match(
    requested_raw: &str,
    pinned_origin: &str,
) -> Result<(), McpRpcError> {
    let requested = origin_from_url_checked(requested_raw)?;
    let pinned = origin_from_url_checked(pinned_origin)?;
    if requested != pinned {
        return Err(McpRpcError::policy_rejected("grvt_target_url_mismatch"));
    }
    Ok(())
}

pub(crate) fn reject_prod_host(raw: &str) -> Result<(), McpRpcError> {
    let (_scheme, authority) = split_url_authority(raw)?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    if host.is_empty() {
        return Err(McpRpcError::invalid_params("grvt_invalid_target_url"));
    }
    if GrvtEnv::Prod.allows_host(host) {
        return Err(McpRpcError::policy_rejected("grvt_prod_host_forbidden"));
    }
    Ok(())
}

fn split_url_authority(raw: &str) -> Result<(&str, &str), McpRpcError> {
    let (scheme, rest) = raw
        .trim()
        .split_once("://")
        .ok_or_else(|| McpRpcError::invalid_params("grvt_invalid_target_url"))?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return Err(McpRpcError::invalid_params("grvt_invalid_target_url"));
    }
    Ok((scheme, rest.split('/').next().unwrap_or_default()))
}

pub(crate) fn require_nonzero_addr(raw: &str) -> Result<String, McpRpcError> {
    grvt_normalize_address(raw)
        .filter(|s| s.trim_start_matches("0x").bytes().any(|b| b != b'0'))
        .ok_or_else(|| McpRpcError::invalid_params("invalid_grvt_authorization_address"))
}

pub(crate) fn required_str<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<&'a str, McpRpcError> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| McpRpcError::invalid_params(format!("missing_or_invalid_{key}")))
}

pub(crate) fn required_i64(obj: &Map<String, Value>, key: &str) -> Result<i64, McpRpcError> {
    obj.get(key)
        .and_then(Value::as_i64)
        .ok_or_else(|| McpRpcError::invalid_params(format!("missing_or_invalid_{key}")))
}

pub(crate) fn required_u64(obj: &Map<String, Value>, key: &str) -> Result<u64, McpRpcError> {
    obj.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| McpRpcError::invalid_params(format!("missing_or_invalid_{key}")))
}
