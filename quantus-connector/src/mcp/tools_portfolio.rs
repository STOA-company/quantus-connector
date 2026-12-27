//! Execution-history and cross-section portfolio summary handlers using `&Broker<ReadOnly>`.
use qb_types::{
    time::{Clock, Deadline},
    Observed, Qty,
};
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    core::{Market, Product, ReadOnly, Scope, Venue},
    mcp::{
        protocol::{format_utc_instant, tool_ok_result, utc_to_kst_yyyymmdd, McpRpcError},
        tools_args::opt_str,
        tools_dispatch::DispatchCtx,
        tools_read::{
            map_connector_err, resolve_single_scope, semantics_wire_str, unknown_result,
            unsupported_result,
        },
        tools_serialize::{
            serialize_bybit_order, serialize_bybit_position, serialize_grvt_order,
            serialize_kb_order, serialize_kb_position, serialize_kis_daily_order,
            serialize_kis_us_holding, serialize_kis_us_order, serialize_kiwoom_order,
            serialize_kiwoom_position, serialize_nh_order, serialize_nh_position,
            serialize_okx_order, serialize_toss_order, serialize_toss_position,
        },
        tools_serialize_ls::{serialize_ls_position, wrap_ls_open_orders},
        tools_serialize_meritz::{serialize_meritz_position, wrap_meritz_open_orders},
    },
    Broker, ConnectorError, KbOrderLifecycleStatus, KbOrdersSnapshot, KisDailyOrderQuery,
    LsOrdersQuery, NhOrderLifecycleStatus,
};

pub(crate) async fn call_get_executions<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, false, false)?;
    if scope.venue == Venue::Kis && scope.market == Market::Kr {
        let trade_date = match opt_str(args, "trade_date")? {
            Some(date) => date.to_owned(),
            None => utc_to_kst_yyyymmdd(ctx.now)
                .ok_or_else(|| McpRpcError::invalid_params("mcp_missing_trade_date"))?,
        };
        let mut query = KisDailyOrderQuery::all_for_date(trade_date);
        if let Some(sym) = opt_str(args, "symbol")? {
            query = query.with_symbol(sym);
        }
        return match ctx
            .broker
            .kis_daily_orders_reconcile(&scope, &query, ctx.clock, ctx.deadline)
            .await
        {
            Ok(Observed::Known(report)) => {
                let executions: Vec<Value> = report
                    .orders
                    .iter()
                    .filter(|row| {
                        Decimal::from_str_exact(&row.filled_qty.value())
                            .is_ok_and(|qty| qty > Decimal::ZERO)
                    })
                    .map(serialize_kis_daily_order)
                    .collect();
                Ok(tool_ok_result(json!({
                    "status": "ok",
                    "venue": report.provider.as_wire_str(),
                    "market": report.market.as_wire_str(),
                    "product": scope.product.as_wire_str(),
                    "mode": mode.as_wire_str(),
                    "trade_date": report.trade_date,
                    "complete": report.complete,
                    "pages_fetched": report.pages_fetched,
                    "executions": executions,
                    "observed_at": format_utc_instant(report.observed_at),
                })))
            }
            Ok(Observed::Unknown { reason }) => Ok(unknown_result(&scope, mode, ctx.now, reason)),
            Err(err) => Ok(map_connector_err(&scope, mode, ctx.now, err)),
        };
    }
    let reason = match scope.venue {
        Venue::Dbfi => "dbfi_executions_not_supported",
        Venue::Binance => "binance_executions_not_supported",
        Venue::Kis => "kis_us_executions_not_supported",
        Venue::Okx => "okx_executions_require_reconcile_ledger",
        Venue::Grvt => "grvt_executions_require_reconcile_ledger",
        Venue::Hyperliquid => "hyperliquid_executions_require_reconcile_ledger",
        Venue::Bitget => "bitget_executions_require_reconcile_ledger",
        Venue::Bybit => "bybit_executions_require_reconcile_ledger",
        Venue::Kiwoom => "kiwoom_executions_require_reconcile_ledger",
        Venue::Toss => "toss_executions_require_reconcile_ledger",
        Venue::Nh if ctx.broker.adapter_flags().nh => "nh_executions_require_reconcile_ledger",
        Venue::Nh => "nh_not_configured",
        Venue::Ls if ctx.broker.adapter_flags().ls => "ls_executions_require_reconcile_ledger",
        Venue::Ls => "ls_not_configured",
        Venue::Kb if ctx.broker.adapter_flags().kb => "kb_executions_require_reconcile_ledger",
        Venue::Kb => "kb_not_configured",
        Venue::Meritz if ctx.broker.adapter_flags().meritz => {
            "meritz_executions_require_reconcile_ledger"
        }
        Venue::Meritz => "meritz_not_configured",
    };
    Ok(unsupported_result(&scope, mode, ctx.now, reason))
}

