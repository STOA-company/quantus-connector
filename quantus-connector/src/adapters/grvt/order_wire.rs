//! GRVT order wire construction and EIP-712 signing via `GrvtEip712SignerPort`.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    adapters::grvt::{
        env::{format_grvt_decimal, grvt_normalize_address},
        order::{GrvtNewOrderRequest, GrvtOrderError},
        order_plan::{ResolvedGrvtClientIds, ValidatedGrvtOrderPlan, GRVT_GTT_EXPIRY_SECS},
        order_verify::verify_serialized_order_envelope,
        signing::{GrvtEip712SignerPort, GrvtSignedDigest, GRVT_BUILDER_FEE_STR},
        signing_typed::{grvt_order_typed_data, GrvtOrderLegSignInput, GrvtOrderSignInput},
    },
    order::OrderSide,
};

const NS_PER_SEC: i128 = 1_000_000_000;

pub(crate) struct PreparedGrvtOrderWire {
    pub(crate) path: &'static str,
    pub(crate) is_bulk: bool,
    pub(crate) body: Vec<u8>,
    pub(crate) parent_client_order_id: String,
    pub(crate) attached_legs: Vec<(String, String)>,
}

pub(crate) struct SignEnvelopeCtx<'a> {
    pub(crate) chain_id: u64,
    pub(crate) signer_address: &'a str,
    pub(crate) signer_key_ref: &'a str,
    pub(crate) builder_account_id: &'a str,
    pub(crate) now: UtcInstant,
    pub(crate) base_nonce: u32,
}

struct LegBuildSpec<'a> {
    side: OrderSide,
    price: Option<Decimal>,
    is_market: bool,
    tif: &'static str,
    reduce_only: bool,
    client_order_id: &'a str,
    expiry_secs: i64,
    nonce: u32,
    slippage_bps: Option<u16>,
    trigger: Option<(&'static str, Decimal)>,
}

pub(crate) fn build_sign_and_verify_order_wire<E: GrvtEip712SignerPort + ?Sized>(
    request: &GrvtNewOrderRequest,
    plan: &ValidatedGrvtOrderPlan,
    ids: &ResolvedGrvtClientIds,
    ctx: &SignEnvelopeCtx<'_>,
    signer: &E,
) -> Result<PreparedGrvtOrderWire, GrvtOrderError> {
    let parent_spec = LegBuildSpec {
        side: request.side,
        price: Some(plan.effective_price),
        is_market: false,
        tif: plan.tif_wire,
        reduce_only: request.reduce_only,
        client_order_id: &ids.parent,
        expiry_secs: plan.expiry_secs,
        nonce: ctx.base_nonce,
        slippage_bps: plan.slippage_bps,
        trigger: None,
    };
    let mut all_orders = vec![build_and_sign_leg(
        request,
        plan,
        &parent_spec,
        ctx,
        signer,
    )?];
    let mut attached_legs = Vec::new();
    append_trigger_legs(
        request,
        plan,
        ids,
        ctx,
        signer,
        &mut all_orders,
        &mut attached_legs,
    )?;
    let is_bulk = all_orders.len() > 1;
    let (path, envelope) = if is_bulk {
        (
            "/full/v2/bulk_orders",
            json!({ "sub_account_id": request.sub_account_id, "orders": all_orders }),
        )
    } else {
        let first = all_orders
            .into_iter()
            .next()
            .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_empty_order_envelope"))?;
        ("/full/v1/create_order", json!({ "order": first }))
    };
    let body = serde_json::to_vec(&envelope)
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_order_serialize_failed"))?;
    let mut expected_cids = vec![ids.parent.clone()];
    for (_, cid) in &attached_legs {
        expected_cids.push(cid.clone());
    }
    verify_serialized_order_envelope(
        &body,
        is_bulk,
        &request.sub_account_id,
        &expected_cids,
        request
            .include_builder_tag
            .then_some(ctx.builder_account_id),
    )?;
    Ok(PreparedGrvtOrderWire {
        path,
        is_bulk,
        body,
        parent_client_order_id: ids.parent.clone(),
        attached_legs,
    })
}

fn append_trigger_legs<E: GrvtEip712SignerPort + ?Sized>(
    request: &GrvtNewOrderRequest,
    plan: &ValidatedGrvtOrderPlan,
    ids: &ResolvedGrvtClientIds,
    ctx: &SignEnvelopeCtx<'_>,
    signer: &E,
    all_orders: &mut Vec<Value>,
    attached_legs: &mut Vec<(String, String)>,
) -> Result<(), GrvtOrderError> {
    let exit_side = match request.side {
        OrderSide::Buy => OrderSide::Sell,
        OrderSide::Sell => OrderSide::Buy,
    };
    let items = [
        (plan.tp_price, "TAKE_PROFIT", &ids.tp, 1_u32),
        (plan.sl_price, "STOP_LOSS", &ids.sl, 2_u32),
    ];
    for (price_opt, trigger_type, cid, offset) in items {
        if let Some(trig_px) = price_opt {
            let spec = LegBuildSpec {
                side: exit_side,
                price: None,
                is_market: true,
                tif: "GOOD_TILL_TIME",
                reduce_only: true,
                client_order_id: cid,
                expiry_secs: GRVT_GTT_EXPIRY_SECS,
                nonce: ctx.base_nonce.wrapping_add(offset),
                slippage_bps: None,
                trigger: Some((trigger_type, trig_px)),
            };
            all_orders.push(build_and_sign_leg(request, plan, &spec, ctx, signer)?);
            attached_legs.push((trigger_type.to_owned(), cid.clone()));
        }
    }
    Ok(())
}

