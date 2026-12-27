use qb_types::{Money, Observed, Price};
use quantus_connector::{
    AvailableBalanceSemantics, Broker, BrokerConfig, ConnectorError, KbOrderLifecycleStatus,
    KbUsVenue, Market, Mode, KB_KR_SELLABLE_ROW_KEY, KB_US_INTEGRATED_MARGIN_UNSUPPORTED,
    KB_US_ROW_KEY,
};
use rust_decimal::Decimal;
use serde_json::json;

use crate::server::{
    clock, deadline, kb_envelope, kb_flag_b, kb_ok, kr_cfg, kr_inst, runtime, scope, us_cfg,
    us_inst, MockKbServer, TestResult,
};

#[test]
fn kr_and_us_quotes_verify_envelope_band_and_venue_identity() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        kb_ok(json!({
            "now_prc": "70000", "b_sq1_askprc": "69900", "s_sq1_askprc": "70100",
            "bdy_cls_prc": "70000", "ulmt_prc": "91000", "llmt_prc": "49000"
        })),
        kb_ok(json!({
            "now_prc": "95000", "ulmt_prc": "91000", "llmt_prc": "49000"
        })),
        kb_ok(json!({
            "is_cd": "AAPL", "krx_cd": "NAS", "now_prc_p4": "190.2500",
            "b_askprc_p4": "190.2000", "s_askprc_p4": "190.3000", "bdy_cls_prc_p4": "189.0000"
        })),
        kb_ok(json!({
            "is_cd": "MSFT", "krx_cd": "NAS", "now_prc_p4": "410.0000"
        })),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_cfg(&srv.origin)))?;

    let kr_q = rt.block_on(broker.quote(
        &scope(Market::Kr, Mode::Demo),
        &kr_inst("A005930")?,
        &clk,
        dl,
    ))?;
    assert!(matches!(
        kr_q,
        Observed::Known(ref q) if q.symbol == "005930" && q.price == Price::parse("70000", qb_types::Currency::new("KRW")?)?
    ));

    let bad_band = rt.block_on(broker.quote(
        &scope(Market::Kr, Mode::Demo),
        &kr_inst("005930")?,
        &clk,
        dl,
    ))?;
    assert_eq!(
        bad_band,
        Observed::Unknown {
            reason: "kb_quote_daily_band_violation".to_owned()
        }
    );

    let us_q = rt.block_on(broker.quote(
        &scope(Market::Us, Mode::Demo),
        &us_inst("AAPL", "NASDAQ")?,
        &clk,
        dl,
    ))?;
    assert!(matches!(
        us_q,
        Observed::Known(ref q) if q.symbol == "AAPL" && q.price == Price::parse("190.25", qb_types::Currency::new("USD")?)?
    ));

    let mismatch = rt.block_on(broker.quote(
        &scope(Market::Us, Mode::Demo),
        &us_inst("AAPL", "NASDAQ")?,
        &clk,
        dl,
    ))?;
    assert_eq!(
        mismatch,
        Observed::Unknown {
            reason: "kb_quote_identity_mismatch".to_owned()
        }
    );

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs
        .iter()
        .all(|r| r.has_valid_kb_headers() && !r.is_write_tr()));
    assert_eq!(reqs.first().and_then(|r| r.tr()), Some("ivu10140"));
    let us_req = reqs.get(2).ok_or("missing us quote request")?;
    assert_eq!(us_req.tr(), Some("gss10030"));
    assert_eq!(
        us_req.json_body()?.pointer("/dataBody/krx_cd"),
        Some(&json!("NAS"))
    );
    Ok(())
}

