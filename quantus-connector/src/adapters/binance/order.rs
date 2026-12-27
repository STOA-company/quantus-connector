//! Binance Spot/Linear order, cancel, and conditional protective exit request domain types.
use rust_decimal::Decimal;

use crate::{
    adapters::binance::{
        read_types::{BinanceAlgoExitKind, BinanceWorkingType},
        types::BinancePositionSide,
    },
    order::{IntentKey, OrderSide, OrderType, TimeInForce},
};

/// Type-level quantity unit preventing quote budgets from ever mixing with base/contract units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceOrderSize {
    /// Base asset quantity serialized as `quantity` on Spot orders.
    BaseQuantity(Decimal),
    /// Quote currency budget serialized as `quoteOrderQty` on Spot MARKET BUY orders only.
    QuoteBudget(Decimal),
    /// Linear perpetual contract count serialized as `quantity` on `POST /fapi/v1/order`.
    Contracts(Decimal),
}

impl BinanceOrderSize {
    pub const fn amount(self) -> Decimal {
        match self {
            Self::BaseQuantity(qty) | Self::QuoteBudget(qty) | Self::Contracts(qty) => qty,
        }
    }

    pub(crate) const fn unit_tag(self) -> &'static str {
        match self {
            Self::BaseQuantity(_) => "base_quantity",
            Self::QuoteBudget(_) => "quote_budget",
            Self::Contracts(_) => "contracts",
        }
    }
}

/// Single-order placement request for Spot (`POST /api/v3/order`) or Linear (`POST /fapi/v1/order`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceNewOrderRequest {
    pub symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub size: BinanceOrderSize,
    pub price: Option<Decimal>,
    pub time_in_force: Option<TimeInForce>,
    pub reduce_only: bool,
    pub position_side: Option<BinancePositionSide>,
    pub client_order_id: Option<String>,
    /// Quote-currency unit reference price required for `BaseQuantity` / `Contracts` MARKET orders.
    /// Bound into the SHA-256 fingerprint and `policy.max_notional` check; never sent on wire.
    pub market_reference_price: Option<Decimal>,
}

impl BinanceNewOrderRequest {
    pub fn spot_limit(
        symbol: impl Into<String>,
        side: OrderSide,
        base_qty: Decimal,
        price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Limit,
            size: BinanceOrderSize::BaseQuantity(base_qty),
            price: Some(price),
            time_in_force: Some(TimeInForce::Gtc),
            reduce_only: false,
            position_side: None,
            client_order_id: None,
            market_reference_price: None,
        }
    }

    pub fn spot_market_quote_buy(symbol: impl Into<String>, quote_budget: Decimal) -> Self {
        Self {
            symbol: symbol.into(),
            side: OrderSide::Buy,
            order_type: OrderType::Market,
            size: BinanceOrderSize::QuoteBudget(quote_budget),
            price: None,
            time_in_force: None,
            reduce_only: false,
            position_side: None,
            client_order_id: None,
            market_reference_price: None,
        }
    }

    pub fn spot_market_base(
        symbol: impl Into<String>,
        side: OrderSide,
        base_qty: Decimal,
        reference_price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Market,
            size: BinanceOrderSize::BaseQuantity(base_qty),
            price: None,
            time_in_force: None,
            reduce_only: false,
            position_side: None,
            client_order_id: None,
            market_reference_price: Some(reference_price),
        }
    }

    pub fn linear_limit(
        symbol: impl Into<String>,
        side: OrderSide,
        contracts: Decimal,
        price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Limit,
            size: BinanceOrderSize::Contracts(contracts),
            price: Some(price),
            time_in_force: Some(TimeInForce::Gtc),
            reduce_only: false,
            position_side: None,
            client_order_id: None,
            market_reference_price: None,
        }
    }

    pub fn linear_market(
        symbol: impl Into<String>,
        side: OrderSide,
        contracts: Decimal,
        reference_price: Decimal,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            side,
            order_type: OrderType::Market,
            size: BinanceOrderSize::Contracts(contracts),
            price: None,
            time_in_force: None,
            reduce_only: false,
            position_side: None,
            client_order_id: None,
            market_reference_price: Some(reference_price),
        }
    }

    pub fn with_time_in_force(mut self, tif: TimeInForce) -> Self {
        self.time_in_force = Some(tif);
        self
    }

    pub fn with_reduce_only(mut self, reduce_only: bool) -> Self {
        self.reduce_only = reduce_only;
        self
    }

    pub fn with_position_side(mut self, position_side: BinancePositionSide) -> Self {
        self.position_side = Some(position_side);
        self
    }

    pub fn with_client_order_id(mut self, client_order_id: impl Into<String>) -> Self {
        self.client_order_id = Some(client_order_id.into());
        self
    }

    pub fn with_market_reference_price(mut self, ref_price: Decimal) -> Self {
        self.market_reference_price = Some(ref_price);
        self
    }
}

