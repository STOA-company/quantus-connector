//! Signed OKX V5 HTTP transport, wire preparation, and dispatch helpers.
use qb_http_client::{
    header::{HeaderValue, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};

use crate::{
    adapters::{
        okx::{OkxAccountConfig, OkxSpotTdMode, OKX_ACCOUNT_CONFIG_PATH},
        okx_auth::{build_okx_auth_headers, OkxAuthProfile, OK_BROKER_ID_HEADER},
        okx_order::{
            OkxCancelOutcome, OkxNewOrderRequest, OkxOrderDispatchOutcome, OkxOrderError,
            OkxOrderSubmitOutcome, OkxPreparedOrderWire,
        },
        okx_order_fingerprint::NotionalSummary,
        okx_order_gate::{
            validate_okx_write_scope, verify_okx_token_binding, OkxDispatchGrant, OkxWriteGuard,
        },
        okx_order_ledger::{
            claim_okx_intent, finish_okx_order_dispatch, DispatchRecordCtx, OkxClaimSlot,
        },
        okx_order_verify::{
            parse_cancel_response, parse_order_response, verify_serialized_order_envelope,
        },
        okx_order_wire::{
            serialize_batch_orders, serialize_single_order, OKX_BATCH_ORDERS_PATH,
            OKX_CANCEL_ORDER_PATH, OKX_SINGLE_ORDER_PATH,
        },
        okx_parse::{classify_okx_non_ok_status, parse_account_config_body},
    },
    core::{classify_http_error, read_body_bounded, Mode, Scope, MAX_RESPONSE_BYTES},
    order::{OrderLedgerPort, PayloadFingerprint},
};

pub(crate) struct OkxHttpContext<'a> {
    pub(crate) origin: &'a str,
    pub(crate) auth: &'a OkxAuthProfile,
    pub(crate) http: &'a NoRetry,
}

pub(crate) struct ClaimedOrderPlan<'a> {
    pub(crate) guard: &'a OkxWriteGuard<'a>,
    pub(crate) grant: OkxDispatchGrant,
    pub(crate) prepared: OkxPreparedOrderWire,
    pub(crate) fingerprint: PayloadFingerprint,
    pub(crate) notional: NotionalSummary,
    pub(crate) client_order_id: String,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) fn build_verified_single_wire(
    request: &OkxNewOrderRequest,
    spot_td_mode: Option<OkxSpotTdMode>,
    code: &str,
    effective_cl_ord_id: Option<&str>,
) -> Result<OkxPreparedOrderWire, OkxOrderError> {
    let body = serialize_single_order(request, spot_td_mode, code, effective_cl_ord_id)?;
    let _rows =
        verify_serialized_order_envelope(OKX_SINGLE_ORDER_PATH, false, Some(code), &body, code)?;
    Ok(OkxPreparedOrderWire {
        path: OKX_SINGLE_ORDER_PATH.to_owned(),
        is_batch: false,
        broker_id_header: Some(code.to_owned()),
        body,
    })
}

pub(crate) fn build_verified_batch_wire(
    requests: &[OkxNewOrderRequest],
    spot_td_mode: Option<OkxSpotTdMode>,
    code: &str,
    effective_cl_ord_ids: Option<&[String]>,
) -> Result<OkxPreparedOrderWire, OkxOrderError> {
    let body = serialize_batch_orders(requests, spot_td_mode, code, effective_cl_ord_ids)?;
    let _rows =
        verify_serialized_order_envelope(OKX_BATCH_ORDERS_PATH, true, Some(code), &body, code)?;
    Ok(OkxPreparedOrderWire {
        path: OKX_BATCH_ORDERS_PATH.to_owned(),
        is_batch: true,
        broker_id_header: Some(code.to_owned()),
        body,
    })
}

