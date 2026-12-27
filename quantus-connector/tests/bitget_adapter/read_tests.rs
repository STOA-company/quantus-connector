//! Read-only loopback and wire-contract tests for Bitget V2 Classic and V3 UTA.
use qb_types::{Currency, Observed};
use quantus_connector::{
    AssetClass, BitgetAccountMode, BitgetExchangeOrderState, BitgetMarginMode, BitgetMyTradesQuery,
    BitgetOrderLookup, BitgetOrderUnit, BitgetPlanType, BitgetPositionSide, Broker, BrokerConfig,
    ConnectorError, Instrument, Market, Mode, Product,
};
use rust_decimal::Decimal;

use crate::server::{
    err_code, json_ok, json_raw, run_async, test_clock, test_config, test_deadline, test_scope,
    MockBitgetServer, TestResult,
};

#[test]
fn spot_and_linear_public_quote_rules_and_funding_match_reference() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"[{"symbol":"BTCUSDT","lastPr":"61234.5","ts":"1760000000000"}]"#),
            json_ok(
                r#"[{"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","pricePrecision":"2","quantityPrecision":"6","minTradeAmount":"0","minTradeUSDT":"1","status":"online"}]"#,
            ),
            json_ok(
                r#"[{"symbol":"BTCUSDT","baseCoin":"BTC","quoteCoin":"USDT","pricePlace":"1","priceEndStep":"5","sizeMultiplier":"0.0001","minTradeNum":"0.0001","minTradeUSDT":"5","symbolStatus":"normal"}]"#,
            ),
            json_ok(
                r#"[{"fundingRate":"0.0001","fundingRateInterval":"8","nextUpdate":"1760028800000"}]"#,
            ),
        ])?;
        let broker = Broker::read_only(
            BrokerConfig::new()
                .with_bitget(test_config(&srv.origin).with_broker_id("BG_PARTNER_1")),
        )?;
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let spot = test_scope(Product::Spot, Mode::Demo);
        let inst = Instrument {
            asset_class: AssetClass::Crypto,
            product: Product::Spot,
            market: Market::Crypto,
            symbol: "BTC/USDT".to_owned(),
            exchange: "BITGET".to_owned(),
            currency: Currency::new("USDT")?,
        };
        let q = broker.quote(&spot, &inst, &clock, dl).await?;
        assert!(matches!(q, Observed::Known(ref v) if v.price.amount() == "61234.5"));
        let spot_rules = broker
            .bitget_exchange_rules(&spot, Some("BTC/USDT"), &clock, dl)
            .await?;
        let Observed::Known(sr) = spot_rules else {
            return Err("expected spot rules".into());
        };
        let r0 = sr.first().ok_or("missing spot rule")?;
        assert_eq!(r0.price_tick, Some(Decimal::new(1, 2)));
        assert_eq!(r0.amount_step, Some(Decimal::new(1, 6)));
        assert!(r0.active);

        let linear = test_scope(Product::Linear, Mode::Demo);
        let lin_rules = broker
            .bitget_exchange_rules(&linear, Some("BTC/USDT:USDT"), &clock, dl)
            .await?;
        let Observed::Known(lr) = lin_rules else {
            return Err("expected linear rules".into());
        };
        let l0 = lr.first().ok_or("missing linear rule")?;
        assert_eq!(l0.price_tick, Some(Decimal::new(5, 1)));
        assert_eq!(l0.amount_step, Some(Decimal::new(1, 4)));
        assert_eq!(l0.min_notional, Some(Decimal::from(5)));

        let fr = broker
            .bitget_funding_rate(&linear, "BTC/USDT:USDT", &clock, dl)
            .await?;
        assert!(matches!(
            fr,
            Observed::Known(ref f) if f.interval_hours == 8 && f.next_funding_time_ms == 1_760_028_800_000
        ));
        let spot_fr = broker
            .bitget_funding_rate(&spot, "BTC/USDT", &clock, dl)
            .await;
        assert!(matches!(spot_fr, Err(ConnectorError::Unsupported { .. })));

        let reqs = srv.requests()?;
        assert_eq!(reqs.len(), 4);
        assert_eq!(
            reqs.first().and_then(|r| r.header("x-channel-api-code")),
            Some("BG_PARTNER_1")
        );
        Ok(())
    })
}

