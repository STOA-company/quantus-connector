use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, KiwoomOrderLifecycleStatus, KiwoomOrderType, Market, Mode, OrderSide,
    KIWOOM_MAX_PAGES,
};
use serde_json::json;

use crate::server::{
    clock_at, deadline, json_reply, mock_config, runtime, scope, KiwoomLoopbackServer, MockReply,
    TestResult, FRESH_UNIX_SECS,
};

fn kr_pos_page(stk_cd: &str, qty: &str, sellable: &str, cur_prc: &str) -> serde_json::Value {
    json!({
        "return_code": 0, "return_msg": "조회가 완료되었습니다",
        "acnt_evlt_remn_indv_tot": [{
            "stk_cd": stk_cd, "stk_nm": "삼성전자",
            "pur_pric": "-000000059000", "cur_prc": cur_prc,
            "rmnd_qty": qty, "trde_able_qty": sellable, "evlt_amt": "+00000000177000"
        }]
    })
}

fn list_contract_replies() -> Result<Vec<MockReply>, Box<dyn std::error::Error>> {
    let kr_p1 = kr_pos_page(
        "A005930",
        "+00000000000003",
        "+00000000000002",
        "+000000059000",
    );
    let kr_p2 = kr_pos_page(
        "A000660",
        "000000000000002",
        "000000000000002",
        "000000180000",
    );
    let us_pos_ok = json!({
        "return_code": 0,
        "result_list": [{
            "crnc_code": "USD", "stk_cd": "AAPL", "frgn_stk_nm": "애플",
            "poss_qty": "000000000010", "sell_alowq": "000000000010",
            "frgn_stk_book_uv": "282.1603", "now_pric": "-275.2400", "evlt_amt": "2752.4000"
        }]
    });
    let us_pos_bad_ccy = json!({
        "return_code": 0,
        "result_list": [{
            "crnc_code": "HKD", "stk_cd": "AAPL", "frgn_stk_nm": "애플",
            "poss_qty": "1", "sell_alowq": "1",
            "frgn_stk_book_uv": "10", "now_pric": "10", "evlt_amt": "10"
        }]
    });
    let kr_open = json!({
        "return_code": 0,
        "oso": [{
            "ord_no": "0000069", "stk_cd": "005930", "stk_nm": "삼성전자",
            "ord_qty": "3", "ord_pric": "+70000", "oso_qty": "1",
            "cntr_tot_amt": "140100", "orig_ord_no": "0000000",
            "io_tp_nm": "+매수", "trde_tp": "보통", "cntr_qty": "2"
        }]
    });
    let us_open = json!({
        "return_code": 0,
        "result_list": [
            {
                "ord_cntr_tp": "10", "ord_no": "000000282", "crnc_code": "USD",
                "stk_cd": "NVDA", "slby_tp": "2", "frgn_trde_tp": "00",
                "ord_qty": "5", "cntr_qty": "0", "ord_remnq": "5",
                "mdfy_qty": "0", "cncl_qty": "0", "ord_uv": "200.0000", "cntr_uv": "0.0000"
            },
            {
                "ord_cntr_tp": "20", "ord_no": "000000283", "crnc_code": "USD",
                "stk_cd": "NVDA", "slby_tp": "2", "frgn_trde_tp": "00",
                "ord_qty": "1", "cntr_qty": "1", "ord_remnq": "0",
                "mdfy_qty": "0", "cncl_qty": "0", "ord_uv": "200.0000", "cntr_uv": "200.0000"
            }
        ]
    });
    Ok(vec![
        json_reply(200, &kr_p1, "Cont-Yn: Y\r\nNext-Key: KEY1\r\n")?,
        json_reply(200, &kr_p2, "CONT-YN: N\r\n")?,
        json_reply(200, &us_pos_ok, "cont-yn: N\r\n")?,
        json_reply(200, &us_pos_bad_ccy, "cont-yn: N\r\n")?,
        json_reply(200, &kr_open, "cont-yn: N\r\n")?,
        json_reply(200, &us_open, "cont-yn: N\r\n")?,
    ])
}

