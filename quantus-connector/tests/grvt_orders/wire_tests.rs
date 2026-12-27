use quantus_connector::{
    grvt_client_order_id, grvt_protected_market_bound, GrvtAttachedTpSl, GrvtEip712PrimaryType,
    GrvtNewOrderRequest, GrvtOrderDispatchOutcome, GrvtOrderKind, GrvtOrderPorts,
    GrvtOrderSubmitOutcome, GrvtWriteGuard, IntentKey, OrderSide,
};
use serde_json::{json, Value};

use crate::{
    server::{MockGrvtOrderServer, ServerReply, SYNTH_ACCOUNT_HEADER, SYNTH_COOKIE},
    support::{
        base_limit_order, clock, deadline, dec, demo_scope, intent_for, order_approval,
        order_client, order_config, policy_with_max, runtime, valid_link_record,
        ConfigurableLinkStore, OrderTestLedger, RecordingSigner, TestResult, BUILDER_ADDR,
        SYNTH_API_KEY, SYNTH_SIGNER_REF,
    },
};

pub fn ok_order_reply(oid: &str, cid: &str) -> String {
    json!({
        "result": {
            "order_id": oid,
            "metadata": {"client_order_id": cid},
            "legs": [{"instrument": "BTC_USDT_Perp", "size": "0.1", "is_buying_asset": true}],
            "state": {"status": "OPEN", "traded_size": ["0"]}
        }
    })
    .to_string()
}

fn submit_accepted(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    pairs: &[(&IntentKey, &GrvtNewOrderRequest)],
) -> Result<Vec<GrvtEip712PrimaryType>, Box<dyn std::error::Error>> {
    let client = order_client(origin)?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    for &(intent, req) in pairs {
        let approval = order_approval(&scope, intent, req)?;
        let guard = GrvtWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: intent,
            scope: &scope,
        };
        let out = rt.block_on(client.submit_order(&guard, req, &ports, &clk, deadline()?))?;
        assert!(matches!(
            out,
            GrvtOrderSubmitOutcome::Dispatched {
                outcome: GrvtOrderDispatchOutcome::Accepted { .. },
                ..
            }
        ));
    }
    Ok(signer.signed_types())
}

#[test]
fn builder_tagged_untagged_and_debug_redaction() -> TestResult {
    let i_tagged = intent_for(10, OrderSide::Buy);
    let i_plain = intent_for(11, OrderSide::Buy);
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(
            200,
            ok_order_reply("oid-10", &grvt_client_order_id(&i_tagged.client_order_id())),
        ),
        ServerReply::json(
            200,
            ok_order_reply("oid-11", &grvt_client_order_id(&i_plain.client_order_id())),
        ),
    ])?;

    let cfg_dbg = format!("{:?}", order_config(&server.origin));
    let cli_dbg = format!("{:?}", order_client(&server.origin)?);
    for secret in [
        SYNTH_API_KEY,
        SYNTH_SIGNER_REF,
        SYNTH_COOKIE,
        SYNTH_ACCOUNT_HEADER,
    ] {
        assert!(!cfg_dbg.contains(secret));
        assert!(!cli_dbg.contains(secret));
    }
    let req_tagged = base_limit_order()?;
    let mut req_plain = base_limit_order()?;
    req_plain.include_builder_tag = false;
    let rt = runtime()?;
    let signed = submit_accepted(
        &rt,
        &server.origin,
        &[(&i_tagged, &req_tagged), (&i_plain, &req_plain)],
    )?;
    assert_eq!(
        signed,
        vec![
            GrvtEip712PrimaryType::OrderWithBuilderFee,
            GrvtEip712PrimaryType::Order,
        ]
    );

    let seen = server.finish()?;
    let tagged_json: Value = serde_json::from_slice(&seen.get(1).ok_or("no req 1")?.raw_body)?;
    let tagged_ord = tagged_json.get("order").ok_or("missing tagged order")?;
    assert_eq!(
        tagged_ord.get("builder").and_then(Value::as_str),
        Some(BUILDER_ADDR)
    );
    assert_eq!(
        tagged_ord.get("builder_fee").and_then(Value::as_str),
        Some("0")
    );
    let plain_json: Value = serde_json::from_slice(&seen.get(2).ok_or("no req 2")?.raw_body)?;
    let plain_ord = plain_json.get("order").ok_or("missing plain order")?;
    assert!(plain_ord.get("builder").is_none());
    assert!(plain_ord.get("builder_fee").is_none());
    Ok(())
}