#[test]
fn hmac_base64_get_signature_matches_golden_vector() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![json_ok(
            r#"[{"symbol":"BTCUSDT","holdSide":"long","total":"0.01","openPriceAvg":"60000","unrealizedPL":"5","leverage":"3","liquidationPrice":"0","cTime":"1"}]"#,
        )])?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let linear = test_scope(Product::Linear, Mode::Demo);
        let res = broker
            .bitget_positions(&linear, None, &test_clock()?, test_deadline()?)
            .await?;
        let Observed::Known(pos) = res else {
            return Err("expected known positions".into());
        };
        let p0 = pos.first().ok_or("missing position")?;
        assert_eq!(p0.side, BitgetPositionSide::Long);
        assert_eq!(p0.liquidation_price, None);

        let reqs = srv.requests()?;
        let r0 = reqs.first().ok_or("missing request")?;
        assert_eq!(r0.method, "GET");
        assert!(r0.sig_valid);
        assert_eq!(
            r0.header("access-sign"),
            Some("e6g2arZ9DpEdQLWzpRCU90iuoRIweR3vHajXixRnQc8=")
        );
        assert_eq!(r0.header("locale"), Some("en-US"));
        assert_eq!(r0.header("paptrading"), None);
        Ok(())
    })
}

#[test]
fn demo_mode_sends_paptrading_on_spot_and_linear_and_never_switches_to_uta() -> TestResult {
    run_async(async {
        let bad_cfg = test_config("http://127.0.0.1:9")
            .with_demo(true)
            .with_account_mode(BitgetAccountMode::UnifiedV3);
        assert!(matches!(
            Broker::read_only(BrokerConfig::new().with_bitget(bad_cfg)),
            Err(ConnectorError::InvalidConfig { reason }) if reason == "bitget_demo_uta_unsupported"
        ));

        let srv = MockBitgetServer::start(vec![
            json_ok(
                r#"[{"coin":"USDT","available":"100","frozen":"2","locked":"3"},{"coin":"ZERO","available":"0","frozen":"0","locked":"0"}]"#,
            ),
            json_ok(
                r#"[{"symbol":"SBTCSUSDT","holdSide":"short","total":"0.05","openPriceAvg":"50000","unrealizedPL":"-2","leverage":"2","liquidationPrice":"70000","cTime":"10"}]"#,
            ),
            err_code(400, "40085", "Unified Account mode"),
        ])?;
        let broker = Broker::read_only(
            BrokerConfig::new().with_bitget(test_config(&srv.origin).with_demo(true)),
        )?;
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let spot = test_scope(Product::Spot, Mode::Demo);
        let Observed::Known(bal) = broker.balances(&spot, &clock, dl).await? else {
            return Err("expected spot balance".into());
        };
        assert_eq!(bal.entries.len(), 1);
        assert_eq!(
            bal.entries.first().map(|e| e.locked.amount()),
            Some("5".to_owned())
        );

        let linear = test_scope(Product::Linear, Mode::Demo);
        let Observed::Known(pos) = broker
            .bitget_positions(&linear, Some("BTC/USDT:USDT"), &clock, dl)
            .await?
        else {
            return Err("expected demo linear position".into());
        };
        assert_eq!(
            pos.first().map(|p| p.native_symbol.as_str()),
            Some("SBTCSUSDT")
        );
        assert_eq!(
            pos.first().map(|p| p.symbol.as_str()),
            Some("BTC/USDT:USDT")
        );

        // 40085 in demo mode MUST NOT auto-switch to UTA v3!
        let bal_40085 = broker.balances(&linear, &clock, dl).await?;
        assert!(matches!(bal_40085, Observed::Unknown { ref reason } if reason.contains("40085")));
        assert!(!broker.bitget_is_uta_active()?);

        let reqs = srv.requests()?;
        assert_eq!(reqs.len(), 3);
        for req in &reqs {
            assert!(req.sig_valid);
            assert_eq!(req.header("paptrading"), Some("1"));
        }
        assert!(reqs
            .get(1)
            .is_some_and(|r| r.target.contains("productType=SUSDT-FUTURES")));
        Ok(())
    })
}