fn build_and_sign_leg<E: GrvtEip712SignerPort + ?Sized>(
    request: &GrvtNewOrderRequest,
    plan: &ValidatedGrvtOrderPlan,
    leg: &LegBuildSpec<'_>,
    ctx: &SignEnvelopeCtx<'_>,
    signer: &E,
) -> Result<Value, GrvtOrderError> {
    let now_ns = ctx.now.utc().unix_timestamp_nanos();
    let exp_ns = i64::try_from(
        now_ns
            .checked_add(i128::from(leg.expiry_secs) * NS_PER_SEC)
            .ok_or(GrvtOrderError::ClockFailure)?,
    )
    .map_err(|_| GrvtOrderError::ClockFailure)?;
    let (builder_opt, fee_opt) = if request.include_builder_tag {
        (
            Some(ctx.builder_account_id.to_owned()),
            Some(GRVT_BUILDER_FEE_STR.to_owned()),
        )
    } else {
        (None, None)
    };
    let sign_input = GrvtOrderSignInput {
        chain_id: ctx.chain_id,
        sub_account_id: request.sub_account_id.clone(),
        is_market: leg.is_market,
        time_in_force: leg.tif.to_owned(),
        post_only: false,
        reduce_only: leg.reduce_only,
        legs: vec![GrvtOrderLegSignInput {
            instrument_hash: request.instrument_spec.instrument_hash.clone(),
            base_decimals: request.instrument_spec.base_decimals,
            size: request.size,
            limit_price: leg.price.unwrap_or(Decimal::ZERO),
            is_buying_asset: leg.side == OrderSide::Buy,
        }],
        builder: builder_opt,
        builder_fee: fee_opt,
        nonce: leg.nonce,
        expiration_ns: exp_ns,
    };
    let typed_data = grvt_order_typed_data(&sign_input)
        .map_err(|err| GrvtOrderError::pre_send_rejected(format!("grvt_sign_build:{err}")))?;
    let signed = signer
        .sign_order_typed_data(&typed_data, ctx.signer_key_ref)
        .map_err(|err| GrvtOrderError::pre_send_rejected(format!("grvt_sign_failed:{err}")))?;
    signed
        .validate()
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_invalid_signed_digest"))?;
    if grvt_normalize_address(&signed.signer).as_deref() != Some(ctx.signer_address) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_signed_digest_signer_mismatch",
        ));
    }
    Ok(assemble_order_json(
        request, plan, leg, ctx, exp_ns, &signed,
    ))
}

fn assemble_order_json(
    request: &GrvtNewOrderRequest,
    plan: &ValidatedGrvtOrderPlan,
    leg: &LegBuildSpec<'_>,
    ctx: &SignEnvelopeCtx<'_>,
    exp_ns: i64,
    signed: &GrvtSignedDigest,
) -> Value {
    let mut metadata = Map::new();
    metadata.insert(
        "client_order_id".to_owned(),
        Value::String(leg.client_order_id.to_owned()),
    );
    if let Some((trigger_type, trigger_px)) = leg.trigger {
        metadata.insert(
            "trigger".to_owned(),
            json!({
                "trigger_type": trigger_type,
                "tpsl": {
                    "trigger_by": "LAST",
                    "trigger_price": format_grvt_decimal(trigger_px),
                    "close_position": false,
                    "is_split_position": false,
                }
            }),
        );
    }
    if let Some(bps) = leg.slippage_bps {
        metadata.insert("slippage_bps".to_owned(), Value::from(bps));
    }
    let limit_str = leg
        .price
        .map(format_grvt_decimal)
        .unwrap_or_else(|| "0".to_owned());
    let mut order = Map::new();
    order.insert(
        "sub_account_id".to_owned(),
        Value::String(request.sub_account_id.clone()),
    );
    order.insert("is_market".to_owned(), Value::Bool(leg.is_market));
    order.insert(
        "time_in_force".to_owned(),
        Value::String(leg.tif.to_owned()),
    );
    order.insert("post_only".to_owned(), Value::Bool(false));
    order.insert("reduce_only".to_owned(), Value::Bool(leg.reduce_only));
    order.insert(
        "legs".to_owned(),
        json!([{
            "instrument": plan.native_instrument,
            "size": format_grvt_decimal(request.size),
            "limit_price": limit_str,
            "is_buying_asset": leg.side == OrderSide::Buy,
        }]),
    );
    order.insert(
        "signature".to_owned(),
        json!({
            "signer": signed.signer,
            "r": signed.r,
            "s": signed.s,
            "v": signed.v,
            "expiration": exp_ns.to_string(),
            "nonce": leg.nonce,
            "chain_id": ctx.chain_id.to_string(),
        }),
    );
    order.insert("metadata".to_owned(), Value::Object(metadata));
    if request.include_builder_tag {
        order.insert(
            "builder".to_owned(),
            Value::String(ctx.builder_account_id.to_owned()),
        );
        order.insert(
            "builder_fee".to_owned(),
            Value::String(GRVT_BUILDER_FEE_STR.to_owned()),
        );
    }
    Value::Object(order)
}
