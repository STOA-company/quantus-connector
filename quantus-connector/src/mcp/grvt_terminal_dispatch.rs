//! Dispatch handlers for the 3 `GrvtTerminalMcpServer` tools.
use qb_types::time::{Clock, Deadline};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    adapters::grvt::{
        builder_terminal::{
            grvt_build_terminal_authorize_preview, GrvtBuilderMarketKind, GrvtBuilderTerminalOptIn,
            GRVT_PERP_MAX_FEE_TENTHS_BP,
        },
        env::{
            format_grvt_decimal, grvt_is_valid_sub_account_id, normalize_grvt_perp_instrument,
            unix_ns_to_utc_instant, GrvtEnv,
        },
        http::GrvtHttpClient,
        read_orders_parse::{parse_json_decimal, parse_positive_unix_ns},
        signing::grvt_client_order_id,
    },
    core::parse_strict_decimal,
    mcp::{
        grvt_terminal::GrvtTerminalMcpServer,
        grvt_terminal_args::{
            origin_from_url_checked, parse_optional_settlement, parse_preview_env,
            require_nonzero_addr, require_pinned_origin_match, required_i64, required_str,
            required_u64, validate_all_overrides,
        },
        protocol::{format_utc_instant, tool_ok_result, McpRpcError},
    },
};

pub(crate) async fn dispatch_grvt_terminal_tool<C: Clock + ?Sized>(
    server: &GrvtTerminalMcpServer,
    params: Option<&Value>,
    clock: &C,
    deadline: Deadline,
) -> Result<Value, McpRpcError> {
    let obj = params
        .and_then(Value::as_object)
        .ok_or_else(|| McpRpcError::invalid_params("mcp_params_must_be_object"))?;
    let name = required_str(obj, "name")?;
    let args = match obj.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(McpRpcError::invalid_params("mcp_arguments_must_be_object")),
    };
    match name {
        "grvt_funding_oi_read" => handle_funding_oi_read(server, &args, clock, deadline).await,
        "grvt_builder_authorize_preview" => handle_builder_authorize_preview(server, &args),
        "grvt_testnet_order_submit" => handle_testnet_order_submit(server, &args, deadline).await,
        _ => Err(McpRpcError::method_not_found("grvt_terminal_unknown_tool")),
    }
}

async fn handle_funding_oi_read<C: Clock + ?Sized>(
    server: &GrvtTerminalMcpServer,
    args: &Map<String, Value>,
    clock: &C,
    deadline: Deadline,
) -> Result<Value, McpRpcError> {
    let env_raw = args.get("env").and_then(Value::as_str).unwrap_or("testnet");
    if !env_raw.eq_ignore_ascii_case("testnet") {
        return Err(McpRpcError::policy_rejected("grvt_prod_env_forbidden"));
    }
    let inst = normalize_grvt_perp_instrument(required_str(args, "instrument")?)
        .map_err(McpRpcError::invalid_params)?;
    let overrides = server.endpoint_overrides();
    if let Some(ov) = overrides {
        validate_all_overrides(ov)?;
    }
    match args.get("market_data_origin") {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) => {
            drop(origin_from_url_checked(raw)?);
            let pinned = overrides
                .ok_or_else(|| {
                    McpRpcError::policy_rejected("grvt_testnet_transport_not_configured")
                })?
                .market_data
                .as_str();
            require_pinned_origin_match(raw, pinned)?;
        }
        Some(_) => return Err(McpRpcError::invalid_params("grvt_invalid_target_url")),
    }
    let client = GrvtHttpClient::new(GrvtEnv::Testnet, overrides)
        .map_err(|_| McpRpcError::policy_rejected("grvt_http_client_rejected"))?;
    let reply = client
        .post_public(
            "/full/v1/ticker",
            &json!({ "instrument": inst.native }),
            deadline,
        )
        .await
        .map_err(|err| McpRpcError::invalid_params(format!("grvt_ticker_error:{err}")))?;
    let row = reply
        .get("result")
        .and_then(Value::as_object)
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_missing_result"))?;
    if let Some(seen_inst) = row.get("instrument").and_then(Value::as_str) {
        if seen_inst != inst.native {
            return Err(McpRpcError::invalid_params(
                "grvt_ticker_instrument_mismatch",
            ));
        }
    }
    let funding = parse_json_decimal(row.get("funding_rate"))
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_invalid_funding_rate"))?;
    let oi = parse_json_decimal(row.get("open_interest"))
        .filter(|d| !d.is_sign_negative())
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_invalid_open_interest"))?;
    let mark = parse_json_decimal(row.get("mark_price"))
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_invalid_mark_price"))?;
    let index = parse_json_decimal(row.get("index_price"))
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_invalid_index_price"))?;
    let event_ns = parse_positive_unix_ns(row.get("event_time"))
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_invalid_event_time"))?;
    let clock_now = clock
        .now()
        .map_err(|_| McpRpcError::invalid_params("grvt_clock_error"))?;
    let observed = unix_ns_to_utc_instant(clock_now, event_ns)
        .ok_or_else(|| McpRpcError::invalid_params("grvt_ticker_event_time_out_of_range"))?;
    Ok(tool_ok_result(json!({
        "instrument": inst.native,
        "funding_rate": format_grvt_decimal(funding),
        "open_interest": format_grvt_decimal(oi),
        "mark_price": format_grvt_decimal(mark),
        "index_price": format_grvt_decimal(index),
        "env": GrvtEnv::Testnet.as_str(),
        "observed_at": format_utc_instant(observed),
    })))
}