fn uta_v3_read_replies() -> Vec<crate::server::MockReply> {
    vec![
        err_code(
            400,
            "40085",
            "Unified Account mode, Classic Account API not supported",
        ),
        json_ok(
            r#"{"assets":[{"coin":"USDT","available":"99","locked":"1"},{"coin":"BGB","available":"0","locked":"0"}]}"#,
        ),
        json_ok(
            r#"{"list":[{"symbol":"BTCUSDT","posSide":"short","total":"0.02","avgPrice":"60000","unrealisedPnl":"-3","leverage":"3","liquidationPrice":"80000","createdTime":"1736378720620"}]}"#,
        ),
        json_ok(
            r#"{"list":[{"orderId":"9001","clientOid":"c1","symbol":"BTCUSDT","side":"sell","orderType":"limit","qty":"0.01","price":"62000","cumExecQty":"0","orderStatus":"new","createdTime":"1"}]}"#,
        ),
        json_ok(
            r#"{"list":[{"execId":"e1","orderId":"9001","symbol":"ETHUSDT","side":"buy","execPrice":"3000","execQty":"1","feeDetail":[{"feeCoin":"USDT","fee":"0.1"}],"createdTime":"1"},{"execId":"e2","orderId":"9002","symbol":"BTCUSDT","side":"buy","execPrice":"60000","execQty":"0.01","feeDetail":[{"feeCoin":"USDT","fee":"0.2"}],"createdTime":"2"}]}"#,
        ),
    ]
}

#[test]
fn uta_v3_40085_switches_once_and_routes_subsequent_reads_directly() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(uta_v3_read_replies())?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let linear = test_scope(Product::Linear, Mode::Demo);
        assert!(!broker.bitget_is_uta_active()?);
        let Observed::Known(bal) = broker.balances(&linear, &clock, dl).await? else {
            return Err("expected uta balance".into());
        };
        assert!(broker.bitget_is_uta_active()?);
        assert_eq!(
            bal.entries.first().map(|e| e.free.amount()),
            Some("99".to_owned())
        );
        let Observed::Known(pos) = broker.bitget_positions(&linear, None, &clock, dl).await? else {
            return Err("expected uta positions".into());
        };
        assert_eq!(pos.first().map(|p| p.side), Some(BitgetPositionSide::Short));
        let Observed::Known(open) = broker.bitget_open_orders(&linear, None, &clock, dl).await?
        else {
            return Err("expected uta open orders".into());
        };
        assert_eq!(
            open.first().map(|o| o.state),
            Some(BitgetExchangeOrderState::Live)
        );
        let fills_q = BitgetMyTradesQuery::new("BTC/USDT:USDT")
            .with_since_ms(1_750_000_000_000)
            .with_limit(50);
        let Observed::Known(fills) = broker
            .bitget_my_trades(&linear, &fills_q, &clock, dl)
            .await?
        else {
            return Err("expected uta fills".into());
        };
        assert_eq!(fills.len(), 1);
        assert_eq!(fills.first().map(|f| f.trade_id.as_str()), Some("e2"));
        let reqs = srv.requests()?;
        assert_eq!(reqs.len(), 5);
        assert!(reqs
            .get(4)
            .is_some_and(|r| r.target.contains("endTime=1752592000000")));
        assert!(matches!(
            broker
                .bitget_leverage(
                    &linear,
                    "BTC/USDT:USDT",
                    BitgetMarginMode::Isolated,
                    &clock,
                    dl
                )
                .await,
            Err(ConnectorError::Unsupported { .. })
        ));
        assert_eq!(broker.bitget_http_attempts()?, 5);
        Ok(())
    })
}

