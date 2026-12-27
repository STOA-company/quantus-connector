//! Exact KRW price-tier tick ladder (`tick_at`, alignment, rounding) and market public rules.
//!
//! Matches the published venue tick tables and the default
//! `KRW_LIMIT_QTY_STEP_UNPUBLISHED` (venue publishes no limit-order quantity step).
use std::fmt;

use rust_decimal::Decimal;

use crate::adapters::krw_common::KrwVenue;

/// Unpublished limit-order quantity step (`1e-8`) used until the venue publishes one
/// for KRW venues that do not publish a limit order quantity increment (Upbit, Korbit).
pub const KRW_LIMIT_QTY_STEP_UNPUBLISHED: &str = "0.00000001";

/// Returns the unpublished limit quantity step fallback (`1e-8`) for venues without a published
/// limit `order_quantity` increment (`Upbit`, `Korbit`), or `None` when the venue publishes its own
/// (`Bithumb`).
pub fn unpublished_krw_limit_qty_step(venue: KrwVenue) -> Option<Decimal> {
    match venue {
        KrwVenue::Upbit | KrwVenue::Korbit => Some(Decimal::new(1, 8)),
        KrwVenue::Bithumb => None,
    }
}

/// Validation failure when constructing a [`KrwTickLadder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TickLadderValidationError {
    Empty,
    InvalidDecimal { field: &'static str },
    NegativeFloor,
    NonPositiveTick,
    DuplicateFloor,
}

impl fmt::Display for TickLadderValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("price_tick_ladder must not be empty"),
            Self::InvalidDecimal { field } => write!(f, "invalid decimal in {field}"),
            Self::NegativeFloor => f.write_str("min_price must be non-negative"),
            Self::NonPositiveTick => f.write_str("tick must be strictly positive"),
            Self::DuplicateFloor => f.write_str("price_tick_ladder has duplicate min_price"),
        }
    }
}

impl std::error::Error for TickLadderValidationError {}

/// Reason a dynamic market's tick ladder (Korbit `/v2/tickSizePolicy`) is absent (fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickLadderError {
    RequestFailed,
    Malformed,
}

impl TickLadderError {
    pub const fn as_code_str(self) -> &'static str {
        match self {
            Self::RequestFailed => "request_failed",
            Self::Malformed => "malformed",
        }
    }
}

/// Scope of a documented `amount_step` inside [`KrwPublicRules`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmountStepScope {
    /// Applies directly to order quantity (limit volume / market-sell volume) — Bithumb.
    OrderQuantity,
    /// Applies only to market-buy base fill truncation, NOT limit order input — Upbit FAQ.
    MarketBuyFill,
}

/// Single inclusive price-tier entry `(min_price, tick)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickTier {
    pub min_price: Decimal,
    pub tick: Decimal,
}

/// Immutable, ascending-sorted KRW price-tier tick ladder.
///
/// Boundary rule: `min_price` is **inclusive** — a price exactly on a floor takes that tier's
/// tick, and anything strictly below it takes the preceding tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwTickLadder {
    tiers: Vec<TickTier>,
}

impl KrwTickLadder {
    /// Validates and sorts `(min_price, tick)` pairs into an immutable [`KrwTickLadder`].
    pub fn from_tiers(raw: Vec<(Decimal, Decimal)>) -> Result<Self, TickLadderValidationError> {
        if raw.is_empty() {
            return Err(TickLadderValidationError::Empty);
        }
        let mut tiers = Vec::with_capacity(raw.len());
        for (min_price, tick) in raw {
            if min_price.is_sign_negative() && !min_price.is_zero() {
                return Err(TickLadderValidationError::NegativeFloor);
            }
            if tick <= Decimal::ZERO {
                return Err(TickLadderValidationError::NonPositiveTick);
            }
            tiers.push(TickTier {
                min_price: min_price.normalize(),
                tick: tick.normalize(),
            });
        }
        tiers.sort_by_key(|tier| tier.min_price);
        for window in tiers.windows(2) {
            if let (Some(a), Some(b)) = (window.first(), window.get(1)) {
                if a.min_price == b.min_price {
                    return Err(TickLadderValidationError::DuplicateFloor);
                }
            }
        }
        Ok(Self { tiers })
    }

    /// Parses static or wire `(min_price_str, tick_str)` pairs into a [`KrwTickLadder`].
    pub fn from_str_pairs(pairs: &[(&str, &str)]) -> Result<Self, TickLadderValidationError> {
        let mut raw = Vec::with_capacity(pairs.len());
        for (floor_str, tick_str) in pairs {
            let floor = crate::adapters::krw_common::json::parse_wire_decimal(floor_str)
                .ok_or(TickLadderValidationError::InvalidDecimal { field: "min_price" })?;
            let tick = crate::adapters::krw_common::json::parse_wire_decimal(tick_str)
                .ok_or(TickLadderValidationError::InvalidDecimal { field: "tick" })?;
            raw.push((floor, tick));
        }
        Self::from_tiers(raw)
    }

    pub fn tiers(&self) -> &[TickTier] {
        &self.tiers
    }

    /// Returns the applicable price tick at `price`, or `None` if `price <= 0` or below the first floor.
    pub fn tick_at(&self, price: Decimal) -> Option<Decimal> {
        if price <= Decimal::ZERO {
            return None;
        }
        let mut applicable = None;
        for tier in &self.tiers {
            if tier.min_price > price {
                break;
            }
            applicable = Some(tier.tick);
        }
        applicable
    }

