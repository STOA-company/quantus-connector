//! Request dispatchers for the 3 Hyperliquid terminal MCP tools.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::hyperliquid::{
        builder_terminal::{
            hl_build_approve_builder_fee_payload, hl_format_builder_fee_rate, HlBuilderMarketKind,
        },
        env::{hl_normalize_coin, HlEnv, HL_DEFAULT_COINS},
        exchange_wire::hl_build_exchange_envelope,
        http::{
            hl_guard_l1_action, AuthorizedHlExchangeDispatch, HlTransportError,
            HL_FORBIDDEN_EXCHANGE_ACTIONS,
        },
        signing_eip712::{hl_action_hash, hl_phantom_agent_digest},
        sub_builder::{HlSubBuilderRouteConfig, HL_SUB_BUILDER_SHARE_SCALE},
    },
    core::{Market, Mode, Product, Scope, Venue},
    mcp::{
        hl_terminal::{extract_origin_host, origin_matches_mainnet_host, HlTerminalMcpServer},
        hl_terminal_args::{
            build_order_action_checked, build_order_wire_from_args, opt_bool, opt_str, opt_u32,
            opt_u64, parse_env_arg, parse_optional_order_builder, parse_signature_arg,
            parse_sub_builder_slots,
        },
        protocol::{format_utc_instant, tool_error_result, tool_ok_result, McpRpcError},
    },
};

pub(crate) async fn dispatch_hl_terminal_tool<C: Clock + ?Sized>(
    server: &HlTerminalMcpServer,
    params: Option<&Value>,
    clock: &C,
    deadline: Deadline,
) -> Result<Value, McpRpcError> {
    let Some(obj) = params.and_then(Value::as_object) else {
        return Err(McpRpcError::invalid_params("mcp_params_must_be_object"));
    };
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Err(McpRpcError::invalid_params("mcp_missing_tool_name"));
    };
    let args = match obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(McpRpcError::invalid_params("mcp_arguments_must_be_object")),
    };
    if HL_FORBIDDEN_EXCHANGE_ACTIONS
        .iter()
        .any(|f| f.eq_ignore_ascii_case(name))
    {
        return Err(McpRpcError::write_forbidden("hl_terminal_forbidden_tool"));
    }
    match name {
        "hl_funding_oi_read" => call_funding_oi_read(server, &args, clock, deadline).await,
        "hl_approve_builder_fee_preview" => call_approve_builder_fee_preview(&args),
        "hl_testnet_order_submit" => call_testnet_order_submit(server, &args, deadline).await,
        _ => Err(McpRpcError::method_not_found("mcp_unknown_tool")),
    }
}

async fn call_funding_oi_read<C: Clock + ?Sized>(
    server: &HlTerminalMcpServer,
    args: &Map<String, Value>,
    clock: &C,
    deadline: Deadline,
) -> Result<Value, McpRpcError> {
    let req_coin = match opt_str(args, "coin")? {
        Some(raw) => {
            Some(hl_normalize_coin(raw).map_err(|e| McpRpcError::invalid_params(e.reason))?)
        }
        None => None,
    };
    let include_all = opt_bool(args, "include_all")?.unwrap_or(false);
    let scope = Scope {
        venue: Venue::Hyperliquid,
        account_ref: "hl-terminal".to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode: Mode::Demo,
        request_id: "hl-funding-oi-read".to_owned(),
    };
    let observed = server
        .info_adapter
        .meta_and_asset_ctxs(&scope, clock, deadline)
        .await
        .map_err(|e| McpRpcError::policy_rejected(e.to_string()))?;
    let Observed::Known(snap) = observed else {
        let reason = match observed {
            Observed::Unknown { reason } => reason,
            Observed::Known(_) => String::new(),
        };
        return Ok(tool_error_result(json!({
            "env": server.configured_env.as_str(),
            "error": reason,
        })));
    };
    let mut markets = Vec::new();
    for entry in &snap.entries {
        if entry.is_delisted {
            continue;
        }
        let selected = match req_coin.as_deref() {
            Some(c) => entry.spec.coin.eq_ignore_ascii_case(c),
            None if include_all => true,
            None => HL_DEFAULT_COINS
                .iter()
                .any(|p| p.eq_ignore_ascii_case(&entry.spec.coin)),
        };
        if selected {
            markets.push(json!({
                "coin": entry.spec.coin,
                "asset_index": entry.spec.asset_index,
                "funding": entry.ctx.funding.to_string(),
                "open_interest": entry.ctx.open_interest.to_string(),
                "mark_px": entry.ctx.mark_px.to_string(),
                "mid_px": entry.ctx.mid_px.map(|d| d.to_string()),
                "oracle_px": entry.ctx.oracle_px.map(|d| d.to_string()),
                "day_ntl_vlm": entry.ctx.day_ntl_vlm.to_string(),
            }));
        }
    }
    if req_coin.is_some() && markets.is_empty() {
        return Ok(tool_error_result(json!({
            "env": snap.env.as_str(),
            "error": "hl_coin_not_found",
            "coin": req_coin,
        })));
    }
    Ok(tool_ok_result(json!({
        "env": snap.env.as_str(),
        "observed_at": format_utc_instant(snap.observed_at),
        "markets": markets,
    })))
}