pub(crate) async fn call_get_portfolio_summary<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, true, false)?;
    let balance_snap = match ctx.broker.balances(&scope, ctx.clock, ctx.deadline).await {
        Ok(Observed::Known(snap)) => snap,
        Ok(Observed::Unknown { reason }) => {
            return Ok(unknown_result(&scope, mode, ctx.now, reason));
        }
        Err(err) => return Ok(map_connector_err(&scope, mode, ctx.now, err)),
    };
    let balance_entries: Vec<Value> = balance_snap
        .entries
        .iter()
        .map(|entry| {
            json!({
                "currency": entry.asset.as_str(),
                "free": entry.free.amount(),
                "locked": entry.locked.amount(),
            })
        })
        .collect();
    let positions = fetch_summary_positions(ctx.broker, &scope, ctx.clock, ctx.deadline).await;
    let open_orders = fetch_summary_orders(ctx.broker, &scope, ctx.clock, ctx.deadline).await;

    Ok(tool_ok_result(json!({
        "status": "ok",
        "venue": balance_snap.provider.as_wire_str(),
        "market": balance_snap.market.as_wire_str(),
        "product": balance_snap.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "observed_at": format_utc_instant(balance_snap.observed_at),
        "balance": {
            "status": "ok",
            "semantics": semantics_wire_str(balance_snap.available_semantics),
            "entries": balance_entries,
        },
        "positions": positions,
        "open_orders": open_orders,
    })))
}

