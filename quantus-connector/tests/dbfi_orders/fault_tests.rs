use qb_types::{Currency, Price, Qty};
use quantus_connector::{
    DbfiNewOrderRequest, DbfiOrderClient, DbfiOrderDispatchOutcome, DbfiOrderError,
    DbfiOrderSubmitOutcome, DbfiOrderType, Market, Mode, OrderSide,
};
use serde_json::json;

use crate::{
    ledger::{guard, intent, order_approval, policy, InMemoryDbfiLedger},
    server::{
        deadline, fixed_clock, json_reply, raw_json_reply, runtime, scope, unlocked_config,
        MockReply, OrderLoopbackServer, TestResult,
    },
};

fn kr_limit_req() -> Result<DbfiNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(DbfiNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: DbfiOrderType::Limit,
        quantity: Qty::parse("1")?,
        price: Some(Price::parse("70000", Currency::new("KRW")?)?),
        kr_venue: None,
        us_venue: None,
    })
}

#[test]
fn dbfi_duplicate_intent_key_single_http_and_payload_conflict() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![json_reply(
        200,
        &json!({"rsp_cd": "00000", "Out": {"OrdNo": 4001}}),
    )?])?;
    let client = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let key = intent("005930", OrderSide::Buy, 1);
    let req = kr_limit_req()?;
    let app = order_approval(&kr, &key, &req, None, 1, now)?;

    let first = rt.block_on(client.submit_order(
        &guard(&pol, &app, &key, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(first, DbfiOrderSubmitOutcome::Dispatched { .. }));

    let replay = rt.block_on(client.submit_order(
        &guard(&pol, &app, &key, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        replay,
        DbfiOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let altered = DbfiNewOrderRequest {
        quantity: Qty::parse("3")?,
        ..req
    };
    let altered_app = order_approval(&kr, &key, &altered, None, 1, now)?;
    let conflict = rt.block_on(client.submit_order(
        &guard(&pol, &altered_app, &key, &kr, None),
        &altered,
        &ledger,
        &clock,
        deadline()?,
    ));
    assert!(matches!(conflict, Err(DbfiOrderError::Conflict(_))));
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn dbfi_fault_injection_disconnect_408_and_sanitized_rejection() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![
        MockReply::DropTcp,
        raw_json_reply(408, r#"{"rsp_cd":"E408","rsp_msg":"timeout"}"#),
        json_reply(
            400,
            &json!({"rsp_cd": "E1004", "rsp_msg": "secret-acct-999-888 token-leak"}),
        )?,
    ])?;
    let client = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let req = kr_limit_req()?;

    let k1 = intent("005930", OrderSide::Buy, 11);
    let a1 = order_approval(&kr, &k1, &req, None, 1, now)?;
    let r1 = rt.block_on(client.submit_order(
        &guard(&pol, &a1, &k1, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        r1,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));

    let k2 = intent("005930", OrderSide::Buy, 12);
    let a2 = order_approval(&kr, &k2, &req, None, 1, now)?;
    let r2 = rt.block_on(client.submit_order(
        &guard(&pol, &a2, &k2, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        r2,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));

    let k3 = intent("005930", OrderSide::Buy, 13);
    let a3 = order_approval(&kr, &k3, &req, None, 1, now)?;
    let r3 = rt.block_on(client.submit_order(
        &guard(&pol, &a3, &k3, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    let r3_debug = format!("{r3:?}");
    assert!(!r3_debug.contains("secret-acct-999-888"));
    assert!(!r3_debug.contains("token-leak"));
    assert!(matches!(
        r3,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Rejected { ref code },
            ..
        } if code == "E1004"
    ));
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn dbfi_fault_injection_claim_failure_dup_json_and_record_outcome_failure() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![
        raw_json_reply(
            200,
            r#"{"rsp_cd":"00000","Out":{"OrdNo":5001,"OrdNo":5002}}"#,
        ),
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 5003}}))?,
    ])?;
    let client = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let req = kr_limit_req()?;

    ledger.inject_next_claim_failure("db_down");
    let k0 = intent("005930", OrderSide::Buy, 10);
    let a0 = order_approval(&kr, &k0, &req, None, 1, now)?;
    assert!(matches!(
        rt.block_on(client.submit_order(
            &guard(&pol, &a0, &k0, &kr, None),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::LedgerUnavailable { .. })
    ));

    let k4 = intent("005930", OrderSide::Buy, 14);
    let a4 = order_approval(&kr, &k4, &req, None, 1, now)?;
    let r4 = rt.block_on(client.submit_order(
        &guard(&pol, &a4, &k4, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        r4,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));

    ledger.inject_next_record_failure("disk_full");
    let k5 = intent("005930", OrderSide::Buy, 15);
    let a5 = order_approval(&kr, &k5, &req, None, 1, now)?;
    let r5 = rt.block_on(client.submit_order(
        &guard(&pol, &a5, &k5, &kr, None),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        r5,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Unknown { .. },
            record: None,
            ..
        }
    ));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}
