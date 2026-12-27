//! JSON serializers for read-only position, order, and execution snapshots using public crate exports only.
use serde_json::{json, Value};

use crate::{
    mcp::protocol::format_utc_instant, BybitExchangeOrderState, BybitMarginMode,
    BybitOrderStatusSnapshot, BybitPositionSide, BybitPositionSnapshot, GrvtOrderStatusSnapshot,
    GrvtPerpState, GrvtPositionSide, KbOrderRow, KbPosition, KisDailyOrderRow, KisOrderStatus,
    KisUsHolding, KisUsOrderRow, KiwoomOrderLifecycleStatus, KiwoomOrderRow, KiwoomPosition,
    NhOrderLifecycleStatus, NhOrderRow, NhPosition, OkxExchangeOrderState, OkxOrderStatusSnapshot,
    OrderSide, OrderType, TossOrderSnapshot, TossOrderStatus, TossPositionSnapshot,
};

fn side_str(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

fn order_type_str(kind: OrderType) -> &'static str {
    match kind {
        OrderType::Limit => "limit",
        OrderType::Market => "market",
    }
}

pub(crate) fn serialize_bybit_position(pos: &BybitPositionSnapshot) -> Value {
    let side = match pos.side {
        BybitPositionSide::Long => "long",
        BybitPositionSide::Short => "short",
    };
    json!({
        "symbol": pos.symbol,
        "native_symbol": pos.native_symbol,
        "side": side,
        "size": pos.size.value(),
        "avg_price": pos.avg_price.as_ref().map(|p| p.amount()),
        "currency": pos.avg_price.as_ref().map(|p| p.currency().as_str()),
        "unrealised_pnl": pos.unrealised_pnl.as_ref().map(|m| m.amount()),
        "leverage": pos.leverage.map(|d| d.normalize().to_string()),
        "liq_price": pos.liq_price.as_ref().map(|p| p.amount()),
        "margin_mode": pos.margin_mode.map(BybitMarginMode::as_wire_str),
        "observed_at": format_utc_instant(pos.observed_at),
    })
}

pub(crate) fn serialize_grvt_perp_state(state: &GrvtPerpState) -> Vec<Value> {
    match &state.position {
        Some(pos) => {
            let side = match pos.side {
                GrvtPositionSide::Long => "long",
                GrvtPositionSide::Short => "short",
            };
            vec![json!({
                "symbol": pos.instrument,
                "side": side,
                "size": pos.size.value(),
                "leverage": state.leverage,
                "margin_mode": pos.margin_mode.as_wire_str(),
                "entry_price": pos.entry_price.as_ref().map(|p| p.amount()),
                "currency": pos.entry_price.as_ref().map(|p| p.currency().as_str()),
                "liquidation_price": pos.liquidation_price.as_ref().map(|p| p.amount()),
                "pending_order_ids": state.pending_order_ids,
                "observed_at": format_utc_instant(state.observed_at),
            })]
        }
        None => Vec::new(),
    }
}

pub(crate) fn serialize_kis_us_holding(holding: &KisUsHolding) -> Value {
    json!({
        "symbol": holding.symbol,
        "name": holding.name,
        "exchange_code": holding.exchange_code,
        "currency": holding.market_value.currency().as_str(),
        "quantity": holding.quantity.value(),
        "sellable": holding.sellable.value(),
        "average_price": holding.average_price.amount(),
        "last_price": holding.last_price.amount(),
        "market_value": holding.market_value.amount(),
    })
}

