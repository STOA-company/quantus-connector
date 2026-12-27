//! Guarded Kiwoom single-order cancellation preflight, ledger verification, and US full-cancel check.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;
use serde_json::json;

use crate::{
    adapters::kiwoom::{
        env::{resolve_us_venue, validate_kiwoom_write_scope, KiwoomUsVenue},
        errors::KiwoomOrderError,
        http::KiwoomTransport,
        order::{KiwoomCancelOrderRequest, KiwoomCancelSubmitOutcome},
        order_cancel_wire::{
            dispatch_cancel_post, record_cancel_outcome, CancelDispatchCtx, PreparedCancelPost,
        },
        order_fingerprint::kiwoom_cancel_fingerprint,
        order_gate::{
            authorize_kiwoom_write, check_existing_kiwoom_intent, resolve_claim,
            validate_kiwoom_guard_identity, KiwoomClaimSlot, KiwoomWriteGuard,
        },
        parse::{
            currency_for_market, is_valid_market_order_no, normalize_input_symbol,
            parse_positive_whole_qty,
        },
        read_us_orders::fetch_us_open_orders_for_venue,
        reconcile_snapshot::prior_record_vendor_id,
        types::{CanonicalWriteRoute, KiwoomOrderLifecycleStatus, KiwoomWriteProfile},
    },
    core::{Market, Scope},
    order::OrderLedgerPort,
};

/// Executes a guarded KR (`kt10003`) or US (`ust20003`, full remaining qty verified via `ust21050`) cancel.
pub(super) async fn execute_cancel_order<J, C>(
    transport: &KiwoomTransport,
    write_profile: KiwoomWriteProfile,
    guard: &KiwoomWriteGuard<'_>,
    request: &KiwoomCancelOrderRequest,
    journal: &J,
    clock: &C,
    deadline: Deadline,
) -> Result<KiwoomCancelSubmitOutcome, KiwoomOrderError>
where
    J: super::cancel_journal::Journal,
    C: Clock + ?Sized,
{
    let ledger = journal.store();
    transport.require_mock_for_write()?;
    validate_kiwoom_write_scope(guard.scope)?;
    let route = CanonicalWriteRoute::from_profile(write_profile)?;

    let (norm_symbol, qty_u64, us_venue) = validate_cancel_inputs(transport, guard, request)?;
    let now = clock.now().map_err(|_| KiwoomOrderError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Err(KiwoomOrderError::pre_send_rejected(reason));
    }
    let currency =
        currency_for_market(guard.scope.market).map_err(KiwoomOrderError::pre_send_rejected)?;
    let fingerprint = kiwoom_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
    let grant = authorize_kiwoom_write(guard, route, Decimal::ZERO, &currency, &fingerprint, now)?;

    if let Some(existing) =
        check_existing_kiwoom_intent(ledger, guard.intent_key, &fingerprint).await?
    {
        return Ok(KiwoomCancelSubmitOutcome::AlreadyRecorded { record: existing });
    }
    verify_original_order_in_ledger(ledger, guard.scope, request, &norm_symbol).await?;
    if guard.scope.market == Market::Us {
        let venue = us_venue
            .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_us_venue_required"))?;
        verify_us_full_cancel_remaining(transport, venue, request, &norm_symbol, clock, deadline)
            .await?;
    }

    let prepared = prepare_cancel_post(
        grant.route,
        guard.scope.market,
        request,
        &norm_symbol,
        qty_u64,
        us_venue,
    )?;
    let send_now = clock.now().map_err(|_| KiwoomOrderError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(send_now) {
        return Err(KiwoomOrderError::pre_send_rejected(reason));
    }
    let client_order_id = guard.intent_key.client_order_id();
    let claim = crate::ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint,
        client_order_id: client_order_id.clone(),
        requested_qty: request.quantity.clone(),
        order_currency: currency,
        generation: guard.policy.generation,
        claimed_at: send_now,
    };
    let result = journal
        .claim(claim.clone(), &request.original_intent_key)
        .await;
    let attempt_id = match resolve_claim(&claim, result)? {
        KiwoomClaimSlot::Acquired(id) => id,
        KiwoomClaimSlot::Existing(record) => {
            return Ok(KiwoomCancelSubmitOutcome::AlreadyRecorded { record });
        }
    };

    let ctx = CancelDispatchCtx {
        scope: guard.scope,
        request,
        norm_symbol: &norm_symbol,
        expected_qty: qty_u64,
        prepared,
        send_now,
    };
    let outcome = dispatch_cancel_post(transport, grant, ctx, clock, deadline).await;
    Ok(record_cancel_outcome(
        journal,
        guard,
        attempt_id,
        client_order_id,
        outcome,
        send_now,
        clock,
    )
    .await)
}