fn call_approve_builder_fee_preview(args: &Map<String, Value>) -> Result<Value, McpRpcError> {
    let env = parse_env_arg(opt_str(args, "env")?)?;
    let market_kind = match opt_str(args, "market_kind")? {
        Some(raw) => {
            HlBuilderMarketKind::parse(raw).map_err(|e| McpRpcError::invalid_params(e.reason))?
        }
        None => HlBuilderMarketKind::Perp,
    };
    let builder_raw = opt_str(args, "builder_address")?.filter(|s| !s.trim().is_empty());
    let fee_opt = opt_u32(args, "fee_tenths_bp")?;
    let has_subs = args.get("sub_builders").is_some_and(|v| !v.is_null());
    if builder_raw.is_none() && fee_opt.is_none() && !has_subs {
        return Ok(tool_ok_result(json!({
            "env": env.as_str(),
            "market_kind": market_kind.as_str(),
            "opt_in_enabled": false,
            "fee_tenths_bp": 0,
            "maxFeeRate": hl_format_builder_fee_rate(0),
            "cap_tenths_bp": market_kind.max_fee_tenths_bp(),
            "typed_data": Value::Null,
            "exchange_action": Value::Null,
            "digest_hex": Value::Null,
            "sub_builder_total_share": 0,
            "primary_builder_share": HL_SUB_BUILDER_SHARE_SCALE,
            "sub_builder_count": 0,
            "http_calls": 0,
            "signed": false,
        })));
    }
    let Some(builder_addr_raw) = builder_raw else {
        return Err(McpRpcError::invalid_params("hl_builder_env_partial_config"));
    };
    let fee_tenths_bp =
        fee_opt.ok_or_else(|| McpRpcError::invalid_params("hl_builder_env_partial_config"))?;
    let nonce = opt_u64(args, "nonce")?
        .filter(|&n| n > 0)
        .ok_or_else(|| McpRpcError::invalid_params("hl_builder_approve_zero_nonce"))?;
    let payload = hl_build_approve_builder_fee_payload(
        env,
        market_kind,
        builder_addr_raw,
        fee_tenths_bp,
        nonce,
    )
    .map_err(|e| McpRpcError::invalid_params(e.reason))?;
    let slots = match args.get("sub_builders") {
        None | Some(Value::Null) => Vec::new(),
        Some(raw_subs) => parse_sub_builder_slots(raw_subs)?,
    };
    let route = HlSubBuilderRouteConfig::new(
        market_kind,
        &payload.builder_address,
        payload.fee_tenths_bp,
        payload.fee_tenths_bp,
        slots,
    )
    .map_err(|e| McpRpcError::invalid_params(e.reason))?;
    let sub_share = route.sub_builder_share_total();
    Ok(tool_ok_result(json!({
        "env": payload.env.as_str(),
        "market_kind": payload.market_kind.as_str(),
        "opt_in_enabled": true,
        "builder_address": payload.builder_address,
        "fee_tenths_bp": payload.fee_tenths_bp,
        "maxFeeRate": payload.max_fee_rate,
        "cap_tenths_bp": payload.market_kind.max_fee_tenths_bp(),
        "nonce": payload.nonce,
        "digest_hex": payload.digest_hex,
        "typed_data": payload.typed_data,
        "exchange_action": payload.exchange_action,
        "sub_builder_total_share": sub_share,
        "primary_builder_share": HL_SUB_BUILDER_SHARE_SCALE.saturating_sub(sub_share),
        "sub_builder_count": route.slots.len(),
        "http_calls": 0,
        "signed": false,
    })))
}

