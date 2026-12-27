use qb_types::Observed;
use quantus_connector::{
    Broker, BrokerConfig, LsOrderLifecycleStatus, LsOrdersQuery, McpPolicyPort, McpServer, Scope,
};
use serde_json::{json, Value};

use crate::{
    fixtures::{
        cosaq00102_us_orders, cosoq00201_us_balance, cspaq12200_balance, t0424_positions_page,
        t0425_orders_page,
    },
    mcp_tests::{call_tool, static_policy, us_order_row},
    server::{
        assert_zero_write_calls, deadline, fixed_clock, json_ok, kr_scope, ls_cfg, runtime,
        us_page_cont, us_page_done, us_scope, MockLsServer, MockReply, TestResult, ACCT_REF,
    },
};

fn us_rejected_order_row(ord_no: &str, qty: u64, unerc: u64, rjt_qty: u64) -> Value {
    json!({"OrdNo": ord_no, "OrgOrdNo": "0", "OrdPtnCode": "02", "OrdTrxPtnCode": "9",
        "OrdMktCode": "82", "ShtnIsuNo": "AAPL", "CrcyCode": "USD", "OrdQty": qty,
        "AllExecQty": 0, "UnercQty": unerc, "CnfQty": 0, "RjtQty": rjt_qty,
        "OvrsOrdPrc": "190.25", "AcntNo": ACCT_REF})
}

fn set(mut row: Value, key: &str, val: Value) -> Value {
    if let Some(obj) = row.as_object_mut() {
        obj.insert(key.to_owned(), val);
    }
    row
}

fn kr_sum(orders: Value) -> [MockReply; 3] {
    [
        json_ok(cspaq12200_balance(ACCT_REF)),
        us_page_done(t0424_positions_page("", json!([]))),
        us_page_done(t0425_orders_page("", orders)),
    ]
}

fn us_sum(orders: Value) -> [MockReply; 3] {
    [
        us_page_done(cosoq00201_us_balance("00001", json!([]))),
        us_page_done(cosoq00201_us_balance("00001", json!([]))),
        us_page_done(cosaq00102_us_orders("00136", orders)),
    ]
}

fn unk(
    rt: &tokio::runtime::Runtime,
    b: &Broker,
    sc: &Scope,
    q: &LsOrdersQuery,
    r: &str,
) -> TestResult {
    let obs = rt.block_on(b.ls_orders(sc, q, &fixed_clock()?, deadline()?))?;
    assert!(matches!(obs, Observed::Unknown { ref reason } if reason == r));
    Ok(())
}

fn call_summary<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    mcp: &McpServer<P>,
    id: u64,
    market: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let args = json!({"venue":"ls","account_ref":ACCT_REF,"market":market,"product":"spot","mode":"paper"});
    call_tool(rt, mcp, id, "get_portfolio_summary", args)
}

