//! Single-POST wire dispatch and ledger outcome recording for Kiwoom cancels (`kt10003`/`ust20003`).
use qb_http_client::StatusCode;
use qb_types::time::{Clock, Deadline, UtcInstant};
use serde_json::{Map, Value};

use crate::{
    adapters::kiwoom::{
        errors::{classify_write_return_code, KiwoomWriteReturnVerdict},
        http::KiwoomTransport,
        json::parse_json_reject_duplicate_keys,
        order::{KiwoomCancelDispatchOutcome, KiwoomCancelOrderRequest, KiwoomCancelSubmitOutcome},
        order_gate::{verify_grant_before_send, KiwoomDispatchGrant, KiwoomWriteGuard},
        parse::{is_valid_market_order_no, parse_kr_whole_field, parse_whole_u64_field},
    },
    core::{Market, Scope},
    order::{AttemptOutcome, OrderLedgerPort},
};

pub(crate) struct PreparedCancelPost {
    pub(crate) path: &'static str,
    pub(crate) api_id: &'static str,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct CancelDispatchCtx<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) request: &'a KiwoomCancelOrderRequest,
    pub(crate) norm_symbol: &'a str,
    pub(crate) expected_qty: u64,
    pub(crate) prepared: PreparedCancelPost,
    pub(crate) send_now: UtcInstant,
}

pub(crate) async fn dispatch_cancel_post<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    grant: KiwoomDispatchGrant,
    ctx: CancelDispatchCtx<'_>,
    clock: &C,
    deadline: Deadline,
) -> KiwoomCancelDispatchOutcome {
    if let Err(err) = verify_grant_before_send(&grant, ctx.scope) {
        return KiwoomCancelDispatchOutcome::Unknown {
            reason: err.to_string(),
        };
    }
    let resp = match transport
        .post_json_raw(
            ctx.prepared.path,
            ctx.prepared.api_id,
            ctx.prepared.body,
            None,
            ctx.send_now,
            deadline,
        )
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return KiwoomCancelDispatchOutcome::Unknown { reason },
    };
    if resp.status != StatusCode::OK {
        return KiwoomCancelDispatchOutcome::Unknown {
            reason: format!("kiwoom_http_status_{}", resp.status.as_u16()),
        };
    }
    let obj = match parse_json_reject_duplicate_keys(&resp.body) {
        Ok(map) => map,
        Err(reason) => return KiwoomCancelDispatchOutcome::Unknown { reason },
    };
    match classify_write_return_code(&obj) {
        KiwoomWriteReturnVerdict::Rejected { return_code } => {
            return KiwoomCancelDispatchOutcome::Rejected { return_code };
        }
        KiwoomWriteReturnVerdict::Unknown { reason } => {
            return KiwoomCancelDispatchOutcome::Unknown { reason };
        }
        KiwoomWriteReturnVerdict::Accepted => {}
    }
    let cancel_ord_no = match check_ack(
        &obj,
        ctx.scope.market,
        &ctx.request.order_id,
        ctx.expected_qty,
    ) {
        Ok(id) => id,
        Err(reason) => return KiwoomCancelDispatchOutcome::Unknown { reason },
    };
    let Ok(observed_at) = clock.now() else {
        return KiwoomCancelDispatchOutcome::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    KiwoomCancelDispatchOutcome::CancelPendingReconcile {
        original_order_id: ctx.request.order_id.clone(),
        cancel_order_id: cancel_ord_no.to_owned(),
        symbol: ctx.norm_symbol.to_owned(),
        market: ctx.scope.market,
        quantity: ctx.request.quantity.clone(),
        observed_at,
    }
}

fn check_ack<'a>(
    obj: &'a Map<String, Value>,
    market: Market,
    parent: &str,
    expected: u64,
) -> Result<&'a str, String> {
    let id = obj
        .get("ord_no")
        .and_then(Value::as_str)
        .filter(|id| is_valid_market_order_no(market, id))
        .ok_or_else(|| "kiwoom_cancel_invalid_ord_no".to_owned())?;
    let qty = match market {
        Market::Kr => parse_kr_whole_field(obj.get("cncl_qty"), "cncl_qty")?,
        Market::Us => parse_whole_u64_field(obj.get("cncl_ord_qty"), "cncl_ord_qty")?,
        Market::Crypto => return Err("unsupported_market".to_owned()),
    };
    // Keep the validated KR receipt in the durable unknown event. A short
    // acknowledgment must not release the dispatch freeze before reconciliation.
    if market == Market::Kr && qty > 0 && qty < expected && id != parent {
        return Err(format!("{}{id}:{qty}", super::reconcile_cancel::PARTIAL));
    }
    if qty != expected {
        return Err("kiwoom_cancel_ack_qty_mismatch".to_owned());
    }
    Ok(id)
}

pub(super) async fn record_cancel_outcome<J, C>(
    journal: &J,
    guard: &KiwoomWriteGuard<'_>,
    attempt_id: u64,
    client_order_id: String,
    outcome: KiwoomCancelDispatchOutcome,
    claimed_at: UtcInstant,
    clock: &C,
) -> KiwoomCancelSubmitOutcome
where
    J: super::cancel_journal::Journal,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(claimed_at);
    let record = match &outcome {
        KiwoomCancelDispatchOutcome::CancelPendingReconcile {
            cancel_order_id,
            quantity,
            observed_at,
            ..
        } => {
            journal
                .ack(
                    guard.intent_key,
                    crate::MarkCancelSentRequest {
                        attempt_id,
                        vendor_id: cancel_order_id.clone(),
                        accepted_qty: quantity.clone(),
                        observed_at: *observed_at,
                    },
                )
                .await
        }
        KiwoomCancelDispatchOutcome::Rejected { return_code } => {
            journal
                .store()
                .record_outcome(
                    guard.intent_key,
                    attempt_id,
                    &AttemptOutcome::Rejected {
                        reason: format!("kiwoom_return_code_{return_code}"),
                        observed_at,
                    },
                )
                .await
        }
        KiwoomCancelDispatchOutcome::Unknown { reason } => {
            journal
                .store()
                .record_outcome(
                    guard.intent_key,
                    attempt_id,
                    &AttemptOutcome::Unknown {
                        reason: reason.clone(),
                        observed_at,
                    },
                )
                .await
        }
    };
    match record {
        Ok(record) => KiwoomCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => KiwoomCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: KiwoomCancelDispatchOutcome::Unknown {
                reason: format!("kiwoom_ledger_record_failed:{}", err.reason),
            },
            record: None,
        },
    }
}
