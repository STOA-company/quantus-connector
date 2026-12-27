use qb_types::{Currency, Money, Observed};
use quantus_connector::{
    AvailableBalanceSemantics, Broker, BrokerConfig, ConnectorError, Market, Mode,
};
use serde_json::json;

use crate::server::{
    deadline, fixed_clock, json_reply, kr_instrument, raw_json_reply, read_config, runtime, scope,
    DbfiLoopbackServer, TestResult,
};

#[test]
fn dbfi_kr_balances_contract_and_missing_or_negative_available_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"Dps2": "500000"}, "Out1": []}),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"OrdAbleAmt": "300000", "Dps2": "500000"}}),
            "",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"Dps2": "500000"}, "Out1": []}),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"Dps2": "500000"}}),
            "",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"Dps2": "500000"}, "Out1": []}),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"OrdAbleAmt": "-100", "Dps2": "500000"}}),
            "",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    let ok_bal = rt.block_on(broker.balances(&kr, &clock, deadline()?))?;
    match ok_bal {
        Observed::Known(snap) => {
            assert_eq!(
                snap.available_semantics,
                AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
            );
            let entry = snap.entries.first().ok_or("missing KRW entry")?;
            assert_eq!(entry.free, Money::parse("300000", Currency::new("KRW")?)?);
            assert_eq!(entry.locked, Money::parse("200000", Currency::new("KRW")?)?);
        }
        Observed::Unknown { reason } => return Err(reason.into()),
    }
    let missing_avail = rt.block_on(broker.balances(&kr, &clock, deadline()?))?;
    assert!(matches!(missing_avail, Observed::Unknown { .. }));
    let negative_avail = rt.block_on(broker.balances(&kr, &clock, deadline()?))?;
    assert!(matches!(negative_avail, Observed::Unknown { .. }));

    let captured = server.finish()?;
    assert_eq!(captured.len(), 6);
    assert_eq!(
        captured.first().map(|r| r.path.as_str()),
        Some("/api/v1/trading/kr-stock/inquiry/balance")
    );
    assert_eq!(
        captured.get(1).map(|r| r.path.as_str()),
        Some("/api/v1/trading/kr-stock/inquiry/acnt-deposit")
    );
    Ok(())
}

#[test]
fn dbfi_us_balances_multipage_and_incomplete_pages_become_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [{"CrcyCode": "JPY", "FcurrDps": "1000", "AstkMnyoutAbleAmt": "1000"}], "Out2": []}),
            "cont_yn: Y\r\ncont_key: US_P2\r\n",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [{"CrcyCode": "USD", "FcurrDps": "1500.25", "AstkMnyoutAbleAmt": "1200.00"}], "Out2": []}),
            "cont_yn: N\r\n",
        )?,
        // Incomplete: cont_yn == Y with missing cont_key
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [{"CrcyCode": "USD", "FcurrDps": "1500.25", "AstkMnyoutAbleAmt": "1200.00"}], "Out2": []}),
            "cont_yn: Y\r\n",
        )?,
        // Missing cont_yn header
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [{"CrcyCode": "USD", "FcurrDps": "1500.25", "AstkMnyoutAbleAmt": "1200.00"}], "Out2": []}),
            "",
        )?,
        // Cyclic cont_key
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [], "Out2": []}),
            "cont_yn: Y\r\ncont_key: LOOP\r\n",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [], "Out2": []}),
            "cont_yn: Y\r\ncont_key: LOOP\r\n",
        )?,
        // Exceeds max_pages = 2
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [], "Out2": []}),
            "cont_yn: Y\r\ncont_key: K1\r\n",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {}, "Out1": [], "Out2": []}),
            "cont_yn: Y\r\ncont_key: K2\r\n",
        )?,
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_dbfi(read_config(&server.origin, true).with_max_pages(2)),
    )?;
    let rt = runtime()?;
    let us = scope(Market::Us, Mode::Demo);
    let ok = rt.block_on(broker.balances(&us, &clock, deadline()?))?;
    match ok {
        Observed::Known(snap) => {
            let entry = snap.entries.first().ok_or("missing USD entry")?;
            assert_eq!(entry.free, Money::parse("1200", Currency::new("USD")?)?);
            assert_eq!(entry.locked, Money::parse("300.25", Currency::new("USD")?)?);
        }
        Observed::Unknown { reason } => return Err(reason.into()),
    }
    assert!(matches!(
        rt.block_on(broker.balances(&us, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&us, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&us, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&us, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    let captured = server.finish()?;
    assert_eq!(captured.len(), 8);
    Ok(())
}

#[test]
fn dbfi_duplicate_json_keys_and_live_scope_blocked() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        raw_json_reply(
            200,
            r#"{"rsp_cd":"00000","Out":{"Prpr":"70000","Prpr":"71000"}}"#,
            "",
        ),
        raw_json_reply(
            200,
            r#"{"rsp_cd":"00000","rsp_cd":"00000","Out":{"Prpr":"70000"}}"#,
            "",
        ),
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, true)))?;
    let rt = runtime()?;
    let live_kr = scope(Market::Kr, Mode::Live);
    let samsung = kr_instrument("005930")?;
    assert!(matches!(
        rt.block_on(broker.quote(&live_kr, &samsung, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&live_kr, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    let kr_paper = scope(Market::Kr, Mode::Paper);
    assert!(matches!(
        rt.block_on(broker.quote(&kr_paper, &samsung, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.quote(&kr_paper, &samsung, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    Ok(())
}
