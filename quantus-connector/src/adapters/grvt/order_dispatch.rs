//! GRVT order/cancel HTTP dispatch, 401 session-expiry safe recovery, and cancel ledger checks.
use qb_types::{
    time::{Clock, Deadline},
    Secret,
};
use serde_json::json;

use crate::{
    adapters::grvt::{
        env::normalize_grvt_perp_instrument,
        http::{GrvtHttpClient, GrvtHttpError},
        http_json::parse_grvt_json_strict,
        order::{
            GrvtCancelOrderRequest, GrvtCancelOutcome, GrvtOrderDispatchOutcome, GrvtOrderError,
        },
        order_gate::{verify_grvt_token_binding, GrvtDispatchGrant},
        order_reply::{
            classify_cancel_http_error, classify_create_order_reply, classify_order_http_error,
        },
        order_wire::PreparedGrvtOrderWire,
        read::{lookup_client_order_strict, GrvtClientOrderLookupResult},
    },
    core::Scope,
    order::{LedgerRecord, LedgerState, OrderLedgerPort},
};

pub(crate) struct GrvtOrderDispatchCtx<'a> {
    pub(crate) http: &'a GrvtHttpClient,
    pub(crate) api_key: &'a Secret<String>,
    pub(crate) scope: &'a Scope,
    pub(crate) sub_account_id: &'a str,
    pub(crate) expected_native: &'a str,
}

pub(crate) async fn dispatch_signed_order<C: Clock + ?Sized>(
    ctx: &GrvtOrderDispatchCtx<'_>,
    grant: GrvtDispatchGrant,
    prepared: &PreparedGrvtOrderWire,
    clock: &C,
    deadline: Deadline,
) -> GrvtOrderDispatchOutcome {
    if let Err(err) = verify_grvt_token_binding(&grant.permit, &grant.intent, ctx.scope) {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: err.to_string(),
        };
    }
    if let Err(err) = ctx.http.ensure_api_key_session(ctx.api_key, deadline).await {
        return classify_order_http_error(err);
    }
    let first_attempt = ctx
        .http
        .post_authed_raw(prepared.path, prepared.body.clone(), deadline)
        .await;
    match first_attempt {
        Ok(reply) => {
            let Ok(observed_at) = clock.now() else {
                return GrvtOrderDispatchOutcome::Unknown {
                    reason: "post_dispatch_clock_failure".to_owned(),
                };
            };
            classify_create_order_reply(&reply, prepared, ctx.expected_native, observed_at)
        }
        Err(GrvtHttpError::Api(api)) if api.is_recoverable_session_401() => {
            recover_from_session_401(ctx, prepared, clock, deadline).await
        }
        Err(err) => classify_order_http_error(err),
    }
}

async fn recover_from_session_401<C: Clock + ?Sized>(
    ctx: &GrvtOrderDispatchCtx<'_>,
    prepared: &PreparedGrvtOrderWire,
    clock: &C,
    deadline: Deadline,
) -> GrvtOrderDispatchOutcome {
    ctx.http.drop_session();
    if let Err(err) = ctx.http.login_api_key(ctx.api_key, deadline).await {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: format!("grvt_401_relogin_failed:{err}"),
        };
    }
    let Ok(observed_at) = clock.now() else {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: "grvt_401_clock_failure".to_owned(),
        };
    };
    match lookup_client_order_strict(
        ctx.http,
        ctx.sub_account_id,
        ctx.expected_native,
        &prepared.parent_client_order_id,
        observed_at,
        deadline,
    )
    .await
    {
        GrvtClientOrderLookupResult::Found(snap) => match snap.order_id {
            Some(oid) => GrvtOrderDispatchOutcome::Accepted {
                order_id: oid,
                client_order_id: prepared.parent_client_order_id.clone(),
                status: snap.status,
                attached: Vec::new(),
            },
            None => GrvtOrderDispatchOutcome::Unknown {
                reason: "grvt_401_lookup_missing_order_id".to_owned(),
            },
        },
        GrvtClientOrderLookupResult::NotFound1004 => {
            match ctx
                .http
                .post_authed_raw(prepared.path, prepared.body.clone(), deadline)
                .await
            {
                Ok(reply) => {
                    let Ok(retry_at) = clock.now() else {
                        return GrvtOrderDispatchOutcome::Unknown {
                            reason: "post_dispatch_clock_failure".to_owned(),
                        };
                    };
                    classify_create_order_reply(&reply, prepared, ctx.expected_native, retry_at)
                }
                Err(err) => classify_order_http_error(err),
            }
        }
        GrvtClientOrderLookupResult::Ambiguous(reason) => GrvtOrderDispatchOutcome::Unknown {
            reason: format!("grvt_401_lookup_inconclusive:{reason}"),
        },
    }
}