#[test]
fn kr_balance_ssqm2952_quantity_guard_and_ssqm1801_sellable_dedup_and_conflict() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let ssqm2952_nonzero = json!({
        "grid_cnt1": "0001", "tl_data_cnt": "0001",
        "Record1": [{
            "is_cd": "A005930", "is_nm": "삼성전자", "hld_q": "0", "ordr_psbl_q": "1",
            "nstmt_s_q": "0", "nstmt_b_q": "1", "ec_q": "1", "val_amt": "70000"
        }]
    });
    let ssqm2952_zero = json!({
        "grid_cnt1": "0001", "tl_data_cnt": "0001",
        "Record1": [{
            "is_cd": "A005930", "is_nm": "삼성전자", "hld_q": "0", "ordr_psbl_q": "0",
            "nstmt_s_q": "0", "nstmt_b_q": "0", "ec_q": "0", "val_amt": "0"
        }]
    });
    let ssqm2952_truncated = json!({"grid_cnt1": "0", "tl_data_cnt": "2", "Record1": []});
    let row_same = json!({"is_no": "A005930", "is_nm": "삼성전자", "ordr_psbl_q": "5"});
    let row_diff = json!({"is_no": "A005930", "is_nm": "삼성전자", "ordr_psbl_q": "9"});

    let srv = MockKbServer::start(vec![
        kb_ok(ssqm2952_nonzero.clone()),
        kb_ok(ssqm2952_zero.clone()),
        kb_ok(ssqm2952_truncated.clone()),
        kb_ok(ssqm2952_truncated.clone()),
        kb_ok(json!({"grid_cnt1": "1", "nxt_key": "p2", "Record1": [row_same.clone()]})),
        kb_ok(json!({"grid_cnt1": "1", "nxt_key": " ", "Record1": [row_same.clone()]})),
        kb_ok(ssqm2952_truncated),
        kb_ok(json!({"grid_cnt1": "1", "nxt_key": "p2", "Record1": [row_same]})),
        kb_ok(json!({"grid_cnt1": "1", "nxt_key": "", "Record1": [row_diff]})),
        kb_ok(json!({"ordr_psbl_csh": "3200000"})),
        kb_ok(ssqm2952_zero),
        kb_ok(json!({"ordr_psbl_csh": "3200000"})),
        kb_ok(ssqm2952_nonzero),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin)))?;
    let sc = scope(Market::Kr, Mode::Demo);

    assert_eq!(KB_KR_SELLABLE_ROW_KEY, &["is_no"]);
    assert_eq!(
        rt.block_on(broker.kb_positions(&sc, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_kr_quantity_semantics_unverified".to_owned()
        }
    );
    let empty_pos = rt.block_on(broker.kb_positions(&sc, &clk, dl))?;
    assert!(matches!(empty_pos, Observed::Known(ref s) if s.positions.is_empty()));

    assert_eq!(
        rt.block_on(broker.kb_positions(&sc, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_kr_holdings_truncated".to_owned()
        }
    );
    let sellable = rt.block_on(broker.kb_sellable_quantity(&sc, "005930", &clk, dl))?;
    assert_eq!(sellable, Observed::Known(Decimal::from(5)));

    let conflict = rt.block_on(broker.kb_sellable_quantity(&sc, "005930", &clk, dl))?;
    assert_eq!(
        conflict,
        Observed::Unknown {
            reason: "kb_kr_sellable_page_row_conflict".to_owned()
        }
    );
    let kr_bal = rt.block_on(broker.balances(&sc, &clk, dl))?;
    assert!(matches!(
        kr_bal,
        Observed::Known(ref b)
            if b.entries.first().map(|e| &e.free)
                == Some(&Money::parse("3200000", qb_types::Currency::new("KRW")?)?)
    ));
    assert_eq!(
        rt.block_on(broker.balances(&sc, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_kr_quantity_semantics_unverified".to_owned()
        }
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 13);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn us_spqm2226_dedup_disguised_empty_guard_and_skqm3350_funding_balance() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let us_row = json!({
        "is_cd": "TSLA", "mkt_clsf": "NAS", "crncy_clsf_nm": "USD", "ln_dt": "", "mtrt_dt": "",
        "is_nm": "Tesla", "frgn_hld_q_p6": "2.000000", "frgn_ordr_psbl_q_p6": "2.000000",
        "now_prc_p4": "200.5000", "byng_avr_prc_p4": "180.0000"
    });
    let us_row_conflict = json!({
        "is_cd": "TSLA", "mkt_clsf": "NAS", "crncy_clsf_nm": "USD", "ln_dt": "", "mtrt_dt": "",
        "is_nm": "Tesla", "frgn_hld_q_p6": "4.000000", "frgn_ordr_psbl_q_p6": "4.000000",
        "now_prc_p4": "200.5000", "byng_avr_prc_p4": "180.0000"
    });
    let disguised_empty = json!({
        "grid_cnt2": "0000", "nxt_key": "", "Record2": [],
        "tl_scrts_exch_val_amt": "0", "tl_krw_val_amt": "0",
        "tl_asts_exch_val_amt": "0", "asts_val_amt": "0",
        "Record1": [{"crncy_clsf_nm": "0001미국나", "tfnd": "스닥USD       TS", "mgn_p2": "LA"}]
    });
    let skqm3350 = json!({
        "grid_cnt": "002",
        "Record1": [
            {"crncy_cd": "KRW", "ntn_nm": "한국", "fcrncy_tfnd": "1000.00", "fcrncy_use_psbl_amt_p2": "1000.00"},
            {"crncy_cd": "USD", "ntn_nm": "미국", "fcrncy_tfnd": "500.25", "fcrncy_use_psbl_amt_p2": "420.50"},
            {"crncy_cd": "   ", "ntn_nm": "   ", "fcrncy_rcvbl_ordr_psbl_amt_p2": "0.00",
             "fcrncy_tfnd": "0.00", "fcrncy_use_psbl_amt_p2": "0.00", "fcrncy_unty_ordr_psbl_amt_p2": "0.00"}
        ]
    });
    let clean_empty_spqm = json!({
        "grid_cnt2": "0000", "nxt_key": "", "Record2": [], "Record1": [],
        "tl_scrts_exch_val_amt": "0", "tl_krw_val_amt": "0",
        "tl_asts_exch_val_amt": "0", "asts_val_amt": "0"
    });

    let srv = MockKbServer::start(vec![
        kb_ok(json!({"grid_cnt2": "1", "nxt_key": "k2", "Record2": [us_row.clone()]})),
        kb_ok(json!({"grid_cnt2": "1", "nxt_key": "", "Record2": [us_row.clone()]})),
        kb_ok(json!({"grid_cnt2": "1", "nxt_key": "k2", "Record2": [us_row]})),
        kb_ok(json!({"grid_cnt2": "1", "nxt_key": "", "Record2": [us_row_conflict]})),
        kb_ok(disguised_empty),
        kb_ok(skqm3350),
        kb_ok(clean_empty_spqm),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_cfg(&srv.origin)))?;
    let sc = scope(Market::Us, Mode::Demo);

    assert_eq!(
        KB_US_ROW_KEY,
        &["is_cd", "mkt_clsf", "crncy_clsf_nm", "ln_dt", "mtrt_dt"]
    );
    let pos = rt.block_on(broker.kb_positions(&sc, &clk, dl))?;
    assert!(matches!(
        pos,
        Observed::Known(ref s)
            if s.positions.len() == 1
                && s.positions.first().map(|p| &p.market_value)
                    == Some(&Money::parse("401", qb_types::Currency::new("USD")?)?)
    ));
    assert_eq!(
        rt.block_on(broker.kb_positions(&sc, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_us_positions_page_row_conflict".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kb_positions(&sc, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_us_empty_holdings_disguised".to_owned()
        }
    );
    let bal = rt.block_on(broker.balances(&sc, &clk, dl))?;
    assert!(matches!(
        bal,
        Observed::Known(ref b)
            if b.available_semantics == AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
                && b.entries.len() == 1
                && b.entries.first().map(|e| &e.free)
                    == Some(&Money::parse("420.5", qb_types::Currency::new("USD")?)?)
    ));
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 7);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn orders_siqm4900_isin_cycle_process_flag_and_orderable_cash_integrated_lock() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        kb_ok(json!({
            "grid_cnt1": "1", "nxt_key": "",
            "Record1": [{
                "ordr_no": "0008901", "stnd_is_no": "KR7005930003", "ordr_q": "3",
                "tl_ccls_q": "1", "nccls_q": "2", "ordr_uprc": "70000", "ccls_uprc": "70000"
            }]
        })),
        kb_ok(json!({"stnd_is_cd": "KR7005930003", "shrt_is_cd": "005930"})),
        kb_ok(json!({"grid_cnt1": "0", "nxt_key": "loop-k", "Record1": []})),
        kb_ok(json!({"grid_cnt1": "0", "nxt_key": "loop-k", "Record1": []})),
        kb_flag_b("9999", json!({})),
        kb_envelope("200", "E", "5000", json!({})),
        kb_ok(json!({"pcnt100_ordr_psbl_amt": "5000000"})),
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_kb(
            us_cfg(&srv.origin)
                .with_us_venue(KbUsVenue::Nasdaq)
                .with_is_integrated(false),
        ),
    )?;
    let kr_sc = scope(Market::Kr, Mode::Demo);
    let us_sc = scope(Market::Us, Mode::Demo);

    let orders = rt.block_on(broker.kb_orders(&kr_sc, Some("005930"), &clk, dl))?;
    assert!(matches!(
        orders,
        Observed::Known(ref s)
            if s.orders.len() == 1
                && s.orders.first().is_some_and(|o| o.order_id == "0008901"
                    && o.symbol == "005930"
                    && o.status == KbOrderLifecycleStatus::Partial)
    ));
    assert_eq!(
        rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "page_cursor_cycle".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_process_flag_b_unverified".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_envelope_not_completed".to_owned()
        }
    );
    let kr_cash = rt.block_on(broker.kb_orderable_cash(&kr_sc, "005930", dl))?;
    assert_eq!(
        kr_cash,
        Observed::Known(Money::parse("5000000", qb_types::Currency::new("KRW")?)?)
    );
    let us_blocked = rt.block_on(broker.kb_orderable_cash(&us_sc, "AAPL", dl));
    assert_eq!(
        us_blocked,
        Err(ConnectorError::Unsupported {
            reason: KB_US_INTEGRATED_MARGIN_UNSUPPORTED.to_owned()
        })
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 7);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}
