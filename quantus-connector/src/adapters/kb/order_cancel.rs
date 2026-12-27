//! Guarded KB cancellation with a durable claim before any broker request.
use std::time::Duration;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::kb::{
        env::validate_kb_write_scope,
        errors::{KbOrderError, KB_KR_PARTIAL_CANCEL_FORBIDDEN, KB_KR_PARTIAL_CANCEL_UNVERIFIED},
        http::KbTransport,
        order::{KbCancelDispatchOutcome, KbCancelOrderRequest, KbCancelSubmitOutcome},
        order_fingerprint::{
            kb_cancel_fingerprint, validate_kb_cancel_basics, ValidatedKbCancelBasics,
        },
        order_gate::{
            authorize_kb_write, validate_kb_guard_identity, KbDispatchGrant, KbWriteGuard,
        },
        order_ledger::{
            build_kb_claim, check_existing_kb_intent, interpret_kb_claim,
            kb_cancel_client_order_id, verify_original_order_in_ledger, KbClaimSlot, KbRecordCtx,
        },
        order_outcome::{
            check_account_not_locally_frozen, record_kb_cancel_outcome, FrozenAccounts,
        },
        order_wire::{
            dispatch_kb_cancel_post, prepare_kr_cancel_wire, prepare_us_cancel_wire,
            KbCancelDispatchCtx, PreparedKbWriteWire,
        },
        parse::parse_nonneg_whole,
        read_orders::fetch_kb_orders,
        types::{KbOrderLifecycleStatus, KbOrdersSnapshot},
        wire_limits::format_kb_limit_price,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::OrderSide,
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, DEFAULT_CANCEL_LEASE_SECS,
};

struct CancelCheckTarget<'a> {
    scope: &'a Scope,
    norm_symbol: &'a str,
    order_id: &'a str,
    expected_side: OrderSide,
    expected_qty: u64,
}

struct PostClaimCancelCtx<'a> {
    scope: &'a Scope,
    basics: &'a ValidatedKbCancelBasics,
    request: &'a KbCancelOrderRequest,
}

/// Executes a guarded KB KR (`ssam1806`) or US (`skam2102`) single-order cancel.
///
/// Both broker checks run under the sending lease. A refused claim makes no KB requests.
pub(crate) async fn execute_kb_cancel_order<L, C>(
    transport: &KbTransport,
    frozen_accounts: &FrozenAccounts,
    guard: &KbWriteGuard<'_>,
    request: &KbCancelOrderRequest,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<KbCancelSubmitOutcome, KbOrderError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    transport.require_mock_for_write()?;
    validate_kb_write_scope(
        guard.scope,
        transport.env,
        &transport.bound_account,
        transport.allow_overseas,
        transport.dry_run,
    )?;
    check_account_not_locally_frozen(frozen_accounts, &guard.scope.account_ref)?;
    let basics = validate_kb_cancel_basics(guard.scope, request, transport.us_venue)?;
    validate_kb_guard_identity(guard, &basics.norm_symbol, None)?;
    let now = clock.now().map_err(|_| KbOrderError::ClockFailure)?;
    let fingerprint =
        kb_cancel_fingerprint(guard.scope, guard.intent_key, request, transport.us_venue)?;
    let grant = authorize_kb_write(guard, Decimal::ZERO, &basics.currency, &fingerprint, now)?;

    if check_existing_kb_intent(ledger, guard.intent_key, &fingerprint)
        .await?
        .is_none()
    {
        verify_original_order_in_ledger(ledger, guard.scope, request, &basics.norm_symbol).await?;
    }
    // Give verification and dispatch one monotonic budget that expires before the lease.
    let remaining = deadline
        .remaining()
        .ok_or_else(|| KbOrderError::pre_send_rejected("deadline_elapsed"))?;
    let wire_deadline =
        Deadline::after(remaining.min(Duration::from_secs(DEFAULT_CANCEL_LEASE_SECS - 1)))
            .ok_or_else(|| KbOrderError::pre_send_rejected("deadline_elapsed"))?;
    let claimed_at = clock.now().map_err(|_| KbOrderError::ClockFailure)?;
    let client_order_id = kb_cancel_client_order_id(guard.intent_key);
    let claim = CancelClaimRequest {
        claim: build_kb_claim(
            guard,
            &fingerprint,
            &client_order_id,
            &request.quantity,
            &basics.currency,
            claimed_at,
        ),
        parent_key: request.original_intent_key.clone(),
        attribution_mode: CancelAttributionMode::Cumulative,
        lease_secs: None,
    };
    let attempt_id =
        match interpret_kb_claim(&claim.claim, ledger.claim_cancel_sending(&claim).await)? {
            KbClaimSlot::Acquired(id) => id,
            KbClaimSlot::Existing(record) => {
                return Ok(KbCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };

    let post_ctx = PostClaimCancelCtx {
        scope: guard.scope,
        basics: &basics,
        request,
    };
    let outcome = match preflight_and_prepare(
        transport,
        guard.scope,
        &basics,
        request,
        clock,
        wire_deadline,
    )
    .await
    {
        Ok(prepared) => {
            reverify_and_dispatch(transport, grant, &post_ctx, prepared, clock, wire_deadline).await
        }
        Err(reason) => KbCancelDispatchOutcome::NotSent {
            reason: reason.to_owned(),
        },
    };
    let rec_ctx = KbRecordCtx {
        intent_key: guard.intent_key,
        attempt_id,
        client_order_id,
        claimed_at,
    };
    Ok(record_kb_cancel_outcome(ledger, frozen_accounts, rec_ctx, outcome, clock).await)
}

async fn preflight_and_prepare<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    basics: &ValidatedKbCancelBasics,
    request: &KbCancelOrderRequest,
    clock: &C,
    deadline: Deadline,
) -> Result<PreparedKbWriteWire, &'static str> {
    let order_id = request.order_id.as_str();
    let target = CancelCheckTarget {
        scope,
        norm_symbol: &basics.norm_symbol,
        order_id,
        expected_side: request.original_intent_key.side,
        expected_qty: basics.qty_u64,
    };
    match scope.market {
        Market::Kr => {
            let wire = prepare_kr_cancel_wire(&basics.norm_symbol, &basics.qty_wire, order_id)
                .map_err(|_| "kb_kr_cancel_wire_invalid")?;
            check_kr_cancel_unfilled(transport, &target, clock, deadline).await?;
            Ok(wire)
        }
        Market::Us => {
            let price_p4 =
                check_us_cancel_full_remainder(transport, &target, clock, deadline).await?;
            prepare_us_cancel_wire(&basics.norm_symbol, order_id, &price_p4)
                .map_err(|_| "kb_us_cancel_wire_invalid")
        }
        Market::Crypto => Err("unsupported_market"),
    }
}

