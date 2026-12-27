//! Public read-only DTOs for GRVT perpetual state, order lookup/status, and instrument specs.
use qb_types::{time::UtcInstant, Price, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::grvt::errors::{GrvtOrderStatus, GrvtRejectReason},
    order::OrderSide,
};

/// Margin mode reported by GRVT perpetual endpoints (`ISOLATED` or `CROSS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtMarginMode {
    Isolated,
    Cross,
}

impl GrvtMarginMode {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Isolated => "ISOLATED",
            Self::Cross => "CROSS",
        }
    }
}

/// Direction of an open GRVT perpetual position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GrvtPositionSide {
    Long,
    Short,
}

/// Active perpetual position row observed from `/full/v1/positions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtPerpPosition {
    pub instrument: String,
    pub side: GrvtPositionSide,
    pub size: Qty,
    pub margin_mode: GrvtMarginMode,
    pub entry_price: Option<Price>,
    pub liquidation_price: Option<Price>,
}

/// Measured perpetual risk/position/open-order snapshot for one GRVT instrument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtPerpState {
    pub instrument: String,
    pub leverage: u32,
    pub max_leverage: Option<Decimal>,
    pub margin_mode: GrvtMarginMode,
    pub position: Option<GrvtPerpPosition>,
    pub pending_order_ids: Vec<String>,
    pub observed_at: UtcInstant,
}

/// Lookup target for `POST /full/v1/order` (`order_id` or `client_order_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtOrderLookup {
    pub instrument: String,
    pub order_id: Option<String>,
    pub client_order_id: Option<String>,
}

impl GrvtOrderLookup {
    pub fn by_order_id(instrument: impl Into<String>, order_id: impl Into<String>) -> Self {
        Self {
            instrument: instrument.into(),
            order_id: Some(order_id.into()),
            client_order_id: None,
        }
    }

    pub fn by_client_order_id(
        instrument: impl Into<String>,
        client_order_id: impl Into<String>,
    ) -> Self {
        Self {
            instrument: instrument.into(),
            order_id: None,
            client_order_id: Some(client_order_id.into()),
        }
    }
}

/// Read-only order snapshot parsed from `/full/v1/order` or `/full/v1/open_orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtOrderStatusSnapshot {
    pub order_id: Option<String>,
    pub client_order_id: Option<String>,
    pub instrument: String,
    pub side: OrderSide,
    pub is_market: bool,
    pub status: GrvtOrderStatus,
    pub reject_reason: Option<GrvtRejectReason>,
    pub size: Qty,
    pub traded_size: Qty,
    pub remaining_qty: Qty,
    pub limit_price: Option<Price>,
    pub avg_fill_price: Option<Price>,
    pub observed_at: UtcInstant,
}

/// Instrument contract rules required for GRVT order grid validation and EIP-712 signing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtInstrumentSpec {
    pub instrument: String,
    pub instrument_hash: String,
    pub base_decimals: u32,
    pub tick_size: Decimal,
    pub min_size: Decimal,
    pub min_notional: Option<Decimal>,
}