pub(crate) async fn dispatch_cancel_wire(
    http: &GrvtHttpClient,
    api_key: &Secret<String>,
    grant: GrvtDispatchGrant,
    scope: &Scope,
    order_id: &str,
    body: Vec<u8>,
    deadline: Deadline,
) -> GrvtCancelOutcome {
    if let Err(err) = verify_grvt_token_binding(&grant.permit, &grant.intent, scope) {
        return GrvtCancelOutcome::Unknown {
            reason: err.to_string(),
        };
    }
    if let Err(err) = http.ensure_api_key_session(api_key, deadline).await {
        return classify_cancel_http_error(err);
    }
    match http
        .post_authed_raw("/full/v1/cancel_order", body, deadline)
        .await
    {
        Ok(_) => GrvtCancelOutcome::CancelPendingReconcile {
            order_id: order_id.to_owned(),
            reason: "cancel_ack_pending_reconcile".to_owned(),
        },
        Err(err) => classify_cancel_http_error(err),
    }
}

pub(crate) async fn verify_cancel_ledger_binding<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &GrvtCancelOrderRequest,
) -> Result<String, GrvtOrderError> {
    let native = normalize_grvt_perp_instrument(&request.instrument)
        .map_err(GrvtOrderError::pre_send_rejected)?
        .native;
    if request.original_intent_key.account_id != scope.account_ref {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_cancel_account_mismatch",
        ));
    }
    let orig = ledger
        .load_record(&request.original_intent_key)
        .await
        .map_err(|err| GrvtOrderError::LedgerUnavailable { reason: err.reason })?
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_cancel_order_not_in_ledger"))?;
    verify_original_record_matches(scope, &native, &request.order_id, &orig)?;
    Ok(native)
}

fn verify_original_record_matches(
    scope: &Scope,
    native: &str,
    order_id: &str,
    orig: &LedgerRecord,
) -> Result<(), GrvtOrderError> {
    if orig.intent_key.account_id != scope.account_ref {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_cancel_account_mismatch",
        ));
    }
    let orig_inst = normalize_grvt_perp_instrument(&orig.intent_key.instrument_id)
        .map_err(GrvtOrderError::pre_send_rejected)?;
    if orig_inst.native != native {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_cancel_instrument_mismatch",
        ));
    }
    let known_vendor =
        orig.reconciled
            .as_ref()
            .map(|s| s.vendor_id.as_str())
            .or(match &orig.state {
                LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
                LedgerState::Sending
                | LedgerState::NotSent { .. }
                | LedgerState::Rejected { .. }
                | LedgerState::Unknown { .. } => None,
            });
    let Some(expected_vendor) = known_vendor else {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_cancel_unconfirmed_order_id",
        ));
    };
    if expected_vendor != order_id {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_cancel_order_id_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn build_and_verify_cancel_body(
    sub_account_id: &str,
    order_id: &str,
) -> Result<Vec<u8>, GrvtOrderError> {
    let payload = json!({
        "sub_account_id": sub_account_id,
        "order_id": order_id,
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_cancel_serialize_failed"))?;
    let parsed = parse_grvt_json_strict(&body)
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_cancel_invalid_json"))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_cancel_not_object"))?;
    if obj.get("sub_account_id").and_then(|v| v.as_str()) != Some(sub_account_id)
        || obj.get("order_id").and_then(|v| v.as_str()) != Some(order_id)
    {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_cancel_payload_mismatch",
        ));
    }
    Ok(body)
}