async fn reverify_and_dispatch<C: Clock + ?Sized>(
    transport: &KbTransport,
    grant: KbDispatchGrant,
    ctx: &PostClaimCancelCtx<'_>,
    prepared: PreparedKbWriteWire,
    clock: &C,
    deadline: Deadline,
) -> KbCancelDispatchOutcome {
    let target = CancelCheckTarget {
        scope: ctx.scope,
        norm_symbol: &ctx.basics.norm_symbol,
        order_id: &ctx.request.order_id,
        expected_side: ctx.request.original_intent_key.side,
        expected_qty: ctx.basics.qty_u64,
    };
    // Recheck fills and the US price immediately before the cancel POST.
    let reverify = match ctx.scope.market {
        Market::Kr => check_kr_cancel_unfilled(transport, &target, clock, deadline).await,
        Market::Us => {
            match check_us_cancel_full_remainder(transport, &target, clock, deadline).await {
                Ok(fresh_price)
                    if prepared
                        .data_body
                        .get("frgn_ordr_prc_p4")
                        .and_then(Value::as_str)
                        == Some(fresh_price.as_str()) =>
                {
                    Ok(())
                }
                Ok(_) => Err("kb_us_cancel_price_changed_after_claim"),
                Err(reason) => Err(reason),
            }
        }
        Market::Crypto => Err("unsupported_market"),
    };
    if let Err(reason) = reverify {
        return KbCancelDispatchOutcome::NotSent {
            reason: reason.to_owned(),
        };
    }
    let dispatch_ctx = KbCancelDispatchCtx {
        scope: ctx.scope,
        norm_symbol: &ctx.basics.norm_symbol,
        original_order_id: &ctx.request.order_id,
        quantity: &ctx.request.quantity,
        prepared,
    };
    dispatch_kb_cancel_post(transport, grant, dispatch_ctx, clock, deadline).await
}

