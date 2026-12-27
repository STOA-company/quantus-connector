use qb_types::{Currency, Money, Observed};
use quantus_connector::{
    AvailableBalanceSemantics, BalanceSnapshot, Broker, BrokerConfig, Market, Mode,
};
use serde_json::{json, Value};

use crate::server::{
    deadline, fixed_clock, json_reply, raw_json_reply, read_config, runtime, scope,
    DbfiLoopbackServer, MockReply, TestResult,
};

fn assert_krw_balance(
    observed: Observed<BalanceSnapshot>,
    expected_free: &str,
    expected_locked: &str,
) -> TestResult {
    match observed {
        Observed::Known(snap) => {
            assert_eq!(
                snap.available_semantics,
                AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
            );
            let entry = snap.entries.first().ok_or("missing KRW entry")?;
            let krw = Currency::new("KRW")?;
            assert_eq!(entry.free, Money::parse(expected_free, krw.clone())?);
            assert_eq!(entry.locked, Money::parse(expected_locked, krw)?);
            Ok(())
        }
        Observed::Unknown { reason } => {
            Err(format!("expected Known, got Unknown({reason})").into())
        }
    }
}

fn kr_balance_reply(out: Value) -> Result<MockReply, Box<dyn std::error::Error>> {
    json_reply(
        200,
        &json!({"rsp_cd": "00000", "Out": out, "Out1": []}),
        "cont_yn: N\r\n",
    )
}

fn kr_deposit_reply(out: &Value, out1: &Value) -> Result<MockReply, Box<dyn std::error::Error>> {
    json_reply(
        200,
        &json!({"rsp_cd": "00000", "Out": out, "Out1": out1}),
        "",
    )
}

fn assert_unknown(
    obs: Observed<BalanceSnapshot>,
    label: &str,
    expected_reason: Option<&str>,
) -> TestResult {
    match (&obs, expected_reason) {
        (Observed::Unknown { reason }, Some(exp)) => {
            assert_eq!(reason, exp, "{label} expected {exp}, got {reason}");
            Ok(())
        }
        (Observed::Unknown { .. }, None) => Ok(()),
        _ => Err(format!("{label} must fail-closed to Observed::Unknown, got {obs:?}").into()),
    }
}

#[test]
fn dbfi_kr_live_wire_out1_deposit_shape_parses_exact_krw_free_and_locked() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        kr_balance_reply(json!({
            "TotBuyAmt": 0, "TotEvalAmt": 0, "TotEvalPnlAmt": 0, "TotErnrat": "0.0000",
            "ThdaySellAmt": 0, "ThdayBuyAmt": 0, "ThdayRlzPnlAmt": 0, "CrdtBnsAmt": 0,
            "DpsastAmt": 500_000_000_u64, "Dps2": 500_000_000_u64
        }))?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out": {},
                "Out1": {
                    "DpsBalAmt": 500_000_000_u64, "MgnMny": 0, "PldgCurAmt": 0,
                    "AddCrdtPldgMny": 0, "RcvblEnsrAmt": 0, "SubstAmt": 0, "DpslRestrcAmt": 0,
                    "WthdwAbleAmt": 500_000_000_u64, "PrsmptDpsD1": 500_000_000_u64,
                    "PrsmptMnyoutAbleAmtD1": 500_000_000_u64, "PrsmptDpsD2": 500_000_000_u64,
                    "PrsmptMnyoutAbleAmtD2": 500_000_000_u64
                },
                "Out2": {}, "Out3": {}, "Out4": {}
            }),
            "",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    let observed = rt.block_on(broker.balances(&kr, &clock, deadline()?))?;
    assert_krw_balance(observed, "500000000", "0")?;

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    let bal_req = captured.first().ok_or("missing balance request")?;
    let dep_req = captured.get(1).ok_or("missing deposit request")?;
    assert_eq!(bal_req.path, "/api/v1/trading/kr-stock/inquiry/balance");
    assert_eq!(
        serde_json::from_slice::<Value>(&bal_req.body)?,
        json!({"In": {"QryTpCode": "2"}})
    );
    assert_eq!(
        dep_req.path,
        "/api/v1/trading/kr-stock/inquiry/acnt-deposit"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&dep_req.body)?,
        json!({"In": {}})
    );
    Ok(())
}

