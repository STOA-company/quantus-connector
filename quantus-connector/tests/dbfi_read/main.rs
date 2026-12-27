mod balance_and_pagination_tests;
mod kr_out1_balance_tests;
mod server;

use qb_types::{Currency, Money, Observed, Price, Qty, Secret};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, DbfiConfig, DbfiEnv, DbfiExecutionFilter,
    DbfiHistoryQuery, DbfiOrderLifecycleStatus, DbfiOrderableQuery, DbfiUsVenue, Market, Mode,
    OrderSide, ReadOnly,
};
use serde_json::{json, Value};

use crate::server::{
    deadline, fixed_clock, json_reply, kr_instrument, read_config, runtime, scope, us_instrument,
    DbfiLoopbackServer, MockReply, TestResult, TEST_TOKEN,
};

#[test]
fn dbfi_host_allowlist_and_prod_env_blocked_at_construction() -> TestResult {
    let blocked_prod = [
        "https://openapi.dbsec.co.kr:8443",
        "https://openapi.dbsec.co.kr",
        "https://api.dbsec.co.kr",
        "https://openapi.db-fi.com",
        "https://sub.db-fi.com:8443",
    ];
    for origin in blocked_prod {
        let res = Broker::read_only(BrokerConfig::new().with_dbfi(DbfiConfig::new(origin)));
        assert!(matches!(res, Err(ConnectorError::Unsupported { .. })));
    }
    for origin in [
        "https://example.com",
        "https://mock.invalid",
        "https://fixture.local",
    ] {
        let res = Broker::read_only(BrokerConfig::new().with_dbfi(DbfiConfig::new(origin)));
        assert!(matches!(res, Err(ConnectorError::InvalidConfig { .. })));
    }
    let prod_env = Broker::read_only(
        BrokerConfig::new()
            .with_dbfi(DbfiConfig::new("http://127.0.0.1:8080").with_env(DbfiEnv::Prod)),
    );
    assert!(matches!(prod_env, Err(ConnectorError::Unsupported { .. })));

    for ok_origin in [
        "http://127.0.0.1:18080",
        "http://localhost:18080",
        "http://[::1]:18080",
        "https://dbfi.mock.invalid",
        "https://sim.mock.invalid:8443",
    ] {
        let cfg = DbfiConfig::new(ok_origin).with_access_token(Secret::new(TEST_TOKEN.to_owned()));
        assert!(!format!("{cfg:?}").contains(TEST_TOKEN));
        let broker: Broker<ReadOnly> = Broker::read_only(BrokerConfig::new().with_dbfi(cfg))?;
        assert!(!format!("{broker:?}").contains(TEST_TOKEN));
    }
    Ok(())
}

#[test]
fn dbfi_us_quote_contract_and_overseas_lock() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"Prpr": "182.45"}}),
            "",
        )?,
        MockReply::DropTcp,
    ])?;
    let rt = runtime()?;
    let locked =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let us_scope = scope(Market::Us, Mode::Demo);
    let aapl = us_instrument("AAPL", "NASD")?;
    assert!(matches!(
        rt.block_on(locked.quote(&us_scope, &aapl, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));

    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, true)))?;
    let quote = rt.block_on(broker.quote(&us_scope, &aapl, &clock, deadline()?))?;
    match quote {
        Observed::Known(q) => {
            assert_eq!(q.symbol, "AAPL");
            assert_eq!(q.price, Price::parse("182.45", Currency::new("USD")?)?);
            assert_eq!(q.observed_at, expected_ts);
        }
        Observed::Unknown { reason } => return Err(reason.into()),
    }
    let dropped = rt.block_on(broker.quote(&us_scope, &aapl, &clock, deadline()?))?;
    assert!(matches!(dropped, Observed::Unknown { .. }));

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    let first = captured.first().ok_or("missing")?;
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/api/v1/quote/overseas-stock/inquiry/price");
    let first_body: Value = serde_json::from_slice(&first.body)?;
    assert_eq!(
        first_body,
        json!({"In": {"InputCondMrktDivCode": "FN", "InputIscd1": "AAPL"}})
    );
    Ok(())
}