async fn check_kr_cancel_unfilled<C: Clock + ?Sized>(
    transport: &KbTransport,
    target: &CancelCheckTarget<'_>,
    clock: &C,
    deadline: Deadline,
) -> Result<(), &'static str> {
    let snapshot = match fetch_kb_orders(
        transport,
        target.scope,
        Some(target.norm_symbol),
        clock,
        deadline,
    )
    .await
    {
        Ok(Observed::Known(snap)) => snap,
        Ok(Observed::Unknown { .. }) | Err(_) => return Err(KB_KR_PARTIAL_CANCEL_UNVERIFIED),
    };
    verify_kr_row_unfilled(&snapshot, target.order_id, target.expected_qty)
}

async fn check_us_cancel_full_remainder<C: Clock + ?Sized>(
    transport: &KbTransport,
    target: &CancelCheckTarget<'_>,
    clock: &C,
    deadline: Deadline,
) -> Result<String, &'static str> {
    let snapshot = match fetch_kb_orders(
        transport,
        target.scope,
        Some(target.norm_symbol),
        clock,
        deadline,
    )
    .await
    {
        Ok(Observed::Known(snap)) => snap,
        Ok(Observed::Unknown { .. }) | Err(_) => return Err("kb_us_cancel_remaining_unverified"),
    };
    verify_us_row_full_remainder(&snapshot, target)
}

fn verify_kr_row_unfilled(
    snapshot: &KbOrdersSnapshot,
    order_id: &str,
    expected_qty: u64,
) -> Result<(), &'static str> {
    let Some(row) = snapshot.orders.iter().find(|r| r.order_id == order_id) else {
        return Err(KB_KR_PARTIAL_CANCEL_UNVERIFIED);
    };
    let filled = parse_row_qty(&row.filled, KB_KR_PARTIAL_CANCEL_UNVERIFIED)?;
    if filled > 0 {
        return Err(KB_KR_PARTIAL_CANCEL_FORBIDDEN);
    }
    let cancelled = parse_row_qty(&row.confirmed_cancelled, KB_KR_PARTIAL_CANCEL_UNVERIFIED)?;
    let remaining = parse_row_qty(&row.remaining, KB_KR_PARTIAL_CANCEL_UNVERIFIED)?;
    let quantity = parse_row_qty(&row.quantity, KB_KR_PARTIAL_CANCEL_UNVERIFIED)?;
    if row.status != KbOrderLifecycleStatus::Open
        || cancelled != 0
        || remaining != expected_qty
        || remaining != quantity
    {
        return Err("kb_kr_cancel_remaining_mismatch");
    }
    Ok(())
}

fn verify_us_row_full_remainder(
    snapshot: &KbOrdersSnapshot,
    target: &CancelCheckTarget<'_>,
) -> Result<String, &'static str> {
    let matching: Vec<_> = snapshot
        .orders
        .iter()
        .filter(|r| r.order_id == target.order_id)
        .collect();
    let [row] = matching.as_slice() else {
        return Err("kb_us_cancel_order_not_found");
    };
    if row.side.is_some_and(|side| side != target.expected_side) {
        return Err("kb_us_cancel_side_mismatch");
    }
    if !matches!(
        row.status,
        KbOrderLifecycleStatus::Open | KbOrderLifecycleStatus::Partial
    ) {
        return Err("kb_us_cancel_order_state_unverified");
    }
    let quantity = parse_row_qty(&row.quantity, "kb_us_cancel_conservation_unverified")?;
    let filled = parse_row_qty(&row.filled, "kb_us_cancel_conservation_unverified")?;
    let cancelled = parse_row_qty(
        &row.confirmed_cancelled,
        "kb_us_cancel_conservation_unverified",
    )?;
    let remaining = parse_row_qty(&row.remaining, "kb_us_cancel_remaining_unverified")?;
    let accounted = filled
        .checked_add(cancelled)
        .and_then(|partial| partial.checked_add(remaining));
    if quantity == 0 || accounted != Some(quantity) {
        return Err("kb_us_cancel_conservation_unverified");
    }
    if remaining == 0 || remaining != target.expected_qty {
        return Err("kb_us_cancel_requires_full_remainder");
    }
    let Some(price) = &row.price else {
        return Err("kb_us_cancel_missing_original_price");
    };
    let Some(price_dec) = parse_strict_decimal(&price.amount()) else {
        return Err("kb_us_cancel_invalid_original_price");
    };
    format_kb_limit_price(price_dec, Market::Us)
        .map_err(|_| "kb_us_cancel_original_price_precision_exceeded")
}

fn parse_row_qty(qty: &qb_types::Qty, err: &'static str) -> Result<u64, &'static str> {
    parse_nonneg_whole(Some(&Value::String(qty.value())), err).map_err(|_| err)
}