#[test]
fn dbfi_kr_out1_conservative_min_total_fallback_and_free_clamp() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let empty_out = json!({});
    let server = DbfiLoopbackServer::start(vec![
        // 1. Out1 conservative min across DpsBalAmt/WthdwAbleAmt/PrsmptMnyoutAbleAmtD2
        kr_balance_reply(json!({"Dps2": 500_000_000_u64, "DpsastAmt": 500_000_000_u64}))?,
        kr_deposit_reply(
            &empty_out,
            &json!({"DpsBalAmt": 500_000_000_u64, "WthdwAbleAmt": 400_000_000_u64, "PrsmptMnyoutAbleAmtD2": 350_000_000_u64}),
        )?,
        // 2. Total fallback from Out1.DpsBalAmt when balance.Out lacks Dps2/DpsastAmt
        kr_balance_reply(json!({}))?,
        kr_deposit_reply(
            &empty_out,
            &json!({"DpsBalAmt": 500_000_000_u64, "WthdwAbleAmt": 400_000_000_u64, "PrsmptMnyoutAbleAmtD1": 450_000_000_u64, "PrsmptMnyoutAbleAmtD2": 350_000_000_u64}),
        )?,
        // 3. Contradictory raw_free > total clamped conservatively so free <= total & locked == 0
        kr_balance_reply(json!({"Dps2": 300_000_000_u64}))?,
        kr_deposit_reply(
            &empty_out,
            &json!({"DpsBalAmt": 500_000_000_u64, "WthdwAbleAmt": 400_000_000_u64}),
        )?,
        // 4. Fallback: Out1 explicit OrdAbleAmt applies only when Out and last_bal omit orderable keys
        kr_balance_reply(json!({"Dps2": 500_000_000_u64}))?,
        kr_deposit_reply(
            &empty_out,
            &json!({"OrdAbleAmt": 420_000_000_u64, "DpsBalAmt": 500_000_000_u64}),
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    for (free, locked) in [
        ("350000000", "150000000"),
        ("350000000", "150000000"),
        ("300000000", "0"),
        ("420000000", "80000000"),
    ] {
        assert_krw_balance(
            rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
            free,
            locked,
        )?;
    }
    assert_eq!(server.finish()?.len(), 8);
    Ok(())
}

#[test]
fn dbfi_kr_out1_empty_negative_non_numeric_and_non_object_fail_closed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let bal_ok = json!({"Dps2": 500_000_000_u64, "DpsastAmt": 500_000_000_u64});
    let empty_out = json!({});
    let server = DbfiLoopbackServer::start(vec![
        kr_balance_reply(bal_ok.clone())?,
        kr_deposit_reply(&empty_out, &json!({}))?,
        kr_balance_reply(bal_ok.clone())?,
        kr_deposit_reply(
            &empty_out,
            &json!({"DpsBalAmt": 500_000_000_u64, "WthdwAbleAmt": -1}),
        )?,
        kr_balance_reply(bal_ok.clone())?,
        kr_deposit_reply(
            &empty_out,
            &json!({"DpsBalAmt": 500_000_000_u64, "PrsmptMnyoutAbleAmtD1": "-50"}),
        )?,
        kr_balance_reply(bal_ok.clone())?,
        kr_deposit_reply(
            &empty_out,
            &json!({"DpsBalAmt": 500_000_000_u64, "PrsmptMnyoutAbleAmtD2": "bad"}),
        )?,
        kr_balance_reply(bal_ok)?,
        kr_deposit_reply(&empty_out, &json!([]))?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    for (case, expected_reason) in [
        ("empty_out1", Some("dbfi_kr_missing_available_cash")),
        ("negative_int", None),
        ("negative_str", None),
        ("non_numeric_str", None),
        ("non_object_out1", Some("dbfi_kr_deposit_out1_not_object")),
    ] {
        assert_unknown(
            rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
            case,
            expected_reason,
        )?;
    }
    assert_eq!(server.finish()?.len(), 10);
    Ok(())
}

#[test]
fn dbfi_kr_out1_validates_all_cash_fields_regardless_of_branch() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let bal_ok = json!({"Dps2": 500_000_000_u64, "DpsastAmt": 500_000_000_u64});
    let dep_out_ok = json!({"OrdAbleAmt": 300_000_000_u64, "Dps2": 500_000_000_u64});
    let empty_out = json!({});
    let bad_cases = [
        (
            "neg_wthdw",
            &empty_out,
            json!({"OrdAbleAmt": 420_000_000_u64, "WthdwAbleAmt": -1}),
            None,
        ),
        (
            "bad_str_wthdw",
            &empty_out,
            json!({"OrdAbleAmt": 420_000_000_u64, "WthdwAbleAmt": "bad"}),
            None,
        ),
        (
            "array_wthdw",
            &empty_out,
            json!({"OrdAbleAmt": 420_000_000_u64, "WthdwAbleAmt": []}),
            None,
        ),
        (
            "bool_wthdw",
            &empty_out,
            json!({"OrdAbleAmt": 420_000_000_u64, "WthdwAbleAmt": true}),
            None,
        ),
        (
            "poisoned_out1_with_valid_out",
            &dep_out_ok,
            json!({"PrsmptDpsD2": -1}),
            None,
        ),
        (
            "non_object_out1_with_valid_out",
            &dep_out_ok,
            json!([]),
            Some("dbfi_kr_deposit_out1_not_object"),
        ),
    ];
    let mut replies = Vec::new();
    for (_, dep_out, out1, _) in &bad_cases {
        replies.push(kr_balance_reply(bal_ok.clone())?);
        replies.push(kr_deposit_reply(dep_out, out1)?);
    }
    replies.push(kr_balance_reply(bal_ok)?);
    replies.push(raw_json_reply(
        200,
        r#"{"rsp_cd":"00000","Out":{},"Out1":{"OrdAbleAmt":420000000,"WthdwAbleAmt":1.5}}"#,
        "",
    ));
    let expected_requests = replies.len();
    let server = DbfiLoopbackServer::start(replies)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    for (case, _, _, expected_reason) in &bad_cases {
        assert_unknown(
            rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
            case,
            *expected_reason,
        )?;
    }
    assert_unknown(
        rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
        "float_wthdw",
        None,
    )?;
    assert_eq!(server.finish()?.len(), expected_requests);
    Ok(())
}

#[test]
fn dbfi_kr_out1_rejects_null_and_blank_even_with_valid_out_or_last_bal() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let bal_no_ord = json!({"Dps2": 500_000_000_u64, "DpsastAmt": 500_000_000_u64});
    let bal_with_ord = json!({"OrdAbleAmt": 300_000_000_u64, "Dps2": 500_000_000_u64});
    let dep_out_ok = json!({"OrdAbleAmt": 300_000_000_u64, "Dps2": 500_000_000_u64});
    let empty_out = json!({});
    let contexts = [
        ("valid_out", &bal_no_ord, &dep_out_ok),
        ("valid_last_bal", &bal_with_ord, &empty_out),
    ];
    let bad_out1s = [
        (
            "null_out1",
            Value::Null,
            Some("dbfi_kr_deposit_out1_not_object"),
        ),
        ("null_wthdw", json!({"WthdwAbleAmt": Value::Null}), None),
        ("empty_wthdw", json!({"WthdwAbleAmt": ""}), None),
        ("blank_wthdw", json!({"WthdwAbleAmt": "   "}), None),
    ];
    let mut replies = Vec::new();
    let mut labels = Vec::new();
    for (ctx, bal, dep_out) in &contexts {
        for (name, out1, expected_reason) in &bad_out1s {
            replies.push(kr_balance_reply((*bal).clone())?);
            replies.push(kr_deposit_reply(dep_out, out1)?);
            labels.push((format!("{ctx}/{name}"), *expected_reason));
        }
    }
    // Omitted (absent) Out1 key with valid Out remains allowed (legacy DBFI shape).
    replies.push(kr_balance_reply(bal_no_ord)?);
    replies.push(json_reply(
        200,
        &json!({"rsp_cd": "00000", "Out": dep_out_ok}),
        "",
    )?);
    let expected_requests = replies.len();
    let server = DbfiLoopbackServer::start(replies)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    for (label, expected_reason) in &labels {
        assert_unknown(
            rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
            label,
            *expected_reason,
        )?;
    }
    assert_krw_balance(
        rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
        "300000000",
        "200000000",
    )?;
    assert_eq!(server.finish()?.len(), expected_requests);
    Ok(())
}

#[test]
fn dbfi_kr_preserves_out_and_last_bal_priority_over_out1() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let empty_out = json!({});
    let out1_ok = json!({
        "OrdAbleAmt": 420_000_000_u64,
        "DpsBalAmt": 500_000_000_u64,
        "WthdwAbleAmt": 420_000_000_u64
    });
    let server = DbfiLoopbackServer::start(vec![
        kr_balance_reply(json!({"OrdAbleAmt": -1, "Dps2": 500_000_000_u64}))?,
        kr_deposit_reply(&empty_out, &out1_ok)?,
        kr_balance_reply(json!({"OrdAbleAmt": 300_000_000_u64, "Dps2": 500_000_000_u64}))?,
        kr_deposit_reply(&empty_out, &out1_ok)?,
        kr_balance_reply(json!({"OrdAbleAmt": 300_000_000_u64, "Dps2": 500_000_000_u64}))?,
        kr_deposit_reply(
            &empty_out,
            &json!({"OrdAbleAmt": 420_000_000_u64, "WthdwAbleAmt": -1}),
        )?,
        kr_balance_reply(json!({"OrdAbleAmt": 300_000_000_u64, "Dps2": 500_000_000_u64}))?,
        kr_deposit_reply(
            &json!({"OrdAbleAmt": 250_000_000_u64, "Dps2": 500_000_000_u64}),
            &out1_ok,
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    assert_unknown(
        rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
        "neg_last_bal",
        None,
    )?;
    assert_krw_balance(
        rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
        "300000000",
        "200000000",
    )?;
    assert_unknown(
        rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
        "poisoned_out1",
        None,
    )?;
    assert_krw_balance(
        rt.block_on(broker.balances(&kr, &clock, deadline()?))?,
        "250000000",
        "250000000",
    )?;
    assert_eq!(server.finish()?.len(), 8);
    Ok(())
}
