use qb_types::Observed;
use quantus_connector::{Broker, BrokerConfig, KbOrderLifecycleStatus, Market, Mode};
use serde_json::{json, Value};

use crate::{
    order_fixtures::{
        build_mcp, call_mcp_tool, kr_balance_and_pos_replies, kr_matrix_payload, kr_row, ptr,
        single_order_payload, unknown_nonzero_replies, us_balance_and_pos_replies,
        us_matrix_payload, us_row, with_raw_field,
    },
    server::{clock, deadline, kb_ok, kr_cfg, runtime, scope, us_cfg, MockKbServer, TestResult},
};

fn assert_matrix_statuses(
    orders: &[quantus_connector::KbOrderRow],
    prefix: &str,
) -> Result<(), String> {
    use KbOrderLifecycleStatus::{Cancelled, Filled, Open, Partial, Rejected, Unknown};
    let expected = [
        (format!("{prefix}01"), Open, "0"),
        (format!("{prefix}02"), Partial, "0"),
        (format!("{prefix}03"), Partial, "3"),
        (format!("{prefix}04"), Cancelled, "3"),
        (format!("{prefix}05"), Filled, "0"),
        (format!("{prefix}06"), Cancelled, "3"),
        (format!("{prefix}07"), Cancelled, "3"),
        (format!("{prefix}08"), Rejected, "0"),
        (format!("{prefix}09"), Rejected, "0"),
        (format!("{prefix}10"), Rejected, "0"),
        (format!("{prefix}11"), Unknown, "0"),
        (format!("{prefix}12"), Partial, "0"),
        (format!("{prefix}13"), Unknown, "0"),
    ];
    assert_eq!(orders.len(), expected.len());
    for (row, (id, st, cncl)) in orders.iter().zip(expected.iter()) {
        assert_eq!(row.order_id, *id);
        assert_eq!(row.status, *st, "status mismatch for {id}");
        assert_eq!(row.confirmed_cancelled.value(), *cncl);
    }
    assert_eq!(Rejected.as_wire_str(), "rejected");
    assert!(Rejected.is_terminal());
    assert!(!Unknown.is_terminal());
    Ok(())
}

fn extract_open_order_ids(summary: &Value) -> Result<Vec<String>, String> {
    assert_eq!(
        ptr(summary, "/result/structuredContent/open_orders/status")?,
        "ok"
    );
    Ok(ptr(summary, "/result/structuredContent/open_orders/items")?
        .as_array()
        .ok_or("open_orders.items not array")?
        .iter()
        .filter_map(|v| v.get("order_id").and_then(Value::as_str).map(str::to_owned))
        .collect())
}

#[test]
fn kr_and_us_rejected_zero_remaining_unknown_and_lifecycle_mcp_filter() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let mut replies = vec![kb_ok(kr_matrix_payload())];
    replies.extend(kr_balance_and_pos_replies());
    replies.push(kb_ok(kr_matrix_payload()));
    replies.push(kb_ok(us_matrix_payload()));
    replies.extend(us_balance_and_pos_replies());
    replies.push(kb_ok(us_matrix_payload()));

    let srv = MockKbServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_cfg(&srv.origin)))?;
    let server = build_mcp(us_cfg(&srv.origin))?;

    let Observed::Known(kr_snap) =
        rt.block_on(broker.kb_orders(&scope(Market::Kr, Mode::Demo), None, &clk, dl))?
    else {
        return Err("expected Known KR snapshot".into());
    };
    assert_matrix_statuses(&kr_snap.orders, "00090")?;
    let kr_summary = call_mcp_tool(&rt, &server, &clk, dl, "get_portfolio_summary", "kr")?;
    assert_eq!(
        extract_open_order_ids(&kr_summary)?,
        vec!["0009001", "0009002", "0009003", "0009012"]
    );

    let Observed::Known(us_snap) =
        rt.block_on(broker.kb_orders(&scope(Market::Us, Mode::Demo), None, &clk, dl))?
    else {
        return Err("expected Known US snapshot".into());
    };
    assert_matrix_statuses(&us_snap.orders, "000010")?;
    let us_summary = call_mcp_tool(&rt, &server, &clk, dl, "get_portfolio_summary", "us")?;
    assert_eq!(
        extract_open_order_ids(&us_summary)?,
        vec!["00001001", "00001002", "00001003", "00001012"]
    );

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 10);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn mcp_portfolio_summary_fails_closed_on_unknown_order_with_nonzero_remaining() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(unknown_nonzero_replies())?;
    let kr_server = build_mcp(kr_cfg(&srv.origin))?;
    let us_server = build_mcp(us_cfg(&srv.origin))?;
    let expected = json!({ "status": "unknown", "reason": "kb_open_orders_status_unknown" });

    for _ in 0..2 {
        let s = call_mcp_tool(&rt, &kr_server, &clk, dl, "get_portfolio_summary", "kr")?;
        assert_eq!(ptr(&s, "/result/structuredContent/open_orders")?, &expected);
    }
    for _ in 0..2 {
        let s = call_mcp_tool(&rt, &us_server, &clk, dl, "get_portfolio_summary", "us")?;
        assert_eq!(ptr(&s, "/result/structuredContent/open_orders")?, &expected);
    }

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 16);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

