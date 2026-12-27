//! Single-POST wire dispatch and ledger outcome recording for Kiwoom orders (`kt10000`/`kt10001`/`ust20000`/`ust20001`).
use qb_http_client::StatusCode;
use qb_types::time::{Clock, Deadline, UtcInstant};
use serde_json::Value;

use crate::{
    adapters::kiwoom::{
        errors::{classify_write_return_code, KiwoomWriteReturnVerdict},
        http::KiwoomTransport,
        json::parse_json_reject_duplicate_keys,
        order::{
            KiwoomNewOrderRequest, KiwoomOrderDispatchOutcome, KiwoomOrderReceipt,
            KiwoomOrderSubmitOutcome,
        },
        order_fingerprint::ValidatedOrderEconomics,
        order_gate::{verify_grant_before_send, KiwoomDispatchGrant, KiwoomWriteGuard},
        parse::is_valid_market_order_no,
    },
    core::{Market, Scope},
    order::{AttemptOutcome, OrderLedgerPort},
};

pub(crate) struct PreparedOrderPost {
    pub(crate) path: &'static str,
    pub(crate) api_id: &'static str,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct OrderDispatchCtx<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) request: &'a KiwoomNewOrderRequest,
    pub(crate) econ: &'a ValidatedOrderEconomics,
    pub(crate) prepared: PreparedOrderPost,
    pub(crate) send_now: UtcInstant,
}

pub(crate) async fn dispatch_order_post<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    grant: KiwoomDispatchGrant,
    ctx: OrderDispatchCtx<'_>,
    clock: &C,
    deadline: Deadline,
) -> KiwoomOrderDispatchOutcome {
    if let Err(err) = verify_grant_before_send(&grant, ctx.scope) {
        return KiwoomOrderDispatchOutcome::Unknown {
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
        Err(reason) => return KiwoomOrderDispatchOutcome::Unknown { reason },
    };
    if resp.status != StatusCode::OK {
        return KiwoomOrderDispatchOutcome::Unknown {
            reason: format!("kiwoom_http_status_{}", resp.status.as_u16()),
        };
    }
    let obj = match parse_json_reject_duplicate_keys(&resp.body) {
        Ok(map) => map,
        Err(reason) => return KiwoomOrderDispatchOutcome::Unknown { reason },
    };
    match classify_write_return_code(&obj) {
        KiwoomWriteReturnVerdict::Rejected { return_code } => {
            return KiwoomOrderDispatchOutcome::Rejected { return_code };
        }
        KiwoomWriteReturnVerdict::Unknown { reason } => {
            return KiwoomOrderDispatchOutcome::Unknown { reason };
        }
        KiwoomWriteReturnVerdict::Accepted => {}
    }
    let Some(order_id) = obj
        .get("ord_no")
        .and_then(Value::as_str)
        .filter(|s| is_valid_market_order_no(ctx.scope.market, s))
    else {
        return KiwoomOrderDispatchOutcome::Unknown {
            reason: "kiwoom_order_invalid_ord_no".to_owned(),
        };
    };
    if ctx.scope.market == Market::Kr
        && obj
            .get("dmst_stex_tp")
            .is_some_and(|v| v.as_str() != Some("KRX"))
    {
        return KiwoomOrderDispatchOutcome::Unknown {
            reason: "kiwoom_order_unexpected_exchange".to_owned(),
        };
    }
    let Ok(observed_at) = clock.now() else {
        return KiwoomOrderDispatchOutcome::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    KiwoomOrderDispatchOutcome::Accepted(KiwoomOrderReceipt {
        order_id: order_id.to_owned(),
        symbol: ctx.econ.norm_symbol.clone(),
        market: ctx.scope.market,
        side: ctx.request.side,
        quantity: ctx.request.quantity.clone(),
        price: ctx.econ.price.clone(),
        observed_at,
    })
}

pub(crate) async fn record_order_outcome<L, C>(
    ledger: &L,
    guard: &KiwoomWriteGuard<'_>,
    attempt_id: u64,
    client_order_id: String,
    outcome: KiwoomOrderDispatchOutcome,
    claimed_at: UtcInstant,
    clock: &C,
) -> KiwoomOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(claimed_at);
    let attempt = match &outcome {
        KiwoomOrderDispatchOutcome::Accepted(receipt) => AttemptOutcome::Accepted {
            vendor_id: receipt.order_id.clone(),
            accepted_qty: receipt.quantity.clone(),
            observed_at: receipt.observed_at,
        },
        KiwoomOrderDispatchOutcome::Rejected { return_code } => AttemptOutcome::Rejected {
            reason: format!("kiwoom_return_code_{return_code}"),
            observed_at,
        },
        KiwoomOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(guard.intent_key, attempt_id, &attempt)
        .await
    {
        Ok(record) => KiwoomOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => KiwoomOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: KiwoomOrderDispatchOutcome::Unknown {
                reason: format!("kiwoom_ledger_record_failed:{}", err.reason),
            },
            record: None,
        },
    }
}
