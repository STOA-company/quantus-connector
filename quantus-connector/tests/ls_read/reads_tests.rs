use qb_types::{Observed, Secret};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, LsConfig, LsOrderLifecycleStatus, LsOrdersQuery,
    LsUsVenue, LS_MAX_PAGES,
};
use serde_json::{json, Value};

use crate::{
    fixtures::{
        cosaq00102_us_orders, cosoq00201_us_balance, cosoq02701_verify, cspaq12200_balance,
        g3101_us_quote, g3104_us_info, t0424_positions_page, t0425_orders_page, t1101_quote,
        t1102_rules,
    },
    server::{
        assert_zero_write_calls, deadline, fixed_clock, json_ok, kr_instrument, kr_scope, ls_cfg,
        runtime, us_instrument, us_page_cont, us_page_done, us_scope, MockLsServer, TestResult,
        ACCT_REF,
    },
};

fn us_order_row(
    ord_no: &str,
    org_ord_no: &str,
    ord_ptn: &str,
    qty: u64,
    exec: u64,
    unerc: u64,
    cnf: u64,
) -> Value {
    json!({
        "OrdNo": ord_no,
        "OrgOrdNo": org_ord_no,
        "OrdPtnCode": ord_ptn,
        "OrdMktCode": "82",
        "ShtnIsuNo": "AAPL",
        "CrcyCode": "USD",
        "OrdQty": qty,
        "AllExecQty": exec,
        "UnercQty": unerc,
        "CnfQty": cnf,
        "OvrsOrdPrc": if ord_ptn == "08" { "0" } else { "190.25" },
        "AcntNo": ACCT_REF,
    })
}