fn build_non_string_text_replies() -> (Vec<crate::server::MockReply>, Vec<(Market, &'static str)>) {
    let bad_values = [
        json!(false),
        json!(0),
        json!([]),
        json!({}),
        json!("거부\n"),
        json!("거부\u{0085}"),
    ];
    let kr_cases = [
        ("rfsl_rsn_nm", "kb_ssqm2341_invalid_rfsl_rsn_nm"),
        ("ordr_st_nm", "kb_ssqm2341_invalid_ordr_st_nm"),
        ("crct_cncl_nm", "kb_ssqm2341_invalid_crct_cncl_nm"),
    ];
    let us_cases = [
        ("rfsl_rsn", "kb_spqm2204_invalid_rfsl_rsn"),
        ("ordr_st_nm", "kb_spqm2204_invalid_ordr_st_nm"),
        ("dl_clsf_nm", "kb_spqm2204_invalid_dl_clsf_nm"),
    ];
    let mut replies = Vec::new();
    let mut plan = Vec::new();
    let mut push_case = |market: Market, row: Value, reason: &'static str| {
        let body = single_order_payload(market, row);
        replies.push(kb_ok(body.clone()));
        replies.push(kb_ok(body.clone()));
        if market == Market::Kr {
            replies.extend(kr_balance_and_pos_replies());
        } else {
            replies.extend(us_balance_and_pos_replies());
        }
        replies.push(kb_ok(body));
        plan.push((market, reason));
    };
    for (field, reason) in kr_cases {
        for raw in &bad_values {
            let row = with_raw_field(kr_row("0009201", "4", "0", "0", &[]), field, raw.clone());
            push_case(Market::Kr, row, reason);
        }
    }
    for (field, reason) in us_cases {
        for raw in &bad_values {
            let row = with_raw_field(
                us_row("00001201", "4.000000", "0.000000", "0.000000", &[]),
                field,
                raw.clone(),
            );
            push_case(Market::Us, row, reason);
        }
    }
    // Non-short-circuit check: valid rfsl_rsn_nm + non-string ordr_st_nm still fails closed.
    let kr_mixed = with_raw_field(
        kr_row("0009208", "4", "0", "0", &[("rfsl_rsn_nm", "증거금 부족")]),
        "ordr_st_nm",
        json!(false),
    );
    push_case(Market::Kr, kr_mixed, "kb_ssqm2341_invalid_ordr_st_nm");
    for raw in [Value::Null, json!("   ")] {
        let kr_null = with_raw_field(
            kr_row("0009209", "4", "0", "0", &[]),
            "rfsl_rsn_nm",
            raw.clone(),
        );
        let us_null = with_raw_field(
            us_row("00001209", "4.000000", "0.000000", "0.000000", &[]),
            "rfsl_rsn",
            raw,
        );
        replies.push(kb_ok(single_order_payload(Market::Kr, kr_null)));
        replies.push(kb_ok(single_order_payload(Market::Us, us_null)));
    }
    (replies, plan)
}

#[test]
fn non_string_and_control_text_fields_fail_closed_across_broker_and_mcp() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let (replies, plan) = build_non_string_text_replies();
    let srv = MockKbServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_cfg(&srv.origin)))?;
    let server = build_mcp(us_cfg(&srv.origin))?;

    for (market, expected_reason) in plan {
        let m_str = if market == Market::Kr { "kr" } else { "us" };
        assert_eq!(
            rt.block_on(broker.kb_orders(&scope(market, Mode::Demo), None, &clk, dl))?,
            Observed::Unknown {
                reason: expected_reason.to_owned()
            }
        );
        let listed = call_mcp_tool(&rt, &server, &clk, dl, "list_orders", m_str)?;
        assert_eq!(ptr(&listed, "/result/structuredContent/status")?, "unknown");
        assert_eq!(
            ptr(&listed, "/result/structuredContent/reason")?,
            expected_reason
        );
        assert!(!listed.to_string().contains("rejected"));
        let summary = call_mcp_tool(&rt, &server, &clk, dl, "get_portfolio_summary", m_str)?;
        assert_eq!(
            ptr(&summary, "/result/structuredContent/open_orders")?,
            &json!({ "status": "unknown", "reason": expected_reason })
        );
        assert!(!summary.to_string().contains("rejected"));
    }
    for _ in 0..2 {
        for market in [Market::Kr, Market::Us] {
            let Observed::Known(snap) =
                rt.block_on(broker.kb_orders(&scope(market, Mode::Demo), None, &clk, dl))?
            else {
                return Err("expected Known snapshot for null/blank rfsl".into());
            };
            assert_eq!(
                snap.orders.first().map(|o| o.status),
                Some(KbOrderLifecycleStatus::Unknown)
            );
        }
    }

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 37 * 6 + 4);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

