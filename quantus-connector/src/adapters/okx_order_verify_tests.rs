use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::{
        okx_order::{
            OkxAttachAlgoOrder, OkxNewOrderRequest, OkxOrderError, OkxOrderMarketSpec,
            OkxOrderType, OkxPosSide, OkxPreparedOrderWire, OkxSwapMarginMode,
        },
        okx_order_gate::{validate_okx_write_scope, verify_okx_token_binding, OkxDispatchGrant},
        okx_order_http::{build_verified_batch_wire, build_verified_single_wire},
        okx_order_verify::verify_serialized_order_envelope,
    },
    core::{ConfirmedIntent, Market, Mode, Product, Scope, Venue, WritePermit},
    order::{IntentKey, OrderSide, PayloadFingerprint},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BROKER_CODE: &str = "W4APITEST";

fn test_scope(venue: Venue, mode: Mode) -> Scope {
    Scope {
        venue,
        account_ref: "acct-okx-01".to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode,
        request_id: "req-internal-verify".to_owned(),
    }
}

fn test_grant(venue: Venue) -> Result<OkxDispatchGrant, Box<dyn std::error::Error>> {
    let intent_key = IntentKey {
        round_id: "round-01".to_owned(),
        account_id: "acct-okx-01".to_owned(),
        strategy_run_id: "strat-01".to_owned(),
        instrument_id: "BTC-USDT-SWAP".to_owned(),
        side: OrderSide::Buy,
        leg_seq: 1,
    };
    let permit = WritePermit::new_sealed(
        "acct-okx-01".to_owned(),
        venue,
        Market::Crypto,
        Product::Linear,
        Mode::Paper,
        1,
    );
    let fp = PayloadFingerprint::parse_hex("a".repeat(64))?;
    let intent = ConfirmedIntent::new_sealed(intent_key, fp, 1, "approval-01".to_owned());
    Ok(OkxDispatchGrant::seal(permit, intent))
}

fn valid_swap_request() -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(OkxNewOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        market_spec: OkxOrderMarketSpec::Swap {
            margin_mode: OkxSwapMarginMode::Isolated,
            reduce_only: false,
            pos_side: Some(OkxPosSide::Net),
        },
        side: OrderSide::Buy,
        order_type: OkxOrderType::Limit,
        sz: Decimal::from_str_exact("1")?,
        px: Some(Decimal::from_str_exact("40000")?),
        market_reference_px: None,
        cl_ord_id: Some("valid2".to_owned()),
        attach_algo_ords: vec![OkxAttachAlgoOrder {
            tp_trigger_px: Some(Decimal::from_str_exact("41000")?),
            sl_trigger_px: None,
        }],
        caller_tag_override: None,
        rwa_spec: None,
    })
}

fn mutate_wire(
    mut wire: OkxPreparedOrderWire,
    edit: impl FnOnce(&mut Value),
) -> Result<OkxPreparedOrderWire, Box<dyn std::error::Error>> {
    let mut val: Value = serde_json::from_slice(&wire.body)?;
    edit(&mut val);
    wire.body = serde_json::to_vec(&val)?;
    Ok(wire)
}

fn verify_wire(wire: &OkxPreparedOrderWire) -> Result<usize, OkxOrderError> {
    verify_serialized_order_envelope(
        &wire.path,
        wire.is_batch,
        wire.broker_id_header.as_deref(),
        &wire.body,
        BROKER_CODE,
    )
}