pub(crate) async fn verify_and_dispatch_with_http<C: Clock + ?Sized>(
    http_ctx: &OkxHttpContext<'_>,
    expected_code: &str,
    grant: OkxDispatchGrant,
    scope: &Scope,
    prepared: &OkxPreparedOrderWire,
    clock: &C,
    deadline: Deadline,
) -> Result<OkxOrderDispatchOutcome, OkxOrderError> {
    validate_okx_write_scope(scope)?;
    verify_okx_token_binding(&grant.permit, &grant.intent, scope)?;
    let expected_rows = verify_serialized_order_envelope(
        &prepared.path,
        prepared.is_batch,
        prepared.broker_id_header.as_deref(),
        &prepared.body,
        expected_code,
    )?;
    match send_signed_post(
        http_ctx,
        scope.mode,
        &prepared.path,
        Some(expected_code),
        prepared.body.clone(),
        clock,
        deadline,
    )
    .await?
    {
        Ok((status, raw_body)) => Ok(parse_order_response(
            status,
            &raw_body,
            prepared.is_batch,
            expected_rows,
        )),
        Err(reason) => Ok(OkxOrderDispatchOutcome::Unknown { reason }),
    }
}

pub(crate) async fn claim_and_dispatch_with_http<L, C>(
    http_ctx: &OkxHttpContext<'_>,
    expected_code: &str,
    plan: ClaimedOrderPlan<'_>,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let attempt_id = match claim_okx_intent(
        ledger,
        plan.guard,
        &plan.fingerprint,
        &plan.client_order_id,
        &plan.notional,
        plan.claimed_at,
    )
    .await?
    {
        OkxClaimSlot::Acquired(id) => id,
        OkxClaimSlot::Existing(record) => {
            return Ok(OkxOrderSubmitOutcome::AlreadyRecorded { record });
        }
    };
    let dispatch = verify_and_dispatch_with_http(
        http_ctx,
        expected_code,
        plan.grant,
        plan.guard.scope,
        &plan.prepared,
        clock,
        deadline,
    )
    .await;
    let ctx = DispatchRecordCtx {
        intent_key: plan.guard.intent_key,
        attempt_id,
        client_order_id: plan.client_order_id,
        requested_qty: &plan.notional.requested_qty,
        claimed_at: plan.claimed_at,
    };
    Ok(finish_okx_order_dispatch(ledger, ctx, dispatch, clock).await)
}

pub(crate) async fn send_signed_post<C: Clock + ?Sized>(
    ctx: &OkxHttpContext<'_>,
    mode: Mode,
    path: &str,
    broker_code: Option<&str>,
    body: Vec<u8>,
    clock: &C,
    deadline: Deadline,
) -> Result<Result<(StatusCode, Vec<u8>), String>, OkxOrderError> {
    let body_str = std::str::from_utf8(&body)
        .map_err(|_| OkxOrderError::pre_send_rejected("okx_order_body_not_utf8"))?;
    let observed_at = clock.now().map_err(|_| OkxOrderError::ClockFailure)?;
    let mut headers =
        build_okx_auth_headers(ctx.auth, mode, &Method::POST, path, body_str, observed_at)
            .map_err(|_| OkxOrderError::pre_send_rejected("okx_auth_header_build_failed"))?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(code) = broker_code {
        let val = HeaderValue::from_str(code)
            .map_err(|_| OkxOrderError::pre_send_rejected("invalid_okx_broker_code"))?;
        headers.insert(OK_BROKER_ID_HEADER, val);
    }
    if !NoRetry::preserves_target(ctx.origin, path) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_order_target"));
    }
    let url = format!("{}{path}", ctx.origin);
    let mut response = match ctx
        .http
        .send(deadline, Method::POST, &url, headers, body)
        .await
    {
        Ok(resp) => resp,
        Err(error) => return Ok(Err(classify_http_error(error))),
    };
    let status = response.status();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(Err(reason)),
    };
    Ok(Ok((status, raw_body)))
}

