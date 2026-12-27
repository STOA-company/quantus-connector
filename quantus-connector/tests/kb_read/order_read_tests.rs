use qb_types::Observed;
use quantus_connector::{Broker, BrokerConfig, KbOrderLifecycleStatus, Market, Mode, OrderSide};
use serde_json::json;

use crate::server::{
    clock, deadline, kb_ok, kr_cfg, runtime, scope, us_cfg, MockKbServer, TestResult,
};

#[test]
fn kr_orders_enforce_conservation_unknown_and_child_cancel_aggregation() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        // 1. KR order with broker-confirmed child cancel -> parent Cancelled, child Cancelled
        kb_ok(json!({
            "grid_cnt1": "2", "nxt_key": "",
            "Record1": [
                {
                    "ordr_no": "0008901", "stnd_is_no": "005930", "ordr_q": "5",
                    "tl_ccls_q": "2", "nccls_q": "0", "ordr_uprc": "70000", "ccls_uprc": "70000"
                },
                {
                    "ordr_no": "0008902", "orgn_ordr_no": "0008901", "stnd_is_no": "005930",
                    "ordr_q": "3", "cncl_q": "3", "tl_ccls_q": "0", "nccls_q": "0",
                    "ordr_st_nm": "취소확인", "rfsl_rsn_nm": "", "crct_q": "0"
                }
            ]
        })),
        // 2. KR quantity conservation violation: filled(3) + remaining(4) > quantity(5) -> Unknown
        kb_ok(json!({
            "grid_cnt1": "1", "nxt_key": "",
            "Record1": [{
                "ordr_no": "0008910", "stnd_is_no": "005930", "ordr_q": "5",
                "tl_ccls_q": "3", "nccls_q": "4", "ordr_uprc": "70000"
            }]
        })),
        // 3. KR unaccounted gap (no confirmed cancel): filled(1) + remaining(1) < quantity(5) -> status Unknown
        kb_ok(json!({
            "grid_cnt1": "1", "nxt_key": "",
            "Record1": [{
                "ordr_no": "0008911", "stnd_is_no": "005930", "ordr_q": "5",
                "tl_ccls_q": "1", "nccls_q": "1", "ordr_uprc": "70000"
            }]
        })),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin)))?;
    let kr_sc = scope(Market::Kr, Mode::Demo);

    let kr_cancelled = rt.block_on(broker.kb_orders(&kr_sc, Some("005930"), &clk, dl))?;
    assert!(matches!(
        kr_cancelled,
        Observed::Known(ref s)
            if s.orders.len() == 2
                && s.orders.first().is_some_and(|o| o.order_id == "0008901"
                    && o.confirmed_cancelled.value() == "3"
                    && o.status == KbOrderLifecycleStatus::Cancelled)
    ));
    assert_eq!(
        rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_ledger_quantities_inconsistent".to_owned()
        }
    );
    let kr_gap = rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?;
    assert!(matches!(
        kr_gap,
        Observed::Known(ref s)
            if s.orders.first().is_some_and(|o| o.order_id == "0008911"
                && o.confirmed_cancelled.value() == "0"
                && o.status == KbOrderLifecycleStatus::Unknown)
    ));
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 3);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn us_orders_enforce_conservation_unknown_and_child_cancel_aggregation() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        kb_ok(json!({
            "grid_cnt": "2", "nxt_key": "",
            "Record1": [
                {
                    "crncy_cd": "USD", "frex_ccd": "NAS", "shrt_is_cd": "AAPL",
                    "ordr_no": "00000123", "etc_trd_ccd": "02",
                    "frgn_ordr_q_p6": "4.000000", "ccls_q_p6": "1.000000", "nccls_q_p6": "0.000000",
                    "frgn_ordr_prc_p6": "190.500000", "frgn_ccls_prc_p6": "190.500000"
                },
                {
                    "crncy_cd": "USD", "frex_ccd": "NAS", "shrt_is_cd": "AAPL",
                    "ordr_no": "00000124", "orgn_ordr_no": "00000123", "etc_trd_ccd": "02",
                    "frgn_ordr_q_p6": "3.000000", "ccls_q_p6": "0.000000", "nccls_q_p6": "0.000000",
                    "ordr_st_nm": "취소확인", "dl_clsf_nm": "매수취소", "rfsl_rsn": ""
                }
            ]
        })),
        kb_ok(json!({
            "grid_cnt": "1", "nxt_key": "",
            "Record1": [{
                "crncy_cd": "USD", "frex_ccd": "NAS", "shrt_is_cd": "AAPL",
                "ordr_no": "00000125", "etc_trd_ccd": "01",
                "frgn_ordr_q_p6": "4.000000", "ccls_q_p6": "2.000000", "nccls_q_p6": "3.000000"
            }]
        })),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_cfg(&srv.origin)))?;
    let us_sc = scope(Market::Us, Mode::Demo);

    let us_cancelled = rt.block_on(broker.kb_orders(&us_sc, Some("AAPL"), &clk, dl))?;
    assert!(matches!(
        us_cancelled,
        Observed::Known(ref s)
            if s.orders.len() == 2
                && s.orders.first().is_some_and(|o| o.order_id == "00000123"
                    && o.side == Some(OrderSide::Buy)
                    && o.confirmed_cancelled.value() == "3"
                    && o.status == KbOrderLifecycleStatus::Cancelled)
    ));
    assert_eq!(
        rt.block_on(broker.kb_orders(&us_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_ledger_quantities_inconsistent".to_owned()
        }
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn orders_pagination_max_pages_cap_and_duplicate_order_no_fail_closed() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        kb_ok(json!({"grid_cnt1": "0", "nxt_key": "p2", "Record1": []})),
        kb_ok(json!({"grid_cnt1": "0", "nxt_key": "p3", "Record1": []})),
        kb_ok(json!({
            "grid_cnt1": "1", "nxt_key": "p2",
            "Record1": [{
                "ordr_no": "0008901", "stnd_is_no": "005930", "ordr_q": "1",
                "tl_ccls_q": "0", "nccls_q": "1"
            }]
        })),
        kb_ok(json!({
            "grid_cnt1": "1", "nxt_key": "",
            "Record1": [{
                "ordr_no": "0008901", "stnd_is_no": "005930", "ordr_q": "1",
                "tl_ccls_q": "0", "nccls_q": "1"
            }]
        })),
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin).with_max_pages(2)))?;
    let kr_sc = scope(Market::Kr, Mode::Demo);

    assert_eq!(
        rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "page_limit_exceeded".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kb_orders(&kr_sc, None, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_orders_duplicate_order_no".to_owned()
        }
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}