fn handle_builder_authorize_preview(
    server: &GrvtTerminalMcpServer,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let env = parse_preview_env(required_str(args, "env")?)?;
    let market_kind = GrvtBuilderMarketKind::parse(required_str(args, "market_kind")?)
        .map_err(|_| McpRpcError::invalid_params("invalid_grvt_builder_market_kind"))?;
    let main = require_nonzero_addr(required_str(args, "main_account_id")?)?;
    let builder = require_nonzero_addr(required_str(args, "builder_account_id")?)?;
    let signer = require_nonzero_addr(required_str(args, "signer")?)?;
    let expiration_ns = required_i64(args, "expiration_ns")?;
    if expiration_ns <= 0 {
        return Err(McpRpcError::invalid_params(
            "invalid_grvt_builder_expiration",
        ));
    }
    let nonce_u64 = required_u64(args, "nonce")?;
    let nonce = u32::try_from(nonce_u64)
        .map_err(|_| McpRpcError::invalid_params("invalid_grvt_builder_nonce"))?;
    let cap_tenths_bp = market_kind.max_fee_tenths_bp();
    let requested_fee = match args.get("fee_tenths_bp") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| McpRpcError::invalid_params("invalid_grvt_builder_fee"))?,
        ),
    };
    if requested_fee.is_some_and(|fee| fee > cap_tenths_bp) {
        return Err(McpRpcError::invalid_params("invalid_grvt_builder_fee"));
    }
    let (fee_tenths_bp, opt_in_enabled, payload) = match server.builder_opt_in() {
        None => (0_u32, false, Value::Null),
        Some(cfg) => {
            if cfg.market_kind() != market_kind {
                return Err(McpRpcError::policy_rejected(
                    "grvt_builder_market_kind_mismatch",
                ));
            }
            if builder != cfg.builder_account_id() {
                return Err(McpRpcError::policy_rejected(
                    "grvt_builder_account_mismatch",
                ));
            }
            let fee = requested_fee.unwrap_or_else(|| cfg.fee_tenths_bp());
            if fee > cfg.fee_tenths_bp() {
                return Err(McpRpcError::invalid_params("invalid_grvt_builder_fee"));
            }
            if fee == 0 {
                (0_u32, false, Value::Null)
            } else {
                let opt_in =
                    GrvtBuilderTerminalOptIn::new(cfg.builder_account_id(), market_kind, fee)
                        .map_err(|_| McpRpcError::invalid_params("invalid_grvt_builder_fee"))?;
                let preview = grvt_build_terminal_authorize_preview(
                    &opt_in,
                    env,
                    &main,
                    &signer,
                    expiration_ns,
                    nonce,
                )
                .map_err(|_| McpRpcError::invalid_params("invalid_grvt_builder_preview"))?;
                (fee, true, preview)
            }
        }
    };
    let daily_settlement = parse_optional_settlement(args, market_kind)?;
    Ok(tool_ok_result(json!({
        "env": env.as_str(),
        "chain_id": env.chain_id(),
        "market_kind": market_kind.as_str(),
        "fee_tenths_bp": fee_tenths_bp,
        "cap_tenths_bp": cap_tenths_bp,
        "opt_in_enabled": opt_in_enabled,
        "payload": payload,
        "daily_settlement": daily_settlement,
        "http_calls": 0,
    })))
}

