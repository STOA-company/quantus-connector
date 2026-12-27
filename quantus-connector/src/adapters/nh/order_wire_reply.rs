//! NH KR/US order & cancel wire dispatch and ACK classification (leading-zero preserving).
use qb_http_client::StatusCode;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Price, Qty,
};

use crate::{
    adapters::nh::{
        errors::NhWriteResponseVerdict,
        errors_classify::classify_write_http_response,
        http::NhTransport,
        http_write::NhPostError,
        order::{
            NhCancelDispatchOutcome, NhNewOrderRequest, NhOrderDispatchOutcome, NhOrderReceipt,
        },
        order_gate::{verify_grant_before_send, NhDispatchGrant},
        order_wire::{
            verify_cancel_order_wire, verify_new_order_wire, PreparedNhCancelWire,
            PreparedNhOrderWire,
        },
    },
    core::{Market, Scope},
};

pub(crate) struct OrderDispatchInput<'a> {
    pub(crate) request: &'a NhNewOrderRequest,
    pub(crate) validated_price: &'a Price,
    pub(crate) prepared: PreparedNhOrderWire,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) struct CancelDispatchInput<'a> {
    pub(crate) quantity: &'a Qty,
    pub(crate) prepared: PreparedNhCancelWire,
    pub(crate) claimed_at: UtcInstant,
}

/// Executes at most one verified new-order POST and captures a single `observed_at` timestamp.
pub(crate) async fn execute_new_order_wire<C: Clock + ?Sized>(
    transport: &NhTransport,
    grant: NhDispatchGrant,
    scope: &Scope,
    input: OrderDispatchInput<'_>,
    clock: &C,
    deadline: Deadline,
) -> (NhOrderDispatchOutcome, UtcInstant) {
    if let Err(err) = verify_grant_before_send(&grant, scope) {
        return (
            NhOrderDispatchOutcome::NotSent {
                reason: err.to_string(),
            },
            input.claimed_at,
        );
    }
    if let Err(err) = verify_new_order_wire(&input.prepared) {
        return (
            NhOrderDispatchOutcome::NotSent {
                reason: err.to_string(),
            },
            input.claimed_at,
        );
    }
    let resp = match transport
        .post_write_json(input.prepared.path, input.prepared.body.clone(), deadline)
        .await
    {
        Ok(resp) => resp,
        Err(NhPostError::PreSend(reason)) => {
            return (NhOrderDispatchOutcome::NotSent { reason }, input.claimed_at);
        }
        Err(NhPostError::Transport(reason)) => {
            let ts = clock.now().unwrap_or(input.claimed_at);
            return (NhOrderDispatchOutcome::Unknown { reason }, ts);
        }
    };
    let Ok(observed_at) = clock.now() else {
        return (
            NhOrderDispatchOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
            },
            input.claimed_at,
        );
    };
    let outcome = parse_new_order_wire_response(
        resp.status,
        &resp.body,
        &input.prepared,
        input.request,
        input.validated_price,
        observed_at,
    );
    (outcome, observed_at)
}

/// Executes at most one verified cancel POST and captures a single `observed_at` timestamp.
pub(crate) async fn execute_cancel_order_wire<C: Clock + ?Sized>(
    transport: &NhTransport,
    grant: NhDispatchGrant,
    scope: &Scope,
    input: CancelDispatchInput<'_>,
    clock: &C,
    deadline: Deadline,
) -> (NhCancelDispatchOutcome, UtcInstant) {
    if let Err(err) = verify_grant_before_send(&grant, scope) {
        return (
            NhCancelDispatchOutcome::NotSent {
                reason: err.to_string(),
            },
            input.claimed_at,
        );
    }
    if let Err(err) = verify_cancel_order_wire(&input.prepared) {
        return (
            NhCancelDispatchOutcome::NotSent {
                reason: err.to_string(),
            },
            input.claimed_at,
        );
    }
    let resp = match transport
        .post_write_json(input.prepared.path, input.prepared.body.clone(), deadline)
        .await
    {
        Ok(resp) => resp,
        Err(NhPostError::PreSend(reason)) => {
            return (
                NhCancelDispatchOutcome::NotSent { reason },
                input.claimed_at,
            );
        }
        Err(NhPostError::Transport(reason)) => {
            let ts = clock.now().unwrap_or(input.claimed_at);
            return (NhCancelDispatchOutcome::Unknown { reason }, ts);
        }
    };
    let Ok(observed_at) = clock.now() else {
        return (
            NhCancelDispatchOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
            },
            input.claimed_at,
        );
    };
    let outcome = parse_cancel_wire_response(
        resp.status,
        &resp.body,
        &input.prepared,
        input.quantity,
        observed_at,
    );
    (outcome, observed_at)
}

/// Parses an NH order POST response preserving exact leading zeros (`mkt:<raw>` / `us:<raw>`).
pub(crate) fn parse_new_order_wire_response(
    status: StatusCode,
    raw_body: &[u8],
    prepared: &PreparedNhOrderWire,
    request: &NhNewOrderRequest,
    validated_price: &Price,
    observed_at: UtcInstant,
) -> NhOrderDispatchOutcome {
    let (number_field, prefix) = match prepared.market {
        Market::Kr => ("mkt_orr_no", "mkt:"),
        Market::Us => ("orr_no", "us:"),
        Market::Crypto => {
            return NhOrderDispatchOutcome::Unknown {
                reason: "unsupported_market".to_owned(),
            };
        }
    };
    match classify_write_http_response(status, raw_body, number_field) {
        NhWriteResponseVerdict::Rejected { code } => NhOrderDispatchOutcome::Rejected { code },
        NhWriteResponseVerdict::Unknown { reason } => NhOrderDispatchOutcome::Unknown { reason },
        NhWriteResponseVerdict::Accepted { order_no_raw, .. } => {
            NhOrderDispatchOutcome::Accepted(NhOrderReceipt {
                order_id: format!("{prefix}{order_no_raw}"),
                symbol: prepared.expected_symbol.clone(),
                market: prepared.market,
                side: request.side,
                order_type: request.order_type,
                quantity: request.quantity.clone(),
                price: validated_price.clone(),
                kr_venue: prepared.expected_kr_venue,
                observed_at,
            })
        }
    }
}

/// Parses an NH cancel POST response preserving exact leading zeros (`mkt:<raw>` / `us:<raw>`).
pub(crate) fn parse_cancel_wire_response(
    status: StatusCode,
    raw_body: &[u8],
    prepared: &PreparedNhCancelWire,
    quantity: &Qty,
    observed_at: UtcInstant,
) -> NhCancelDispatchOutcome {
    let (number_field, prefix) = match prepared.market {
        Market::Kr => ("mkt_orr_no", "mkt:"),
        Market::Us => ("orr_no", "us:"),
        Market::Crypto => {
            return NhCancelDispatchOutcome::Unknown {
                reason: "unsupported_market".to_owned(),
            };
        }
    };
    match classify_write_http_response(status, raw_body, number_field) {
        NhWriteResponseVerdict::Rejected { code } => NhCancelDispatchOutcome::Rejected { code },
        NhWriteResponseVerdict::Unknown { reason } => NhCancelDispatchOutcome::Unknown { reason },
        NhWriteResponseVerdict::Accepted { order_no_raw, .. } => {
            NhCancelDispatchOutcome::CancelPendingReconcile {
                original_order_id: prepared.expected_original_order_id.clone(),
                cancel_order_id: format!("{prefix}{order_no_raw}"),
                symbol: prepared.expected_symbol.clone(),
                market: prepared.market,
                quantity: quantity.clone(),
                observed_at,
            }
        }
    }
}