#[test]
fn protected_market_ioc_quantizes_bounds_and_omits_reference_price_on_wire() -> TestResult {
    let i_buy = intent_for(12, OrderSide::Buy);
    let i_sell = intent_for(13, OrderSide::Sell);
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(
            200,
            ok_order_reply("oid-12", &grvt_client_order_id(&i_buy.client_order_id())),
        ),
        ServerReply::json(
            200,
            ok_order_reply("oid-13", &grvt_client_order_id(&i_sell.client_order_id())),
        ),
    ])?;
    let mut req_buy = base_limit_order()?;
    req_buy.kind = GrvtOrderKind::ProtectedMarketIoc {
        slippage_bps: Some(50),
    };
    req_buy.market_reference_price = Some(dec("70000.1")?);
    let mut req_sell = req_buy.clone();
    req_sell.side = OrderSide::Sell;
    let rt = runtime()?;
    drop(submit_accepted(
        &rt,
        &server.origin,
        &[(&i_buy, &req_buy), (&i_sell, &req_sell)],
    )?);

    let seen = server.finish()?;
    let buy_raw = seen.get(1).ok_or("no buy req")?.body_text();
    assert!(!buy_raw.contains("market_reference_price"));
    let buy_json: Value = serde_json::from_str(&buy_raw)?;
    let buy_ord = buy_json.get("order").ok_or("missing buy order")?;
    assert_eq!(
        buy_ord.get("is_market").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        buy_ord.get("time_in_force").and_then(Value::as_str),
        Some("IMMEDIATE_OR_CANCEL")
    );
    let exp_buy = grvt_protected_market_bound(OrderSide::Buy, dec("70000.1")?, 50, dec("0.5")?)?;
    assert_eq!(
        buy_ord
            .pointer("/legs/0/limit_price")
            .and_then(Value::as_str),
        Some(exp_buy.normalize().to_string().as_str())
    );
    let sell_json: Value = serde_json::from_slice(&seen.get(2).ok_or("no sell req")?.raw_body)?;
    let exp_sell = grvt_protected_market_bound(OrderSide::Sell, dec("70000.1")?, 50, dec("0.5")?)?;
    assert_eq!(
        sell_json
            .pointer("/order/legs/0/limit_price")
            .and_then(Value::as_str),
        Some(exp_sell.normalize().to_string().as_str())
    );
    Ok(())
}

fn assert_bulk_tpsl_body(
    raw_body: &[u8],
    parent_cid: &str,
    tp_cid: &str,
    sl_cid: &str,
) -> TestResult {
    let body: Value = serde_json::from_slice(raw_body)?;
    assert_eq!(
        body.pointer("/orders/0/metadata/client_order_id")
            .and_then(Value::as_str),
        Some(parent_cid)
    );
    assert_eq!(
        body.pointer("/orders/1/metadata/client_order_id")
            .and_then(Value::as_str),
        Some(tp_cid)
    );
    assert_eq!(
        body.pointer("/orders/2/metadata/client_order_id")
            .and_then(Value::as_str),
        Some(sl_cid)
    );
    for idx in [1_usize, 2_usize] {
        let row = body
            .get("orders")
            .and_then(Value::as_array)
            .and_then(|a| a.get(idx))
            .ok_or("missing child")?;
        assert_eq!(row.get("reduce_only").and_then(Value::as_bool), Some(true));
        assert_eq!(
            row.pointer("/metadata/trigger/tpsl/close_position")
                .and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(
            row.pointer("/metadata/trigger/tpsl/is_split_position")
                .and_then(Value::as_bool),
            Some(false)
        );
    }
    Ok(())
}

#[test]
fn attached_tpsl_bulk_order_wire_shape_and_receipts() -> TestResult {
    let intent = intent_for(20, OrderSide::Buy);
    let base_key = intent.client_order_id();
    let parent_cid = grvt_client_order_id(&base_key);
    let tp_cid = grvt_client_order_id(&format!("{base_key}:tp"));
    let sl_cid = grvt_client_order_id(&format!("{base_key}:sl"));
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(
            200,
            json!({
                "result": {
                    "orders": [
                        {
                            "order_id": "oid-parent",
                            "metadata": {"client_order_id": parent_cid},
                            "legs": [{"instrument": "BTC_USDT_Perp", "size": "0.1", "is_buying_asset": true}],
                            "state": {"status": "OPEN", "traded_size": ["0"]}
                        },
                        {"order_id": "oid-tp", "metadata": {"client_order_id": tp_cid}, "state": {"status": "PENDING"}},
                        {"order_id": "oid-sl", "metadata": {"client_order_id": sl_cid}, "state": {"status": "PENDING"}}
                    ]
                }
            })
            .to_string(),
        ),
    ])?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let mut req = base_limit_order()?;
    req.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: Some(dec("75000")?),
        sl_price: Some(dec("65000")?),
    });
    let approval = order_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    let out = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
    let GrvtOrderSubmitOutcome::Dispatched {
        outcome: GrvtOrderDispatchOutcome::Accepted {
            order_id, attached, ..
        },
        ..
    } = out
    else {
        return Err("expected Accepted bulk order".into());
    };
    assert_eq!(order_id, "oid-parent");
    assert_eq!(attached.len(), 2);

    let seen = server.finish()?;
    let bulk_req = seen.get(1).ok_or("missing bulk req")?;
    assert_eq!(bulk_req.path, "/full/v2/bulk_orders");
    assert_bulk_tpsl_body(&bulk_req.raw_body, &parent_cid, &tp_cid, &sl_cid)
}