/// Single-order cancellation request (`DELETE /api/v3/order` or `DELETE /fapi/v1/order`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceCancelOrderRequest {
    pub original_intent_key: IntentKey,
    pub symbol: String,
    pub order_id: String,
    pub orig_client_order_id: Option<String>,
}

impl BinanceCancelOrderRequest {
    pub fn new(
        original_intent_key: IntentKey,
        symbol: impl Into<String>,
        order_id: impl Into<String>,
    ) -> Self {
        Self {
            original_intent_key,
            symbol: symbol.into(),
            order_id: order_id.into(),
            orig_client_order_id: None,
        }
    }

    pub fn with_orig_client_order_id(mut self, client_order_id: impl Into<String>) -> Self {
        self.orig_client_order_id = Some(client_order_id.into());
        self
    }
}

/// Linear-only attached protective exit leg (`POST /fapi/v1/algoOrder`, `reduceOnly=true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceAttachedExitRequest {
    pub parent_intent_key: IntentKey,
    pub parent_client_order_id: String,
    pub parent_order_id: Option<String>,
    pub symbol: String,
    pub side: OrderSide,
    pub exit_kind: BinanceAlgoExitKind,
    pub quantity: Decimal,
    pub trigger_price: Decimal,
    pub working_type: Option<BinanceWorkingType>,
    pub position_side: Option<BinancePositionSide>,
    pub client_algo_id: Option<String>,
}

impl BinanceAttachedExitRequest {
    pub fn new(
        parent_intent_key: IntentKey,
        parent_client_order_id: impl Into<String>,
        symbol: impl Into<String>,
        exit_kind: BinanceAlgoExitKind,
        quantity: Decimal,
        trigger_price: Decimal,
    ) -> Self {
        let closing_side = match parent_intent_key.side {
            OrderSide::Buy => OrderSide::Sell,
            OrderSide::Sell => OrderSide::Buy,
        };
        Self {
            parent_intent_key,
            parent_client_order_id: parent_client_order_id.into(),
            parent_order_id: None,
            symbol: symbol.into(),
            side: closing_side,
            exit_kind,
            quantity,
            trigger_price,
            working_type: Some(BinanceWorkingType::ContractPrice),
            position_side: None,
            client_algo_id: None,
        }
    }

    pub fn with_parent_order_id(mut self, parent_order_id: impl Into<String>) -> Self {
        self.parent_order_id = Some(parent_order_id.into());
        self
    }

    pub fn with_working_type(mut self, working_type: BinanceWorkingType) -> Self {
        self.working_type = Some(working_type);
        self
    }

    pub fn with_position_side(mut self, position_side: BinancePositionSide) -> Self {
        self.position_side = Some(position_side);
        self
    }

    pub fn with_client_algo_id(mut self, client_algo_id: impl Into<String>) -> Self {
        self.client_algo_id = Some(client_algo_id.into());
        self
    }
}

/// Linear-only single algo-order cancellation request (`DELETE /fapi/v1/algoOrder`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceCancelAlgoOrderRequest {
    pub original_exit_intent_key: IntentKey,
    pub symbol: String,
    pub algo_id: String,
    pub client_algo_id: Option<String>,
}

impl BinanceCancelAlgoOrderRequest {
    pub fn new(
        original_exit_intent_key: IntentKey,
        symbol: impl Into<String>,
        algo_id: impl Into<String>,
    ) -> Self {
        Self {
            original_exit_intent_key,
            symbol: symbol.into(),
            algo_id: algo_id.into(),
            client_algo_id: None,
        }
    }

    pub fn with_client_algo_id(mut self, client_algo_id: impl Into<String>) -> Self {
        self.client_algo_id = Some(client_algo_id.into());
        self
    }
}
