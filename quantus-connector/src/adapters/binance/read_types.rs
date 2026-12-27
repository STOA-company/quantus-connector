//! Binance Spot/Linear order status, trade fill, conditional algo order, and reconcile DTOs.
use qb_types::{time::UtcInstant, Money, Price, Qty};

use crate::{
    adapters::binance::types::BinancePositionSide,
    order::{IntentKey, OrderSide, OrderType},
};

/// Exchange-reported order lifecycle status from Binance Spot/Linear REST APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceExchangeOrderState {
    New,
    PartiallyFilled,
    Filled,
    Canceled,
    PendingCancel,
    Rejected,
    Expired,
    ExpiredInMatch,
}

/// Lookup identifier for `GET /api/v3/order` or `GET /fapi/v1/order`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceOrderLookup {
    pub symbol: String,
    pub order_id: Option<String>,
    pub orig_client_order_id: Option<String>,
}

impl BinanceOrderLookup {
    pub fn by_order_id(symbol: impl Into<String>, order_id: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: Some(order_id.into()),
            orig_client_order_id: None,
        }
    }

    pub fn by_client_order_id(
        symbol: impl Into<String>,
        orig_client_order_id: impl Into<String>,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: None,
            orig_client_order_id: Some(orig_client_order_id.into()),
        }
    }
}

/// Read-only snapshot of a Binance Spot or Linear order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceOrderStatusSnapshot {
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub native_symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub state: BinanceExchangeOrderState,
    pub orig_qty: Qty,
    pub executed_qty: Qty,
    pub orig_quote_order_qty: Option<Money>,
    pub cumulative_quote_qty: Option<Money>,
    pub price: Option<Price>,
    pub avg_price: Option<Price>,
    pub reduce_only: bool,
    pub position_side: Option<BinancePositionSide>,
    pub time_ms: i64,
    pub observed_at: UtcInstant,
}

/// Query parameters for `GET /api/v3/myTrades` (Spot) and `GET /fapi/v1/userTrades` (Linear).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceMyTradesQuery {
    pub symbol: String,
    pub order_id: Option<String>,
    pub from_id: Option<u64>,
    pub start_time_ms: Option<i64>,
    pub limit: Option<u16>,
}

impl BinanceMyTradesQuery {
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: None,
            from_id: None,
            start_time_ms: None,
            limit: None,
        }
    }

    pub fn with_order_id(mut self, order_id: impl Into<String>) -> Self {
        self.order_id = Some(order_id.into());
        self
    }

    pub fn with_from_id(mut self, from_id: u64) -> Self {
        self.from_id = Some(from_id);
        self
    }

    pub fn with_start_time_ms(mut self, start_time_ms: i64) -> Self {
        self.start_time_ms = Some(start_time_ms);
        self
    }

    pub fn with_limit(mut self, limit: u16) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// Single trade execution fill row from `/api/v3/myTrades` or `/fapi/v1/userTrades`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceTradeFill {
    pub trade_id: String,
    pub order_id: String,
    pub symbol: String,
    pub native_symbol: String,
    pub side: OrderSide,
    pub price: Price,
    pub qty: Qty,
    pub commission: Option<Money>,
    pub time_ms: i64,
}

/// Working trigger price reference for Binance Linear conditional algo orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceWorkingType {
    ContractPrice,
    MarkPrice,
}

impl BinanceWorkingType {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::ContractPrice => "CONTRACT_PRICE",
            Self::MarkPrice => "MARK_PRICE",
        }
    }
}

/// Protective exit order type for Binance Linear `POST /fapi/v1/algoOrder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceAlgoExitKind {
    StopMarket,
    TakeProfitMarket,
}

impl BinanceAlgoExitKind {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::StopMarket => "STOP_MARKET",
            Self::TakeProfitMarket => "TAKE_PROFIT_MARKET",
        }
    }

    pub(crate) const fn short_tag(self) -> &'static str {
        match self {
            Self::StopMarket => "sl",
            Self::TakeProfitMarket => "tp",
        }
    }
}

/// Open conditional protective exit row from `GET /fapi/v1/openAlgoOrders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceAlgoOrderSnapshot {
    pub algo_id: String,
    pub client_algo_id: Option<String>,
    pub symbol: String,
    pub native_symbol: String,
    pub exit_kind: BinanceAlgoExitKind,
    pub side: Option<OrderSide>,
    pub quantity: Qty,
    pub trigger_price: Price,
    pub reduce_only: bool,
    pub algo_status: String,
    pub observed_at: UtcInstant,
}

/// Target order reconciled across Binance order status + myTrades/userTrades into `OrderLedgerPort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceReconcileTarget {
    pub intent_key: IntentKey,
    pub symbol: String,
    pub order_id: Option<String>,
}

impl BinanceReconcileTarget {
    pub fn new(intent_key: IntentKey, symbol: impl Into<String>) -> Self {
        Self {
            intent_key,
            symbol: symbol.into(),
            order_id: None,
        }
    }

    pub fn with_order_id(mut self, order_id: impl Into<String>) -> Self {
        self.order_id = Some(order_id.into());
        self
    }
}
