//! Pending-order book entries and the worst-case gross projection over them.
use std::collections::BTreeMap;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        env::hl_normalize_coin,
        errors::HlError,
        exposure_math::{notional, overflow, PendingSides},
        order::HlNewOrderRequest,
        order_evidence::{
            HlExposureEvidence, HL_MAX_EXCHANGE_LAG_MS, HL_MAX_EXCHANGE_LEAD_MS,
            HL_MAX_REF_PRICE_AGE_SECS,
        },
    },
    core::parse_strict_decimal,
    order::{IntentKey, OrderSide},
    reconcile::ReconcileSnapshot,
};

/// Every snapshot the gate still accepts has an exchange time at most this far in the past (its
/// maximum age plus the maximum exchange lag, plus the maximum clock lead), so older fills need no
/// tracking.
const LOT_HORIZON_MS: u64 = HL_MAX_REF_PRICE_AGE_SECS.unsigned_abs() * 1_000
    + HL_MAX_EXCHANGE_LAG_MS
    + HL_MAX_EXCHANGE_LEAD_MS;

/// Identity of one wallet snapshot: our observation time and the exchange's own state time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotId {
    observed_at: UtcInstant,
    exchange_ms: u64,
}

impl SnapshotId {
    pub(crate) fn of(evidence: &HlExposureEvidence) -> Self {
        Self {
            observed_at: evidence.observed_at,
            exchange_ms: evidence.exchange_time_ms,
        }
    }

    /// `true` only when the snapshot is later than the event on both clocks. `exchange_ms` is the
    /// exchange's own event time or, when only our clock is known, its `exchange_watermark_ms`.
    pub(crate) fn is_after(self, learned_at: UtcInstant, exchange_ms: u64) -> bool {
        self.observed_at.utc() > learned_at.utc() && self.exchange_ms > exchange_ms
    }
}

/// Signed quantity of one order together with the position it was evaluated against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingLeg {
    pub(crate) coin: String,
    pub(crate) side: OrderSide,
    pub(crate) reduce_only: bool,
    pub(crate) size: Decimal,
    pub(crate) worst_px: Decimal,
    position: Decimal,
    ref_px: Decimal,
    snapshot: SnapshotId,
}

impl PendingLeg {
    pub(crate) fn from_request(request: &HlNewOrderRequest) -> Result<Self, HlError> {
        let ref_px = request.market_ref.reference_px;
        Ok(Self {
            coin: hl_normalize_coin(&request.spec.coin)?,
            side: request.side,
            reduce_only: request.reduce_only,
            size: request.size,
            worst_px: request.limit_px.max(ref_px),
            position: request.exposure.current_coin_position_sz,
            ref_px,
            snapshot: SnapshotId::of(&request.exposure),
        })
    }
}

/// A fill that stays counted until a snapshot later than `learned_at` and `exchange_ms` arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FilledLot {
    pub(crate) qty: Decimal,
    pub(crate) exchange_ms: u64,
    pub(crate) learned_at: UtcInstant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingOrder {
    pub(crate) token: u64,
    leg: PendingLeg,
    /// Quantity that may still fill.
    pub(crate) open_qty: Decimal,
    /// When the exchange's acceptance was learned: on our clock, and as the latest exchange time that
    /// can correspond to it (`None` while in flight or uncertain).
    pub(crate) accepted_at: Option<(UtcInstant, u64)>,
    pub(crate) lots: BTreeMap<String, FilledLot>,
}

impl PendingOrder {
    pub(crate) fn in_flight(token: u64, leg: PendingLeg) -> Self {
        Self {
            token,
            open_qty: leg.size,
            leg,
            accepted_at: None,
            lots: BTreeMap::new(),
        }
    }

    pub(crate) fn is_settled(&self) -> bool {
        self.open_qty <= Decimal::ZERO && self.lots.is_empty()
    }

    /// Forgets fills that every still-acceptable snapshot necessarily shows.
    pub(crate) fn prune(&mut self, now: UtcInstant, now_ms: u64) {
        let oldest_observed = now.checked_sub_secs(HL_MAX_REF_PRICE_AGE_SECS);
        self.lots.retain(|_, lot| {
            lot.exchange_ms.saturating_add(LOT_HORIZON_MS) >= now_ms
                || oldest_observed.is_none_or(|t| t.utc() <= lot.learned_at.utc())
        });
    }

    /// Replaces the reply-derived lot with the individually reconciled fills.
    pub(crate) fn apply_fills(
        &mut self,
        snapshot: &ReconcileSnapshot,
        reply_lot: &str,
        observed_at: UtcInstant,
        observed_ms: u64,
    ) -> Result<(), HlError> {
        let mut fresh = Vec::new();
        let learned_at = self
            .lots
            .get(reply_lot)
            .map_or(observed_at, |lot| lot.learned_at);
        for (exec_id, fill) in &snapshot.fills {
            let qty = parse_strict_decimal(&fill.qty.value())
                .ok_or_else(|| HlError::precision("hl_exposure_invalid_fill_qty"))?;
            // Ledger fills keep whole seconds; use the last millisecond of that second.
            let exchange_ms = u64::try_from(fill.occurred_at_unix_secs)
                .ok()
                .and_then(|secs| secs.checked_mul(1_000)?.checked_add(999))
                .ok_or_else(|| HlError::parse("hl_exposure_invalid_fill_time"))?;
            let known = self.lots.contains_key(exec_id);
            if !known && exchange_ms.saturating_add(LOT_HORIZON_MS) >= observed_ms {
                fresh.push((
                    exec_id.clone(),
                    FilledLot {
                        qty,
                        exchange_ms,
                        learned_at,
                    },
                ));
            }
        }
        self.lots.remove(reply_lot);
        self.lots.extend(fresh);
        Ok(())
    }