async fn fetch_summary_positions<C: Clock + ?Sized>(
    broker: &Broker<ReadOnly>,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Value {
    match scope.venue {
        Venue::Bybit if scope.product == Product::Linear => wrap_section(
            broker.bybit_positions(scope, None, clock, deadline).await,
            |rows| rows.iter().map(serialize_bybit_position).collect(),
        ),
        Venue::Bitget => section_unsupported("bitget_mcp_positions_not_wired"),
        Venue::Hyperliquid => section_unsupported("hyperliquid_mcp_positions_not_wired"),
        Venue::Bybit => section_unsupported("bybit_positions_requires_linear"),
        Venue::Kis if scope.market == Market::Us => wrap_section(
            broker.kis_us_mock_holdings(scope, clock, deadline).await,
            |snap| {
                snap.positions
                    .iter()
                    .map(serialize_kis_us_holding)
                    .collect()
            },
        ),
        Venue::Kis => section_unsupported("kis_kr_positions_not_supported"),
        Venue::Kiwoom => wrap_section(
            broker.kiwoom_positions(scope, None, clock, deadline).await,
            |snap| {
                snap.positions
                    .iter()
                    .map(serialize_kiwoom_position)
                    .collect()
            },
        ),
        Venue::Toss => wrap_section(
            broker.toss_positions(scope, clock, deadline).await,
            |rows| rows.iter().map(serialize_toss_position).collect(),
        ),
        Venue::Nh => wrap_section(broker.nh_positions(scope, clock, deadline).await, |snap| {
            snap.positions.iter().map(serialize_nh_position).collect()
        }),
        Venue::Ls => wrap_section(broker.ls_positions(scope, clock, deadline).await, |snap| {
            snap.positions.iter().map(serialize_ls_position).collect()
        }),
        Venue::Kb => wrap_section(broker.kb_positions(scope, clock, deadline).await, |snap| {
            snap.positions.iter().map(serialize_kb_position).collect()
        }),
        Venue::Meritz => wrap_section(
            broker.meritz_positions(scope, clock, deadline).await,
            |snap| {
                snap.positions
                    .iter()
                    .map(serialize_meritz_position)
                    .collect()
            },
        ),
        Venue::Grvt => section_unsupported("grvt_positions_requires_symbol"),
        Venue::Dbfi | Venue::Binance | Venue::Okx => section_unsupported(&format!(
            "{}_positions_not_supported",
            scope.venue.as_wire_str()
        )),
    }
}

async fn fetch_summary_orders<C: Clock + ?Sized>(
    broker: &Broker<ReadOnly>,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Value {
    match scope.venue {
        Venue::Bitget => section_unsupported("bitget_mcp_orders_not_wired"),
        Venue::Hyperliquid => section_unsupported("hyperliquid_mcp_orders_not_wired"),
        Venue::Bybit => wrap_section(
            broker.bybit_open_orders(scope, None, clock, deadline).await,
            |rows| rows.iter().map(serialize_bybit_order).collect(),
        ),
        Venue::Okx => wrap_section(
            broker.okx_open_orders(scope, None, clock, deadline).await,
            |rows| rows.iter().map(serialize_okx_order).collect(),
        ),
        Venue::Grvt => wrap_section(
            broker.grvt_open_orders(scope, None, clock, deadline).await,
            |rows| rows.iter().map(serialize_grvt_order).collect(),
        ),
        Venue::Kis if scope.market == Market::Us => wrap_section(
            broker
                .kis_us_mock_open_orders(scope, None, None, clock, deadline)
                .await,
            |snap| snap.orders.iter().map(serialize_kis_us_order).collect(),
        ),
        Venue::Kis => section_unsupported("kis_kr_open_orders_require_trade_date"),
        Venue::Kiwoom => wrap_section(
            broker
                .kiwoom_open_orders(scope, None, clock, deadline)
                .await,
            |snap| snap.orders.iter().map(serialize_kiwoom_order).collect(),
        ),
        Venue::Toss => wrap_section(
            broker.toss_open_orders(scope, None, clock, deadline).await,
            |rows| rows.iter().map(serialize_toss_order).collect(),
        ),
        Venue::Nh => {
            let nh_res = match broker.nh_orders(scope, None, None, clock, deadline).await {
                Ok(Observed::Known(snap))
                    if snap
                        .orders
                        .iter()
                        .any(|row| row.status == NhOrderLifecycleStatus::Unknown) =>
                {
                    Ok(Observed::Unknown {
                        reason: "nh_open_orders_status_unknown".to_owned(),
                    })
                }
                other => other,
            };
            wrap_section(nh_res, |snap| {
                snap.orders
                    .iter()
                    .filter(|row| {
                        matches!(
                            row.status,
                            NhOrderLifecycleStatus::Open | NhOrderLifecycleStatus::Partial
                        )
                    })
                    .map(serialize_nh_order)
                    .collect()
            })
        }
        Venue::Ls => wrap_ls_open_orders(
            broker
                .ls_orders(scope, &LsOrdersQuery::all(), clock, deadline)
                .await,
        ),
        Venue::Kb => wrap_kb_open_orders(broker.kb_orders(scope, None, clock, deadline).await),
        Venue::Meritz => {
            wrap_meritz_open_orders(broker.meritz_orders(scope, None, clock, deadline).await)
        }
        Venue::Dbfi | Venue::Binance => section_unsupported(&format!(
            "{}_orders_not_supported",
            scope.venue.as_wire_str()
        )),
    }
}

fn wrap_kb_open_orders(res: Result<Observed<KbOrdersSnapshot>, ConnectorError>) -> Value {
    match res {
        Ok(Observed::Known(snap)) => match filter_kb_open_orders(&snap) {
            Observed::Known(items) => json!({ "status": "ok", "items": items }),
            Observed::Unknown { reason } => json!({ "status": "unknown", "reason": reason }),
        },
        other => wrap_section(other, |_| Vec::new()),
    }
}

fn filter_kb_open_orders(snap: &KbOrdersSnapshot) -> Observed<Vec<Value>> {
    let mut items = Vec::new();
    for row in &snap.orders {
        match row.status {
            KbOrderLifecycleStatus::Open | KbOrderLifecycleStatus::Partial => {
                items.push(serialize_kb_order(row));
            }
            KbOrderLifecycleStatus::Filled
            | KbOrderLifecycleStatus::Cancelled
            | KbOrderLifecycleStatus::Rejected => {}
            KbOrderLifecycleStatus::Unknown => {
                if !qty_is_zero(&row.remaining) {
                    return Observed::Unknown {
                        reason: "kb_open_orders_status_unknown".to_owned(),
                    };
                }
            }
        }
    }
    Observed::Known(items)
}

fn qty_is_zero(qty: &Qty) -> bool {
    Decimal::from_str_exact(&qty.value()).is_ok_and(|d| d.is_zero())
}

pub(crate) fn wrap_section<T, F>(res: Result<Observed<T>, ConnectorError>, map_items: F) -> Value
where
    F: FnOnce(&T) -> Vec<Value>,
{
    match res {
        Ok(Observed::Known(val)) => json!({ "status": "ok", "items": map_items(&val) }),
        Ok(Observed::Unknown { reason }) => json!({ "status": "unknown", "reason": reason }),
        Err(ConnectorError::ClockFailure) => {
            json!({ "status": "unknown", "reason": "clock_failure" })
        }
        Err(
            ConnectorError::Unsupported { reason }
            | ConnectorError::InvalidConfig { reason }
            | ConnectorError::WriteDisabled { reason },
        ) => section_unsupported(&reason),
    }
}

fn section_unsupported(reason: &str) -> Value {
    json!({ "status": "unsupported", "reason": reason })
}