pub(crate) async fn dispatch_cancel_wire<C: Clock + ?Sized>(
    ctx: &OkxHttpContext<'_>,
    grant: OkxDispatchGrant,
    scope: &Scope,
    body: Vec<u8>,
    clock: &C,
    deadline: Deadline,
) -> Result<OkxCancelOutcome, OkxOrderError> {
    verify_okx_token_binding(&grant.permit, &grant.intent, scope)?;
    match send_signed_post(
        ctx,
        scope.mode,
        OKX_CANCEL_ORDER_PATH,
        None,
        body,
        clock,
        deadline,
    )
    .await?
    {
        Ok((status, raw_body)) => Ok(parse_cancel_response(status, &raw_body)),
        Err(reason) => Ok(OkxCancelOutcome::Unknown { reason }),
    }
}

pub(crate) async fn maybe_resolve_spot_td_mode<C: Clock + ?Sized>(
    ctx: &OkxHttpContext<'_>,
    needs_spot: bool,
    scope: &Scope,
    measured_spot_config: Option<&Observed<OkxAccountConfig>>,
    spot_config_max_age_secs: i64,
    clock: &C,
    deadline: Deadline,
) -> Result<Option<OkxSpotTdMode>, OkxOrderError> {
    if !needs_spot {
        return Ok(None);
    }
    if let Some(obs) = measured_spot_config {
        return match obs {
            Observed::Known(cfg) => {
                let now = clock.now().map_err(|_| OkxOrderError::ClockFailure)?;
                if spot_config_max_age_secs <= 0 {
                    return Err(OkxOrderError::pre_send_rejected(
                        "invalid_okx_spot_config_max_age_secs",
                    ));
                }
                if cfg.observed_at.utc() > now.utc() {
                    return Err(OkxOrderError::pre_send_rejected(
                        "okx_spot_config_future_timestamp",
                    ));
                }
                if (now.utc() - cfg.observed_at.utc()).whole_seconds() > spot_config_max_age_secs {
                    return Err(OkxOrderError::pre_send_rejected("okx_spot_config_stale"));
                }
                Ok(Some(cfg.spot_td_mode))
            }
            Observed::Unknown { reason } => Err(OkxOrderError::pre_send_rejected(format!(
                "okx_spot_acct_lv_unknown:{reason}"
            ))),
        };
    }
    match measure_account_config(ctx, scope.mode, clock, deadline).await? {
        Observed::Known(cfg) => Ok(Some(cfg.spot_td_mode)),
        Observed::Unknown { reason } => Err(OkxOrderError::pre_send_rejected(format!(
            "okx_spot_acct_lv_unknown:{reason}"
        ))),
    }
}

async fn measure_account_config<C: Clock + ?Sized>(
    ctx: &OkxHttpContext<'_>,
    mode: Mode,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<OkxAccountConfig>, OkxOrderError> {
    let observed_at = clock.now().map_err(|_| OkxOrderError::ClockFailure)?;
    if !NoRetry::preserves_target(ctx.origin, OKX_ACCOUNT_CONFIG_PATH) {
        return Err(OkxOrderError::pre_send_rejected(
            "invalid_okx_config_target",
        ));
    }
    let headers = build_okx_auth_headers(
        ctx.auth,
        mode,
        &Method::GET,
        OKX_ACCOUNT_CONFIG_PATH,
        "",
        observed_at,
    )
    .map_err(|_| OkxOrderError::pre_send_rejected("okx_auth_header_build_failed"))?;
    let url = format!("{}{OKX_ACCOUNT_CONFIG_PATH}", ctx.origin);
    let mut response = match ctx
        .http
        .send(deadline, Method::GET, &url, headers, Vec::new())
        .await
    {
        Ok(resp) => resp,
        Err(error) => {
            return Ok(Observed::Unknown {
                reason: classify_http_error(error),
            });
        }
    };
    let status = response.status();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if status != StatusCode::OK {
        return Ok(Observed::Unknown {
            reason: classify_okx_non_ok_status(status, &raw_body),
        });
    }
    Ok(parse_account_config_body(&raw_body, observed_at))
}
