//! JSON serializers and portfolio order wrapper for LS Securities read snapshots.
use qb_types::Observed;
use serde_json::{json, Value};

use crate::{
    core::ConnectorError, mcp::tools_portfolio::wrap_section, LsOrderLifecycleStatus, LsOrderRow,
    LsOrdersSnapshot, LsPosition,
};

pub(crate) fn serialize_ls_position(pos: &LsPosition) -> Value {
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

pub(crate) fn serialize_ls_order(row: &LsOrderRow) -> Value {
    let status = match row.status {
        LsOrderLifecycleStatus::Open => "open",
        LsOrderLifecycleStatus::Partial => "partial",
        LsOrderLifecycleStatus::Filled => "filled",
        LsOrderLifecycleStatus::Cancelled => "cancelled",
        LsOrderLifecycleStatus::Rejected => "rejected",
        LsOrderLifecycleStatus::Unknown => "unknown",
    };
    json!({
        "order_id": row.order_id,
        "original_order_id": row.original_order_id,
        "symbol": row.symbol,
        "market": row.market.as_wire_str(),
        "venue_code": row.venue_code,
        "qty": row.quantity.as_ref().map(qb_types::Qty::value),
        "filled_qty": row.filled.as_ref().map(qb_types::Qty::value),
        "cancelled_qty": row.confirmed_cancelled.value(),
        "remaining_qty": row.remaining.value(),
        "price": row.price.as_ref().map(qb_types::Price::amount),
        "fill_price": row.fill_price.as_ref().map(qb_types::Price::amount),
        "status": status,
    })
}

pub(crate) fn wrap_ls_open_orders(
    res: Result<Observed<LsOrdersSnapshot>, ConnectorError>,
) -> Value {
    let observed = res.map(|obs| match obs {
        Observed::Known(snap)
            if snap
                .orders
                .iter()
                .any(|row| row.status == LsOrderLifecycleStatus::Unknown) =>
        {
            Observed::Unknown {
                reason: "ls_open_orders_status_unknown".to_owned(),
            }
        }
        Observed::Known(snap) => Observed::Known(snap),
        Observed::Unknown { reason } => Observed::Unknown { reason },
    });
    wrap_section(observed, |snap| {
        snap.orders
            .iter()
            .filter(|row| {
                matches!(
                    row.status,
                    LsOrderLifecycleStatus::Open | LsOrderLifecycleStatus::Partial
                )
            })
            .map(serialize_ls_order)
            .collect()
    })
}