async fn handle_testnet_order_submit(
    server: &GrvtTerminalMcpServer,
    args: &Map<String, Value>,
    deadline: Deadline,
) -> Result<Value, McpRpcError> {
    let env_raw = args.get("env").and_then(Value::as_str).unwrap_or("testnet");
    if !env_raw.eq_ignore_ascii_case("testnet") {
        return Err(McpRpcError::policy_rejected("grvt_prod_order_forbidden"));
    }
    let dry_run = match args.get("dry_run") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(McpRpcError::invalid_params("invalid_dry_run_flag")),
    };
    if let Some(ov) = server.endpoint_overrides() {
        validate_all_overrides(ov)?;
    }
    match args.get("target_url") {
        None | Some(Value::Null) => {}
        Some(Value::String(url)) => {
            drop(origin_from_url_checked(url)?);
            let pinned = server.endpoint_overrides().ok_or_else(|| {
                McpRpcError::policy_rejected("grvt_testnet_transport_not_configured")
            })?;
            require_pinned_origin_match(url, &pinned.trades)?;
        }
        Some(_) => return Err(McpRpcError::invalid_params("grvt_invalid_target_url")),
    }
    if !dry_run && !server.order_gate().allow_real_orders() {
        return Err(McpRpcError::policy_rejected("grvt_real_orders_disabled"));
    }
    let order_wire = build_testnet_order_wire(args, server.builder_opt_in())?;
    let fee_tenths_bp = order_wire.builder_fee_tenths_bp;
    if dry_run {
        return Ok(tool_ok_result(json!({
            "dry_run": true,
            "submitted": false,
            "env": GrvtEnv::Testnet.as_str(),
            "chain_id": GrvtEnv::Testnet.chain_id(),
            "endpoint_path": "/full/v1/create_order",
            "order_wire": order_wire.wire,
            "builder_fee_tenths_bp": fee_tenths_bp,
            "cap_tenths_bp": GRVT_PERP_MAX_FEE_TENTHS_BP,
            "http_calls": 0,
        })));
    }
    let overrides = server
        .endpoint_overrides()
        .ok_or_else(|| McpRpcError::policy_rejected("grvt_testnet_transport_not_configured"))?;
    validate_all_overrides(overrides)?;
    let api_key = server
        .testnet_api_key()
        .ok_or_else(|| McpRpcError::policy_rejected("grvt_testnet_api_key_missing"))?;
    let client = GrvtHttpClient::new(GrvtEnv::Testnet, Some(overrides))
        .map_err(|_| McpRpcError::policy_rejected("grvt_http_client_rejected"))?;
    client
        .login_api_key(api_key, deadline)
        .await
        .map_err(|err| McpRpcError::policy_rejected(format!("grvt_testnet_login_error:{err}")))?;
    let exchange_reply = client
        .post_authed("/full/v1/create_order", &order_wire.wire, deadline)
        .await
        .map_err(|err| McpRpcError::policy_rejected(format!("grvt_testnet_order_error:{err}")))?;
    Ok(tool_ok_result(json!({
        "dry_run": false,
        "submitted": true,
        "env": GrvtEnv::Testnet.as_str(),
        "chain_id": GrvtEnv::Testnet.chain_id(),
        "endpoint_path": "/full/v1/create_order",
        "order_wire": order_wire.wire,
        "builder_fee_tenths_bp": fee_tenths_bp,
        "cap_tenths_bp": GRVT_PERP_MAX_FEE_TENTHS_BP,
        "exchange_reply": exchange_reply,
    })))
}

struct PreparedOrderWire {
    wire: Value,
    builder_fee_tenths_bp: u32,
}