fn algo_page1_json() -> String {
    let rows: Vec<String> = (0..100_u32)
        .map(|i| {
            format!(
                r#"{{"orderId":"p{i}","clientOid":"c{i}","planType":"loss_plan","triggerPrice":"55000","size":"0.01","planStatus":"live"}}"#
            )
        })
        .collect();
    format!(r#"{{"entrustedList":[{}],"endId":"p99"}}"#, rows.join(","))
}

#[test]
fn spot_market_buy_quote_budget_and_duplicate_json_key() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(
                r#"[{"orderId":"1","side":"buy","orderType":"market","size":"100.123456789123456789","baseVolume":"0.002","quoteVolume":"90","status":"partially_filled","cTime":"1"}]"#,
            ),
            json_ok(
                r#"[{"orderId":"1","side":"buy","orderType":"market","size":"100.123456789123456789","baseVolume":"0.002","quoteVolume":"90","status":"cancelled","cTime":"1"}]"#,
            ),
            json_raw(200, r#"{"code":"00000","code":"00000","data":[]}"#),
        ])?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let spot = test_scope(Product::Spot, Mode::Demo);
        let lkp = BitgetOrderLookup::by_order_id("BTC/USDT", "1");
        let Observed::Known(open_q) = broker.bitget_order_status(&spot, &lkp, &clock, dl).await?
        else {
            return Err("expected open quote order".into());
        };
        assert_eq!(open_q.unit, BitgetOrderUnit::QuoteCoin);
        assert_eq!(open_q.requested_base_qty, None);
        assert_eq!(
            open_q
                .requested_quote_amount
                .as_ref()
                .map(qb_types::Money::amount),
            Some("100.123456789123456789".to_owned())
        );
        assert_eq!(open_q.remaining_base_qty, None);
        let Observed::Known(term_q) = broker.bitget_order_status(&spot, &lkp, &clock, dl).await?
        else {
            return Err("expected terminal quote order".into());
        };
        assert_eq!(
            term_q.remaining_base_qty.map(|q| q.value()),
            Some("0".to_owned())
        );
        let dup = broker.balances(&spot, &clock, dl).await?;
        assert!(
            matches!(dup, Observed::Unknown { ref reason } if reason == "bitget_duplicate_json_key")
        );
        Ok(())
    })
}

#[test]
fn linear_leverage_mismatch_returns_none_and_algo_paginates() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(
                r#"{"marginMode":"isolated","crossedMarginLeverage":"10","isolatedLongLever":"3","isolatedShortLever":"5"}"#,
            ),
            json_ok(&algo_page1_json()),
            json_ok(
                r#"{"entrustedList":[{"orderId":"p100","clientOid":"c100","planType":"profit_plan","triggerPrice":"70000","size":"0.01","planStatus":"live"}],"endId":"p100"}"#,
            ),
        ])?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let linear = test_scope(Product::Linear, Mode::Demo);
        let Observed::Known(lev) = broker
            .bitget_leverage(
                &linear,
                "BTC/USDT:USDT",
                BitgetMarginMode::Isolated,
                &clock,
                dl,
            )
            .await?
        else {
            return Err("expected leverage".into());
        };
        assert_eq!(lev.leverage, None);
        assert_eq!(lev.margin_mode, Some(BitgetMarginMode::Isolated));
        let Observed::Known(algos) = broker
            .bitget_attached_algo_orders(&linear, "BTC/USDT:USDT", &clock, dl)
            .await?
        else {
            return Err("expected algo rows".into());
        };
        assert_eq!(algos.len(), 101);
        assert_eq!(
            algos.last().map(|a| a.plan_type),
            Some(BitgetPlanType::ProfitPlan)
        );
        Ok(())
    })
}