pub(crate) fn serialize_kiwoom_position(pos: &KiwoomPosition) -> Value {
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

pub(crate) fn serialize_toss_position(pos: &TossPositionSnapshot) -> Value {
    json!({
        "symbol": pos.symbol,
        "name": pos.name,
        "market": pos.market.as_wire_str(),
        "currency": pos.currency.as_str(),
        "quantity": pos.quantity,
        "sellable": pos.sellable,
        "quantity_exact": pos.quantity_exact.map(|d| d.normalize().to_string()),
        "sellable_exact": pos.sellable_exact.map(|d| d.normalize().to_string()),
        "average_price": pos.average_price.amount(),
        "last_price": pos.last_price.amount(),
        "market_value": pos.market_value.amount(),
        "observed_at": format_utc_instant(pos.observed_at),
    })
}

pub(crate) fn serialize_bybit_order(order: &BybitOrderStatusSnapshot) -> Value {
    let state = match order.state {
        BybitExchangeOrderState::New => "new",
        BybitExchangeOrderState::PartiallyFilled => "partially_filled",
        BybitExchangeOrderState::Untriggered => "untriggered",
        BybitExchangeOrderState::Filled => "filled",
        BybitExchangeOrderState::Cancelled => "cancelled",
        BybitExchangeOrderState::PartiallyFilledCanceled => "partially_filled_canceled",
        BybitExchangeOrderState::Rejected => "rejected",
        BybitExchangeOrderState::Deactivated => "deactivated",
    };
    json!({
        "order_id": order.order_id,
        "client_order_id": order.order_link_id,
        "symbol": order.symbol,
        "side": side_str(order.side),
        "order_type": order_type_str(order.order_type),
        "state": state,
        "qty": order.qty.value(),
        "filled_qty": order.cum_exec_qty.value(),
        "price": order.price.as_ref().map(|p| p.amount()),
        "avg_price": order.avg_price.as_ref().map(|p| p.amount()),
        "reduce_only": order.reduce_only,
        "observed_at": format_utc_instant(order.observed_at),
    })
}

pub(crate) fn serialize_okx_order(order: &OkxOrderStatusSnapshot) -> Value {
    let state = match order.state {
        OkxExchangeOrderState::Live => "live",
        OkxExchangeOrderState::PartiallyFilled => "partially_filled",
        OkxExchangeOrderState::Filled => "filled",
        OkxExchangeOrderState::Canceled => "canceled",
        OkxExchangeOrderState::MmpCanceled => "mmp_canceled",
    };
    json!({
        "order_id": order.ord_id,
        "client_order_id": order.cl_ord_id,
        "symbol": order.inst_id,
        "state": state,
        "qty": order.sz.value(),
        "filled_qty": order.acc_fill_sz.value(),
        "avg_price": order.avg_px.as_ref().map(|p| p.amount()),
        "observed_at": format_utc_instant(order.observed_at),
    })
}

pub(crate) fn serialize_grvt_order(order: &GrvtOrderStatusSnapshot) -> Value {
    json!({
        "order_id": order.order_id,
        "client_order_id": order.client_order_id,
        "symbol": order.instrument,
        "side": side_str(order.side),
        "is_market": order.is_market,
        "status": order.status.as_str(),
        "qty": order.size.value(),
        "filled_qty": order.traded_size.value(),
        "remaining_qty": order.remaining_qty.value(),
        "limit_price": order.limit_price.as_ref().map(|p| p.amount()),
        "avg_fill_price": order.avg_fill_price.as_ref().map(|p| p.amount()),
        "observed_at": format_utc_instant(order.observed_at),
    })
}

fn kis_status_str(status: KisOrderStatus) -> &'static str {
    match status {
        KisOrderStatus::Open => "open",
        KisOrderStatus::Partial => "partial",
        KisOrderStatus::Filled => "filled",
        KisOrderStatus::Cancelled => "cancelled",
        KisOrderStatus::Unknown => "unknown",
    }
}

pub(crate) fn serialize_kis_daily_order(row: &KisDailyOrderRow) -> Value {
    json!({
        "order_date": row.order_date,
        "order_id": row.order_id,
        "original_order_id": row.original_order_id,
        "symbol": row.symbol,
        "side": row.side.map(side_str),
        "qty": row.order_qty.value(),
        "filled_qty": row.filled_qty.value(),
        "remaining_qty": row.remaining_qty.value(),
        "cancelled_flag": row.cancelled_flag,
        "order_price": row.order_price.as_ref().map(|p| p.amount()),
        "avg_fill_price": row.avg_fill_price.as_ref().map(|p| p.amount()),
        "status": kis_status_str(row.status),
    })
}

pub(crate) fn serialize_kis_us_order(row: &KisUsOrderRow) -> Value {
    json!({
        "order_id": row.order_id,
        "original_order_id": row.original_order_id,
        "symbol": row.symbol,
        "order_date": row.order_date,
        "order_time": row.order_time,
        "exchange_code": row.exchange_code,
        "qty": row.order_qty.value(),
        "filled_qty": row.filled_qty.value(),
        "remaining_qty": row.remaining_qty.value(),
        "fill_price": row.fill_price.as_ref().map(|p| p.amount()),
        "status": kis_status_str(row.status),
    })
}