#[test]
fn kr_and_us_quotes_rules_balances_and_verify_account() -> TestResult {
    let srv = MockLsServer::start(vec![
        json_ok(t1101_quote("72600", "72500")),
        json_ok(t1102_rules()),
        json_ok(g3101_us_quote("190.25", "Y", "0")),
        json_ok(g3104_us_info("189.55")),
        json_ok(cspaq12200_balance(ACCT_REF)),
        us_page_done(cosoq00201_us_balance("00001", json!([]))),
        us_page_cont(cosoq00201_us_balance("00001", json!([])), "NEXT1"),
        json_ok(cspaq12200_balance(ACCT_REF)),
        json_ok(cosoq02701_verify(ACCT_REF)),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk) = (runtime()?, fixed_clock()?);
    let (kr_sc, us_sc) = (kr_scope(), us_scope());
    let (kr_i, us_i) = (kr_instrument("005930")?, us_instrument("AAPL")?);

    let kr_q = rt.block_on(broker.ls_quote(&kr_sc, &kr_i, &clk, deadline()?))?;
    assert!(matches!(kr_q, Observed::Known(ref q) if q.bid.is_none() && q.ask.is_none()));
    let rules = rt.block_on(broker.ls_rules(&kr_sc, &kr_i, &clk, deadline()?))?;
    assert!(matches!(
        rules,
        Observed::Known(ref r)
            if r.limit_up.as_ref().map(|p| p.amount()) == Some("94200".to_owned())
            && r.limit_down.as_ref().map(|p| p.amount()) == Some("50800".to_owned())
    ));
    let us_q = rt.block_on(broker.ls_quote(&us_sc, &us_i, &clk, deadline()?))?;
    assert!(matches!(
        us_q,
        Observed::Known(ref q)
            if q.halted == Some(true)
            && q.prev_close.as_ref().map(|p| p.amount()) == Some("189.55".to_owned())
    ));
    let kr_bal = rt.block_on(broker.balances(&kr_sc, &clk, deadline()?))?;
    assert!(matches!(kr_bal, Observed::Known(ref b) if b.entries.len() == 1));
    let us_bal = rt.block_on(broker.balances(&us_sc, &clk, deadline()?))?;
    assert!(matches!(us_bal, Observed::Known(ref b) if b.entries.len() == 1));
    let us_bal_cont = rt.block_on(broker.balances(&us_sc, &clk, deadline()?))?;
    assert!(matches!(
        us_bal_cont,
        Observed::Unknown { ref reason } if reason == "ls_unexpected_continuation_page"
    ));
    let v_kr = rt.block_on(broker.ls_verify_account(&kr_sc, &clk, deadline()?))?;
    assert!(matches!(v_kr, Observed::Known(ref v) if v.account_no == ACCT_REF));
    let v_us = rt.block_on(broker.ls_verify_account(&us_sc, &clk, deadline()?))?;
    assert!(matches!(v_us, Observed::Known(ref v) if v.account_no == ACCT_REF));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 9);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn kr_and_us_paginated_positions_dedup_and_conflict_rejection() -> TestResult {
    let kr_row = json!({"expcode":"005930","hname":"삼성전자","janqty":10,"mdposqt":10,"pamt":70000,"price":72500,"appamt":725000});
    let kr_row2 = json!({"expcode":"000660","hname":"SK하이닉스","janqty":5,"mdposqt":5,"pamt":180000,"price":185000,"appamt":925000});
    let kr_conflict = json!({"expcode":"005930","hname":"삼성전자","janqty":99,"mdposqt":99,"pamt":70000,"price":72500,"appamt":725000});
    let us_row = json!({"CrcyCode":"USD","ShtnIsuNo":"AAPL","JpnMktHanglIsuNm":"애플","AstkBalQty":3,"AstkSellAbleQty":3,"FcstckUprc":"180.50","OvrsScrtsCurpri":"190.25","FcurrEvalAmt":"570.75"});
    let srv = MockLsServer::start(vec![
        us_page_cont(
            t0424_positions_page("005930", json!([kr_row.clone()])),
            "KR_P2",
        ),
        us_page_done(t0424_positions_page("", json!([kr_row.clone(), kr_row2]))),
        us_page_cont(t0424_positions_page("005930", json!([kr_row])), "KR_C2"),
        us_page_done(t0424_positions_page("", json!([kr_conflict]))),
        us_page_cont(
            cosoq00201_us_balance("00001", json!([us_row.clone()])),
            "K2",
        ),
        us_page_done(cosoq00201_us_balance("00001", json!([us_row]))),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk) = (runtime()?, fixed_clock()?);

    let kr_pos = rt.block_on(broker.ls_positions(&kr_scope(), &clk, deadline()?))?;
    assert!(
        matches!(kr_pos, Observed::Known(ref p) if p.positions.len() == 2 && p.pages_fetched == 2)
    );
    let kr_bad = rt.block_on(broker.ls_positions(&kr_scope(), &clk, deadline()?))?;
    assert!(
        matches!(kr_bad, Observed::Unknown { ref reason } if reason == "ls_kr_conflicting_duplicate_position_row")
    );
    let us_pos = rt.block_on(broker.ls_positions(&us_scope(), &clk, deadline()?))?;
    assert!(
        matches!(us_pos, Observed::Known(ref p) if p.positions.len() == 1 && p.pages_fetched == 2)
    );
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 6);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn us_orders_single_child_cancel_and_unverified_gap_conservation() -> TestResult {
    let parent_a = us_order_row("0007701", "0", "02", 5, 2, 0, 0);
    let child_unconf = us_order_row("0007703", "7701", "08", 3, 0, 0, 0);
    let child_conf = us_order_row("0007703", "7701", "08", 3, 0, 0, 3);
    let parent_open = us_order_row("0007702", "0", "02", 5, 2, 3, 0);
    let parent_part = us_order_row("0007704", "0", "02", 10, 2, 5, 0);
    let child_part = us_order_row("0007705", "0007704", "08", 3, 0, 0, 3);
    let srv = MockLsServer::start(vec![
        us_page_done(cosaq00102_us_orders("00136", json!([parent_a.clone()]))),
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([parent_a.clone(), child_unconf]),
        )),
        us_page_done(cosaq00102_us_orders("00136", json!([parent_a, child_conf]))),
        us_page_done(cosaq00102_us_orders("00136", json!([parent_open]))),
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([parent_part, child_part]),
        )),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk) = (runtime()?, fixed_clock()?);

    for _ in 0..2 {
        let gap = rt.block_on(broker.ls_orders(
            &us_scope(),
            &LsOrdersQuery::default(),
            &clk,
            deadline()?,
        ))?;
        assert!(matches!(
            gap,
            Observed::Unknown { ref reason } if reason == "ls_us_order_conservation_unverified"
        ));
    }

    let cancelled =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(
        cancelled,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "7701"
                && o.status == LsOrderLifecycleStatus::Cancelled
                && o.quantity.as_ref().map(qb_types::Qty::value).as_deref() == Some("5")
                && o.filled.as_ref().map(qb_types::Qty::value).as_deref() == Some("2")
                && o.confirmed_cancelled.value() == "3"
                && o.remaining.value() == "0"
                && o.fill_price.is_none())
    ));

    let open_part =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(
        open_part,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "7702"
                && o.status == LsOrderLifecycleStatus::Partial
                && o.confirmed_cancelled.value() == "0"
                && o.remaining.value() == "3")
    ));

    let part_cxl =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(
        part_cxl,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "7704"
                && o.status == LsOrderLifecycleStatus::Partial
                && o.confirmed_cancelled.value() == "3"
                && o.remaining.value() == "5")
    ));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 5);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn us_orders_global_child_cancel_parent_conflict_fail_closed() -> TestResult {
    let parent_a = us_order_row("0007701", "0", "02", 5, 2, 0, 0);
    let parent_b = us_order_row("0007709", "0", "02", 5, 2, 0, 0);
    let child_for_a = us_order_row("0007703", "7701", "08", 3, 0, 0, 3);
    let child_same_id_for_b = us_order_row("7703", "0007709", "08", 3, 0, 0, 3);
    let root_same_id = us_order_row("7703", "0", "02", 3, 3, 0, 0);
    let srv = MockLsServer::start(vec![
        // Single-page conflict: same child OrdNo 7703 attached to two distinct parents 7701 & 7709
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([
                parent_a.clone(),
                parent_b.clone(),
                child_for_a.clone(),
                child_same_id_for_b.clone()
            ]),
        )),
        // Cross-page conflict: same child OrdNo 7703 attached to 7701 on page 1 and 7709 on page 2
        us_page_cont(
            cosaq00102_us_orders("00136", json!([parent_a.clone(), child_for_a.clone()])),
            "CONF_P2",
        ),
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([parent_b, child_same_id_for_b]),
        )),
        // Root vs child conflict: same OrdNo 7703 appears as root and as child of 7701
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([parent_a.clone(), root_same_id, child_for_a.clone()]),
        )),
        // Legitimate pagination overlap: identical child 7703 for SAME parent 7701 -> Known
        us_page_cont(
            cosaq00102_us_orders("00136", json!([parent_a, child_for_a.clone()])),
            "DEDUP_P2",
        ),
        us_page_done(cosaq00102_us_orders("00136", json!([child_for_a]))),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk) = (runtime()?, fixed_clock()?);

    for _ in 0..3 {
        let conflict = rt.block_on(broker.ls_orders(
            &us_scope(),
            &LsOrdersQuery::default(),
            &clk,
            deadline()?,
        ))?;
        assert!(matches!(
            conflict,
            Observed::Unknown { ref reason } if reason == "ls_us_cancel_child_parent_conflict"
        ));
    }

    let deduped =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(
        deduped,
        Observed::Known(ref s)
            if s.pages_fetched == 2
            && s.orders.first().is_some_and(|o| o.order_id == "7701"
                && o.status == LsOrderLifecycleStatus::Cancelled
                && o.confirmed_cancelled.value() == "3")
    ));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 6);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn kr_and_us_orders_explicit_ord_dt_cycle_and_max_pages_bounds() -> TestResult {
    let mut replies = vec![
        us_page_cont(
            t0425_orders_page(
                "0008901",
                json!([{"ordno":"0008901","orgordno":"0","expcode":"005930","qty":5,"cheqty":2,"ordrem":0,"price":72500,"cfmqty":0}]),
            ),
            "ORD_P2",
        ),
        us_page_done(t0425_orders_page(
            "",
            json!([{"ordno":"0008902","orgordno":"0008901","expcode":"005930","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3}]),
        )),
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([us_order_row("0007702", "0", "02", 5, 2, 3, 0)]),
        )),
        us_page_cont(cosaq00102_us_orders("00136", json!([])), "LOOP_K"),
        us_page_cont(cosaq00102_us_orders("00136", json!([])), "LOOP_K"),
    ];
    for idx in 1..=LS_MAX_PAGES {
        replies.push(us_page_cont(
            cosaq00102_us_orders("00136", json!([])),
            &format!("PAGE_{idx}"),
        ));
    }
    let srv = MockLsServer::start(replies)?;
    let (rt, clk) = (runtime()?, fixed_clock()?);

    let no_dt_cfg = LsConfig::new(&srv.origin, Secret::new("synth-ls-tok".to_owned()))
        .with_allow_overseas(true)
        .with_us_venue(LsUsVenue::Nasdaq);
    let no_dt_broker = Broker::read_only(BrokerConfig::new().with_ls(no_dt_cfg))?;
    assert!(matches!(
        rt.block_on(no_dt_broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?)),
        Err(ConnectorError::InvalidConfig { ref reason }) if reason == "ls_us_explicit_ord_dt_required"
    ));

    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let kr_ords =
        rt.block_on(broker.ls_orders(&kr_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(
        kr_ords,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "8901"
                && o.status == LsOrderLifecycleStatus::Cancelled
                && o.fill_price.is_none())
    ));
    let us_ords =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(
        us_ords,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "7702"
                && o.status == LsOrderLifecycleStatus::Partial
                && o.fill_price.is_none())
    ));
    let cyc =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(cyc, Observed::Unknown { ref reason } if reason == "page_cursor_cycle"));
    let cap =
        rt.block_on(broker.ls_orders(&us_scope(), &LsOrdersQuery::default(), &clk, deadline()?))?;
    assert!(matches!(cap, Observed::Unknown { ref reason } if reason == "page_limit_exceeded"));
    let kr_only = Broker::read_only(BrokerConfig::new().with_ls(LsConfig::new(
        &srv.origin,
        Secret::new("synth-ls-tok".to_owned()),
    )))?;
    assert!(matches!(
        rt.block_on(kr_only.quote(&us_scope(), &us_instrument("AAPL")?, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_overseas_disabled"
    ));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 5 + LS_MAX_PAGES);
    assert_zero_write_calls(&seen);
    let us_ord_req = seen.get(2).ok_or("missing us orders req")?;
    assert_eq!(
        us_ord_req.body_json()?.pointer("/COSAQ00102InBlock1/OrdDt"),
        Some(&json!("20261127"))
    );
    Ok(())
}