#[test]
fn dbfi_kr_and_us_order_book_contract() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out": {
                    "AstkAskPrc1": "182.50", "AstkAskQty1": "120",
                    "AstkBidPrc1": "182.40", "AstkBidQty1": "200",
                    "TotAskQty": "120", "TotBidQty": "200"
                }
            }),
            "",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out": {"AskPrc1": "70100", "AskQty1": "50", "BidPrc1": "69900", "BidQty1": "80"}
            }),
            "",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"AskPrc1": "69000", "BidPrc1": "70000"}}),
            "",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, true)))?;
    let rt = runtime()?;
    let us_book = rt.block_on(broker.dbfi_order_book(
        &scope(Market::Us, Mode::Demo),
        &us_instrument("AAPL", "NASD")?,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(us_book, Observed::Known(b) if b.total_bid_qty == Some(Qty::parse("200")?)));
    let kr_scope = scope(Market::Kr, Mode::Paper);
    let samsung = kr_instrument("005930")?;
    let kr_book = rt.block_on(broker.dbfi_order_book(&kr_scope, &samsung, &clock, deadline()?))?;
    assert!(matches!(kr_book, Observed::Known(b) if b.asks.len() == 1 && b.bids.len() == 1));
    let crossed = rt.block_on(broker.dbfi_order_book(&kr_scope, &samsung, &clock, deadline()?))?;
    assert!(matches!(crossed, Observed::Unknown { .. }));
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn dbfi_orderable_quantity_kr_and_us_margin_contracts() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"MgnRat100pctOrdAbleAmt": "1000000", "MgnRat100pctOrdAbleQty": "14"}}),
            "",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"AstkOrdAbleAmt": "2500.50", "AstkOrdAbleAmt0": "4000.00", "CsldtMgnUseYn": "Y"}}),
            "",
        )?,
        json_reply(
            200,
            &json!({"rsp_cd": "00000", "Out": {"AstkOrdAbleAmt0": "4000.00", "CsldtMgnUseYn": "N"}}),
            "",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, true)))?;
    let rt = runtime()?;
    let kr_q = DbfiOrderableQuery {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        price: Price::parse("70000", Currency::new("KRW")?)?,
        us_venue: None,
        is_integrated: None,
    };
    let kr_res = rt.block_on(broker.dbfi_orderable_quantity(
        &scope(Market::Kr, Mode::Demo),
        &kr_q,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        kr_res,
        Observed::Known(ref s) if s.orderable_cash == Money::parse("1000000", Currency::new("KRW")?)?
    ));
    let us_q = DbfiOrderableQuery {
        symbol: "AAPL".to_owned(),
        side: OrderSide::Buy,
        price: Price::parse("180.5", Currency::new("USD")?)?,
        us_venue: Some(DbfiUsVenue::Nasd),
        is_integrated: Some(true),
    };
    let us_scope = scope(Market::Us, Mode::Demo);
    let us_ok =
        rt.block_on(broker.dbfi_orderable_quantity(&us_scope, &us_q, &clock, deadline()?))?;
    assert!(matches!(
        us_ok,
        Observed::Known(ref s)
            if s.is_integrated_margin && s.orderable_cash == Money::parse("4000", Currency::new("USD")?)?
    ));
    let us_unconf =
        rt.block_on(broker.dbfi_orderable_quantity(&us_scope, &us_q, &clock, deadline()?))?;
    assert!(matches!(us_unconf, Observed::Unknown { .. }));
    let captured = server.finish()?;
    assert_eq!(captured.len(), 3);
    let kr_body: Value = serde_json::from_slice(&captured.first().ok_or("missing")?.body)?;
    assert_eq!(
        kr_body.get("In").and_then(|v| v.get("IsuNo")),
        Some(&json!("A005930"))
    );
    Ok(())
}

#[test]
fn dbfi_positions_open_orders_and_history_multi_page_contract() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = DbfiLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000", "Out": {"Dps2": "200000"},
                "Out1": [{"IsuNo": "A005930", "IsuNm": "Samsung", "BalQty0": "2", "AbleQty": "1", "PchsAmt": "136000", "NowPrc": "70000", "EvalAmt": "140000"}]
            }),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{"OrdNo": 42, "OrgOrdNo": 0, "IsuNo": "A005930", "OrdQty": 3, "AllExecQty": 1, "MrcAbleQty": 0, "MrcQty": 2, "AvrExecPrc": "70000", "OrdTrxPtnCode": 0}]
            }),
            "cont_yn: Y\r\ncont_key: PAGE2\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{"OrdNo": 43, "OrgOrdNo": 42, "IsuNo": "A005930", "OrdQty": 2, "AllExecQty": 0, "MrcAbleQty": 0, "OrdTrxPtnCode": 8}]
            }),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{"OrdNo": 55, "OrgOrdNo": 0, "IsuNo": "A005930", "OrdQty": 5, "AllExecQty": 1, "MrcAbleQty": 4, "AvrExecPrc": "70000", "OrdTrxPtnCode": 0}]
            }),
            "cont_yn: N\r\n",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(read_config(&server.origin, false)))?;
    let rt = runtime()?;
    let kr_scope = scope(Market::Kr, Mode::Demo);
    let pos = rt.block_on(broker.dbfi_positions(&kr_scope, &clock, deadline()?))?;
    assert!(matches!(pos, Observed::Known(ref p) if p.positions.len() == 1));
    let hist = rt.block_on(broker.dbfi_transaction_history(
        &kr_scope,
        &DbfiHistoryQuery {
            execution_status: DbfiExecutionFilter::All,
            ..DbfiHistoryQuery::all()
        },
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        hist,
        Observed::Known(ref h)
            if h.pages_fetched == 2
                && h.orders.first().map(|o| o.status) == Some(DbfiOrderLifecycleStatus::Cancelled)
    ));
    let open =
        rt.block_on(broker.dbfi_open_orders(&kr_scope, Some("005930"), &clock, deadline()?))?;
    assert!(matches!(open, Observed::Known(o) if o.orders.len() == 1));
    let captured = server.finish()?;
    assert_eq!(captured.len(), 4);
    assert_eq!(
        captured.get(2).and_then(|r| r.header("cont_key")),
        Some("PAGE2")
    );
    Ok(())
}
