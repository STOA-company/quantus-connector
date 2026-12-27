//! Guarded Meritz KR/US modify and cancel orchestration enforcing Core Invariant 1 cleanly.
use qb_types::time::{Clock, Deadline};
use rust_decimal::Decimal;

use crate::{
    adapters::meritz::{
        env::{validate_meritz_write_scope, MeritzUsVenue, UsChangeVenuePolicy},
        http::MeritzTransport,
        order::{MeritzModifyOrderRequest, MeritzOrderSubmitOutcome},
        order_change_target::{resolve_us_change_target, UsOriginalLookup},
        order_dispatch::{
            dispatch_order_wire, record_order_outcome, OrderPostMeta, OutcomeRecordCtx,
        },
        order_fingerprint::{
            enforce_meritz_write_locks, meritz_modify_fingerprint, validate_order_economics,
            ValidatedMeritzOrderEcon,
        },
        order_gate::{authorize_meritz_write, validate_meritz_guard_identity, MeritzWriteGuard},
        order_ledger::{
            check_existing_meritz_intent, claim_meritz_intent, ensure_account_not_locally_frozen,
            verify_original_order_in_ledger, LocalFrozenAccounts, MeritzClaimSlot,
        },
        order_wire::serialize_modify_wire,
        parse::{is_valid_yyyymmdd, parse_meritz_order_no_str},
        write_errors::MeritzOrderError,
    },
    core::Market,
    order::OrderLedgerPort,
};

pub(crate) struct MeritzChangeCtx<'a> {
    pub(crate) transport: &'a MeritzTransport,
    pub(crate) locally_frozen_accounts: &'a LocalFrozenAccounts,
}

struct ValidatedModifyInputs {
    orig_no_u64: u64,
    canonical_orig_id: String,
    econ: ValidatedMeritzOrderEcon,
}

pub(crate) fn check_common_change_gates(
    ctx: &MeritzChangeCtx<'_>,
    guard: &MeritzWriteGuard<'_>,
    order_date: Option<&str>,
    original_intent_key: &crate::order::IntentKey,
) -> Result<(), MeritzOrderError> {
    enforce_meritz_write_locks(ctx.transport, guard.scope)?;
    validate_meritz_write_scope(guard.scope, ctx.transport.allow_overseas)?;
    ensure_account_not_locally_frozen(
        ctx.locally_frozen_accounts,
        &guard.scope.account_ref,
        &guard.intent_key.account_id,
    )?;
    if let Some(date) = order_date {
        if !is_valid_yyyymmdd(date) {
            return Err(MeritzOrderError::pre_send_rejected(
                "meritz_invalid_order_date",
            ));
        }
    }
    original_intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)
}

fn validate_modify_inputs(
    ctx: &MeritzChangeCtx<'_>,
    guard: &MeritzWriteGuard<'_>,
    request: &MeritzModifyOrderRequest,
) -> Result<ValidatedModifyInputs, MeritzOrderError> {
    check_common_change_gates(
        ctx,
        guard,
        request.order_date.as_deref(),
        &request.original_intent_key,
    )?;
    let (orig_no_u64, canonical_orig_id) = parse_meritz_order_no_str(&request.original_order_id)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_no"))?;
    let econ = validate_order_economics(
        guard.scope,
        &request.symbol,
        request.order_type,
        &request.quantity,
        request.price.as_ref(),
        ctx.transport.us_venue,
        request.us_venue,
    )?;
    validate_meritz_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
    Ok(ValidatedModifyInputs {
        orig_no_u64,
        canonical_orig_id,
        econ,
    })
}

pub(crate) fn check_clock_and_token<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    clock: &C,
) -> Result<qb_types::time::UtcInstant, MeritzOrderError> {
    let now = clock.now().map_err(|_| MeritzOrderError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Err(MeritzOrderError::pre_send_rejected(reason));
    }
    Ok(now)
}

