//! KB order/cancel wire serialization, final-boundary XLSX length checks, and strict response parsing.
use qb_http_client::StatusCode;
use qb_types::{
    time::{Clock, Deadline},
    Qty,
};
use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        errors::{classify_kb_envelope, KbEnvelope, KbOrderError},
        http::KbTransport,
        json::parse_json_reject_duplicate_keys,
        order::{KbCancelDispatchOutcome, KbOrderDispatchOutcome, KbOrderReceipt},
        order_fingerprint::ValidatedKbOrderEconomics,
        order_gate::{verify_kb_grant_before_send, KbDispatchGrant},
        parse::parse_nonneg_whole,
        read_orders::extract_valid_order_no,
        wire_limits::check_kb_order_lengths,
    },
    core::{Market, Scope},
    order::OrderSide,
};

pub(crate) struct PreparedKbWriteWire {
    pub(crate) tr: &'static str,
    pub(crate) data_body: Map<String, Value>,
}

/// Builds and validates KR (`ssam1801`/`ssam1802`) or US (`skam2101`) order `dataBody`.
pub(crate) fn prepare_new_order_wire(
    market: Market,
    side: OrderSide,
    econ: &ValidatedKbOrderEconomics,
) -> Result<PreparedKbWriteWire, KbOrderError> {
    let mut body = Map::new();
    let tr = match market {
        Market::Kr => {
            body.insert("mkt_tm_clsf".to_owned(), Value::String("1".to_owned()));
            body.insert("is_cd".to_owned(), Value::String(econ.norm_symbol.clone()));
            body.insert("ordr_q".to_owned(), Value::String(econ.qty_wire.clone()));
            body.insert(
                "ordr_uprc".to_owned(),
                Value::String(econ.price_wire.clone()),
            );
            body.insert("ordr_ccd".to_owned(), Value::String("00".to_owned()));
            body.insert("sor_ordr_ccd".to_owned(), Value::String("K".to_owned()));
            match side {
                OrderSide::Buy => "ssam1802",
                OrderSide::Sell => "ssam1801",
            }
        }
        Market::Us => {
            let trd_dl_ccd = match side {
                OrderSide::Buy => "02",
                OrderSide::Sell => "01",
            };
            body.insert(
                "trd_dl_ccd".to_owned(),
                Value::String(trd_dl_ccd.to_owned()),
            );
            body.insert("is_cd".to_owned(), Value::String(econ.norm_symbol.clone()));
            body.insert("frgn_ordr_typ_cd".to_owned(), Value::String("2".to_owned()));
            body.insert(
                "frgn_ordr_q".to_owned(),
                Value::String(econ.qty_wire.clone()),
            );
            body.insert(
                "frgn_ordr_prc_p4".to_owned(),
                Value::String(econ.price_wire.clone()),
            );
            "skam2101"
        }
        Market::Crypto => {
            return Err(KbOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    check_kb_order_lengths(tr, &body)?;
    Ok(PreparedKbWriteWire {
        tr,
        data_body: body,
    })
}

/// Builds and validates KR (`ssam1806`) cancel `dataBody` (`crct_clsf: "1"`).
pub(crate) fn prepare_kr_cancel_wire(
    norm_symbol: &str,
    qty_wire: &str,
    original_order_id: &str,
) -> Result<PreparedKbWriteWire, KbOrderError> {
    let mut body = Map::new();
    body.insert("is_cd".to_owned(), Value::String(norm_symbol.to_owned()));
    body.insert("ordr_q".to_owned(), Value::String(qty_wire.to_owned()));
    body.insert("crct_clsf".to_owned(), Value::String("1".to_owned()));
    body.insert(
        "orgn_ordr_no".to_owned(),
        Value::String(original_order_id.to_owned()),
    );
    check_kb_order_lengths("ssam1806", &body)?;
    Ok(PreparedKbWriteWire {
        tr: "ssam1806",
        data_body: body,
    })
}

/// Builds and validates US (`skam2102`) cancel `dataBody` (`crct_cncl_clsf: "2"`).
pub(crate) fn prepare_us_cancel_wire(
    norm_symbol: &str,
    original_order_id: &str,
    original_price_p4: &str,
) -> Result<PreparedKbWriteWire, KbOrderError> {
    let mut body = Map::new();
    body.insert("crct_cncl_clsf".to_owned(), Value::String("2".to_owned()));
    body.insert("is_cd".to_owned(), Value::String(norm_symbol.to_owned()));
    body.insert(
        "orgn_ordr_no".to_owned(),
        Value::String(original_order_id.to_owned()),
    );
    body.insert(
        "frgn_ordr_prc_p4".to_owned(),
        Value::String(original_price_p4.to_owned()),
    );
    check_kb_order_lengths("skam2102", &body)?;
    Ok(PreparedKbWriteWire {
        tr: "skam2102",
        data_body: body,
    })
}

pub(crate) struct KbOrderDispatchCtx<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) side: OrderSide,
    pub(crate) quantity: &'a Qty,
    pub(crate) econ: &'a ValidatedKbOrderEconomics,
    pub(crate) prepared: PreparedKbWriteWire,
}

/// Consumes `grant`, re-verifies Layer-5 guards + XLSX lengths, and transmits at most 1 order POST.
pub(crate) async fn dispatch_kb_order_post<C: Clock + ?Sized>(
    transport: &KbTransport,
    grant: KbDispatchGrant,
    ctx: KbOrderDispatchCtx<'_>,
    clock: &C,
    deadline: Deadline,
) -> KbOrderDispatchOutcome {
    if let Err(err) = verify_kb_grant_before_send(&grant, ctx.scope) {
        return KbOrderDispatchOutcome::NotSent {
            reason: format!("post_claim_not_sent:{err}"),
        };
    }
    let raw_result = match transport
        .post_write_tr_raw(
            ctx.scope.mode,
            ctx.prepared.tr,
            &ctx.prepared.data_body,
            deadline,
        )
        .await
    {
        Ok(res) => res,
        Err(err) => {
            return KbOrderDispatchOutcome::NotSent {
                reason: format!("post_claim_not_sent:{err}"),
            };
        }
    };
    let resp = match raw_result {
        Ok(resp) => resp,
        Err(reason) => return KbOrderDispatchOutcome::Unknown { reason },
    };
    if resp.status.is_redirection() {
        return KbOrderDispatchOutcome::Unknown {
            reason: "kb_redirect_forbidden".to_owned(),
        };
    }
    if resp.status != StatusCode::OK {
        return KbOrderDispatchOutcome::Unknown {
            reason: format!("kb_http_status_{}", resp.status.as_u16()),
        };
    }
    let value = match parse_json_reject_duplicate_keys(&resp.body) {
        Ok(v) => v,
        Err(reason) => return KbOrderDispatchOutcome::Unknown { reason },
    };
    match classify_kb_envelope(&value) {
        KbEnvelope::Unknown { reason } => KbOrderDispatchOutcome::Unknown { reason },
        KbEnvelope::Completed(body) => classify_accepted_order_body(ctx, body, clock),
    }
}

fn classify_accepted_order_body<C: Clock + ?Sized>(
    ctx: KbOrderDispatchCtx<'_>,
    body: &Map<String, Value>,
    clock: &C,
) -> KbOrderDispatchOutcome {
    if ctx.scope.market == Market::Kr {
        let returned_sym = body.get("is_cd").and_then(Value::as_str);
        let returned_qty = parse_nonneg_whole(body.get("ordr_q"), "kb_accepted_invalid_ordr_q");
        if returned_sym != Some(ctx.econ.norm_symbol.as_str())
            || returned_qty != Ok(ctx.econ.qty_u64)
        {
            return KbOrderDispatchOutcome::Unknown {
                reason: "kb_accepted_order_identity_mismatch".to_owned(),
            };
        }
    }
    let order_id = match extract_valid_order_no(body) {
        Ok(id) => id,
        Err(reason) => return KbOrderDispatchOutcome::Unknown { reason },
    };
    let Ok(observed_at) = clock.now() else {
        return KbOrderDispatchOutcome::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    KbOrderDispatchOutcome::Accepted(KbOrderReceipt {
        order_id,
        symbol: ctx.econ.norm_symbol.clone(),
        market: ctx.scope.market,
        side: ctx.side,
        quantity: ctx.quantity.clone(),
        price: ctx.econ.price.clone(),
        observed_at,
    })
}

pub(crate) struct KbCancelDispatchCtx<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) norm_symbol: &'a str,
    pub(crate) original_order_id: &'a str,
    pub(crate) quantity: &'a Qty,
    pub(crate) prepared: PreparedKbWriteWire,
}

