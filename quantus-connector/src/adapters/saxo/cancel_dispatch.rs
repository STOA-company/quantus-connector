//! Cancel wire dispatch and post-ack activity verification for [`crate::SaxoOrderClient`].
use qb_http_client::Method;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Qty,
};

use crate::{
    adapters::{
        digitalx::auth::{encode_form_params, push_encoded},
        saxo::{
            http::SaxoTransport,
            order::{SaxoCancelOrderRequest, SaxoCancelOutcome},
            order_dispatch::attempt_for_reject,
            parse::parse_saxo_order_row,
            read::{closed_by_last_activity, find_saxo_order_row},
            reject_codes::SaxoWriteFailure,
        },
    },
    order::AttemptOutcome,
};

pub(crate) async fn dispatch_cancel<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    req: &SaxoCancelOrderRequest,
    zero: &Qty,
    claimed_at: UtcInstant,
    clock: &C,
    deadline: Deadline,
) -> (SaxoCancelOutcome, AttemptOutcome) {
    let mut encoded_id = String::new();
    push_encoded(&mut encoded_id, &req.order_id);
    let q = encode_form_params(&[("AccountKey", transport.auth.account_key())]);
    let path = format!("/trade/v2/orders/{encoded_id}?{q}");
    let ts = clock.now().unwrap_or(claimed_at);
    match transport
        .write_json(Method::DELETE, &path, None, clock, deadline)
        .await
    {
        Ok(Ok(_)) => verify_cancel_after_ack(transport, req, zero, ts, clock, deadline).await,
        Ok(Err(failure)) => map_cancel_failure(failure, ts),
        Err(_) => {
            let reason = "saxo_cancel_dispatch_unknown".to_owned();
            (
                SaxoCancelOutcome::Unknown {
                    observed_order_id: None,
                    reason: reason.clone(),
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at: ts,
                },
            )
        }
    }
}

async fn verify_cancel_after_ack<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    req: &SaxoCancelOrderRequest,
    zero: &Qty,
    ts: UtcInstant,
    clock: &C,
    deadline: Deadline,
) -> (SaxoCancelOutcome, AttemptOutcome) {
    if let Ok(Ok(Some(row))) =
        find_saxo_order_row(transport, &req.order_id, true, clock, deadline).await
    {
        if let Ok(mut seen) = parse_saxo_order_row(transport, &row) {
            seen.symbol = req.symbol.clone();
            seen.market = Some(req.market);
            if seen.status.is_terminal() {
                return (
                    SaxoCancelOutcome::Resolved { snapshot: seen },
                    AttemptOutcome::Accepted {
                        vendor_id: req.order_id.clone(),
                        accepted_qty: zero.clone(),
                        observed_at: ts,
                    },
                );
            }
            let reason = "saxo_cancel_still_open".to_owned();
            return (
                SaxoCancelOutcome::UnknownPendingReconcile {
                    order_id: req.order_id.clone(),
                    latest: Some(seen),
                    reason: reason.clone(),
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at: ts,
                },
            );
        }
    }
    if let Ok(Ok(Some(mut done))) =
        closed_by_last_activity(transport, &req.order_id, clock, deadline).await
    {
        done.symbol = req.symbol.clone();
        done.market = Some(req.market);
        return (
            SaxoCancelOutcome::Resolved { snapshot: done },
            AttemptOutcome::Accepted {
                vendor_id: req.order_id.clone(),
                accepted_qty: zero.clone(),
                observed_at: ts,
            },
        );
    }
    let reason = "saxo_cancel_absent_without_final_activity".to_owned();
    (
        SaxoCancelOutcome::UnknownPendingReconcile {
            order_id: req.order_id.clone(),
            latest: None,
            reason: reason.clone(),
        },
        AttemptOutcome::Unknown {
            reason,
            observed_at: ts,
        },
    )
}

fn map_cancel_failure(
    failure: SaxoWriteFailure,
    ts: UtcInstant,
) -> (SaxoCancelOutcome, AttemptOutcome) {
    match &failure {
        SaxoWriteFailure::Definitive { kind, code, .. } => (
            SaxoCancelOutcome::Rejected {
                failure: failure.clone(),
            },
            attempt_for_reject(*kind, code, ts),
        ),
        SaxoWriteFailure::Unknown {
            observed_order_id,
            reason,
            ..
        } => (
            SaxoCancelOutcome::Unknown {
                observed_order_id: observed_order_id.clone(),
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at: ts,
            },
        ),
    }
}
