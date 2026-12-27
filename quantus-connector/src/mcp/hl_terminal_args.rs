//! Strict JSON argument parsers for the 3 Hyperliquid terminal MCP tools.
use serde_json::{json, Map, Value};

use crate::{
    adapters::hyperliquid::{
        builder_terminal::HlBuilderMarketKind,
        env::{HlBuilderConfig, HlEnv},
        order_wire::{
            hl_build_order_action, HlGrouping, HlOrderTypeSpec, HlOrderWire, HlTimeInForce,
        },
        signing::HlSignature,
        sub_builder::{HlSubBuilderRouteConfig, HlSubBuilderSlot},
    },
    core::parse_strict_decimal,
    mcp::protocol::McpRpcError,
};

pub(crate) fn build_order_wire_from_args(
    args: &Map<String, Value>,
) -> Result<HlOrderWire, McpRpcError> {
    let asset =
        opt_u32(args, "asset")?.ok_or_else(|| McpRpcError::invalid_params("hl_missing_asset"))?;
    let is_buy = args
        .get("is_buy")
        .and_then(Value::as_bool)
        .ok_or_else(|| McpRpcError::invalid_params("hl_missing_is_buy"))?;
    let px_raw = opt_str(args, "limit_px")?
        .ok_or_else(|| McpRpcError::invalid_params("hl_missing_limit_px"))?;
    let sz_raw =
        opt_str(args, "size")?.ok_or_else(|| McpRpcError::invalid_params("hl_missing_size"))?;
    let px = parse_strict_decimal(px_raw)
        .ok_or_else(|| McpRpcError::invalid_params("hl_invalid_limit_px"))?;
    let sz = parse_strict_decimal(sz_raw)
        .ok_or_else(|| McpRpcError::invalid_params("hl_invalid_size"))?;
    let reduce_only = opt_bool(args, "reduce_only")?.unwrap_or(false);
    let tif = match opt_str(args, "tif")?.unwrap_or("Gtc") {
        "Alo" => HlTimeInForce::Alo,
        "Ioc" => HlTimeInForce::Ioc,
        "Gtc" => HlTimeInForce::Gtc,
        _ => return Err(McpRpcError::invalid_params("hl_invalid_tif")),
    };
    let cloid = opt_str(args, "cloid")?;
    HlOrderWire::build(
        asset,
        is_buy,
        px,
        sz,
        reduce_only,
        HlOrderTypeSpec::Limit { tif },
        cloid,
    )
    .map_err(|e| McpRpcError::invalid_params(e.reason))
}

pub(crate) fn parse_optional_order_builder(
    args: &Map<String, Value>,
) -> Result<(Option<HlBuilderConfig>, Value), McpRpcError> {
    let builder_raw = opt_str(args, "builder_address")?.filter(|s| !s.trim().is_empty());
    let fee_opt = opt_u32(args, "fee_tenths_bp")?;
    let max_fee_opt = opt_u32(args, "max_fee_tenths_bp")?;
    let subs_val = args.get("sub_builders").filter(|v| !v.is_null());
    if builder_raw.is_none() && fee_opt.is_none() && max_fee_opt.is_none() && subs_val.is_none() {
        return Ok((None, json!([])));
    }
    let Some(addr_raw) = builder_raw else {
        return Err(McpRpcError::invalid_params("hl_builder_env_partial_config"));
    };
    let slots = match subs_val {
        Some(raw_subs) => parse_sub_builder_slots(raw_subs)?,
        None => Vec::new(),
    };
    let fee =
        fee_opt.ok_or_else(|| McpRpcError::invalid_params("hl_builder_env_partial_config"))?;
    let max_fee = max_fee_opt.unwrap_or(fee);
    let hook =
        HlSubBuilderRouteConfig::new(HlBuilderMarketKind::Perp, addr_raw, fee, max_fee, slots)
            .and_then(|route| route.build_order_hook(HlEnv::Testnet, None))
            .map_err(|e| McpRpcError::invalid_params(e.reason))?;
    let allocs = hook.allocations.iter().map(|a| {
        json!({
            "slot_index": a.slot_index,
            "address": a.address,
            "label": a.label,
            "share": a.share,
            "derived_fee_tenths_bp": a.derived_fee_tenths_bp.to_string(),
        })
    });
    let allocs = Value::Array(allocs.collect());
    Ok((Some(hook.builder_config), allocs))
}