fn kr_cancel_fallback_replies(blocked_values: &[Value]) -> Vec<crate::server::MockReply> {
    let parent = kr_row("0009301", "5", "0", "2", &[]);
    let base_child = kr_row(
        "0009302",
        "3",
        "0",
        "0",
        &[
            ("orgn_ordr_no", "0009301"),
            ("cncl_q", "3"),
            ("crct_cncl_nm", "취소확인"),
            ("rfsl_rsn_nm", ""),
            ("crct_q", "0"),
        ],
    );
    let pair = |child: Value| json!({ "grid_cnt1": "2", "nxt_key": "", "Record1": [parent.clone(), child] });
    let mut replies = Vec::new();
    for raw in blocked_values {
        let body = pair(with_raw_field(
            base_child.clone(),
            "ordr_st_nm",
            raw.clone(),
        ));
        replies.push(kb_ok(body.clone()));
        replies.extend(kr_balance_and_pos_replies());
        replies.push(kb_ok(body));
    }
    let absent_key_body = pair(base_child);
    replies.push(kb_ok(absent_key_body.clone()));
    replies.extend(kr_balance_and_pos_replies());
    replies.push(kb_ok(absent_key_body));
    replies
}

#[test]
fn kr_cancel_does_not_fallback_when_ordr_st_nm_key_is_present_blank_or_null() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let blocked_values = [json!(""), json!("   "), Value::Null];
    let srv = MockKbServer::start(kr_cancel_fallback_replies(&blocked_values))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin)))?;
    let server = build_mcp(kr_cfg(&srv.origin))?;
    let expected_unknown =
        json!({ "status": "unknown", "reason": "kb_open_orders_status_unknown" });

    for raw in &blocked_values {
        let Observed::Known(snap) =
            rt.block_on(broker.kb_orders(&scope(Market::Kr, Mode::Demo), None, &clk, dl))?
        else {
            return Err(format!("expected Known KR snapshot for ordr_st_nm={raw}").into());
        };
        let [parent_row, child_row] = snap.orders.as_slice() else {
            return Err(format!("expected 2 KR orders, got {}", snap.orders.len()).into());
        };
        assert_eq!(parent_row.order_id, "0009301");
        assert_eq!(
            parent_row.status,
            KbOrderLifecycleStatus::Unknown,
            "parent must not become Partial when ordr_st_nm={raw}"
        );
        assert_eq!(parent_row.confirmed_cancelled.value(), "0");
        assert_eq!(child_row.order_id, "0009302");
        assert_eq!(child_row.status, KbOrderLifecycleStatus::Unknown);
        assert_eq!(child_row.confirmed_cancelled.value(), "0");

        let summary = call_mcp_tool(&rt, &server, &clk, dl, "get_portfolio_summary", "kr")?;
        assert_eq!(
            ptr(&summary, "/result/structuredContent/open_orders")?,
            &expected_unknown
        );
    }

    let Observed::Known(snap) =
        rt.block_on(broker.kb_orders(&scope(Market::Kr, Mode::Demo), None, &clk, dl))?
    else {
        return Err("expected Known KR snapshot when ordr_st_nm key is absent".into());
    };
    let [parent_row, child_row] = snap.orders.as_slice() else {
        return Err(format!("expected 2 KR orders, got {}", snap.orders.len()).into());
    };
    assert_eq!(parent_row.order_id, "0009301");
    assert_eq!(parent_row.status, KbOrderLifecycleStatus::Partial);
    assert_eq!(parent_row.confirmed_cancelled.value(), "3");
    assert_eq!(child_row.order_id, "0009302");
    assert_eq!(child_row.status, KbOrderLifecycleStatus::Cancelled);
    assert_eq!(child_row.confirmed_cancelled.value(), "3");

    let summary = call_mcp_tool(&rt, &server, &clk, dl, "get_portfolio_summary", "kr")?;
    assert_eq!(extract_open_order_ids(&summary)?, vec!["0009301"]);

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 20);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}
