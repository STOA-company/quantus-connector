//! Single-venue `list_orders` dispatcher over `&Broker<ReadOnly>`.
use qb_types::{
    time::{Clock, UtcInstant},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    core::{Market, Scope, Venue},
    mcp::{
        policy::McpReadMode,
        protocol::{format_utc_instant, tool_ok_result, utc_to_kst_yyyymmdd, McpRpcError},
        tools_args::opt_str,
        tools_dispatch::DispatchCtx,
        tools_read::{map_connector_err, resolve_single_scope, unknown_result, unsupported_result},
        tools_serialize::{
            serialize_bybit_order, serialize_grvt_order, serialize_kb_order,
            serialize_kis_daily_order, serialize_kis_us_order, serialize_kiwoom_order,
            serialize_nh_order, serialize_okx_order, serialize_toss_order,
        },
        tools_serialize_ls::serialize_ls_order,
        tools_serialize_meritz::serialize_meritz_order,
    },
    KisDailyOrderQuery, LsOrdersQuery,
};

pub(crate) async fn call_list_orders<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, false, false)?;
    let symbol = opt_str(args, "symbol")?;
    let trade_date = opt_str(args, "trade_date")?;
    match scope.venue {
        Venue::Bybit | Venue::Okx | Venue::Grvt => {
            call_crypto_orders(ctx, &scope, mode, symbol).await
        }
        Venue::Kis => call_kis_orders(ctx, &scope, mode, symbol, trade_date).await,
        Venue::Nh => match ctx
            .broker
            .nh_orders(&scope, symbol, trade_date, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(orders_ok(
                &scope,
                mode,
                snap.observed_at,
                snap.orders.iter().map(serialize_nh_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(&scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(&scope, mode, ctx.now, err)),
        },
        Venue::Bitget => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "bitget_mcp_orders_not_wired",
        )),
        Venue::Hyperliquid => Ok(unsupported_result(
            &scope,
            mode,
            ctx.now,
            "hyperliquid_mcp_orders_not_wired",
        )),
        Venue::Kiwoom | Venue::Toss | Venue::Kb | Venue::Meritz => {
            call_equity_orders(ctx, &scope, mode, symbol).await
        }
        Venue::Ls => call_ls_orders(ctx, &scope, mode, symbol, trade_date).await,
        Venue::Dbfi | Venue::Binance => {
            let reason = format!("{}_orders_not_supported", scope.venue.as_wire_str());
            Ok(unsupported_result(&scope, mode, ctx.now, reason))
        }
    }
}