/// Consumes `grant`, re-verifies Layer-5 guards + XLSX lengths, and transmits at most 1 cancel POST.
pub(crate) async fn dispatch_kb_cancel_post<C: Clock + ?Sized>(
    transport: &KbTransport,
    grant: KbDispatchGrant,
    ctx: KbCancelDispatchCtx<'_>,
    clock: &C,
    deadline: Deadline,
) -> KbCancelDispatchOutcome {
    if let Err(err) = verify_kb_grant_before_send(&grant, ctx.scope) {
        return KbCancelDispatchOutcome::NotSent {
            reason: format!("post_claim_not_sent:{err}"),
        };
    }
    let raw_result = match transport
        .post_write_tr_raw(
            ctx.scope.mode,
            ctx.prepared.tr,
            &ctx.prepared.data_body,
            deadline,
        )
        .await
    {
        Ok(res) => res,
        Err(err) => {
            return KbCancelDispatchOutcome::NotSent {
                reason: format!("post_claim_not_sent:{err}"),
            };
        }
    };
    let resp = match raw_result {
        Ok(resp) => resp,
        Err(reason) => return KbCancelDispatchOutcome::Unknown { reason },
    };
    if resp.status.is_redirection() {
        return KbCancelDispatchOutcome::Unknown {
            reason: "kb_redirect_forbidden".to_owned(),
        };
    }
    if resp.status != StatusCode::OK {
        return KbCancelDispatchOutcome::Unknown {
            reason: format!("kb_http_status_{}", resp.status.as_u16()),
        };
    }
    let value = match parse_json_reject_duplicate_keys(&resp.body) {
        Ok(v) => v,
        Err(reason) => return KbCancelDispatchOutcome::Unknown { reason },
    };
    let KbEnvelope::Completed(body) = classify_kb_envelope(&value) else {
        return KbCancelDispatchOutcome::Unknown {
            reason: "kb_cancel_envelope_not_completed".to_owned(),
        };
    };
    if ctx.scope.market == Market::Kr
        && (body.get("orgn_ordr_no").and_then(Value::as_str) != Some(ctx.original_order_id)
            || body.get("is_cd").and_then(Value::as_str) != Some(ctx.norm_symbol))
    {
        return KbCancelDispatchOutcome::Unknown {
            reason: "kb_cancel_identity_mismatch".to_owned(),
        };
    }
    let cancel_order_id = match extract_valid_order_no(body) {
        Ok(id) => id,
        Err(reason) => return KbCancelDispatchOutcome::Unknown { reason },
    };
    let Ok(observed_at) = clock.now() else {
        return KbCancelDispatchOutcome::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    KbCancelDispatchOutcome::CancelPendingReconcile {
        original_order_id: ctx.original_order_id.to_owned(),
        cancel_order_id,
        symbol: ctx.norm_symbol.to_owned(),
        market: ctx.scope.market,
        quantity: ctx.quantity.clone(),
        observed_at,
    }
}