#[test]
fn duplicate_json_keys_at_any_depth_rejected_in_envelope_verifier() -> TestResult {
    let dup_top = OkxPreparedOrderWire {
        path: "/api/v5/trade/order".to_owned(),
        is_batch: false,
        broker_id_header: Some(BROKER_CODE.to_owned()),
        body: format!(
            r#"{{"tag":"EVIL","instId":"BTC-USDT-SWAP","tdMode":"isolated","side":"buy","ordType":"limit","sz":"1","px":"40000","tag":"{BROKER_CODE}"}}"#
        )
        .into_bytes(),
    };
    let dup_escaped = OkxPreparedOrderWire {
        path: "/api/v5/trade/order".to_owned(),
        is_batch: false,
        broker_id_header: Some(BROKER_CODE.to_owned()),
        body: format!(
            r#"{{"tag":"EVIL","instId":"BTC-USDT-SWAP","tdMode":"isolated","side":"buy","ordType":"limit","sz":"1","px":"40000","t\u0061g":"{BROKER_CODE}"}}"#
        )
        .into_bytes(),
    };
    let dup_batch = OkxPreparedOrderWire {
        path: "/api/v5/trade/batch-orders".to_owned(),
        is_batch: true,
        broker_id_header: Some(BROKER_CODE.to_owned()),
        body: format!(
            r#"[{{"instId":"BTC-USDT-SWAP","tdMode":"isolated","side":"buy","ordType":"limit","sz":"1","px":"40000","tag":"{BROKER_CODE}"}},{{"tag":"EVIL","instId":"BTC-USDT-SWAP","tdMode":"isolated","side":"buy","ordType":"limit","sz":"1","px":"40000","tag":"{BROKER_CODE}"}}]"#
        )
        .into_bytes(),
    };
    let dup_algo = OkxPreparedOrderWire {
        path: "/api/v5/trade/order".to_owned(),
        is_batch: false,
        broker_id_header: Some(BROKER_CODE.to_owned()),
        body: format!(
            r#"{{"instId":"BTC-USDT-SWAP","tdMode":"isolated","side":"buy","ordType":"limit","sz":"1","px":"40000","attachAlgoOrds":[{{"tpTriggerPx":"41000","tpTriggerPx":"42000","tpOrdPx":"-1"}}],"tag":"{BROKER_CODE}"}}"#
        )
        .into_bytes(),
    };

    for wire in [dup_top, dup_escaped, dup_batch, dup_algo] {
        assert_eq!(
            verify_wire(&wire),
            Err(OkxOrderError::PreSendRejected {
                reason: "okx_duplicate_json_key".to_owned()
            })
        );
    }
    Ok(())
}

#[test]
fn tampered_single_tags_headers_and_algo_rejected_in_envelope_verifier() -> TestResult {
    let valid = valid_swap_request()?;
    let single = || build_verified_single_wire(&valid, None, BROKER_CODE, None);
    assert_eq!(verify_wire(&single()?), Ok(1));

    let dropped_tag = mutate_wire(single()?, |v| {
        if let Some(m) = v.as_object_mut() {
            m.remove("tag");
        }
    })?;
    let tampered_tag = mutate_wire(single()?, |v| {
        if let Some(m) = v.as_object_mut() {
            m.insert("tag".to_owned(), Value::String("OTHERCODE".to_owned()));
        }
    })?;
    let mut missing_hdr = single()?;
    missing_hdr.broker_id_header = None;
    let mut wrong_hdr = single()?;
    wrong_hdr.broker_id_header = Some("WRONGBRK".to_owned());
    let algo_tag = mutate_wire(single()?, |v| {
        if let Some(inner) = v
            .get_mut("attachAlgoOrds")
            .and_then(Value::as_array_mut)
            .and_then(|arr| arr.first_mut())
            .and_then(Value::as_object_mut)
        {
            inner.insert("tag".to_owned(), Value::String(BROKER_CODE.to_owned()));
        }
    })?;

    for (wire, expected) in [
        (dropped_tag, "okx_missing_body_tag"),
        (tampered_tag, "okx_body_tag_mismatch"),
        (missing_hdr, "okx_broker_id_header_missing_or_mismatch"),
        (wrong_hdr, "okx_broker_id_header_missing_or_mismatch"),
        (algo_tag, "okx_attach_algo_must_not_contain_tag"),
    ] {
        assert_eq!(
            verify_wire(&wire),
            Err(OkxOrderError::PreSendRejected {
                reason: expected.to_owned()
            })
        );
    }
    Ok(())
}