pub(crate) fn build_order_action_checked(
    wire: HlOrderWire,
    builder: Option<&HlBuilderConfig>,
) -> Result<
    (
        crate::adapters::hyperliquid::signing_msgpack::HlMsgpackValue,
        Value,
    ),
    McpRpcError,
> {
    hl_build_order_action(&[wire], HlGrouping::Na, builder)
        .map_err(|e| McpRpcError::invalid_params(e.reason))
}

/// Parses `[{ address, share, label? }]`; `share` is in units of 0.001% of the total builder fee.
pub(crate) fn parse_sub_builder_slots(raw: &Value) -> Result<Vec<HlSubBuilderSlot>, McpRpcError> {
    let Some(items) = raw.as_array() else {
        return Err(McpRpcError::invalid_params("hl_sub_builders_must_be_array"));
    };
    let mut slots = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(McpRpcError::invalid_params("hl_sub_builder_not_object"));
        };
        let addr = opt_str(obj, "address")?
            .ok_or_else(|| McpRpcError::invalid_params("hl_sub_builder_missing_address"))?;
        if obj.contains_key("fee_tenths_bp") {
            return Err(McpRpcError::invalid_params(
                "hl_sub_builder_absolute_fee_unsupported_use_share",
            ));
        }
        if obj
            .keys()
            .any(|k| !matches!(k.as_str(), "address" | "share" | "label"))
        {
            return Err(McpRpcError::invalid_params("hl_sub_builder_unknown_field"));
        }
        let share = opt_u32(obj, "share")?
            .ok_or_else(|| McpRpcError::invalid_params("hl_sub_builder_missing_share"))?;
        let label = opt_str(obj, "label")?;
        slots.push(
            HlSubBuilderSlot::new(addr, share, label)
                .map_err(|e| McpRpcError::invalid_params(e.reason))?,
        );
    }
    Ok(slots)
}

pub(crate) fn parse_signature_arg(raw: Option<&Value>) -> Result<HlSignature, McpRpcError> {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return Err(McpRpcError::invalid_params("hl_order_missing_signature"));
    };
    let r = opt_str(obj, "r")?.ok_or_else(|| McpRpcError::invalid_params("hl_invalid_sig_r"))?;
    let s = opt_str(obj, "s")?.ok_or_else(|| McpRpcError::invalid_params("hl_invalid_sig_s"))?;
    let v = opt_u64(obj, "v")?.ok_or_else(|| McpRpcError::invalid_params("hl_invalid_sig_v"))?;
    let v_u8 = u8::try_from(v).map_err(|_| McpRpcError::invalid_params("hl_invalid_sig_v"))?;
    if !matches!(v_u8, 27 | 28) || !is_hex_32(r) || !is_hex_32(s) {
        return Err(McpRpcError::invalid_params("hl_invalid_signature_shape"));
    }
    Ok(HlSignature {
        r: r.to_ascii_lowercase(),
        s: s.to_ascii_lowercase(),
        v: v_u8,
    })
}

pub(crate) fn parse_env_arg(raw: Option<&str>) -> Result<HlEnv, McpRpcError> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("testnet") => Ok(HlEnv::Testnet),
        Some("mainnet") => Ok(HlEnv::Mainnet),
        Some(_) => Err(McpRpcError::invalid_params("hl_invalid_env")),
    }
}

pub(crate) fn opt_str<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, McpRpcError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(McpRpcError::invalid_params(format!("hl_invalid_{key}"))),
    }
}

pub(crate) fn opt_bool(obj: &Map<String, Value>, key: &str) -> Result<Option<bool>, McpRpcError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(McpRpcError::invalid_params(format!("hl_invalid_{key}"))),
    }
}

pub(crate) fn opt_u64(obj: &Map<String, Value>, key: &str) -> Result<Option<u64>, McpRpcError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| McpRpcError::invalid_params(format!("hl_invalid_{key}"))),
        Some(_) => Err(McpRpcError::invalid_params(format!("hl_invalid_{key}"))),
    }
}

pub(crate) fn opt_u32(obj: &Map<String, Value>, key: &str) -> Result<Option<u32>, McpRpcError> {
    let Some(v) = opt_u64(obj, key)? else {
        return Ok(None);
    };
    u32::try_from(v)
        .map(Some)
        .map_err(|_| McpRpcError::invalid_params(format!("hl_invalid_{key}")))
}

fn is_hex_32(raw: &str) -> bool {
    raw.strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .is_some_and(|b| b.len() == 64 && b.bytes().all(|c| c.is_ascii_hexdigit()))
}
