#[path = "../common/krx_regular.rs"]
mod krx;

use qb_types::{Currency, Price, Qty};
use quantus_connector::{
    KiwoomNewOrderRequest, KiwoomOrderClient, KiwoomOrderDispatchOutcome, KiwoomOrderSubmitOutcome,
    KiwoomOrderType, KiwoomWriteProfile, Market, Mode, OrderSide,
};
use serde_json::{json, Value};

use crate::{
    ledger::{guard, intent, order_approval, policy, InMemoryKiwoomLedger},
    server::{
        deadline, json_reply, order_config, runtime, scope, OrderLoopbackServer, TestResult,
        VALID_FUTURE_EXPIRES_DT,
    },
};

#[test]
fn kiwoom_3360_krx_limit_requests_match_kt10000_and_kt10001() -> TestResult {
    let cases = krx::limits();
    let replies = (1..=cases.len())
        .map(|n| {
            json_reply(
                200,
                &json!({"return_code":0,"ord_no":format!("{n:07}")}),
                "",
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let server = OrderLoopbackServer::start(replies)?;
    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let rt = runtime()?;
    let scope = scope(Market::Kr, Mode::Paper);
    let ledger = InMemoryKiwoomLedger::new();
    let mut policy = policy(Market::Kr, Mode::Paper, 1, "1000000000")?;
    for (index, case) in cases.iter().enumerate() {
        let clock = krx::regular_clock(index / 120)?;
        policy.expires_at = clock.0.checked_sub_secs(-180).ok_or("bad clock")?;
        let req = KiwoomNewOrderRequest {
            symbol: case.symbol.to_owned(),
            side: case.side,
            order_type: KiwoomOrderType::Limit,
            quantity: Qty::parse(&case.shares.to_string())?,
            price: Some(Price::parse(&case.won.to_string(), Currency::new("KRW")?)?),
            us_venue: None,
        };
        let key = intent(&req.symbol, case.side, u32::try_from(index + 1)?);
        let approval = order_approval(&scope, &key, &req, 1, clock.0)?;
        let guard = guard(&policy, &approval, &key, &scope);
        let result =
            rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
        assert!(matches!(
            result,
            KiwoomOrderSubmitOutcome::Dispatched {
                outcome: KiwoomOrderDispatchOutcome::Accepted(receipt), ..
            } if receipt.order_id == format!("{:07}", index + 1)
                && receipt.quantity == req.quantity && receipt.observed_at == clock.0
        ));
    }
    let seen = server.finish()?;
    assert_eq!(seen.len(), cases.len());
    for (http, case) in seen.iter().zip(cases) {
        let tr = if case.side == OrderSide::Buy {
            "kt10000"
        } else {
            "kt10001"
        };
        assert_eq!(http.method, "POST");
        assert_eq!(http.path, "/api/dostk/ordr");
        assert_eq!(http.header("api-id"), Some(tr));
        assert_eq!(
            serde_json::from_slice::<Value>(&http.body)?,
            json!({"dmst_stex_tp":"KRX", "stk_cd":case.symbol, "ord_qty":case.shares.to_string(),
                   "ord_uv":case.won.to_string(), "trde_tp":"0"})
        );
    }
    Ok(())
}
