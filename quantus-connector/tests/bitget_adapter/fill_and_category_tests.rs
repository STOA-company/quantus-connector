//! Regression tests for fill `orderId` + cursor pagination and UTA `category`.
use qb_types::{time::Clock, Observed};
use quantus_connector::{
    BitgetAccountMode, BitgetOrderLookup, BitgetReconcileTarget, Broker, BrokerConfig, Mode,
    OrderSide, Product,
};

use crate::{
    ledger::TestBitgetLedger,
    server::{
        json_ok, run_async, test_clock, test_config, test_deadline, test_intent, test_scope,
        MockBitgetServer, TestResult,
    },
};

#[test]
fn uta_reconcile_filters_order_id_and_paginates_cursor() -> TestResult {
    run_async(async {
        let mut page1 = Vec::with_capacity(100);
        for i in 0..100usize {
            page1.push(format!(
                r#"{{"execId":"other-{i}","orderId":"ord-other","symbol":"ETHUSDT","category":"USDT-FUTURES","side":"buy","execPrice":"3000","execQty":"0.1","feeDetail":[],"createdTime":"1000"}}"#
            ));
        }
        let p1_body = format!(r#"{{"list":[{}],"cursor":"cur-100"}}"#, page1.join(","));
        let p2_body = r#"{"list":[{"execId":"target-1","orderId":"ord-50","symbol":"BTCUSDT","category":"USDT-FUTURES","side":"buy","execPrice":"60000","execQty":"0.05","feeDetail":[{"feeCoin":"USDT","fee":"0.3"}],"createdTime":"2000"}]}"#;
        let srv = MockBitgetServer::start(vec![
            json_ok(
                r#"{"orderId":"ord-50","clientOid":"cid-50","category":"USDT-FUTURES","symbol":"BTCUSDT","side":"buy","orderType":"limit","qty":"0.05","price":"60000","cumExecQty":"0.05","orderStatus":"filled","createdTime":"1000"}"#,
            ),
            json_ok(&p1_body),
            json_ok(p2_body),
        ])?;
        let cfg = test_config(&srv.origin).with_account_mode(BitgetAccountMode::UnifiedV3);
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(cfg))?;
        let ledger = TestBitgetLedger::default();
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        let key = test_intent("BTC/USDT:USDT", OrderSide::Buy, 50);
        ledger.insert_accepted(
            key.clone(),
            "cid-50",
            "ord-50",
            "0.05",
            "USDT",
            clock.now()?,
        )?;
        let target = BitgetReconcileTarget::new(key, "BTC/USDT:USDT").with_order_id("ord-50");
        let Observed::Known(snap) = broker
            .bitget_reconcile_order(&scope, &target, &ledger, &clock, dl)
            .await?
        else {
            return Err("expected reconciled snapshot across 2 UTA fill pages".into());
        };
        assert_eq!(snap.cumulative_filled.value(), "0.05");
        assert_eq!(snap.pages_fetched, 3);
        let reqs = srv.requests()?;
        assert!(reqs.get(1).ok_or("r1")?.target.contains("orderId=ord-50"));
        assert!(reqs.get(2).ok_or("r2")?.target.contains("orderId=ord-50"));
        assert!(reqs.get(2).ok_or("r2")?.target.contains("cursor=cur-100"));
        Ok(())
    })
}