async fn call_testnet_order_submit(
    server: &HlTerminalMcpServer,
    args: &Map<String, Value>,
    deadline: Deadline,
) -> Result<Value, McpRpcError> {
    let req_env = parse_env_arg(opt_str(args, "env")?)?;
    let dry_run = opt_bool(args, "dry_run")?.unwrap_or(true);
    enforce_mainnet_hard_blocks(server, req_env, args)?;

    let wire = build_order_wire_from_args(args)?;
    let (builder_cfg, sub_allocs) = parse_optional_order_builder(args)?;
    let (action_mp, action_json) = build_order_action_checked(wire, builder_cfg.as_ref())?;
    hl_guard_l1_action(&action_json).map_err(|e| McpRpcError::policy_rejected(e.reason))?;
    let nonce = opt_u64(args, "nonce")?.unwrap_or(if dry_run { 1 } else { 0 });
    if nonce == 0 {
        return Err(McpRpcError::invalid_params("hl_order_missing_nonce"));
    }
    let action_hash = hl_action_hash(&action_mp, None, nonce, None)
        .map_err(|e| McpRpcError::invalid_params(e.reason))?;
    let phantom_digest = hl_phantom_agent_digest(action_hash, HlEnv::Testnet);
    let action_hash_hex = format!("0x{}", hex::encode(action_hash));
    let phantom_digest_hex = format!("0x{}", hex::encode(phantom_digest));

    if dry_run {
        return Ok(tool_ok_result(json!({
            "env": "testnet",
            "dry_run": true,
            "submitted": false,
            "http_calls": 0,
            "nonce": nonce,
            "action": action_json,
            "action_hash_hex": action_hash_hex,
            "phantom_digest_hex": phantom_digest_hex,
            "builder_fee_tenths_bp": builder_cfg.as_ref().map_or(0, |b| b.fee_tenths_bp),
            "sub_builder_allocations": sub_allocs,
        })));
    }
    if !server.bound_is_loopback && !server.order_gate.allow_real_orders {
        return Err(McpRpcError::policy_rejected("hl_allow_real_orders_false"));
    }
    let Some(ref http) = server.testnet_http else {
        return Err(McpRpcError::policy_rejected(
            "hl_testnet_transport_unavailable",
        ));
    };
    let sig = parse_signature_arg(args.get("signature"))?;
    let envelope = hl_build_exchange_envelope(action_json, nonce, &sig, None, None);
    let dispatch = AuthorizedHlExchangeDispatch::new_sealed(envelope)
        .map_err(|e| McpRpcError::policy_rejected(e.reason))?;
    let resp = http
        .post_authorized_exchange(dispatch, deadline)
        .await
        .map_err(|err| match err {
            HlTransportError::PreSend { reason } | HlTransportError::Uncertain { reason } => {
                McpRpcError::policy_rejected(reason)
            }
        })?;
    Ok(tool_ok_result(json!({
        "env": "testnet",
        "dry_run": false,
        "submitted": true,
        "http_calls": 1,
        "nonce": nonce,
        "action_hash_hex": action_hash_hex,
        "phantom_digest_hex": phantom_digest_hex,
        "exchange_response": resp,
    })))
}

fn enforce_mainnet_hard_blocks(
    server: &HlTerminalMcpServer,
    req_env: HlEnv,
    args: &Map<String, Value>,
) -> Result<(), McpRpcError> {
    if req_env == HlEnv::Mainnet || server.configured_env == HlEnv::Mainnet {
        let reason = if server.order_gate.allow_real_orders {
            "hl_testnet_tool_rejects_mainnet"
        } else {
            "hl_mainnet_order_blocked_allow_real_orders_false"
        };
        return Err(McpRpcError::policy_rejected(reason));
    }
    if origin_matches_mainnet_host(&server.bound_origin) {
        return Err(McpRpcError::policy_rejected(
            "hl_mainnet_host_blocked_allow_real_orders_false",
        ));
    }
    for key in ["target_host", "base_url"] {
        if let Some(raw) = opt_str(args, key)? {
            if origin_matches_mainnet_host(raw) {
                let reason = if server.order_gate.allow_real_orders {
                    "hl_testnet_tool_rejects_mainnet_host"
                } else {
                    "hl_mainnet_host_blocked_allow_real_orders_false"
                };
                return Err(McpRpcError::policy_rejected(reason));
            }
            let bound_host = extract_origin_host(&server.bound_origin);
            if !extract_origin_host(raw).eq_ignore_ascii_case(bound_host) {
                return Err(McpRpcError::policy_rejected("hl_target_origin_mismatch"));
            }
        }
    }
    Ok(())
}