pub(crate) fn serialize_kiwoom_order(row: &KiwoomOrderRow) -> Value {
    let status = match row.status {
        KiwoomOrderLifecycleStatus::Open => "open",
        KiwoomOrderLifecycleStatus::Partial => "partial",
        KiwoomOrderLifecycleStatus::Filled => "filled",
        KiwoomOrderLifecycleStatus::Cancelled => "cancelled",
        KiwoomOrderLifecycleStatus::Unknown => "unknown",
    };
    json!({
        "order_id": row.order_id,
        "symbol": row.symbol,
        "market": row.market.as_wire_str(),
        "side": row.side.map(side_str),
        "qty": row.quantity.value(),
        "filled_qty": row.filled.value(),
        "cancelled_qty": row.cancelled.value(),
        "remaining_qty": row.remaining.value(),
        "price": row.price.as_ref().map(|p| p.amount()),
        "fill_price": row.fill_price.as_ref().map(|p| p.amount()),
        "status": status,
    })
}

pub(crate) fn serialize_toss_order(order: &TossOrderSnapshot) -> Value {
    let status = match order.status {
        TossOrderStatus::Open => "open",
        TossOrderStatus::Partial => "partial",
        TossOrderStatus::Filled => "filled",
        TossOrderStatus::Cancelled => "cancelled",
        TossOrderStatus::Rejected => "rejected",
        TossOrderStatus::Unknown => "unknown",
    };
    json!({
        "order_id": order.order_id,
        "client_order_id": order.client_order_id,
        "symbol": order.symbol,
        "market": order.market.as_wire_str(),
        "qty": order.quantity.map(|d| d.normalize().to_string()),
        "order_amount": order.order_amount.map(|d| d.normalize().to_string()),
        "filled_qty": order.filled.normalize().to_string(),
        "cancelled_qty": order.cancelled.map(|d| d.normalize().to_string()),
        "remaining_qty": order.remaining.map(|d| d.normalize().to_string()),
        "status": status,
        "observed_at": format_utc_instant(order.observed_at),
    })
}

pub(crate) fn serialize_nh_position(pos: &NhPosition) -> Value {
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

pub(crate) fn serialize_nh_order(row: &NhOrderRow) -> Value {
    let status = match row.status {
        NhOrderLifecycleStatus::Open => "open",
        NhOrderLifecycleStatus::Partial => "partial",
        NhOrderLifecycleStatus::Filled => "filled",
        NhOrderLifecycleStatus::Cancelled => "cancelled",
        NhOrderLifecycleStatus::Unknown => "unknown",
    };
    json!({
        "order_id": row.order_id,
        "original_order_id": row.original_order_id,
        "symbol": row.symbol,
        "market": row.market.as_wire_str(),
        "side": row.side.map(side_str),
        "order_type": row.order_type.map(order_type_str),
        "qty": row.quantity.value(),
        "filled_qty": row.filled.value(),
        "cancelled_qty": row.cancelled.value(),
        "remaining_qty": row.remaining.value(),
        "price": row.price.amount(),
        "fill_price": row.fill_price.as_ref().map(|p| p.amount()),
        "kr_venue": row.kr_venue.map(|v| v.as_wire_str()),
        "status": status,
    })
}

pub(crate) fn serialize_kb_position(pos: &KbPosition) -> Value {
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

pub(crate) fn serialize_kb_order(row: &KbOrderRow) -> Value {
    json!({
        "order_id": row.order_id,
        "symbol": row.symbol,
        "market": row.market.as_wire_str(),
        "side": row.side.map(side_str),
        "qty": row.quantity.value(),
        "filled_qty": row.filled.value(),
        "confirmed_cancelled_qty": row.confirmed_cancelled.value(),
        "remaining_qty": row.remaining.value(),
        "price": row.price.as_ref().map(|p| p.amount()),
        "fill_price": row.fill_price.as_ref().map(|p| p.amount()),
        "status": row.status.as_wire_str(),
    })
}