async fn call_crypto_orders<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
    symbol: Option<&str>,
) -> Result<Value, McpRpcError> {
    match scope.venue {
        Venue::Bybit => match ctx
            .broker
            .bybit_open_orders(scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(rows)) => Ok(orders_ok(
                scope,
                mode,
                ctx.now,
                rows.iter().map(serialize_bybit_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Okx => match ctx
            .broker
            .okx_open_orders(scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(rows)) => Ok(orders_ok(
                scope,
                mode,
                ctx.now,
                rows.iter().map(serialize_okx_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Grvt => match ctx
            .broker
            .grvt_open_orders(scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(rows)) => Ok(orders_ok(
                scope,
                mode,
                ctx.now,
                rows.iter().map(serialize_grvt_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Dbfi
        | Venue::Binance
        | Venue::Bitget
        | Venue::Hyperliquid
        | Venue::Kis
        | Venue::Kiwoom
        | Venue::Toss
        | Venue::Nh
        | Venue::Ls
        | Venue::Kb
        | Venue::Meritz => {
            let reason = format!("{}_orders_not_supported", scope.venue.as_wire_str());
            Ok(unsupported_result(scope, mode, ctx.now, reason))
        }
    }
}

async fn call_equity_orders<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
    symbol: Option<&str>,
) -> Result<Value, McpRpcError> {
    match scope.venue {
        Venue::Kiwoom => match ctx
            .broker
            .kiwoom_open_orders(scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(orders_ok(
                scope,
                mode,
                snap.observed_at,
                snap.orders.iter().map(serialize_kiwoom_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Toss => match ctx
            .broker
            .toss_open_orders(scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(rows)) => Ok(orders_ok(
                scope,
                mode,
                ctx.now,
                rows.iter().map(serialize_toss_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Kb => match ctx
            .broker
            .kb_orders(scope, symbol, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(orders_ok(
                scope,
                mode,
                snap.observed_at,
                snap.orders.iter().map(serialize_kb_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Venue::Meritz => call_meritz_orders(ctx, scope, mode, symbol).await,
        Venue::Dbfi
        | Venue::Binance
        | Venue::Bitget
        | Venue::Okx
        | Venue::Kis
        | Venue::Grvt
        | Venue::Hyperliquid
        | Venue::Bybit
        | Venue::Nh
        | Venue::Ls => {
            let reason = format!("{}_orders_not_supported", scope.venue.as_wire_str());
            Ok(unsupported_result(scope, mode, ctx.now, reason))
        }
    }
}

async fn call_meritz_orders<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
    symbol: Option<&str>,
) -> Result<Value, McpRpcError> {
    match ctx
        .broker
        .meritz_orders(scope, symbol, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(snap)) => Ok(orders_ok(
            scope,
            mode,
            snap.observed_at,
            snap.orders.iter().map(serialize_meritz_order).collect(),
        )),
        Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
        Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
    }
}

async fn call_kis_orders<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
    symbol: Option<&str>,
    trade_date: Option<&str>,
) -> Result<Value, McpRpcError> {
    match scope.market {
        Market::Us => match ctx
            .broker
            .kis_us_mock_open_orders(scope, symbol, None, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(snap)) => Ok(orders_ok(
                scope,
                mode,
                snap.observed_at,
                snap.orders.iter().map(serialize_kis_us_order).collect(),
            )),
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
        },
        Market::Kr => {
            let resolved_date = match trade_date {
                Some(d) => d.to_owned(),
                None => utc_to_kst_yyyymmdd(ctx.now)
                    .ok_or_else(|| McpRpcError::invalid_params("mcp_missing_trade_date"))?,
            };
            let mut query = KisDailyOrderQuery::all_for_date(resolved_date);
            if let Some(sym) = symbol {
                query = query.with_symbol(sym);
            }
            match ctx
                .broker
                .kis_daily_orders_reconcile(scope, &query, ctx.clock, ctx.deadline)
                .await
            {
                Ok(Observed::Known(report)) => Ok(orders_ok(
                    scope,
                    mode,
                    report.observed_at,
                    report
                        .orders
                        .iter()
                        .map(serialize_kis_daily_order)
                        .collect(),
                )),
                Ok(Observed::Unknown { reason }) => {
                    Ok(unknown_result(scope, mode, ctx.now, reason))
                }
                Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
            }
        }
        Market::Crypto => Ok(unsupported_result(
            scope,
            mode,
            ctx.now,
            "unsupported_market",
        )),
    }
}

fn orders_ok(
    scope: &Scope,
    mode: McpReadMode,
    observed_at: UtcInstant,
    orders: Vec<Value>,
) -> Value {
    tool_ok_result(json!({
        "status": "ok",
        "venue": scope.venue.as_wire_str(),
        "market": scope.market.as_wire_str(),
        "product": scope.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "orders": orders,
        "observed_at": format_utc_instant(observed_at),
    }))
}

async fn call_ls_orders<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    scope: &Scope,
    mode: McpReadMode,
    symbol: Option<&str>,
    trade_date: Option<&str>,
) -> Result<Value, McpRpcError> {
    let mut query = LsOrdersQuery::all();
    if let Some(sym) = symbol {
        query = query.with_symbol(sym);
    }
    if let Some(dt) = trade_date {
        query = query.with_ord_dt(dt);
    }
    match ctx
        .broker
        .ls_orders(scope, &query, ctx.clock, ctx.deadline)
        .await
    {
        Ok(Observed::Known(snap)) => Ok(orders_ok(
            scope,
            mode,
            snap.observed_at,
            snap.orders.iter().map(serialize_ls_order).collect(),
        )),
        Ok(Observed::Unknown { reason }) => Ok(unknown_result(scope, mode, ctx.now, reason)),
        Err(err) => Ok(map_connector_err(scope, mode, ctx.now, err)),
    }
}
