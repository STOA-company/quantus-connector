//! JSON serializers for Meritz read snapshots and equity order-book tool handler.
use qb_types::{time::Clock, Observed};
use serde_json::{json, Map, Value};

use crate::{
    core::{ConnectorError, Venue},
    mcp::{
        policy::McpReadMode,
        protocol::{format_utc_instant, McpRpcError},
        tools_args::{build_instrument, opt_str, req_str},
        tools_dispatch::DispatchCtx,
        tools_portfolio::wrap_section,
        tools_read::{map_observed, resolve_single_scope, unsupported_result},
    },
    KiwoomQuoteSnapshot, KiwoomTradingStatus, MeritzOrderLifecycleStatus, MeritzOrderRow,
    MeritzOrdersSnapshot, MeritzPosition, MeritzQuoteSnapshot, MeritzTradingStatus, OrderSide,
};

fn side_str(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

pub(crate) fn serialize_meritz_position(pos: &MeritzPosition) -> Value {
    json!({
        "symbol": pos.symbol,
        "name": pos.name,
        "market": pos.market.as_wire_str(),
        "currency": pos.market_value.currency().as_str(),
        "quantity": pos.quantity.value(),
        "sellable": pos.sellable.value(),
        "average_price": pos.average_price.amount(),
        "last_price": pos.last_price.amount(),
        "market_value": pos.market_value.amount(),
    })
}

pub(crate) fn serialize_meritz_order(row: &MeritzOrderRow) -> Value {
    let status = match row.status {
        MeritzOrderLifecycleStatus::Open => "open",
        MeritzOrderLifecycleStatus::Partial => "partial",
        MeritzOrderLifecycleStatus::Filled => "filled",
        MeritzOrderLifecycleStatus::Cancelled => "cancelled",
        MeritzOrderLifecycleStatus::Rejected => "rejected",
        MeritzOrderLifecycleStatus::Unknown => "unknown",
    };
    json!({
        "order_id": row.order_id,
        "symbol": row.symbol,
        "market": row.market.as_wire_str(),
        "side": row.side.map(side_str),
        "qty": row.quantity.value(),
        "filled_qty": row.filled.value(),
        "cancelled_qty": row.cancelled.value(),
        "remaining_qty": row.remaining.as_ref().map(|q| q.value()),
        "price": row.price.as_ref().map(|p| p.amount()),
        "fill_price": row.fill_price.as_ref().map(|p| p.amount()),
        "status": status,
    })
}

pub(crate) fn serialize_kiwoom_order_book(snap: &KiwoomQuoteSnapshot, mode: McpReadMode) -> Value {
    let status_str = match snap.trading_status {
        KiwoomTradingStatus::Normal => "normal",
        KiwoomTradingStatus::SuspendedOrUnknown => "suspended_or_unknown",
    };
    json!({
        "status": "ok",
        "venue": snap.quote.provider.as_wire_str(),
        "market": snap.quote.market.as_wire_str(),
        "product": snap.quote.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "symbol": snap.quote.symbol,
        "currency": snap.quote.price.currency().as_str(),
        "last_price": snap.quote.price.amount(),
        "best_bid": snap.bid.as_ref().map(|p| p.amount()),
        "best_ask": snap.ask.as_ref().map(|p| p.amount()),
        "prev_close": snap.prev_close.as_ref().map(|p| p.amount()),
        "trading_status": status_str,
        "observed_at": format_utc_instant(snap.quote.observed_at),
    })
}

pub(crate) fn serialize_meritz_order_book(snap: &MeritzQuoteSnapshot, mode: McpReadMode) -> Value {
    let status_str = match snap.trading_status {
        MeritzTradingStatus::Halted => "halted",
        MeritzTradingStatus::Unknown => "unknown",
    };
    json!({
        "status": "ok",
        "venue": snap.quote.provider.as_wire_str(),
        "market": snap.quote.market.as_wire_str(),
        "product": snap.quote.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "symbol": snap.quote.symbol,
        "currency": snap.quote.price.currency().as_str(),
        "last_price": snap.quote.price.amount(),
        "best_bid": snap.bid.as_ref().map(|p| p.amount()),
        "best_ask": snap.ask.as_ref().map(|p| p.amount()),
        "prev_close": snap.prev_close.as_ref().map(|p| p.amount()),
        "trading_status": status_str,
        "observed_at": format_utc_instant(snap.quote.observed_at),
    })
}

pub(crate) async fn call_get_order_book<C: Clock + ?Sized>(
    ctx: &DispatchCtx<'_, C>,
    args: &Map<String, Value>,
) -> Result<Value, McpRpcError> {
    let symbol = req_str(args, "symbol")?;
    let (scope, mode) = resolve_single_scope(args, ctx.policy, ctx.default_mode, false, false)?;
    let is_kiwoom = match scope.venue {
        Venue::Kiwoom => true,
        Venue::Meritz => false,
        Venue::Dbfi
        | Venue::Binance
        | Venue::Bitget
        | Venue::Okx
        | Venue::Kis
        | Venue::Grvt
        | Venue::Hyperliquid
        | Venue::Bybit
        | Venue::Toss
        | Venue::Nh
        | Venue::Ls
        | Venue::Kb => {
            let reason = format!("{}_order_book_not_supported", scope.venue.as_wire_str());
            return Ok(unsupported_result(&scope, mode, ctx.now, reason));
        }
    };
    let instrument = build_instrument(
        scope.venue,
        scope.market,
        scope.product,
        symbol,
        opt_str(args, "exchange")?,
        opt_str(args, "currency")?,
    )?;
    if is_kiwoom {
        let res = ctx
            .broker
            .kiwoom_quote(&scope, &instrument, ctx.clock, ctx.deadline)
            .await;
        Ok(map_observed(&scope, mode, ctx.now, res, |s| {
            serialize_kiwoom_order_book(&s, mode)
        }))
    } else {
        let res = ctx
            .broker
            .meritz_quote(&scope, &instrument, ctx.clock, ctx.deadline)
            .await;
        Ok(map_observed(&scope, mode, ctx.now, res, |s| {
            serialize_meritz_order_book(&s, mode)
        }))
    }
}

pub(crate) fn wrap_meritz_open_orders(
    res: Result<Observed<MeritzOrdersSnapshot>, ConnectorError>,
) -> Value {
    let checked = res.map(|obs| match obs {
        Observed::Known(snap)
            if snap
                .orders
                .iter()
                .any(|row| row.status == MeritzOrderLifecycleStatus::Unknown) =>
        {
            Observed::Unknown {
                reason: "meritz_open_orders_status_unknown".to_owned(),
            }
        }
        Observed::Known(snap) => Observed::Known(snap),
        Observed::Unknown { reason } => Observed::Unknown { reason },
    });
    wrap_section(checked, |snap| {
        snap.orders
            .iter()
            .filter(|row| is_meritz_open_order(row.status))
            .map(serialize_meritz_order)
            .collect()
    })
}

fn is_meritz_open_order(status: MeritzOrderLifecycleStatus) -> bool {
    match status {
        MeritzOrderLifecycleStatus::Open | MeritzOrderLifecycleStatus::Partial => true,
        MeritzOrderLifecycleStatus::Filled
        | MeritzOrderLifecycleStatus::Cancelled
        | MeritzOrderLifecycleStatus::Rejected
        | MeritzOrderLifecycleStatus::Unknown => false,
    }
}