fn build_testnet_order_wire(
    args: &Map<String, Value>,
    builder_opt_in: Option<&GrvtBuilderTerminalOptIn>,
) -> Result<PreparedOrderWire, McpRpcError> {
    let inst = normalize_grvt_perp_instrument(required_str(args, "instrument")?)
        .map_err(McpRpcError::invalid_params)?;
    let sub_account_id = required_str(args, "sub_account_id")?;
    if !grvt_is_valid_sub_account_id(sub_account_id) {
        return Err(McpRpcError::invalid_params("grvt_invalid_sub_account_id"));
    }
    let is_buying = match required_str(args, "side")?.to_ascii_lowercase().as_str() {
        "buy" => true,
        "sell" => false,
        _ => return Err(McpRpcError::invalid_params("grvt_invalid_order_side")),
    };
    let size = parse_strict_decimal(required_str(args, "size")?)
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| McpRpcError::invalid_params("grvt_invalid_order_size"))?;
    let (is_market, limit_price) = match args.get("limit_price") {
        None | Some(Value::Null) => (true, "0".to_owned()),
        Some(Value::String(raw)) => {
            let px = parse_strict_decimal(raw)
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| McpRpcError::invalid_params("grvt_invalid_limit_price"))?;
            (false, format_grvt_decimal(px))
        }
        Some(_) => return Err(McpRpcError::invalid_params("grvt_invalid_limit_price")),
    };
    let fee_tenths_bp = match args.get("builder_fee_tenths_bp") {
        None | Some(Value::Null) => 0_u32,
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| McpRpcError::invalid_params("invalid_grvt_builder_fee"))?,
    };
    if fee_tenths_bp > GRVT_PERP_MAX_FEE_TENTHS_BP {
        return Err(McpRpcError::invalid_params("invalid_grvt_builder_fee"));
    }
    let cid = match args.get("client_order_id").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => s.trim().to_owned(),
        Some(_) | None => grvt_client_order_id(&format!(
            "{sub_account_id}:{}:{}:{}",
            inst.native,
            is_buying,
            format_grvt_decimal(size)
        )),
    };
    let mut order = Map::new();
    order.insert(
        "sub_account_id".to_owned(),
        Value::String(sub_account_id.to_owned()),
    );
    order.insert("is_market".to_owned(), Value::Bool(is_market));
    order.insert(
        "legs".to_owned(),
        json!([{
            "instrument": inst.native,
            "size": format_grvt_decimal(size),
            "limit_price": limit_price,
            "is_buying_asset": is_buying,
        }]),
    );
    order.insert("metadata".to_owned(), json!({ "client_order_id": cid }));
    if fee_tenths_bp > 0 {
        attach_order_builder_fee(args, &mut order, builder_opt_in, fee_tenths_bp)?;
    }
    Ok(PreparedOrderWire {
        wire: json!({ "order": Value::Object(order) }),
        builder_fee_tenths_bp: fee_tenths_bp,
    })
}

fn attach_order_builder_fee(
    args: &Map<String, Value>,
    order: &mut Map<String, Value>,
    builder_opt_in: Option<&GrvtBuilderTerminalOptIn>,
    fee_tenths_bp: u32,
) -> Result<(), McpRpcError> {
    let cfg = builder_opt_in
        .ok_or_else(|| McpRpcError::policy_rejected("grvt_builder_opt_in_disabled"))?;
    if cfg.market_kind() != GrvtBuilderMarketKind::Perp {
        return Err(McpRpcError::policy_rejected(
            "grvt_builder_market_kind_mismatch",
        ));
    }
    if fee_tenths_bp > cfg.fee_tenths_bp() {
        return Err(McpRpcError::invalid_params("invalid_grvt_builder_fee"));
    }
    let builder = require_nonzero_addr(required_str(args, "builder_account_id")?)?;
    if builder != cfg.builder_account_id() {
        return Err(McpRpcError::policy_rejected(
            "grvt_builder_account_mismatch",
        ));
    }
    let opt_in =
        GrvtBuilderTerminalOptIn::new(&builder, GrvtBuilderMarketKind::Perp, fee_tenths_bp)
            .map_err(|_| McpRpcError::invalid_params("invalid_grvt_builder_fee"))?;
    order.insert(
        "builder".to_owned(),
        Value::String(opt_in.builder_account_id().to_owned()),
    );
    order.insert(
        "builder_fee".to_owned(),
        Value::String(opt_in.fee_rate_str()),
    );
    Ok(())
}
