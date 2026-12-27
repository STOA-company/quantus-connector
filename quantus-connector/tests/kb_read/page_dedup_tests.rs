use qb_types::{Currency, Money, Observed};
use quantus_connector::{Broker, BrokerConfig, Market, Mode};
use rust_decimal::Decimal;
use serde_json::json;

use crate::server::{
    clock, deadline, kb_ok, kr_cfg, runtime, scope, us_cfg, MockKbServer, TestResult,
};

#[test]
fn spqm2226_us_positions_deduplicates_identical_and_rejects_conflicting_same_page_rows(
) -> TestResult {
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

    let srv = MockKbServer::start(vec![
        // 1. Same page contains 2 verbatim-identical rows -> reflected only once.
        kb_ok(json!({
            "grid_cnt2": "2", "nxt_key": "",
            "Record2": [us_row.clone(), us_row.clone()]
        })),
        // 2. Same page contains 2 rows with same KB_US_ROW_KEY but conflicting qty -> fail closed.
        kb_ok(json!({
            "grid_cnt2": "2", "nxt_key": "",
            "Record2": [us_row, us_row_conflict]
        })),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_cfg(&srv.origin)))?;
    let sc = scope(Market::Us, Mode::Demo);

    let expected_mv = Money::parse("401", Currency::new("USD")?)?;
    let deduped = rt.block_on(broker.kb_positions(&sc, &clk, dl))?;
    assert!(matches!(
        deduped,
        Observed::Known(ref s)
            if s.positions.len() == 1
                && s.positions.first().is_some_and(|p| p.symbol == "TSLA"
                    && p.quantity.value() == "2"
                    && p.sellable.value() == "2"
                    && p.market_value == expected_mv)
    ));

    let conflict = rt.block_on(broker.kb_positions(&sc, &clk, dl))?;
    assert_eq!(
        conflict,
        Observed::Unknown {
            reason: "kb_us_positions_page_row_conflict".to_owned()
        }
    );

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn ssqm1801_kr_sellable_deduplicates_identical_and_rejects_conflicting_same_page_rows() -> TestResult
{
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let ssqm2952_truncated = json!({"grid_cnt1": "0", "tl_data_cnt": "2", "Record1": []});
    let row_same = json!({"is_no": "A005930", "is_nm": "삼성전자", "ordr_psbl_q": "5"});
    let row_diff = json!({"is_no": "A005930", "is_nm": "삼성전자", "ordr_psbl_q": "9"});

    let srv = MockKbServer::start(vec![
        // 1. SSQM2952 truncated -> SSQM1801 single page with 2 verbatim-identical rows -> 5 (not 10).
        kb_ok(ssqm2952_truncated.clone()),
        kb_ok(json!({
            "grid_cnt1": "2", "nxt_key": "",
            "Record1": [row_same.clone(), row_same.clone()]
        })),
        // 2. SSQM2952 truncated -> SSQM1801 single page with same is_no but conflicting qty -> Unknown.
        kb_ok(ssqm2952_truncated),
        kb_ok(json!({
            "grid_cnt1": "2", "nxt_key": "",
            "Record1": [row_same, row_diff]
        })),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin)))?;
    let sc = scope(Market::Kr, Mode::Demo);

    let sellable = rt.block_on(broker.kb_sellable_quantity(&sc, "005930", &clk, dl))?;
    assert_eq!(sellable, Observed::Known(Decimal::from(5)));

    let conflict = rt.block_on(broker.kb_sellable_quantity(&sc, "005930", &clk, dl))?;
    assert_eq!(
        conflict,
        Observed::Unknown {
            reason: "kb_kr_sellable_page_row_conflict".to_owned()
        }
    );

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}
