//! Per-cancel claim, US preflight and single cancel dispatch.
use std::time::Duration;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency,
};
use rust_decimal::Decimal;

use super::{
    env::{resolve_optional_us_venue, MeritzUsVenue, UsChangeVenuePolicy},
    order::{MeritzCancelOrderRequest, MeritzCancelSubmitOutcome},
    order_change::{check_clock_and_token, check_common_change_gates, MeritzChangeCtx},
    order_change_target::{resolve_us_change_target, UsOriginalLookup},
    order_dispatch::{
        dispatch_cancel_wire, record_cancel_outcome, CancelPostMeta, OutcomeRecordCtx,
    },
    order_fingerprint::meritz_cancel_fingerprint,
    order_gate::{authorize_meritz_write, validate_meritz_guard_identity, MeritzWriteGuard},
    order_ledger::{
        check_existing_meritz_intent, claim_meritz_cancel, meritz_cancel_client_order_id,
        persist_unknown_fallback_or_freeze, verify_original_order_in_ledger, MeritzClaimSlot,
    },
    order_wire::serialize_cancel_wire,
    parse::{
        currency_for_market, normalize_input_symbol, parse_meritz_order_no_str,
        parse_positive_whole_qty,
    },
    write_errors::MeritzOrderError,
};
use crate::{AttemptOutcome, CancelLedgerPort, Market, DEFAULT_CANCEL_LEASE_SECS};

struct ValidatedCancelInputs {
    orig_no_u64: u64,
    canonical_orig_id: String,
    norm_symbol: String,
    qty_u64: u64,
    currency: Currency,
    expected_us_venue: Option<MeritzUsVenue>,
}

fn validate_cancel_inputs(
    ctx: &MeritzChangeCtx<'_>,
    guard: &MeritzWriteGuard<'_>,
    request: &MeritzCancelOrderRequest,
) -> Result<ValidatedCancelInputs, MeritzOrderError> {
    check_common_change_gates(
        ctx,
        guard,
        request.order_date.as_deref(),
        &request.original_intent_key,
    )?;
    let (orig_no_u64, canonical_orig_id) = parse_meritz_order_no_str(&request.original_order_id)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(guard.scope.market, &request.symbol)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "meritz_invalid_cancel_qty")
        .map_err(MeritzOrderError::pre_send_rejected)?;
    let expected_us_venue = if guard.scope.market == Market::Us {
        resolve_optional_us_venue(ctx.transport.us_venue, request.us_venue)?
    } else {
        None
    };
    validate_meritz_guard_identity(guard, &norm_symbol, None)?;
    let currency =
        currency_for_market(guard.scope.market).map_err(MeritzOrderError::pre_send_rejected)?;
    Ok(ValidatedCancelInputs {
        orig_no_u64,
        canonical_orig_id,
        norm_symbol,
        qty_u64,
        currency,
        expected_us_venue,
    })
}

