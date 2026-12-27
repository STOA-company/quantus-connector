//! Per-wallet tracker of signed pending order quantities, so that no exposure snapshot can be spent
//! twice: not by two orders counting the same offsetting position, and not by a fill the snapshot
//! does not show yet.
//!
//! ## Single writer per wallet
//! The tracker lives in this process. Exactly one process may write for a wallet: the new owner
//! first raises the account generation in the ledger (claims of the old owner then fail), and
//! configures [`crate::HlOrderClientConfig::with_exposure_owner_since`] with the instant after that
//! (mandatory in `Mode::Live`). Snapshots from before it never authorize new exposure, because they
//! may miss fills only the previous owner knew about. Unresolved sends stay frozen by the ledger.
//!
//! ## Two clocks
//! The exchange clock may lead ours by up to 5 s. An event known only by our clock (a reply, the
//! handoff) therefore counts as shown only in a snapshot whose exchange time is more than 5 s later.
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
};

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_address, HlEnv},
        errors::{HlError, HlErrorKind},
        exposure_book::{FilledLot, PendingLeg, PendingOrder, PendingView, SnapshotId},
        order::HlReconcileTarget,
        order_dispatch::instant_to_ms,
        order_evidence::exchange_watermark_ms,
    },
    core::parse_strict_decimal,
    order::IntentKey,
    reconcile::ReconcileSnapshot,
};

/// Lot id of a fill known only from the submit reply, until reconciliation lists the real fills.
const REPLY_LOT: &str = "submit-reply";

type Book = BTreeMap<IntentKey, PendingOrder>;

/// Pending-quantity book shared by every client of one trading `(env, trading_user_address)`.
#[derive(Debug, Default)]
pub struct HlExposureTracker {
    book: Mutex<Book>,
    next_token: AtomicU64,
}

type SharedExposureRegistry = Mutex<BTreeMap<(HlEnv, String), Arc<HlExposureTracker>>>;

static SHARED_EXPOSURE_TRACKERS: OnceLock<SharedExposureRegistry> = OnceLock::new();

impl HlExposureTracker {
    /// Creates an isolated exposure tracker (useful for deterministic unit tests).
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the process-wide shared exposure tracker for `(env, trading_user_address)`.
    pub fn shared_for_wallet(env: HlEnv, trading_user_address: &str) -> Result<Arc<Self>, HlError> {
        let norm = hl_normalize_address(trading_user_address)?;
        let registry = SHARED_EXPOSURE_TRACKERS.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut guard = registry
            .lock()
            .map_err(|_| HlError::new(HlErrorKind::LedgerError, "hl_exposure_registry_poisoned"))?;
        Ok(guard
            .entry((env, norm))
            .or_insert_with(|| Arc::new(Self::new()))
            .clone())
    }

    /// Runs `evaluate` against all other pending orders and, when it accepts, reserves the returned
    /// leg's full signed quantity in the same critical section (never held across `.await`).
    ///
    /// Returns `None` as token when the intent is already tracked (a replay).
    pub(crate) fn evaluate_and_reserve<T, F>(
        &self,
        intent_key: &IntentKey,
        snapshot: SnapshotId,
        now: UtcInstant,
        evaluate: F,
    ) -> Result<(T, Option<u64>), HlError>
    where
        F: FnOnce(&PendingView<'_>) -> Result<(T, PendingLeg), HlError>,
    {
        let mut book = self.lock()?;
        let now_ms = instant_to_ms(now)?;
        book.retain(|_, order| {
            order.prune(now, now_ms);
            !order.is_settled()
        });
        let (value, leg) = evaluate(&PendingView::new(&book, intent_key, snapshot))?;
        if book.contains_key(intent_key) {
            return Ok((value, None));
        }
        let token = self
            .next_token
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        book.insert(intent_key.clone(), PendingOrder::in_flight(token, leg));
        Ok((value, Some(token)))
    }

    /// Drops the reservation matching `token` after proof that nothing reached the exchange book:
    /// pre-claim failure, replay, `NotSent`, or `Rejected`.
    pub(crate) fn release_token(&self, intent_key: &IntentKey, token: Option<u64>) {
        let (Some(tok), Ok(mut book)) = (token, self.lock()) else {
            return;
        };
        if book.get(intent_key).is_some_and(|o| o.token == tok) {
            book.remove(intent_key);
        }
    }

    /// Records the exchange's acceptance. `filled` is the quantity the reply reported as filled; the
    /// rest keeps counting as working until reconciliation proves otherwise.
    pub(crate) fn mark_accepted(
        &self,
        intent_key: &IntentKey,
        token: Option<u64>,
        filled: Decimal,
        observed_at: UtcInstant,
    ) {
        let (Some(tok), Ok(mut book)) = (token, self.lock()) else {
            return;
        };
        let Some(order) = book.get_mut(intent_key).filter(|o| o.token == tok) else {
            return;
        };
        // On an unrepresentable clock value the whole quantity simply stays in flight.
        let Ok(watermark_ms) = exchange_watermark_ms(observed_at) else {
            return;
        };
        order.accepted_at = Some((observed_at, watermark_ms));
        let filled = filled.min(order.open_qty);
        if filled > Decimal::ZERO {
            order.open_qty = order.open_qty.saturating_sub(filled);
            order.lots.insert(
                REPLY_LOT.to_owned(),
                FilledLot {
                    qty: filled,
                    exchange_ms: watermark_ms,
                    learned_at: observed_at,
                },
            );
        }
    }

    /// Applies a verified, persisted reconciliation: cancelled quantity is released, the working
    /// remainder keeps counting, and every fill stays counted until a wallet snapshot shows it.
    ///
    /// [`crate::Broker::hl_reconcile_order`] does this for the wallet's shared tracker. Call it only
    /// for a tracker injected through [`crate::HlOrderClientConfig::with_exposure_tracker`].
    pub fn apply_reconciled(
        &self,
        target: &HlReconcileTarget,
        snapshot: &ReconcileSnapshot,
    ) -> Result<(), HlError> {
        let observed_at = snapshot.last_observed_at;
        let observed_ms = instant_to_ms(observed_at)?;
        let watermark_ms = exchange_watermark_ms(observed_at)?;
        let open_qty = parse_strict_decimal(&snapshot.open_remaining.value())
            .ok_or_else(|| HlError::precision("hl_exposure_invalid_open_remaining"))?;
        let leg = PendingLeg::from_request(&target.original_request)?;
        let mut book = self.lock()?;
        let mut order = match book.remove(&target.intent_key) {
            Some(existing) => existing,
            // Not tracked yet, e.g. the first reconciliation after a restart.
            None => {
                let token = self
                    .next_token
                    .fetch_add(1, Ordering::Relaxed)
                    .saturating_add(1);
                PendingOrder::in_flight(token, leg)
            }
        };
        let applied = order.apply_fills(snapshot, REPLY_LOT, observed_at, observed_ms);
        if applied.is_ok() {
            order.open_qty = open_qty;
            order.accepted_at.get_or_insert((observed_at, watermark_ms));
        }
        if !order.is_settled() {
            book.insert(target.intent_key.clone(), order);
        }
        applied
    }

    fn lock(&self) -> Result<MutexGuard<'_, Book>, HlError> {
        self.book
            .lock()
            .map_err(|_| HlError::new(HlErrorKind::LedgerError, "hl_exposure_tracker_poisoned"))
    }
}
