use qb_types::{Currency, Money, Observed};
use quantus_connector::{AvailableBalanceSemantics, Broker, BrokerConfig, Market, Mode};
use serde_json::{json, Value};

use crate::server::{
    clock_at, deadline, json_reply, mock_config, runtime, scope, KiwoomLoopbackServer, TestResult,
    FRESH_UNIX_SECS,
};

fn kr_and_us_balance_replies() -> Result<Vec<crate::server::MockReply>, Box<dyn std::error::Error>>
{
    let kt00001_official = json!({
        "entr": "000000000017534", "ord_alow_amt": "000000000085341",
        "100stk_ord_alow_amt": "000000000012550", "d2_entra": "000000000012550",
        "prsm_dpst_aset_amt": "000001012632507", "return_code": 0, "return_msg": "ok"
    });
    let kt00001_neg = json!({
        "entr": "000000000017534", "ord_alow_amt": "000000000010000",
        "100stk_ord_alow_amt": "000000000012550", "d2_entra": "-00000000000500",
        "return_code": 0, "return_msg": "ok"
    });
    let kt00001_bad = json!({
        "entr": "000000000017534", "ord_alow_amt": "NaN",
        "100stk_ord_alow_amt": "12550", "d2_entra": "12550", "return_code": 0
    });
    let ust21110_ok = json!({
        "return_code": 0, "krw_entra": "999999999",
        "result_list": [{"crnc_code": "USD", "fc_ord_alowa": "125.37", "fc_entra": "50", "fc_pymn_alowa": "40"}]
    });
    let ust21110_dup = json!({
        "return_code": 0,
        "result_list": [
            {"crnc_code": "USD", "fc_entra": "50", "fc_pymn_alowa": "40"},
            {"crnc_code": "USD", "fc_entra": "10", "fc_pymn_alowa": "10"}
        ]
    });
    Ok(vec![
        json_reply(200, &kt00001_official, "")?,
        json_reply(200, &kt00001_neg, "")?,
        json_reply(200, &kt00001_bad, "")?,
        json_reply(200, &ust21110_ok, "cont-yn: N\r\n")?,
        json_reply(200, &ust21110_dup, "cont-yn: N\r\n")?,
    ])
}

#[test]
fn kr_and_us_balances_enforce_min_clamp_and_single_usd_row() -> TestResult {
    let server = KiwoomLoopbackServer::start(kr_and_us_balance_replies()?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_kiwoom(mock_config(&server.origin, None)))?;
    let rt = runtime()?;
    let clock = clock_at(FRESH_UNIX_SECS)?;
    let kr_sc = scope(Market::Kr, Mode::Paper);
    let us_sc = scope(Market::Us, Mode::Paper);
    let krw = Currency::new("KRW")?;
    let usd = Currency::new("USD")?;

    let Observed::Known(bal1) = rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))? else {
        return Err("expected KR balance".into());
    };
    assert_eq!(
        bal1.available_semantics,
        AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
    );
    assert_eq!(
        bal1.entries.first().map(|e| &e.free),
        Some(&Money::parse("12550", krw.clone())?)
    );
    let Observed::Known(bal2) = rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))? else {
        return Err("expected clamped KR balance".into());
    };
    assert_eq!(
        bal2.entries.first().map(|e| &e.free),
        Some(&Money::parse("0", krw)?)
    );
    assert!(matches!(
        rt.block_on(broker.balances(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));

    let Observed::Known(us_bal) = rt.block_on(broker.balances(&us_sc, &clock, deadline()?))? else {
        return Err("expected US balance".into());
    };
    assert_eq!(
        us_bal.entries.first().map(|e| &e.free),
        Some(&Money::parse("40", usd)?)
    );
    assert_eq!(
        rt.block_on(broker.balances(&us_sc, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_us_cash_duplicate_usd_row".to_owned()
        }
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 5);
    let first = seen.first().ok_or("missing kt00001 call")?;
    assert_eq!(first.method, "POST");
    assert_eq!(first.header("api-id"), Some("kt00001"));
    assert_eq!(
        serde_json::from_slice::<Value>(&first.body)?,
        json!({"qry_tp": "2"})
    );
    Ok(())
}
