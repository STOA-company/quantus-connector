//! Plain data types for the Hyperliquid rebalance planner (re-exported from [`super::order_plan`]).
use std::collections::BTreeMap;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        account::HlPerpCatalog,
        env::HlEnv,
        errors::HlError,
        order_wire::{HlGrouping, HlOrderTypeSpec},
        precision::HlInstrumentSpec,
    },
    order::OrderSide,
};

/// Plain, deterministic planner output for one rebalance leg.
///
/// This is data only: it carries no signer, nonce, ledger, or transport.
/// It records the inputs a later execution layer would need to re-verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlPlannedOrder {
    pub env: HlEnv,
    pub account_id: String,
    pub spec: HlInstrumentSpec,
    pub side: OrderSide,
    pub size: Decimal,
    pub limit_px: Decimal,
    /// Mid price (`(bid + ask) / 2`) the leg was sized against.
    pub reference_px: Decimal,
    /// Observation timestamp of the market and position inputs.
    pub observed_at: UtcInstant,
    pub order_type: HlOrderTypeSpec,
    pub reduce_only: bool,
    pub grouping: HlGrouping,
    pub attach_builder: bool,
    /// Account equity in USDC the plan was computed against (`> 0`).
    pub equity_usd: Decimal,
    /// Gross notional across all open positions assumed before this leg.
    pub pre_gross_notional_usd: Decimal,
    /// Signed current base size of this coin (`> 0` long, `< 0` short, `0` flat).
    pub current_coin_position_sz: Decimal,
    /// Aggregate resting open-order notional that could add gross exposure.
    pub open_orders_notional_usd: Decimal,
}

/// Single target weight entry for portfolio rebalancing (signed: `> 0` long, `< 0` short, `0` flat).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlTargetWeight {
    pub coin: String,
    pub target_weight: Decimal,
}

/// Per-coin market reference quote (`bid`, `ask`) for deterministic planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlCoinPriceRef {
    pub bid: Decimal,
    pub ask: Decimal,
}

impl HlCoinPriceRef {
    pub fn checked_mid(self) -> Result<Decimal, HlError> {
        let sum = self
            .bid
            .checked_add(self.ask)
            .ok_or_else(|| HlError::precision("hl_plan_mid_overflow"))?;
        sum.checked_div(Decimal::from(2_u32))
            .ok_or_else(|| HlError::precision("hl_plan_mid_div_overflow"))
    }
}

/// Margin mode the caller has confirmed for the account being planned.
///
/// The planner supports `Isolated` at no more than 1x gross. `Cross` is always rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlMarginMode {
    Isolated,
    Cross,
}

/// Pure planning inputs for generating Hyperliquid rebalance orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlPlanInput<'a> {
    /// Environment the plan is for; must equal the catalog's environment.
    pub env: HlEnv,
    pub account_id: String,
    pub equity_usd: Decimal,
    /// Hard-capped at 1x: any value above `1` is rejected.
    pub max_gross_leverage: Decimal,
    /// Must be `Isolated`; `Cross` is rejected.
    pub margin_mode: HlMarginMode,
    /// Slippage cap in bps (`None` selects `DEFAULT_HL_MARKET_SLIPPAGE_BPS = 50`; `Some(0)` enforces
    /// zero slippage). Limit prices are rounded inward so the resulting price never exceeds this cap.
    pub slippage_bps: Option<u16>,
    /// Aggregate notional of existing open resting orders that could add gross exposure.
    pub open_orders_notional_usd: Decimal,
    /// Observation timestamp attached to every planned order.
    pub observed_at: UtcInstant,
    pub attach_builder: bool,
    /// Sealed catalog every instrument is resolved from (never raw specs).
    pub catalog: &'a HlPerpCatalog,
    /// Origin the caller expects the catalog to have been fetched from.
    pub expected_origin: String,
    /// Planning time used for the catalog freshness check.
    pub now: UtcInstant,
    pub prices: BTreeMap<String, HlCoinPriceRef>,
    /// Current signed base sizes (`> 0` long, `< 0` short) across ALL open positions.
    pub current_positions: BTreeMap<String, Decimal>,
    pub targets: Vec<HlTargetWeight>,
}

/// Single order skipped or deferred during planning with explicit reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlSkippedOrder {
    pub coin: String,
    pub raw_delta_sz: Decimal,
    pub reason: String,
}

/// Result of deterministic portfolio rebalance planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlPlanReport {
    pub target_gross_leverage: Decimal,
    pub projected_peak_gross_leverage: Decimal,
    /// `true` when exposure-increasing legs were deferred until reduction legs are confirmed on-chain.
    pub requires_confirmed_reductions_before_increases: bool,
    pub orders: Vec<HlPlannedOrder>,
    pub skipped: Vec<HlSkippedOrder>,
}
