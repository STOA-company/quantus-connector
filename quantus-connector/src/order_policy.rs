//! Policy verification, approval validation, wire serialization, and response classification.
use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE},
    Response, StatusCode,
};
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};
use rust_decimal::Decimal;

use crate::{
    core::{
        is_clean_text, parse_strict_decimal, read_body_bounded, ConfirmedIntent, Mode, WritePermit,
        MAX_RESPONSE_BYTES,
    },
    order::{
        parse_order_decimals, ApprovalRecord, AttemptOutcome, OrderRequest, OrderWireRequest,
        OrderWireResponse, PayloadFingerprint, PolicySnapshot,
    },
    order_gate::OrderGateError,
};

const IDEMPOTENCY_KEY_HEADER: HeaderName = HeaderName::from_static("idempotency-key");
const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");
const PAYLOAD_FP_HEADER: HeaderName = HeaderName::from_static("x-payload-fingerprint");
const APPROVAL_REF_HEADER: HeaderName = HeaderName::from_static("x-approval-ref");

pub(crate) fn validate_request_and_notional(
    request: &OrderRequest,
) -> Result<(Decimal, Decimal), OrderGateError> {
    request.intent_key.validate()?;
    if request.scope.account_ref != request.intent_key.account_id {
        return Err(OrderGateError::invalid_request(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&request.scope.request_id) {
        return Err(OrderGateError::invalid_request("invalid_request_id"));
    }
    let (qty, price) = parse_order_decimals(request)?;
    let notional = qty
        .checked_mul(price)
        .ok_or_else(|| OrderGateError::invalid_request("order_notional_overflow"))?;
    Ok((qty, notional))
}

pub(crate) fn verify_policy(
    policy: &PolicySnapshot,
    request: &OrderRequest,
    notional: Decimal,
    now: UtcInstant,
) -> Result<WritePermit, OrderGateError> {
    if request.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(OrderGateError::policy_rejected("live_mode_forbidden"));
    }
    if policy.revoked {
        return Err(OrderGateError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(OrderGateError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(OrderGateError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(OrderGateError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(OrderGateError::policy_rejected("policy_expired"));
    }
    if policy.account_id != request.intent_key.account_id {
        return Err(OrderGateError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != request.scope.venue {
        return Err(OrderGateError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != request.scope.market {
        return Err(OrderGateError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != request.scope.product {
        return Err(OrderGateError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != request.scope.mode {
        return Err(OrderGateError::policy_rejected("policy_mode_mismatch"));
    }
    if policy.max_notional.currency() != request.price.currency() {
        return Err(OrderGateError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let Some(max_notional) = parse_strict_decimal(&max_text) else {
        return Err(OrderGateError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(OrderGateError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional > max_notional {
        return Err(OrderGateError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(WritePermit::new_sealed(
        policy.account_id.clone(),
        policy.venue,
        policy.market,
        policy.product,
        policy.mode,
        policy.generation,
    ))
}

pub(crate) fn verify_approval(
    approval: &ApprovalRecord,
    request: &OrderRequest,
    fingerprint: &PayloadFingerprint,
    policy_generation: u64,
    now: UtcInstant,
) -> Result<ConfirmedIntent, OrderGateError> {
    if !is_clean_text(&approval.approval_ref) {
        return Err(OrderGateError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if approval.intent_key != request.intent_key {
        return Err(OrderGateError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(OrderGateError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != policy_generation {
        return Err(OrderGateError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(OrderGateError::approval_rejected(
            "approval_timestamp_in_future",
        ));
    }
    Ok(ConfirmedIntent::new_sealed(
        approval.intent_key.clone(),
        approval.fingerprint.clone(),
        approval.generation,
        approval.approval_ref.clone(),
    ))
}

pub(crate) fn verify_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
) -> Result<(), OrderGateError> {
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(OrderGateError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(OrderGateError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn build_wire_request(
    permit: &WritePermit,
    intent: &ConfirmedIntent,
    request: &OrderRequest,
    client_order_id: &str,
) -> OrderWireRequest {
    OrderWireRequest {
        client_order_id: client_order_id.to_owned(),
        account_id: permit.account_id.clone(),
        venue: permit.venue.as_wire_str().to_owned(),
        market: permit.market.as_wire_str().to_owned(),
        product: permit.product.as_wire_str().to_owned(),
        mode: permit.mode.as_wire_str().to_owned(),
        instrument_id: intent.intent_key.instrument_id.clone(),
        side: intent.intent_key.side,
        order_type: request.order_type,
        quantity: request.quantity.value(),
        price: request.price.amount(),
        currency: request.price.currency().as_str().to_owned(),
        time_in_force: request.time_in_force,
        generation: permit.generation,
    }
}

pub(crate) fn build_order_headers(
    client_order_id: &str,
    request_id: &str,
    fingerprint: &str,
    approval_ref: &str,
) -> Result<HeaderMap, ()> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let idem_value = HeaderValue::from_str(client_order_id).map_err(|_| ())?;
    let req_value = HeaderValue::from_str(request_id).map_err(|_| ())?;
    let fp_value = HeaderValue::from_str(fingerprint).map_err(|_| ())?;
    let approval_value = HeaderValue::from_str(approval_ref).map_err(|_| ())?;
    headers.insert(IDEMPOTENCY_KEY_HEADER, idem_value);
    headers.insert(REQUEST_ID_HEADER, req_value);
    headers.insert(PAYLOAD_FP_HEADER, fp_value);
    headers.insert(APPROVAL_REF_HEADER, approval_value);
    Ok(headers)
}

pub(crate) fn classify_order_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_client_id: &str,
    expected_qty: Decimal,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    if matches!(
        status,
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        return classify_explicit_rejection(status, raw_body, expected_client_id, observed_at);
    }
    if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
        return AttemptOutcome::Unknown {
            reason: format!("order_http_status_{}", status.as_u16()),
            observed_at,
        };
    }
    let Ok(wire) = serde_json::from_slice::<OrderWireResponse>(raw_body) else {
        return AttemptOutcome::Unknown {
            reason: "order_response_invalid_json".to_owned(),
            observed_at,
        };
    };
    if wire.status == "REJECTED" {
        return parse_rejected_wire(&wire, expected_client_id, observed_at);
    }
    if wire.status != "ACCEPTED" {
        return AttemptOutcome::Unknown {
            reason: format!("order_response_unexpected_status_{}", wire.status),
            observed_at,
        };
    }
    parse_accepted_wire(&wire, expected_client_id, expected_qty, observed_at)
}

fn classify_explicit_rejection(
    status: StatusCode,
    raw_body: &[u8],
    expected_client_id: &str,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    let Ok(wire) = serde_json::from_slice::<OrderWireResponse>(raw_body) else {
        return AttemptOutcome::Unknown {
            reason: format!("order_http_status_{}", status.as_u16()),
            observed_at,
        };
    };
    if wire.status != "REJECTED" {
        return AttemptOutcome::Unknown {
            reason: format!("order_http_status_{}", status.as_u16()),
            observed_at,
        };
    }
    parse_rejected_wire(&wire, expected_client_id, observed_at)
}

fn parse_rejected_wire(
    wire: &OrderWireResponse,
    expected_client_id: &str,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    if let Some(returned_id) = &wire.client_order_id {
        if returned_id != expected_client_id {
            return AttemptOutcome::Unknown {
                reason: "order_response_client_id_mismatch".to_owned(),
                observed_at,
            };
        }
    }
    let Some(reason) = wire.reason.as_deref().filter(|r| is_clean_text(r)) else {
        return AttemptOutcome::Unknown {
            reason: "order_rejection_missing_reason".to_owned(),
            observed_at,
        };
    };
    AttemptOutcome::Rejected {
        reason: reason.to_owned(),
        observed_at,
    }
}

fn parse_accepted_wire(
    wire: &OrderWireResponse,
    expected_client_id: &str,
    expected_qty: Decimal,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    if wire.client_order_id.as_deref() != Some(expected_client_id) {
        return AttemptOutcome::Unknown {
            reason: "order_response_client_id_mismatch".to_owned(),
            observed_at,
        };
    }
    let Some(vendor_id) = wire.vendor_id.as_deref().filter(|id| is_clean_text(id)) else {
        return AttemptOutcome::Unknown {
            reason: "order_response_missing_vendor_id".to_owned(),
            observed_at,
        };
    };
    let Some(qty_text) = wire.accepted_qty.as_deref() else {
        return AttemptOutcome::Unknown {
            reason: "order_response_missing_accepted_qty".to_owned(),
            observed_at,
        };
    };
    let Some(accepted_dec) = parse_strict_decimal(qty_text) else {
        return AttemptOutcome::Unknown {
            reason: "order_response_invalid_accepted_qty".to_owned(),
            observed_at,
        };
    };
    if accepted_dec != expected_qty {
        return AttemptOutcome::Unknown {
            reason: "order_response_accepted_qty_mismatch".to_owned(),
            observed_at,
        };
    }
    let Ok(accepted_qty) = Qty::parse(&accepted_dec.normalize().to_string()) else {
        return AttemptOutcome::Unknown {
            reason: "order_response_invalid_accepted_qty".to_owned(),
            observed_at,
        };
    };
    AttemptOutcome::Accepted {
        vendor_id: vendor_id.to_owned(),
        accepted_qty,
        observed_at,
    }
}

pub(crate) enum DispatchResult {
    Recordable(AttemptOutcome),
    PostDispatchClockFailed {
        reason: String,
        observed_vendor_id: Option<String>,
        fallback_at: UtcInstant,
    },
}

pub(crate) fn not_sent_result<C: Clock + ?Sized>(
    reason: &str,
    claimed_at: UtcInstant,
    clock: &C,
) -> DispatchResult {
    DispatchResult::Recordable(AttemptOutcome::NotSent {
        reason: reason.to_owned(),
        observed_at: clock.now().unwrap_or(claimed_at),
    })
}

pub(crate) fn post_dispatch_error<C: Clock + ?Sized>(
    reason: String,
    claimed_at: UtcInstant,
    clock: &C,
) -> DispatchResult {
    match clock.now() {
        Ok(observed_at) => DispatchResult::Recordable(AttemptOutcome::Unknown {
            reason,
            observed_at,
        }),
        Err(_) => DispatchResult::PostDispatchClockFailed {
            reason: format!("post_dispatch_clock_failure:{reason}"),
            observed_vendor_id: None,
            fallback_at: claimed_at,
        },
    }
}

pub(crate) async fn finalize_http_response<C: Clock + ?Sized>(
    mut response: Response,
    client_order_id: &str,
    expected_qty: Decimal,
    claimed_at: UtcInstant,
    clock: &C,
) -> DispatchResult {
    let status = response.status();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => return post_dispatch_error(reason, claimed_at, clock),
    };
    let Ok(observed_at) = clock.now() else {
        let preview =
            classify_order_response(status, &raw_body, client_order_id, expected_qty, claimed_at);
        return DispatchResult::PostDispatchClockFailed {
            reason: "post_dispatch_clock_failure".to_owned(),
            observed_vendor_id: preview.vendor_id().map(str::to_owned),
            fallback_at: claimed_at,
        };
    };
    DispatchResult::Recordable(classify_order_response(
        status,
        &raw_body,
        client_order_id,
        expected_qty,
        observed_at,
    ))
}