/// Executes a guarded KR or US single-order cancel. US cancel permits suffix-less `iscd: "AAPL"`
/// history rows (`UsChangeVenuePolicy::RejectExplicitConflict`) and blocks only explicit conflicts.
pub(crate) async fn execute_cancel_order<L, C>(
    ctx: &MeritzChangeCtx<'_>,
    guard: &MeritzWriteGuard<'_>,
    request: &MeritzCancelOrderRequest,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<MeritzCancelSubmitOutcome, MeritzOrderError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let v = validate_cancel_inputs(ctx, guard, request)?;
    let now = check_clock_and_token(ctx.transport, clock)?;
    let fp = meritz_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
    authorize_meritz_write(guard, Decimal::ZERO, &v.currency, &fp, now)?;
    if let Some(existing) = check_existing_meritz_intent(ledger, guard.intent_key, &fp).await? {
        return Ok(MeritzCancelSubmitOutcome::AlreadyRecorded { record: existing });
    }
    verify_original_order_in_ledger(
        ledger,
        guard.scope,
        &request.original_intent_key,
        &v.canonical_orig_id,
        &v.norm_symbol,
        Some(guard.intent_key.side),
    )
    .await?;
    let lookup = UsOriginalLookup {
        target_order_no: v.orig_no_u64,
        expected_symbol: &v.norm_symbol,
        expected_side: guard.intent_key.side,
        expected_order_date: request.order_date.as_deref(),
        venue_policy: UsChangeVenuePolicy::RejectExplicitConflict(v.expected_us_venue),
        requested_qty: Decimal::from(v.qty_u64),
    };
    let deadline = limit_cancel_deadline(deadline, Duration::from_secs(DEFAULT_CANCEL_LEASE_SECS))?;
    let claimed_at = check_clock_and_token(ctx.transport, clock)?;
    let cid = meritz_cancel_client_order_id(&v.canonical_orig_id, guard.intent_key);
    let attempt_id =
        match claim_meritz_cancel(ledger, guard, request, &cid, &fp, &v.currency, claimed_at)
            .await?
        {
            MeritzClaimSlot::Acquired(id) => id,
            MeritzClaimSlot::Existing(record) => {
                return Ok(MeritzCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
    let rec_ctx = OutcomeRecordCtx {
        intent_key: guard.intent_key,
        attempt_id,
        client_order_id: cid,
        claimed_at,
        locally_frozen_accounts: ctx.locally_frozen_accounts,
    };
    let prepared = async {
        let us_date =
            resolve_us_change_target(ctx.transport, guard.scope.market, &lookup, clock, deadline)
                .await?;
        let prepared = serialize_cancel_wire(
            guard.scope.market,
            v.orig_no_u64,
            &v.norm_symbol,
            v.qty_u64,
            us_date.as_deref(),
        )?;
        let send_now = check_clock_and_token(ctx.transport, clock)?;
        let deadline =
            limit_cancel_deadline(deadline, remaining_cancel_lease(claimed_at, send_now)?)?;
        let grant = authorize_meritz_write(guard, Decimal::ZERO, &v.currency, &fp, send_now)?;
        Ok((prepared, send_now, deadline, grant))
    }
    .await;
    let (prepared, send_now, deadline, grant) = match prepared {
        Ok(result) => result,
        Err(err) => return Err(record_preflight_failure(ledger, &rec_ctx, clock, err).await),
    };
    let meta = CancelPostMeta {
        scope: guard.scope,
        original_order_id: &v.canonical_orig_id,
        symbol: &v.norm_symbol,
        quantity: &request.quantity,
        send_now,
    };
    let outcome = dispatch_cancel_wire(ctx.transport, grant, prepared, meta, clock, deadline).await;
    Ok(record_cancel_outcome(ledger, rec_ctx, outcome, clock).await)
}

fn remaining_cancel_lease(
    claimed_at: UtcInstant,
    now: UtcInstant,
) -> Result<Duration, MeritzOrderError> {
    let elapsed = (now.utc() - claimed_at.utc()).unsigned_abs();
    Duration::from_secs(DEFAULT_CANCEL_LEASE_SECS)
        .checked_sub(elapsed)
        .filter(|left| !left.is_zero() && now.utc() >= claimed_at.utc())
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_cancel_lease_expired"))
}

fn limit_cancel_deadline(
    deadline: Deadline,
    lease_left: Duration,
) -> Result<Deadline, MeritzOrderError> {
    deadline
        .remaining()
        .and_then(|left| Deadline::after(left.min(lease_left)))
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_cancel_deadline_expired"))
}

async fn record_preflight_failure<L: CancelLedgerPort + ?Sized, C: Clock + ?Sized>(
    ledger: &L,
    ctx: &OutcomeRecordCtx<'_>,
    clock: &C,
    error: MeritzOrderError,
) -> MeritzOrderError {
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let outcome = AttemptOutcome::NotSent {
        reason: error.to_string(),
        observed_at,
    };
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &outcome)
        .await
    {
        Ok(_) => error,
        Err(err) => {
            persist_unknown_fallback_or_freeze(
                ledger,
                ctx.intent_key,
                ctx.attempt_id,
                observed_at,
                clock,
                ctx.locally_frozen_accounts,
            )
            .await;
            MeritzOrderError::ledger_unavailable(err.reason)
        }
    }
}
