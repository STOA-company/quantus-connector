use quantus_connector::{
    grvt_client_order_id, GrvtErrorKind, GrvtOrderDispatchOutcome, GrvtOrderPorts,
    GrvtOrderSubmitOutcome, GrvtWriteGuard, OrderSide,
};
use serde_json::json;

use crate::{
    server::{MockGrvtOrderServer, ServerReply},
    support::{
        base_limit_order, clock, deadline, demo_scope, intent_for, order_approval, order_client,
        policy_with_max, runtime, valid_link_record, ConfigurableLinkStore, OrderTestLedger,
        RecordingSigner, TestResult,
    },
};

fn order_reply(oid: &str, cid: &str) -> String {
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

fn dispatch_one(
    origin: &str,
    seq: u32,
) -> Result<GrvtOrderSubmitOutcome, Box<dyn std::error::Error>> {
    let client = order_client(origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let req = base_limit_order()?;
    let intent = intent_for(seq, OrderSide::Buy);
    let approval = order_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    Ok(rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?)
}

#[test]
fn session_401_recovery_when_order_already_accepted_does_zero_resend() -> TestResult {
    let cid = grvt_client_order_id(&intent_for(50, OrderSide::Buy).client_order_id());
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(401, json!({"code": 1000, "message": "expired"}).to_string()),
        ServerReply::login_ok(),
        ServerReply::json(200, order_reply("oid-recovered-1", &cid)),
    ])?;
    let out = dispatch_one(&server.origin, 50)?;
    assert!(matches!(
        out,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "oid-recovered-1"
    ));
    let seen = server.finish()?;
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/auth/api_key/login",
            "/full/v1/create_order",
            "/auth/api_key/login",
            "/full/v1/order",
        ]
    );
    Ok(())
}

#[test]
fn session_401_recovery_when_404_1004_resends_once_with_identical_body() -> TestResult {
    let cid = grvt_client_order_id(&intent_for(51, OrderSide::Buy).client_order_id());
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(401, json!({"code": 1000, "message": "expired"}).to_string()),
        ServerReply::login_ok(),
        ServerReply::json(
            404,
            json!({"code": 1004, "message": "not found"}).to_string(),
        ),
        ServerReply::json(200, order_reply("oid-resent-1", &cid)),
    ])?;
    let out = dispatch_one(&server.origin, 51)?;
    assert!(matches!(
        out,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "oid-resent-1"
    ));
    let seen = server.finish()?;
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "/auth/api_key/login",
            "/full/v1/create_order",
            "/auth/api_key/login",
            "/full/v1/order",
            "/full/v1/create_order",
        ]
    );
    let first_create = &seen.get(1).ok_or("missing first create")?.raw_body;
    let second_create = &seen.get(4).ok_or("missing second create")?.raw_body;
    assert_eq!(first_create, second_create);
    Ok(())
}

#[test]
fn session_401_recovery_when_lookup_ambiguous_does_zero_resend() -> TestResult {
    for (seq, lookup_reply) in [
        (
            52,
            ServerReply::json(500, json!({"code": 1002, "message": "err"}).to_string()),
        ),
        (53, ServerReply::DropTcp),
        (
            54,
            ServerReply::json(401, json!({"code": 1008, "message": "ip"}).to_string()),
        ),
    ] {
        let server = MockGrvtOrderServer::start(vec![
            ServerReply::login_ok(),
            ServerReply::json(401, json!({"code": 1000, "message": "expired"}).to_string()),
            ServerReply::login_ok(),
            lookup_reply,
        ])?;
        let out = dispatch_one(&server.origin, seq)?;
        assert!(matches!(
            out,
            GrvtOrderSubmitOutcome::Dispatched {
                outcome: GrvtOrderDispatchOutcome::Unknown { .. },
                ..
            }
        ));
        let seen = server.finish()?;
        let creates = seen
            .iter()
            .filter(|r| r.path == "/full/v1/create_order")
            .count();
        assert_eq!(creates, 1);
    }
    Ok(())
}

#[test]
fn session_401_1008_and_403_2091_skip_relogin_lookup_and_resend() -> TestResult {
    for (seq, reply, expected_kind) in [
        (
            55,
            ServerReply::json(401, json!({"code": 1008, "message": "ip"}).to_string()),
            GrvtErrorKind::Auth,
        ),
        (
            56,
            ServerReply::json(
                403,
                json!({"code": 2091, "message": "restricted"}).to_string(),
            ),
            GrvtErrorKind::AccountRestricted,
        ),
    ] {
        let server = MockGrvtOrderServer::start(vec![ServerReply::login_ok(), reply])?;
        let out = dispatch_one(&server.origin, seq)?;
        assert!(matches!(
            out,
            GrvtOrderSubmitOutcome::Dispatched {
                outcome: GrvtOrderDispatchOutcome::Rejected { kind, .. },
                ..
            } if kind == expected_kind
        ));
        let seen = server.finish()?;
        let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["/auth/api_key/login", "/full/v1/create_order"]);
    }
    Ok(())
}
