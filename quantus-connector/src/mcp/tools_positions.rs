//! Single-venue `get_positions` dispatcher over `&Broker<ReadOnly>`.
use qb_types::{
    time::{Clock, UtcInstant},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    core::{Market, Scope, Venue},
    mcp::{
        policy::McpReadMode,
        protocol::{format_utc_instant, tool_ok_result, McpRpcError},
        tools_args::opt_str,
        tools_dispatch::DispatchCtx,
        tools_read::{map_connector_err, resolve_single_scope, unknown_result, unsupported_result},
        tools_serialize::{
            serialize_bybit_position, serialize_grvt_perp_state, serialize_kb_position,
            serialize_kis_us_holding, serialize_kiwoom_position, serialize_nh_position,
            serialize_toss_position,
        },
        tools_serialize_ls::serialize_ls_position,
        tools_serialize_meritz::serialize_meritz_position,
    },
};

pub(crate) async fn call_get_positions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, true, true)?;
    let symbol = opt_str(args, "symbol")?;
    match scope.venue {
        Venue::Bitget => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "bitget_mcp_positions_not_wired",
        )),
        Venue::Hyperliquid => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "hyperliquid_mcp_positions_not_wired",
        )),
        Venue::Bybit => match ctx
            .broker
            .bybit_positions(&scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(rows)) => Ok(positions_ok(
                &scope,
                mode,
                ctx.now,
                rows.iter().map(serialize_bybit_position).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(&scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(&scope, mode, ctx.now, err)),
        },
        Venue::Grvt => call_grvt_positions(ctx, &scope, mode, symbol).await,
        Venue::Kis => call_kis_positions(ctx, &scope, mode).await,
        Venue::Kiwoom | Venue::Toss | Venue::Nh | Venue::Ls | Venue::Kb | Venue::Meritz => {
            call_equity_positions(ctx, &scope, mode).await
        }
        Venue::Dbfi | Venue::Binance | Venue::Okx => {
            let reason = format!("{}_positions_not_supported", scope.venue.as_wire_str());
            Ok(unsupported_result(&scope, mode, ctx.now, reason))
        }
    }
}

async fn call_equity_positions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
) -> Result<Value, McpRpcError> {
    match scope.venue {
        Venue::Kiwoom => match ctx
            .broker
            .kiwoom_positions(scope, None, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(positions_ok(
                scope,
                mode,
                snap.observed_at,
                snap.positions
                    .iter()
                    .map(serialize_kiwoom_position)
                    .collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Toss => match ctx
            .broker
            .toss_positions(scope, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(rows)) => Ok(positions_ok(
                scope,
                mode,
                ctx.now,
                rows.iter().map(serialize_toss_position).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Nh => match ctx
            .broker
            .nh_positions(scope, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(positions_ok(
                scope,
                mode,
                snap.observed_at,
                snap.positions.iter().map(serialize_nh_position).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Ls => call_ls_positions(ctx, scope, mode).await,
        Venue::Kb => match ctx
            .broker
            .kb_positions(scope, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(positions_ok(
                scope,
                mode,
                snap.observed_at,
                snap.positions.iter().map(serialize_kb_position).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Meritz => call_meritz_positions(ctx, scope, mode).await,
        Venue::Dbfi
        | Venue::Binance
        | Venue::Bitget
        | Venue::Okx
        | Venue::Kis
        | Venue::Grvt
        | Venue::Hyperliquid
        | Venue::Bybit => {
            let reason = format!("{}_positions_not_supported", scope.venue.as_wire_str());
            Ok(unsupported_result(scope, mode, ctx.now, reason))
        }
    }
}

async fn call_ls_positions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
) -> Result<Value, McpRpcError> {
    match ctx
        .broker
        .ls_positions(scope, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(snap)) => Ok(positions_ok(
            scope,
            mode,
            snap.observed_at,
            snap.positions.iter().map(serialize_ls_position).collect(),
        )),
        Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
        Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
    }
}

async fn call_meritz_positions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
) -> Result<Value, McpRpcError> {
    match ctx
        .broker
        .meritz_positions(scope, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(snap)) => Ok(positions_ok(
            scope,
            mode,
            snap.observed_at,
            snap.positions
                .iter()
                .map(serialize_meritz_position)
                .collect(),
        )),
        Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
        Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
    }
}

async fn call_grvt_positions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
    symbol: Option<&str>,
) -> Result<Value, McpRpcError> {
    let Some(sym) = symbol else {
        return Ok(unsupported_result(
            scope,
            mode,
            ctx.now,
            "grvt_positions_requires_symbol",
        ));
    };
    match ctx
        .broker
        .grvt_perp_state(scope, sym, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(state)) => Ok(positions_ok(
            scope,
            mode,
            state.observed_at,
            serialize_grvt_perp_state(&state),
        )),
        Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
        Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
    }
}

async fn call_kis_positions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
) -> Result<Value, McpRpcError> {
    if scope.market != Market::Us {
        return Ok(unsupported_result(
            scope,
            mode,
            ctx.now,
            "kis_kr_positions_not_supported",
        ));
    }
    match ctx
        .broker
        .kis_us_mock_holdings(scope, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(snap)) => Ok(positions_ok(
            scope,
            mode,
            snap.observed_at,
            snap.positions
                .iter()
                .map(serialize_kis_us_holding)
                .collect(),
        )),
        Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
        Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
    }
}

fn positions_ok(
    scope: &Scope,
    mode: McpReadMode,
    observed_at: UtcInstant,
    positions: Vec<Value>,
) -> Value {
    tool_ok_result(json!({
        "status": "ok",
        "venue": scope.venue.as_wire_str(),
        "market": scope.market.as_wire_str(),
        "product": scope.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "positions": positions,
        "observed_at": format_utc_instant(observed_at),
    }))
}