#[test]
fn positions_and_open_orders_join_pages_and_validate_kr_us_contracts() -> TestResult {
    let server = KiwoomLoopbackServer::start(list_contract_replies()?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_kiwoom(mock_config(&server.origin, None)))?;
    let rt = runtime()?;
    let clock = clock_at(FRESH_UNIX_SECS)?;
    let kr_sc = scope(Market::Kr, Mode::Paper);
    let us_sc = scope(Market::Us, Mode::Paper);

    let Observed::Known(kr_pos) =
        rt.block_on(broker.kiwoom_positions(&kr_sc, None, &clock, deadline()?))?
    else {
        return Err("expected KR positions".into());
    };
    assert_eq!((kr_pos.pages_fetched, kr_pos.positions.len()), (2, 2));
    let first = kr_pos.positions.first().ok_or("missing first pos")?;
    assert_eq!(first.symbol, "005930");
    assert_eq!(first.quantity, Qty::parse("3")?);
    assert_eq!(first.sellable, Qty::parse("2")?);
    assert_eq!(first.market_value.amount(), "177000");
    assert_eq!(
        first.average_price,
        Price::parse("59000", Currency::new("KRW")?)?
    );

    let Observed::Known(us_pos) =
        rt.block_on(broker.kiwoom_positions(&us_sc, None, &clock, deadline()?))?
    else {
        return Err("expected US positions".into());
    };
    assert_eq!(us_pos.positions.len(), 1);
    assert_eq!(
        rt.block_on(broker.kiwoom_positions(&us_sc, None, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_us_position_non_usd".to_owned()
        }
    );

    let Observed::Known(kr_ord) =
        rt.block_on(broker.kiwoom_open_orders(&kr_sc, Some("005930"), &clock, deadline()?))?
    else {
        return Err("expected KR open orders".into());
    };
    let ord = kr_ord.orders.first().ok_or("missing open order")?;
    assert_eq!(
        (ord.order_id.as_str(), ord.side, ord.order_type, ord.status),
        (
            "0000069",
            Some(OrderSide::Buy),
            Some(KiwoomOrderType::Limit),
            KiwoomOrderLifecycleStatus::Partial,
        )
    );
    assert_eq!(
        ord.fill_price,
        Some(Price::parse("70050", Currency::new("KRW")?)?)
    );

    let Observed::Known(us_ord) =
        rt.block_on(broker.kiwoom_open_orders(&us_sc, Some("NVDA"), &clock, deadline()?))?
    else {
        return Err("expected US open orders".into());
    };
    assert_eq!(us_ord.orders.len(), 1);
    assert_eq!(
        us_ord.orders.first().map(|o| &o.remaining),
        Some(&Qty::parse("5")?)
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 6);
    assert_eq!(seen.get(1).and_then(|r| r.header("cont-yn")), Some("Y"));
    assert_eq!(seen.get(1).and_then(|r| r.header("next-key")), Some("KEY1"));
    Ok(())
}

#[test]
fn pagination_rejects_missing_cont_yn_empty_key_cycle_and_over_20_pages() -> TestResult {
    let page = kr_pos_page("A005930", "1", "1", "59000");
    let mut replies = vec![
        json_reply(200, &page, "")?,
        json_reply(200, &page, "cont-yn: Y\r\n")?,
        json_reply(200, &page, "cont-yn: Y\r\nnext-key: LOOP\r\n")?,
        json_reply(200, &page, "cont-yn: Y\r\nnext-key: LOOP\r\n")?,
    ];
    for idx in 0..(KIWOOM_MAX_PAGES + 3) {
        replies.push(json_reply(
            200,
            &page,
            &format!("cont-yn: Y\r\nnext-key: PAGE{idx}\r\n"),
        )?);
    }
    let server = KiwoomLoopbackServer::start(replies)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_kiwoom(mock_config(&server.origin, None)))?;
    let rt = runtime()?;
    let clock = clock_at(FRESH_UNIX_SECS)?;
    let kr_sc = scope(Market::Kr, Mode::Paper);

    for expected in [
        "kiwoom_missing_cont_yn",
        "kiwoom_missing_next_key",
        "page_cursor_cycle",
        "page_limit_exceeded",
    ] {
        assert_eq!(
            rt.block_on(broker.kiwoom_positions(&kr_sc, None, &clock, deadline()?))?,
            Observed::Unknown {
                reason: expected.to_owned()
            }
        );
    }
    assert_eq!(server.finish()?.len(), 4 + KIWOOM_MAX_PAGES);
    Ok(())
}