    /// `true` when `snapshot` was taken after the exchange accepted this order, so the working
    /// remainder is part of the snapshot's open orders.
    fn listed_in(&self, snapshot: SnapshotId) -> bool {
        self.accepted_at
            .is_some_and(|(at, ms)| snapshot.is_after(at, ms))
    }

    fn unseen_fills(&self, snapshot: SnapshotId) -> Result<Decimal, HlError> {
        let mut total = Decimal::ZERO;
        for lot in self.lots.values() {
            if !snapshot.is_after(lot.learned_at, lot.exchange_ms) {
                total = total.checked_add(lot.qty).ok_or_else(overflow)?;
            }
        }
        Ok(total)
    }
}

/// Worst-case gross notional once the evaluated order is added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GrossProjection {
    pub(crate) gross_usd: Decimal,
    /// Part of `gross_usd` caused by the evaluated order itself.
    pub(crate) added_usd: Decimal,
}

/// All pending orders except the evaluated intent, seen from one wallet snapshot.
#[derive(Debug)]
pub(crate) struct PendingView<'a> {
    book: &'a BTreeMap<IntentKey, PendingOrder>,
    exclude: &'a IntentKey,
    snapshot: SnapshotId,
}

#[derive(Default)]
struct OtherCoin {
    sides: PendingSides,
    /// Position and price from the very same snapshot, when an order was evaluated against it.
    known: Option<(Decimal, Decimal)>,
}

impl<'a> PendingView<'a> {
    pub(crate) fn new(
        book: &'a BTreeMap<IntentKey, PendingOrder>,
        exclude: &'a IntentKey,
        snapshot: SnapshotId,
    ) -> Self {
        Self {
            book,
            exclude,
            snapshot,
        }
    }

    /// Projects the worst gross notional reachable by any fill order of `leg` and all pending orders.
    pub(crate) fn project(
        &self,
        leg: &PendingLeg,
        evidence: &HlExposureEvidence,
    ) -> Result<GrossProjection, HlError> {
        let mut same_coin = PendingSides::default();
        let mut others: BTreeMap<&str, OtherCoin> = BTreeMap::new();
        let mut listed_usd = Decimal::ZERO;
        for (key, order) in self.book {
            if key == self.exclude {
                continue;
            }
            let o = &order.leg;
            let unseen = order.unseen_fills(self.snapshot)?;
            if o.coin == leg.coin {
                let qty = unseen.checked_add(order.open_qty).ok_or_else(overflow)?;
                same_coin.add(o.side, o.reduce_only, qty, o.worst_px)?;
                continue;
            }
            let mut qty = unseen;
            // A resting reduce-only order is never part of the open-order notional, and it can use up
            // the position a pending reversal nets against: it always stays in `sides`.
            if order.listed_in(self.snapshot) && !o.reduce_only {
                listed_usd = notional(order.open_qty, o.worst_px)?
                    .checked_add(listed_usd)
                    .ok_or_else(overflow)?;
            } else {
                qty = qty.checked_add(order.open_qty).ok_or_else(overflow)?;
            }
            let other = others.entry(o.coin.as_str()).or_default();
            other.sides.add(o.side, o.reduce_only, qty, o.worst_px)?;
            if o.snapshot == self.snapshot {
                other.known = Some((o.position, o.ref_px));
            }
        }

        // Reduce-only orders listed by the exchange, including ones this process never sent. Those that
        // are tracked too count twice, which can only raise the projection.
        for (coin, resting) in &evidence.reduce_only_open_sz {
            if *coin == leg.coin {
                same_coin.add_resting_reduce_only(*resting)?;
            } else if let Some(other) = others.get_mut(coin.as_str()) {
                other.sides.add_resting_reduce_only(*resting)?;
            }
        }

        let before = same_coin.added_to(leg.position, leg.ref_px)?;
        let mut with_leg = same_coin;
        with_leg.add(leg.side, leg.reduce_only, leg.size, leg.worst_px)?;
        let after = with_leg.added_to(leg.position, leg.ref_px)?;

        // The evidence must at least cover its own position in this coin.
        let mut gross = evidence
            .current_gross_notional_usd
            .max(notional(leg.position.abs(), leg.ref_px)?)
            .checked_add(evidence.open_orders_notional_usd.max(listed_usd))
            .and_then(|v| v.checked_add(after))
            .ok_or_else(overflow)?;
        for other in others.values() {
            let added = match other.known {
                Some((position, ref_px)) => other.sides.added_to(position, ref_px)?,
                None => other.sides.added_without_netting()?,
            };
            gross = gross.checked_add(added).ok_or_else(overflow)?;
        }
        Ok(GrossProjection {
            gross_usd: gross,
            added_usd: after.checked_sub(before).ok_or_else(overflow)?,
        })
    }
}
