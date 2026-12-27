//! Read-only Hyperliquid `/info` DTOs using exact `Decimal` arithmetic (zero floats).
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{env::HlEnv, precision::HlInstrumentSpec},
    order::OrderSide,
};

/// Hyperliquid `/info` per-request response limit for `userFills` and `userFillsByTime`.
pub const HL_USER_FILLS_PAGE_LIMIT: usize = 2_000;

/// Hyperliquid retention cap on `userFillsByTime` (only the latest 10,000 fills are retained).
pub const HL_USER_FILLS_RETENTION_LIMIT: usize = 10_000;

/// Dynamic market context returned alongside universe metadata in `metaAndAssetCtxs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlAssetCtx {
    pub mark_px: Decimal,
    pub mid_px: Option<Decimal>,
    pub oracle_px: Option<Decimal>,
    pub funding: Decimal,
    pub open_interest: Decimal,
    pub day_ntl_vlm: Decimal,
}

/// Combined perpetual asset metadata + live market context entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlUniverseEntry {
    pub spec: HlInstrumentSpec,
    pub ctx: HlAssetCtx,
    /// Metadata `isDelisted` flag. A delisted asset keeps its original `universe` position (so every
    /// later `asset_index` stays correct) but must never be resolved for planning.
    pub is_delisted: bool,
}

/// Environment-scoped snapshot returned by `POST /info {"type": "metaAndAssetCtxs"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlUniverseSnapshot {
    pub env: HlEnv,
    pub entries: Vec<HlUniverseEntry>,
    pub observed_at: UtcInstant,
}

impl HlUniverseSnapshot {
    pub fn find_coin(&self, coin: &str) -> Option<&HlUniverseEntry> {
        self.entries
            .iter()
            .find(|e| e.spec.coin.eq_ignore_ascii_case(coin))
    }
}

/// Account margin summary parsed from `clearinghouseState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlMarginSummary {
    pub account_value: Decimal,
    pub total_ntl_pos: Decimal,
    pub total_raw_usd: Decimal,
    pub total_margin_used: Decimal,
    pub withdrawable: Decimal,
}

/// Single open perpetual position parsed from `clearinghouseState.assetPositions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlPosition {
    pub coin: String,
    /// Signed base size (`> 0` long, `< 0` short).
    pub szi: Decimal,
    pub entry_px: Option<Decimal>,
    pub position_value: Decimal,
    pub unrealized_pnl: Decimal,
    pub leverage: u32,
    pub is_cross: bool,
    pub liquidation_px: Option<Decimal>,
    pub margin_used: Decimal,
}

/// Account clearinghouse snapshot returned by `POST /info {"type": "clearinghouseState"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlClearinghouseState {
    pub user_address: String,
    pub margin_summary: HlMarginSummary,
    pub positions: Vec<HlPosition>,
    pub observed_at: UtcInstant,
    /// The exchange's own state time (`time`, ms); `None` when the response omitted it.
    pub exchange_time_ms: Option<u64>,
}

/// Single open order row returned by `POST /info {"type": "openOrders"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlOpenOrder {
    pub coin: String,
    pub side: OrderSide,
    pub limit_px: Decimal,
    pub sz: Decimal,
    pub orig_sz: Option<Decimal>,
    pub oid: u64,
    pub timestamp_ms: u64,
    pub cloid: Option<String>,
    pub reduce_only: bool,
}

/// Single price level in a Hyperliquid L2 order book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlL2Level {
    pub px: Decimal,
    pub sz: Decimal,
    pub n: u64,
}

/// L2 book snapshot returned by `POST /info {"type": "l2Book"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlL2Book {
    pub coin: String,
    pub time_ms: u64,
    pub bids: Vec<HlL2Level>,
    pub asks: Vec<HlL2Level>,
    pub observed_at: UtcInstant,
}

impl HlL2Book {
    pub fn best_bid(&self) -> Option<Decimal> {
        self.bids.first().map(|lvl| lvl.px)
    }

    pub fn best_ask(&self) -> Option<Decimal> {
        self.asks.first().map(|lvl| lvl.px)
    }

    pub fn mid_price(&self) -> Option<Decimal> {
        let bid = self.best_bid()?;
        let ask = self.best_ask()?;
        bid.checked_add(ask)?.checked_div(Decimal::from(2_u32))
    }
}

/// Single fill record returned by `POST /info {"type": "userFills" | "userFillsByTime"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlUserFill {
    pub coin: String,
    pub px: Decimal,
    pub sz: Decimal,
    pub side: OrderSide,
    pub time_ms: u64,
    pub oid: u64,
    pub tid: u64,
    pub fee: Decimal,
    /// Fee currency exactly as reported (upper-cased); `None` when the response omitted `feeToken`.
    pub fee_token: Option<String>,
    pub crossed: bool,
    /// Realized PnL as reported; `None` when the response omitted `closedPnl` (not the same as `0`).
    pub closed_pnl: Option<Decimal>,
    pub cloid: Option<String>,
    pub hash: String,
}

/// Identifier an `orderStatus` request was made with; the response must echo the same order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlOrderLookup {
    Oid(u64),
    /// Normalized 128-bit client order id (`0x` + 32 hex).
    Cloid(String),
}

/// Canonical lifecycle state parsed from `POST /info {"type": "orderStatus"}`.
///
/// Every official terminal/rejected status maps to `Filled`, `Canceled`, `Rejected`, or
/// `MarginCanceled`; the exact wire string is kept in [`HlOrderStatusSnapshot::raw_status`].
/// A status this adapter does not know stays `Other`, which is **not** terminal (fail safe).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlOrderStatusState {
    Open,
    Filled,
    Canceled,
    Rejected,
    Triggered,
    MarginCanceled,
    UnknownOid,
    Other,
}

impl HlOrderStatusState {
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::Canceled | Self::Rejected | Self::MarginCanceled
        )
    }
}

/// Order status lookup response returned by `POST /info {"type": "orderStatus"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlOrderStatusSnapshot {
    pub state: HlOrderStatusState,
    /// Exact status string from the response (`unknownOid` for an unknown order).
    pub raw_status: String,
    pub coin: Option<String>,
    pub side: Option<OrderSide>,
    pub oid: Option<u64>,
    pub cloid: Option<String>,
    pub limit_px: Option<Decimal>,
    pub remaining_sz: Option<Decimal>,
    pub orig_sz: Option<Decimal>,
    pub order_timestamp_ms: Option<u64>,
    pub status_timestamp_ms: Option<u64>,
    pub observed_at: UtcInstant,
}
