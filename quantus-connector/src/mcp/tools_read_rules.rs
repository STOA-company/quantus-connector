//! Single-venue `get_rules` read tool handler over `&Broker<ReadOnly>`.
use qb_types::{time::Clock, Observed};
use serde_json::{json, Map, Value};

use crate::{
    core::Venue,
    mcp::{
        protocol::{format_utc_instant, tool_ok_result, McpRpcError},
        tools_dispatch::DispatchCtx,
        tools_read::{map_connector_err, resolve_single_scope, unknown_result, unsupported_result},
    },
    BybitMarginMode,
};

pub(crate) async fn call_get_rules<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, false, false)?;
    match scope.venue {
        Venue::Okx => match ctx
            .broker
            .okx_account_config(&scope, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(cfg)) => Ok(tool_ok_result(json!({
                "status": "ok",
                "venue": scope.venue.as_wire_str(),
                "market": scope.market.as_wire_str(),
                "product": scope.product.as_wire_str(),
                "mode": mode.as_wire_str(),
                "account_level": cfg.account_level.as_wire_str(),
                "spot_td_mode": cfg.spot_td_mode.as_wire_str(),
                "pos_mode": cfg.pos_mode,
                "perm": cfg.perm,
                "observed_at": format_utc_instant(cfg.observed_at),
            }))),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(&scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(&scope, mode, ctx.now, err)),
        },
        Venue::Bybit => match ctx
            .broker
            .bybit_account_config(&scope, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(cfg)) => Ok(tool_ok_result(json!({
                "status": "ok",
                "venue": scope.venue.as_wire_str(),
                "market": scope.market.as_wire_str(),
                "product": scope.product.as_wire_str(),
                "mode": mode.as_wire_str(),
                "unified_margin_status": cfg.unified_margin_status,
                "raw_margin_mode": cfg.raw_margin_mode,
                "margin_mode": cfg.margin_mode.map(BybitMarginMode::as_wire_str),
                "observed_at": format_utc_instant(cfg.observed_at),
            }))),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(&scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(&scope, mode, ctx.now, err)),
        },
        Venue::Dbfi | Venue::Binance | Venue::Kis | Venue::Grvt | Venue::Kiwoom | Venue::Toss => {
            let reason = format!("{}_rules_not_supported", scope.venue.as_wire_str());
            Ok(unsupported_result(&scope, mode, ctx.now, reason))
        }
        Venue::Nh if ctx.broker.adapter_flags().nh => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "nh_rules_not_supported",
        )),
        Venue::Ls if ctx.broker.adapter_flags().ls => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "ls_rules_not_supported",
        )),
        Venue::Kb if ctx.broker.adapter_flags().kb => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "kb_rules_not_supported",
        )),
        Venue::Meritz if ctx.broker.adapter_flags().meritz => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "meritz_rules_not_supported",
        )),
        Venue::Bitget | Venue::Hyperliquid | Venue::Nh | Venue::Ls | Venue::Kb | Venue::Meritz => {
            let reason = format!("{}_not_configured", scope.venue.as_wire_str());
            Ok(unsupported_result(&scope, mode, ctx.now, reason))
        }
    }
}