fn assert_part_sum<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    mcp: &McpServer<P>,
    id: u64,
    market: &str,
    expected_pairs: &[(&str, &str)],
) -> TestResult {
    let summary = call_summary(rt, mcp, id, market)?;
    let oo = summary
        .pointer("/result/structuredContent/open_orders")
        .ok_or("missing open_orders")?;
    assert_eq!(oo.get("status"), Some(&json!("ok")));
    let items = oo
        .get("items")
        .and_then(Value::as_array)
        .ok_or("missing open_orders.items")?;
    let pairs: Vec<(&str, &str)> = items
        .iter()
        .map(|r| {
            (
                r.get("order_id").and_then(Value::as_str).unwrap_or(""),
                r.get("status").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(pairs, expected_pairs);
    let p = items.get(1).ok_or("missing partial row")?;
    assert_eq!(p.get("qty"), Some(&json!("10")));
    assert_eq!(p.get("filled_qty"), Some(&json!("2")));
    assert_eq!(p.get("cancelled_qty"), Some(&json!("3")));
    assert_eq!(p.get("remaining_qty"), Some(&json!("5")));
    Ok(())
}

fn sum_unk<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    mcp: &McpServer<P>,
    id: u64,
    mkt: &str,
    reason: &str,
) -> TestResult {
    let s = call_summary(rt, mcp, id, mkt)?;
    let sc = s
        .pointer("/result/structuredContent")
        .ok_or("missing structuredContent")?;
    assert_eq!(sc.get("status"), Some(&json!("ok")));
    assert_eq!(sc.pointer("/open_orders/status"), Some(&json!("unknown")));
    assert_eq!(sc.pointer("/open_orders/reason"), Some(&json!(reason)));
    Ok(())
}

#[test]
fn kr_orders_partial_cancel_preserves_remaining_and_rejects_gap() -> TestResult {
    let p1 = json!([
        {"ordno":"0008910","orgordno":"0","expcode":"005930","qty":10,"cheqty":2,"ordrem":5,"price":72500,"cfmqty":0},
        {"ordno":"0008911","orgordno":"0008910","expcode":"005930","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3},
    ]);
    let p2 = json!([
        {"ordno":"0008912","orgordno":"0","expcode":"005930","qty":10,"cheqty":0,"ordrem":7,"price":72500,"cfmqty":0},
        {"ordno":"0008913","orgordno":"0008912","expcode":"005930","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3},
    ]);
    let p3 = json!([
        {"ordno":"0008914","orgordno":"0","expcode":"005930","qty":10,"cheqty":2,"ordrem":5,"price":72500,"cfmqty":0},
        {"ordno":"0008915","orgordno":"0008914","expcode":"005930","qty":2,"cheqty":0,"ordrem":0,"price":0,"cfmqty":2},
    ]);
    let srv = MockLsServer::start(vec![
        us_page_done(t0425_orders_page("", p1)),
        us_page_done(t0425_orders_page("", p2)),
        us_page_done(t0425_orders_page("", p3)),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk, q) = (runtime()?, fixed_clock()?, LsOrdersQuery::default());

    let kr_part = rt.block_on(broker.ls_orders(&kr_scope(), &q, &clk, deadline()?))?;
    assert!(matches!(
        kr_part,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "8910"
                && o.status == LsOrderLifecycleStatus::Partial
                && o.quantity.as_ref().map(qb_types::Qty::value).as_deref() == Some("10")
                && o.filled.as_ref().map(qb_types::Qty::value).as_deref() == Some("2")
                && o.confirmed_cancelled.value() == "3" && o.remaining.value() == "5")
            && s.orders.get(1).is_some_and(|o| o.order_id == "8911"
                && o.status == LsOrderLifecycleStatus::Cancelled
                && o.confirmed_cancelled.value() == "3")
    ));
    let kr_zero_fill_part = rt.block_on(broker.ls_orders(&kr_scope(), &q, &clk, deadline()?))?;
    assert!(matches!(
        kr_zero_fill_part,
        Observed::Known(ref s) if s.orders.first().is_some_and(|o| o.order_id == "8912"
            && o.status == LsOrderLifecycleStatus::Partial
            && o.confirmed_cancelled.value() == "3" && o.remaining.value() == "7")
    ));
    let kr_broken = rt.block_on(broker.ls_orders(&kr_scope(), &q, &clk, deadline()?))?;
    assert!(matches!(
        kr_broken,
        Observed::Known(ref s) if s.orders.first().is_some_and(|o| o.order_id == "8914"
            && o.status == LsOrderLifecycleStatus::Unknown && o.confirmed_cancelled.value() == "0")
    ));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 3);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn kr_and_us_orders_classify_rejected_and_fail_closed_on_contradiction() -> TestResult {
    let kr_row = json!([{"ordno":"0008916","orgordno":"0","expcode":"005930","qty":4,"cheqty":0,"ordrem":0,"price":72500,"cfmqty":0,"status":"거부"}]);
    let u1 = json!([us_rejected_order_row("0007716", 4, 0, 4)]);
    let u2 = json!([us_rejected_order_row("0007717", 4, 2, 4)]);
    let srv = MockLsServer::start(vec![
        us_page_done(t0425_orders_page("", kr_row)),
        us_page_done(cosaq00102_us_orders("00136", u1)),
        us_page_done(cosaq00102_us_orders("00136", u2)),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk, q) = (runtime()?, fixed_clock()?, LsOrdersQuery::default());

    for (scope, id) in [(kr_scope(), "8916"), (us_scope(), "7716")] {
        let rej = rt.block_on(broker.ls_orders(&scope, &q, &clk, deadline()?))?;
        assert!(matches!(
            rej,
            Observed::Known(ref s) if s.orders.first().is_some_and(|o| o.order_id == id
                && o.status == LsOrderLifecycleStatus::Rejected && o.remaining.value() == "0")
        ));
    }
    unk(
        &rt,
        &broker,
        &us_scope(),
        &q,
        "ls_us_order_conservation_unverified",
    )?;
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 3);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn mcp_portfolio_summary_keeps_kr_partial_cancel_and_excludes_rejected() -> TestResult {
    let kr_rows = json!([
        {"ordno":"8901","orgordno":"0","expcode":"005930","qty":5,"cheqty":0,"ordrem":5,"price":72500,"cfmqty":0},
        {"ordno":"8910","orgordno":"0","expcode":"005930","qty":10,"cheqty":2,"ordrem":5,"price":72500,"cfmqty":0},
        {"ordno":"8911","orgordno":"8910","expcode":"005930","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3},
        {"ordno":"8902","orgordno":"0","expcode":"005930","qty":3,"cheqty":3,"ordrem":0,"price":72400,"cfmqty":0},
        {"ordno":"8903","orgordno":"0","expcode":"005930","qty":4,"cheqty":0,"ordrem":0,"price":72300,"cfmqty":0},
        {"ordno":"8904","orgordno":"8903","expcode":"005930","qty":4,"cheqty":0,"ordrem":0,"price":0,"cfmqty":4},
        {"ordno":"8905","orgordno":"0","expcode":"005930","qty":6,"cheqty":0,"ordrem":0,"price":72200,"cfmqty":0,"status":"거부"},
    ]);
    let us_rows = json!([
        us_order_row("7701", "0", "02", 5, 0, 5, 0),
        us_order_row("7702", "0", "02", 10, 2, 5, 0),
        us_order_row("7706", "7702", "08", 3, 0, 0, 3),
        us_order_row("7703", "0", "02", 3, 3, 0, 0),
        us_order_row("7704", "0", "02", 4, 0, 0, 0),
        us_order_row("7705", "7704", "08", 4, 0, 0, 4),
        us_rejected_order_row("7707", 4, 0, 4),
    ]);
    let mut replies = Vec::new();
    replies.extend(kr_sum(kr_rows));
    replies.extend(us_sum(us_rows));
    let srv = MockLsServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let mcp = McpServer::new(broker, static_policy(vec![ACCT_REF.to_owned()])?);
    let rt = runtime()?;

    assert_part_sum(
        &rt,
        &mcp,
        11,
        "kr",
        &[("8901", "open"), ("8910", "partial")],
    )?;
    assert_part_sum(
        &rt,
        &mcp,
        12,
        "us",
        &[("7701", "open"), ("7702", "partial")],
    )?;
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 6);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn mcp_portfolio_summary_fails_closed_on_unknown_ls_order_status() -> TestResult {
    let r = (
        json!({"ordno":"8901","orgordno":"0","expcode":"005930","qty":5,"cheqty":0,"ordrem":5,"price":72500,"cfmqty":0}),
        json!({"ordno":"8999","orgordno":"0","expcode":"005930","qty":10,"cheqty":2,"ordrem":5,"price":72500,"cfmqty":0}),
        json!({"ordno":"8998","orgordno":"0","expcode":"005930","qty":10,"cheqty":2,"ordrem":5,"price":72500,"cfmqty":0}),
        json!({"ordno":"8997","orgordno":"8998","expcode":"005930","qty":2,"cheqty":0,"ordrem":0,"price":0,"cfmqty":2}),
    );
    let u = (
        us_order_row("7701", "0", "02", 5, 0, 5, 0),
        us_order_row("7799", "0", "02", 10, 2, 5, 0),
        us_order_row("7798", "7701", "08", 2, 0, 0, 0),
    );
    let mut replies = Vec::new();
    replies.extend(kr_sum(json!([r.0, r.1])));
    replies.extend(kr_sum(json!([r.0, r.2, r.3])));
    replies.extend(us_sum(json!([u.0, u.1])));
    replies.extend(us_sum(json!([u.0, u.2])));
    let srv = MockLsServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let mcp = McpServer::new(broker, static_policy(vec![ACCT_REF.to_owned()])?);
    let rt = runtime()?;

    for (id, market, reason) in [
        (21, "kr", "ls_open_orders_status_unknown"),
        (22, "kr", "ls_open_orders_status_unknown"),
        (23, "us", "ls_us_order_conservation_unverified"),
        (24, "us", "ls_open_orders_status_unknown"),
    ] {
        sum_unk(&rt, &mcp, id, market, reason)?;
    }
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 12);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn kr_orders_global_child_cancel_conflict_fails_closed() -> TestResult {
    let p1 = json!({"ordno":"0001001","orgordno":"0","expcode":"005930","qty":5,"cheqty":2,"ordrem":0,"price":72500,"cfmqty":0});
    let p2 = json!({"ordno":"0001002","orgordno":"0","expcode":"005930","qty":5,"cheqty":2,"ordrem":0,"price":72500,"cfmqty":0});
    let c1 = json!({"ordno":"0009901","orgordno":"0001001","expcode":"005930","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3});
    let c2 = json!({"ordno":"9901","orgordno":"1002","expcode":"005930","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3});
    let c_qty = json!({"ordno":"9901","orgordno":"1001","expcode":"005930","qty":2,"cheqty":0,"ordrem":0,"price":0,"cfmqty":2});
    let c_sym = json!({"ordno":"9901","orgordno":"1001","expcode":"000660","qty":3,"cheqty":0,"ordrem":0,"price":0,"cfmqty":3});
    let c_raw = set(c1.clone(), "ordtime", json!("090002"));
    let mut replies = vec![
        us_page_done(t0425_orders_page("", json!([p1, p2, c1, c2]))),
        us_page_cont(t0425_orders_page("0009901", json!([p1, c1])), "KR_CONF_P2"),
        us_page_done(t0425_orders_page("", json!([p2, c2]))),
        us_page_done(t0425_orders_page("", json!([p1, c1, c_qty]))),
        us_page_done(t0425_orders_page("", json!([p1, c1, c_sym]))),
        us_page_done(t0425_orders_page("", json!([p1, c1, c_raw]))),
        us_page_cont(t0425_orders_page("0009901", json!([p1, c1])), "KR_DEDUP_P2"),
        us_page_done(t0425_orders_page("", json!([p1, c1]))),
    ];
    replies.extend(kr_sum(json!([p1, p2, c1, c2])));
    let srv = MockLsServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk, q) = (runtime()?, fixed_clock()?, LsOrdersQuery::all());
    for _ in 0..5 {
        unk(
            &rt,
            &broker,
            &kr_scope(),
            &q,
            "ls_kr_child_cancel_global_conflict",
        )?;
    }
    let dedup = rt.block_on(broker.ls_orders(&kr_scope(), &q, &clk, deadline()?))?;
    assert!(matches!(
        dedup,
        Observed::Known(ref s) if s.pages_fetched == 2 && s.orders.len() == 2
        && s.orders.first().is_some_and(|o| o.order_id == "1001"
            && o.status == LsOrderLifecycleStatus::Cancelled && o.confirmed_cancelled.value() == "3")
    ));
    let mcp = McpServer::new(broker, static_policy(vec![ACCT_REF.to_owned()])?);
    sum_unk(&rt, &mcp, 31, "kr", "ls_kr_child_cancel_global_conflict")?;
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 11);
    assert_zero_write_calls(&seen);
    Ok(())
}

#[test]
fn kr_and_us_duplicate_conflicting_order_id_fails_closed() -> TestResult {
    let kr_open = json!({"ordno":"0001001","orgordno":"0","expcode":"005930","qty":5,"cheqty":0,"ordrem":5,"price":72500,"cfmqty":"0"});
    let kr_filled = json!({"ordno":"1001","orgordno":"0","expcode":"005930","qty":5,"cheqty":5,"ordrem":0,"price":72500,"cfmqty":"0"});
    let kr_cfm1 = set(kr_open.clone(), "cfmqty", json!("1"));
    let us_open = set(
        us_order_row("0007701", "0", "02", 5, 0, 5, 0),
        "CnfQty",
        json!("0"),
    );
    let us_filled = us_order_row("7701", "0", "02", 5, 5, 0, 0);
    let us_cnf1 = set(us_open.clone(), "CnfQty", json!("1"));
    let us_p = us_order_row("0007710", "0", "02", 5, 2, 0, 0);
    let us_ca = set(
        us_order_row("0007711", "7710", "08", 3, 0, 0, 3),
        "OrdTime",
        json!("093001"),
    );
    let us_cb = set(us_ca.clone(), "OrdTime", json!("093002"));
    let mut replies = vec![
        us_page_done(t0425_orders_page("", json!([kr_open, kr_filled]))),
        us_page_done(cosaq00102_us_orders("00136", json!([us_open, us_filled]))),
        us_page_done(t0425_orders_page("", json!([kr_open, kr_cfm1]))),
        us_page_done(cosaq00102_us_orders("00136", json!([us_open, us_cnf1]))),
        us_page_cont(t0425_orders_page("0001001", json!([kr_open])), "KR_DUP_P2"),
        us_page_done(t0425_orders_page("", json!([kr_open]))),
        us_page_cont(cosaq00102_us_orders("00136", json!([us_open])), "US_DUP_P2"),
        us_page_done(cosaq00102_us_orders("00136", json!([us_open]))),
        us_page_done(cosaq00102_us_orders("00136", json!([us_p, us_ca, us_cb]))),
    ];
    replies.extend(kr_sum(json!([kr_open, kr_filled])));
    replies.extend(us_sum(json!([us_open, us_filled])));
    replies.extend(kr_sum(json!([kr_open, kr_cfm1])));
    replies.extend(us_sum(json!([us_open, us_cnf1])));
    let srv = MockLsServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let (rt, clk, q) = (runtime()?, fixed_clock()?, LsOrdersQuery::all());
    for scope in [kr_scope(), us_scope(), kr_scope(), us_scope()] {
        unk(
            &rt,
            &broker,
            &scope,
            &q,
            "ls_duplicate_conflicting_order_id",
        )?;
    }
    for (scope, id) in [(kr_scope(), "1001"), (us_scope(), "7701")] {
        let dedup = rt.block_on(broker.ls_orders(&scope, &q, &clk, deadline()?))?;
        assert!(matches!(
            dedup,
            Observed::Known(ref s) if s.pages_fetched == 2 && s.orders.len() == 1
            && s.orders.first().is_some_and(|o| o.order_id == id && o.status == LsOrderLifecycleStatus::Open)
        ));
    }
    unk(
        &rt,
        &broker,
        &us_scope(),
        &q,
        "ls_us_order_conflicting_duplicate_cancel",
    )?;
    let mcp = McpServer::new(broker, static_policy(vec![ACCT_REF.to_owned()])?);
    for (id, mkt) in [(32, "kr"), (33, "us"), (34, "kr"), (35, "us")] {
        sum_unk(&rt, &mcp, id, mkt, "ls_duplicate_conflicting_order_id")?;
    }
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 21);
    assert_zero_write_calls(&seen);
    Ok(())
}