fn mutate_batch_row(
    wire: OkxPreparedOrderWire,
    edit: impl FnOnce(&mut serde_json::Map<String, Value>),
) -> Result<OkxPreparedOrderWire, Box<dyn std::error::Error>> {
    mutate_wire(wire, |v| {
        if let Some(r1) = v
            .as_array_mut()
            .and_then(|arr| arr.get_mut(1))
            .and_then(Value::as_object_mut)
        {
            edit(r1);
        }
    })
}

#[test]
fn forged_required_fields_batch_tags_and_token_binding_rejected() -> TestResult {
    let valid = valid_swap_request()?;
    let single = || build_verified_single_wire(&valid, None, BROKER_CODE, None);

    let zero_sz = mutate_wire(single()?, |v| {
        if let Some(m) = v.as_object_mut() {
            m.insert("sz".to_owned(), Value::String("0".to_owned()));
        }
    })?;
    let neg_sz = mutate_wire(single()?, |v| {
        if let Some(m) = v.as_object_mut() {
            m.insert("sz".to_owned(), Value::String("-5".to_owned()));
        }
    })?;
    let empty_inst = mutate_wire(single()?, |v| {
        if let Some(m) = v.as_object_mut() {
            m.insert("instId".to_owned(), Value::String(String::new()));
        }
    })?;
    let bad_td = mutate_wire(single()?, |v| {
        if let Some(m) = v.as_object_mut() {
            m.remove("tdMode");
        }
    })?;
    let mut second = valid.clone();
    second.cl_ord_id = Some("valid3".to_owned());
    let batch = vec![valid, second];
    let valid_batch = build_verified_batch_wire(&batch, None, BROKER_CODE, None)?;
    assert_eq!(verify_wire(&valid_batch), Ok(2));

    let batch_drop = mutate_batch_row(valid_batch.clone(), |r1| {
        r1.remove("tag");
    })?;
    let batch_tamper = mutate_batch_row(valid_batch, |r1| {
        r1.insert("tag".to_owned(), Value::String("FORGED".to_owned()));
    })?;

    for (wire, expected) in [
        (zero_sz, "okx_invalid_or_non_positive_sz"),
        (neg_sz, "okx_invalid_or_non_positive_sz"),
        (empty_inst, "okx_missing_or_invalid_inst_id"),
        (bad_td, "okx_missing_or_invalid_td_mode"),
        (batch_drop, "okx_batch_row_1_missing_body_tag"),
        (batch_tamper, "okx_batch_row_1_body_tag_mismatch"),
    ] {
        assert_eq!(
            verify_wire(&wire),
            Err(OkxOrderError::PreSendRejected {
                reason: expected.to_owned()
            })
        );
    }

    let okx_scope = test_scope(Venue::Okx, Mode::Paper);
    let okx_grant = test_grant(Venue::Okx)?;
    assert_eq!(
        verify_okx_token_binding(&okx_grant.permit, &okx_grant.intent, &okx_scope),
        Ok(())
    );
    let wrong_grant = test_grant(Venue::Binance)?;
    assert_eq!(
        verify_okx_token_binding(&wrong_grant.permit, &wrong_grant.intent, &okx_scope),
        Err(OkxOrderError::PolicyRejected {
            reason: "policy_venue_mismatch".to_owned()
        })
    );
    assert_eq!(
        validate_okx_write_scope(&test_scope(Venue::Binance, Mode::Paper)),
        Err(OkxOrderError::PreSendRejected {
            reason: "venue_mismatch".to_owned()
        })
    );
    assert_eq!(
        validate_okx_write_scope(&test_scope(Venue::Okx, Mode::Live)),
        Err(OkxOrderError::PreSendRejected {
            reason: "live_mode_forbidden".to_owned()
        })
    );
    Ok(())
}