fn modify_venue_policy(
    market: Market,
    us_venue: Option<MeritzUsVenue>,
) -> Result<UsChangeVenuePolicy, MeritzOrderError> {
    match (market, us_venue) {
        (Market::Us, Some(venue)) => Ok(UsChangeVenuePolicy::RequireMatch(venue)),
        (Market::Us, None) => Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_venue_mismatch",
        )),
        _ => Ok(UsChangeVenuePolicy::RejectExplicitConflict(None)),
    }
}

/// Executes a guarded KR or US limit-order modification. US modify strictly requires history venue
/// match (`UsChangeVenuePolicy::RequireMatch`); mismatch/absence/conflict blocks BEFORE claim.
pub(crate) async fn execute_modify_order<L, C>(
    ctx: &MeritzChangeCtx<'_>,
    guard: &MeritzWriteGuard<'_>,
    request: &MeritzModifyOrderRequest,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<MeritzOrderSubmitOutcome, MeritzOrderError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let v = validate_modify_inputs(ctx, guard, request)?;
    let now = check_clock_and_token(ctx.transport, clock)?;
    let fp = meritz_modify_fingerprint(guard.scope, guard.intent_key, request)?;
    authorize_meritz_write(guard, v.econ.notional, &v.econ.currency, &fp, now)?;
    if let Some(existing) = check_existing_meritz_intent(ledger, guard.intent_key, &fp).await? {
        return Ok(MeritzOrderSubmitOutcome::AlreadyRecorded { record: existing });
    }
    verify_original_order_in_ledger(
        ledger,
        guard.scope,
        &request.original_intent_key,
        &v.canonical_orig_id,
        &v.econ.norm_symbol,
        Some(request.side),
    )
    .await?;
    let venue_policy = modify_venue_policy(guard.scope.market, v.econ.us_venue)?;
    let lookup = UsOriginalLookup {
        target_order_no: v.orig_no_u64,
        expected_symbol: &v.econ.norm_symbol,
        expected_side: request.side,
        expected_order_date: request.order_date.as_deref(),
        venue_policy,
        requested_qty: Decimal::from(v.econ.qty_u64),
    };
    let us_date =
        resolve_us_change_target(ctx.transport, guard.scope.market, &lookup, clock, deadline)
            .await?;
    let prepared = serialize_modify_wire(
        guard.scope.market,
        v.orig_no_u64,
        us_date.as_deref(),
        &v.econ,
    )?;
    let send_now = check_clock_and_token(ctx.transport, clock)?;
    // The history lookup takes time, so policy and approval are checked again at send time.
    let grant = authorize_meritz_write(guard, v.econ.notional, &v.econ.currency, &fp, send_now)?;
    let cid = guard.intent_key.client_order_id();
    let attempt_id = match claim_meritz_intent(
        ledger,
        guard,
        &fp,
        &cid,
        &request.quantity,
        &v.econ.currency,
        send_now,
    )
    .await?
    {
        MeritzClaimSlot::Acquired(id) => id,
        MeritzClaimSlot::Existing(record) => {
            return Ok(MeritzOrderSubmitOutcome::AlreadyRecorded { record });
        }
    };
    let meta = OrderPostMeta {
        scope: guard.scope,
        original_order_id: Some(&v.canonical_orig_id),
        symbol: &v.econ.norm_symbol,
        side: request.side,
        quantity: &request.quantity,
        price: &v.econ.price,
        send_now,
    };
    let outcome = dispatch_order_wire(ctx.transport, grant, prepared, meta, clock, deadline).await;
    let rec_ctx = OutcomeRecordCtx {
        intent_key: guard.intent_key,
        attempt_id,
        client_order_id: cid,
        claimed_at: send_now,
        locally_frozen_accounts: ctx.locally_frozen_accounts,
    };
    Ok(record_order_outcome(ledger, rec_ctx, outcome, clock).await)
}
