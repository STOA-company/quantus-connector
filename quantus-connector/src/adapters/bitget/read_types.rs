//! Read-only snapshot and query domain structs for the Bitget V2/V3 adapter.
use qb_types::{time::UtcInstant, Currency, Money, Price, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::bitget::types::{
        BitgetExchangeOrderState, BitgetMarginMode, BitgetOrderUnit, BitgetPlanType,
        BitgetPositionSide,
    },
    order::{IntentKey, OrderSide, OrderType},
};

/// Market rule row parsed from `/api/v2/spot/public/symbols` or `/api/v2/mix/market/contracts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetMarketRule {
    pub symbol: String,
    pub native_symbol: String,
    pub base: String,
    pub quote: String,
    pub price_tick: Option<Decimal>,
    pub amount_step: Option<Decimal>,
    pub min_qty: Option<Decimal>,
    pub min_notional: Option<Decimal>,
    pub active: bool,
    pub observed_at: UtcInstant,
}

/// Linear perpetual funding rate row (`GET /api/v2/mix/market/current-fund-rate`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetFundingRate {
    pub symbol: String,
    pub rate: Decimal,
    pub interval_hours: u32,
    pub next_funding_time_ms: i64,
    pub observed_at: UtcInstant,
}

/// Open USDT-linear perpetual position row (`total != 0`), Classic V2 or UTA V3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetPositionSnapshot {
    pub symbol: String,
    pub native_symbol: String,
    pub side: BitgetPositionSide,
    pub size: Qty,
    pub entry_price: Option<Price>,
    pub unrealized_pnl: Option<Money>,
    pub leverage: Option<Decimal>,
    pub liquidation_price: Option<Price>,
    pub margin_mode: Option<BitgetMarginMode>,
    /// Margin currency (`marginCoin`); `None` when absent or malformed.
    pub margin_coin: Option<Currency>,
    /// Isolated margin held by a UTA V3 position, without unrealized PnL (`positionBalance`).
    /// `None` on Classic V2, or when absent, malformed, or negative.
    pub position_balance: Option<Money>,
    pub created_at_ms: i64,
    pub observed_at: UtcInstant,
}

/// Symbol-level margin mode and leverage snapshot (`GET /api/v2/mix/account/account`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetLeverageSnapshot {
    pub symbol: String,
    pub native_symbol: String,
    pub raw_margin_mode: String,
    pub margin_mode: Option<BitgetMarginMode>,
    pub requested_mode: BitgetMarginMode,
    /// `None` for isolated when long and short leverages differ.
    pub leverage: Option<Decimal>,
    pub crossed_margin_leverage: Option<Decimal>,
    pub isolated_long_leverage: Option<Decimal>,
    pub isolated_short_leverage: Option<Decimal>,
    pub observed_at: UtcInstant,
}

/// Lookup identifier for Bitget single-order queries (exactly one of `order_id` or `client_oid`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetOrderLookup {
    pub symbol: String,
    pub order_id: Option<String>,
    pub client_oid: Option<String>,
}

impl BitgetOrderLookup {
    pub fn by_order_id(symbol: impl Into<String>, order_id: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: Some(order_id.into()),
            client_oid: None,
        }
    }

    pub fn by_client_oid(symbol: impl Into<String>, client_oid: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: None,
            client_oid: Some(client_oid.into()),
        }
    }
}

/// Read-only Bitget order snapshot separating Spot market buy quote budget from base quantities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetOrderStatusSnapshot {
    pub order_id: String,
    pub client_oid: Option<String>,
    pub symbol: String,
    pub native_symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub unit: BitgetOrderUnit,
    pub state: BitgetExchangeOrderState,
    /// Requested base quantity (`None` for Spot market BUY quote-budget orders).
    pub requested_base_qty: Option<Qty>,
    /// Requested quote budget (`Some` strictly for Spot market BUY orders).
    pub requested_quote_amount: Option<Money>,
    /// Executed base quantity (`baseVolume` on V2, `cumExecQty` on V3).
    pub filled_base_qty: Qty,
    /// `Some(0)` on terminal orders; `None` on open Spot market BUY quote-budget orders.
    pub remaining_base_qty: Option<Qty>,
    /// Executed quote value (`quoteVolume` on V2, `cumExecValue` on V3).
    pub quote_volume: Option<Money>,
    pub price: Option<Price>,
    pub avg_price: Option<Price>,
    pub reduce_only: bool,
    pub margin_mode: Option<BitgetMarginMode>,
    pub created_at_ms: i64,
    pub observed_at: UtcInstant,
}

/// Query parameters for `fetch_bitget_my_trades`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetMyTradesQuery {
    pub symbol: String,
    pub order_id: Option<String>,
    pub since_ms: Option<i64>,
    pub limit: Option<u16>,
}

impl BitgetMyTradesQuery {
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: None,
            since_ms: None,
            limit: None,
        }
    }

    pub fn with_order_id(mut self, order_id: impl Into<String>) -> Self {
        self.order_id = Some(order_id.into());
        self
    }

    pub fn with_since_ms(mut self, since_ms: i64) -> Self {
        self.since_ms = Some(since_ms);
        self
    }

    pub fn with_limit(mut self, limit: u16) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// Parsed account trade fill (`spot/trade/fills`, `mix/order/fills`, or UTA `v3/trade/fills`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetTradeFill {
    pub trade_id: String,
    pub order_id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub price: Price,
    pub qty: Qty,
    pub fee: Decimal,
    pub fee_asset: String,
    pub timestamp_ms: i64,
}

/// Parsed pending conditional TP/SL protection order (`mix/order/orders-plan-pending`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetAlgoOrderSnapshot {
    pub algo_id: String,
    pub client_oid: Option<String>,
    pub symbol: String,
    pub plan_type: BitgetPlanType,
    pub tp_trigger: Option<Price>,
    pub sl_trigger: Option<Price>,
    pub qty: Qty,
    pub state: String,
    pub reduce_only: bool,
    pub observed_at: UtcInstant,
}

/// Target order reconciled across Bitget order status + fills into `OrderLedgerPort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetReconcileTarget {
    pub intent_key: IntentKey,
    pub symbol: String,
    pub order_id: Option<String>,
}

impl BitgetReconcileTarget {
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