#[test]
fn classic_v2_reconcile_paginates_spot_and_linear_with_id_less_than() -> TestResult {
    run_async(async {
        let mut spot_p1 = Vec::with_capacity(100);
        let mut mix_p1 = Vec::with_capacity(100);
        for i in 0..100usize {
            spot_p1.push(format!(
                r#"{{"tradeId":"sp-{i}","orderId":"ord-other","side":"buy","priceAvg":"50000","size":"0.001","feeDetail":{{"feeCoin":"USDT","totalFee":"0"}},"cTime":"1000"}}"#
            ));
            mix_p1.push(format!(
                r#"{{"tradeId":"mx-{i}","orderId":"ord-other","side":"buy","price":"50000","baseVolume":"0.001","feeDetail":[],"cTime":"1000"}}"#
            ));
        }
        let srv = MockBitgetServer::start(vec![
            json_ok(
                r#"[{"symbol":"BTCUSDT","orderId":"ord-s1","clientOid":"cid-s1","side":"buy","orderType":"limit","size":"0.02","price":"50000","baseVolume":"0.02","status":"filled","cTime":"1000"}]"#,
            ),
            json_ok(&format!("[{}]", spot_p1.join(","))),
            json_ok(
                r#"[{"tradeId":"sp-target","orderId":"ord-s1","side":"buy","priceAvg":"50000","size":"0.02","feeDetail":{"feeCoin":"USDT","totalFee":"0.1"},"cTime":"2000"}]"#,
            ),
            json_ok(
                r#"[{"symbol":"BTCUSDT","orderId":"ord-m1","clientOid":"cid-m1","side":"sell","orderType":"limit","size":"0.03","price":"60000","baseVolume":"0.03","status":"filled","cTime":"1000"}]"#,
            ),
            json_ok(&format!(
                r#"{{"fillList":[{}],"endId":"mx-end-99"}}"#,
                mix_p1.join(",")
            )),
            json_ok(
                r#"{"fillList":[{"tradeId":"mx-target","orderId":"ord-m1","side":"sell","price":"60000","baseVolume":"0.03","feeDetail":[],"cTime":"2000"}],"endId":"mx-target"}"#,
            ),
        ])?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let ledger = TestBitgetLedger::default();
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let now = clock.now()?;

        let spot = test_scope(Product::Spot, Mode::Demo);
        let ks = test_intent("BTC/USDT", OrderSide::Buy, 51);
        ledger.insert_accepted(ks.clone(), "cid-s1", "ord-s1", "0.02", "USDT", now)?;
        let ts = BitgetReconcileTarget::new(ks, "BTC/USDT").with_order_id("ord-s1");
        let Observed::Known(ss) = broker
            .bitget_reconcile_order(&spot, &ts, &ledger, &clock, dl)
            .await?
        else {
            return Err("expected spot reconciled".into());
        };
        assert_eq!(
            (ss.cumulative_filled.value().as_str(), ss.pages_fetched),
            ("0.02", 3)
        );

        let lin = test_scope(Product::Linear, Mode::Demo);
        let km = test_intent("BTC/USDT:USDT", OrderSide::Sell, 52);
        ledger.insert_accepted(km.clone(), "cid-m1", "ord-m1", "0.03", "USDT", now)?;
        let tm = BitgetReconcileTarget::new(km, "BTC/USDT:USDT").with_order_id("ord-m1");
        let Observed::Known(sm) = broker
            .bitget_reconcile_order(&lin, &tm, &ledger, &clock, dl)
            .await?
        else {
            return Err("expected mix reconciled".into());
        };
        assert_eq!(
            (sm.cumulative_filled.value().as_str(), sm.pages_fetched),
            ("0.03", 3)
        );

        let reqs = srv.requests()?;
        assert!(reqs.get(1).ok_or("r1")?.target.contains("orderId=ord-s1"));
        assert!(reqs.get(2).ok_or("r2")?.target.contains("idLessThan=sp-99"));
        assert!(reqs.get(4).ok_or("r4")?.target.contains("orderId=ord-m1"));
        assert!(reqs
            .get(5)
            .ok_or("r5")?
            .target
            .contains("idLessThan=mx-end-99"));
        Ok(())
    })
}

#[test]
fn uta_order_info_rejects_mismatched_or_missing_category() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(
                r#"{"orderId":"fut-1","clientOid":"c-fut","category":"USDT-FUTURES","symbol":"BTCUSDT","side":"buy","orderType":"limit","qty":"0.01","price":"60000","cumExecQty":"0","orderStatus":"new","createdTime":"1000"}"#,
            ),
            json_ok(
                r#"{"orderId":"fut-2","clientOid":"c-fut2","symbol":"BTCUSDT","side":"buy","orderType":"limit","qty":"0.01","price":"60000","cumExecQty":"0","orderStatus":"new","createdTime":"1000"}"#,
            ),
            json_ok(
                r#"{"orderId":"spot-1","clientOid":"c-spot","category":"SPOT","symbol":"BTCUSDT","side":"buy","orderType":"limit","qty":"0.01","price":"60000","cumExecQty":"0","orderStatus":"new","createdTime":"1000"}"#,
            ),
        ])?;
        let cfg = test_config(&srv.origin).with_account_mode(BitgetAccountMode::UnifiedV3);
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(cfg))?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let spot = test_scope(Product::Spot, Mode::Demo);

        let r1 = broker
            .bitget_order_status(
                &spot,
                &BitgetOrderLookup::by_order_id("BTC/USDT", "fut-1"),
                &clock,
                dl,
            )
            .await?;
        assert!(matches!(
            r1,
            Observed::Unknown { ref reason } if reason == "bitget_uta_order_category_mismatch"
        ));
        let r2 = broker
            .bitget_order_status(
                &spot,
                &BitgetOrderLookup::by_order_id("BTC/USDT", "fut-2"),
                &clock,
                dl,
            )
            .await?;
        assert!(matches!(
            r2,
            Observed::Unknown { ref reason } if reason == "bitget_uta_order_missing_category"
        ));
        let r3 = broker
            .bitget_order_status(
                &spot,
                &BitgetOrderLookup::by_order_id("BTC/USDT", "spot-1"),
                &clock,
                dl,
            )
            .await?;
        assert!(matches!(r3, Observed::Known(ref s) if s.order_id == "spot-1"));
        Ok(())
    })
}