fn validate_cancel_inputs(
    transport: &KiwoomTransport,
    guard: &KiwoomWriteGuard<'_>,
    request: &KiwoomCancelOrderRequest,
) -> Result<(String, u64, Option<KiwoomUsVenue>), KiwoomOrderError> {
    if !is_valid_market_order_no(guard.scope.market, &request.order_id) {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_invalid_order_no",
        ));
    }
    let norm_symbol = normalize_input_symbol(guard.scope.market, &request.symbol)
        .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_invalid_symbol"))?;
    let qty_u64 = parse_positive_whole_qty(&request.quantity, "kiwoom_invalid_cancel_qty")
        .map_err(KiwoomOrderError::pre_send_rejected)?;
    let us_venue = match guard.scope.market {
        Market::Kr => None,
        Market::Us => Some(resolve_us_venue(transport.us_venue, request.us_venue)?),
        Market::Crypto => {
            return Err(KiwoomOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    validate_kiwoom_guard_identity(guard, &norm_symbol, None)?;
    request
        .original_intent_key
        .validate()
        .map_err(KiwoomOrderError::from_gate_error)?;
    Ok((norm_symbol, qty_u64, us_venue))
}

async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &KiwoomCancelOrderRequest,
    norm_symbol: &str,
) -> Result<(), KiwoomOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(KiwoomOrderError::pre_send_rejected(
                "kiwoom_cancel_original_intent_not_found",
            ));
        }
        Err(err) => return Err(KiwoomOrderError::ledger_unavailable(err.reason)),
    };
    if orig.intent_key.account_id != scope.account_ref {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_cancel_account_mismatch",
        ));
    }
    let Some(orig_sym) = normalize_input_symbol(scope.market, &orig.intent_key.instrument_id)
    else {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_cancel_invalid_ledger_symbol",
        ));
    };
    if orig_sym != norm_symbol {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_cancel_symbol_mismatch",
        ));
    }
    if prior_record_vendor_id(&orig) != Some(request.order_id.as_str()) {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_cancel_order_id_mismatch",
        ));
    }
    Ok(())
}

async fn verify_us_full_cancel_remaining<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    venue: KiwoomUsVenue,
    request: &KiwoomCancelOrderRequest,
    norm_symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<(), KiwoomOrderError> {
    let snapshot =
        match fetch_us_open_orders_for_venue(transport, venue, Some(norm_symbol), clock, deadline)
            .await?
        {
            Observed::Known(snap) => snap,
            Observed::Unknown { reason } => {
                return Err(KiwoomOrderError::pre_send_rejected(reason))
            }
        };
    let matching: Vec<_> = snapshot
        .orders
        .iter()
        .filter(|row| row.order_id == request.order_id)
        .collect();
    let [open_row] = matching.as_slice() else {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_us_cancel_open_order_not_found",
        ));
    };
    if !matches!(
        open_row.status,
        KiwoomOrderLifecycleStatus::Open | KiwoomOrderLifecycleStatus::Partial
    ) {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_us_cancel_order_not_open",
        ));
    }
    if open_row.remaining != request.quantity {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_us_partial_cancel_forbidden",
        ));
    }
    Ok(())
}

fn prepare_cancel_post(
    route: CanonicalWriteRoute,
    market: Market,
    request: &KiwoomCancelOrderRequest,
    norm_symbol: &str,
    qty_u64: u64,
    us_venue: Option<KiwoomUsVenue>,
) -> Result<PreparedCancelPost, KiwoomOrderError> {
    match market {
        Market::Kr => {
            let payload = json!({
                "dmst_stex_tp": "KRX",
                "orig_ord_no": request.order_id,
                "stk_cd": norm_symbol,
                "cncl_qty": qty_u64.to_string(),
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| KiwoomOrderError::invalid_config("kiwoom_cancel_serialize_failed"))?;
            Ok(PreparedCancelPost {
                path: route.kr_order_path(),
                api_id: route.kr_cancel_tr(),
                body,
            })
        }
        Market::Us => {
            let venue = us_venue
                .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_us_venue_required"))?;
            let payload = json!({
                "stex_tp": venue.as_stex_tp(),
                "stk_cd": norm_symbol,
                "orig_ord_no": request.order_id,
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| KiwoomOrderError::invalid_config("kiwoom_cancel_serialize_failed"))?;
            Ok(PreparedCancelPost {
                path: route.us_order_path(),
                api_id: route.us_cancel_tr(),
                body,
            })
        }
        Market::Crypto => Err(KiwoomOrderError::pre_send_rejected("unsupported_market")),
    }
}