    /// Returns `true` strictly when `price > 0`, falls within a tier, and is an exact integer
    /// multiple of `tick_at(price)`.
    pub fn is_aligned(&self, price: Decimal) -> bool {
        let Some(tick) = self.tick_at(price) else {
            return false;
        };
        is_step_aligned(price, tick)
    }

    /// Floors `price` down to the greatest tick-aligned price `<= price` that stays `> 0`.
    pub fn round_down(&self, price: Decimal) -> Option<Decimal> {
        let tick = self.tick_at(price)?;
        let steps = price.checked_div(tick)?.trunc();
        let candidate = steps.checked_mul(tick)?.normalize();
        if candidate <= Decimal::ZERO {
            return None;
        }
        let tier_tick = self.tick_at(candidate)?;
        if is_step_aligned(candidate, tier_tick) {
            Some(candidate)
        } else {
            let re_steps = candidate.checked_div(tier_tick)?.trunc();
            let snapped = re_steps.checked_mul(tier_tick)?.normalize();
            (snapped > Decimal::ZERO).then_some(snapped)
        }
    }

    /// Ceils `price` up to the smallest tick-aligned price `>= price` (re-aligning if rounding
    /// crosses into a higher price tier).
    pub fn round_up(&self, price: Decimal) -> Option<Decimal> {
        let tick = self.tick_at(price)?;
        let candidate = ceil_to_step(price, tick)?;
        let tier_tick = self.tick_at(candidate)?;
        if is_step_aligned(candidate, tier_tick) {
            Some(candidate)
        } else {
            ceil_to_step(candidate, tier_tick)
        }
    }
}

fn ceil_to_step(value: Decimal, step: Decimal) -> Option<Decimal> {
    let rem = value.checked_rem(step)?;
    if rem.is_zero() {
        return Some(value.normalize());
    }
    let floored = value.checked_sub(rem)?;
    Some(floored.checked_add(step)?.normalize())
}

/// Returns `true` iff `value > 0`, `step > 0`, and `value % step == 0` in exact decimal arithmetic.
pub fn is_step_aligned(value: Decimal, step: Decimal) -> bool {
    if value <= Decimal::ZERO || step <= Decimal::ZERO {
        return false;
    }
    value
        .checked_rem(step)
        .is_some_and(|remainder| remainder.is_zero())
}

/// Document-derived or policy-fetched public rules matching the reference client.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KrwPublicRules {
    pub amount_step: Option<Decimal>,
    pub amount_step_scope: Option<AmountStepScope>,
    pub amount_rounding: Option<&'static str>,
    pub min_quantity: Option<Decimal>,
    pub min_notional: Option<Decimal>,
    pub max_notional: Option<Decimal>,
    pub price_tick_ladder: Option<KrwTickLadder>,
    pub price_tick_ladder_error: Option<TickLadderError>,
    pub source: Option<&'static str>,
    pub verified_on: Option<&'static str>,
}

/// Spot trading pair metadata and effective KRW rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwMarket {
    pub venue: KrwVenue,
    pub symbol: String,
    pub native: String,
    pub base: String,
    pub quote: String,
    pub active: bool,
    pub warning: bool,
    pub price_tick: Option<Decimal>,
    pub amount_step: Option<Decimal>,
    pub min_notional: Option<Decimal>,
    pub public_rules: Option<KrwPublicRules>,
}

impl KrwMarket {
    /// Effective limit-order quantity increment following `CexAdapter.rules`:
    /// published `amount_step` first, then `public_rules.amount_step` only if scope is
    /// `OrderQuantity` (never Upbit's `MarketBuyFill` FAQ quantum!), then
    /// [`unpublished_krw_limit_qty_step`] (`1e-8`) for KRW quote markets.
    pub fn effective_limit_qty_step(&self) -> Option<Decimal> {
        if let Some(step) = self.amount_step.filter(|s| *s > Decimal::ZERO) {
            return Some(step);
        }
        if let Some(rules) = &self.public_rules {
            let scope_ok = matches!(
                rules.amount_step_scope,
                None | Some(AmountStepScope::OrderQuantity)
            );
            if scope_ok {
                if let Some(step) = rules.amount_step.filter(|s| *s > Decimal::ZERO) {
                    return Some(step);
                }
            }
        }
        if self.quote == "KRW" {
            return unpublished_krw_limit_qty_step(self.venue);
        }
        None
    }

    /// Returns the tick applicable at `price`: price-tier ladder wins over scalar `price_tick`.
    /// Returns `None` (fail-closed) if ladder is missing/errored or `price` is invalid/below floor.
    pub fn tick_at(&self, price: Decimal) -> Option<Decimal> {
        if price <= Decimal::ZERO {
            return None;
        }
        if let Some(rules) = &self.public_rules {
            if let Some(ladder) = &rules.price_tick_ladder {
                return ladder.tick_at(price);
            }
            if rules.price_tick_ladder_error.is_some() {
                return None;
            }
        }
        self.price_tick.filter(|t| *t > Decimal::ZERO)
    }

    /// Effective minimum notional in quote currency.
    pub fn effective_min_notional(&self) -> Option<Decimal> {
        self.min_notional
            .or_else(|| self.public_rules.as_ref().and_then(|r| r.min_notional))
            .filter(|v| *v > Decimal::ZERO)
    }
}
