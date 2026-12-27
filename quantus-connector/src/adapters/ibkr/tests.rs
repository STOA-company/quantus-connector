//! Offline `127.0.0.1` loopback tests for IBKR read-only options & TWS rules.
#[cfg(test)]
mod cases {
    use qb_types::Secret;
    use rust_decimal::Decimal;

    use crate::{
        adapters::{
            digitalx::test_support::inner::{
                clock_at, deadline_5s, runtime, LoopbackServer, MockResponse, TestResult,
            },
            ibkr::{
                client::IbkrOptionsClient,
                env::{ibkr_write_blocked, IBKR_GATEWAY_BASE_URL, IBKR_PROD_BASE_URL},
                tws_rules::{
                    ibkr_apply_tws_status_update, ibkr_canonical_decimal, ibkr_classify_tws_notice,
                    ibkr_validate_stock_order_terms, IbkrTwsNormalizedStatus, IbkrTwsNoticeClass,
                    IbkrTwsOrderState, IbkrTwsOrderStatusKind, IbkrTwsStatusUpdate,
                    IBKR_MAX_SAFE_INT_QTY,
                },
                types::{
                    IbkrCalendarDate, IbkrHistorySource, IbkrOptionError, IbkrOptionRight,
                    IbkrOptionsConfig, IbkrSessionHeaders,
                },
            },
        },
        core::{ConnectorError, Mode},
    };

    // 2024-02-20T00:00:00Z — matches the fixed reference date for option contracts.
    const TODAY_2024_02_20: i64 = 1_708_387_200;

    fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
        Ok(Decimal::from_str_exact(s)?)
    }

    fn client_for(origin: &str, retries: usize) -> Result<IbkrOptionsClient, ConnectorError> {
        let headers =
            IbkrSessionHeaders::new().insert("Cookie", Secret::new("x-sess=secret-val".to_owned()));
        let cfg = IbkrOptionsConfig::new(format!("{origin}/v1/api"))
            .with_session_headers(headers)
            .with_snapshot_retries(retries)
            .with_snapshot_wait_ms(500);
        IbkrOptionsClient::new(cfg)
    }

    #[test]
    fn guards_readonly_origin_live_and_redaction() -> TestResult {
        assert!(matches!(
            ibkr_write_blocked(),
            ConnectorError::WriteDisabled { .. }
        ));
        assert!(IbkrOptionsClient::new(IbkrOptionsConfig::new(IBKR_GATEWAY_BASE_URL)).is_ok());
        assert!(matches!(
            IbkrOptionsClient::new(IbkrOptionsConfig::new(IBKR_PROD_BASE_URL)),
            Err(ConnectorError::InvalidConfig { .. })
        ));
        assert!(IbkrOptionsClient::new(
            IbkrOptionsConfig::new(IBKR_PROD_BASE_URL).with_approved_external_read_hosts(true)
        )
        .is_ok());

        let c = client_for("http://127.0.0.1:9", 1)?;
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("secret-val") && dbg.contains("[REDACTED]"));

        let rt = runtime()?;
        let err = rt.block_on(c.find_underlying(Mode::Live, "IBM", deadline_5s()?));
        assert!(matches!(
            err,
            Err(IbkrOptionError::Connector(
                ConnectorError::WriteDisabled { .. }
            ))
        ));
        Ok(())
    }

    #[test]
    fn scene1_chain_to_snapshot_with_c_h_prefix_zero_bid_and_unverified() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"[{"conid":"8314","symbol":"IBM","sections":[{"secType":"STK"},{"secType":"OPT","months":"MAR24;APR24"}]}]"#,
            ),
            MockResponse::json(200, r#"{"call":[70,75,100],"put":[70,100]}"#),
            MockResponse::json(
                200,
                r#"[{"conid":7001,"ticker":"IBM","right":"C","strike":100,"maturityDate":"20240315","exchange":"SMART","currency":"USD"}]"#,
            ),
            MockResponse::json(
                200,
                r#"[{"conid":7001,"31":"C1.23","84":"0.00","86":"1.35","88":"1.2K","7633":"27.5","7308":"0.52","6509":"RpB"}]"#,
            ),
        ])?;
        let (ib, clk, dl, rt) = (
            client_for(&srv.origin, 1)?,
            clock_at(TODAY_2024_02_20)?,
            deadline_5s()?,
            runtime()?,
        );
        assert_eq!(
            rt.block_on(ib.find_underlying(Mode::Demo, "IBM", dl))?,
            8314
        );
        assert_eq!(ib.expiry_months(8314)?, vec!["MAR24", "APR24"]);
        let strikes = rt.block_on(ib.strikes(Mode::Demo, 8314, "MAR24", "SMART", &clk, dl))?;
        assert_eq!(strikes.call, vec![dec("70")?, dec("75")?, dec("100")?]);
        let contracts = rt.block_on(ib.option_contracts(
            Mode::Demo,
            8314,
            ("MAR24", dec("100")?, IbkrOptionRight::Call),
            &clk,
            dl,
        ))?;
        let c = contracts.first().ok_or("missing contract")?;
        assert_eq!(
            (c.conid, c.maturity),
            (
                7001,
                Some(IbkrCalendarDate {
                    year: 2024,
                    month: 3,
                    day: 15
                })
            )
        );
        let quotes = rt.block_on(ib.snapshot_with_wait(
            Mode::Demo,
            &[7001],
            Some(&["last", "bid", "ask", "bid_size", "iv_pct", "delta"]),
            |_| {},
            dl,
        ))?;
        let q = quotes.first().ok_or("missing quote")?;
        assert!(q.has_data && q.last_is_prev_close && !q.halted);
        assert_eq!(
            (q.last, q.bid, q.ask, q.bid_size),
            (
                Some(dec("1.23")?),
                Some(dec("0.00")?),
                Some(dec("1.35")?),
                None
            )
        );
        assert_eq!(q.unverified, vec!["88".to_owned()]);
        assert_eq!(
            (
                q.raw.get("88").map(String::as_str),
                q.availability.as_deref()
            ),
            (Some("1.2K"), Some("RpB"))
        );
        let snap_req = srv.requests().get(3).cloned().ok_or("snap req")?;
        assert_eq!(snap_req.path(), "/v1/api/iserver/marketdata/snapshot");
        assert!(snap_req
            .query()
            .contains("fields=31%2C84%2C86%2C88%2C7633%2C7308%2C6509"));
        assert_eq!(snap_req.header("cookie"), Some("x-sess=secret-val"));
        Ok(())
    }

    #[test]
    fn scene1_option_info_schema_only_empty_maturity() -> TestResult {
        let srv = LoopbackServer::start(vec![MockResponse::json(
            200,
            r#"{"conid":7002,"ticker":"IBM","right":"P","strike":105,"maturityDate":""}"#,
        )])?;
        let (ib, clk, dl, rt) = (
            client_for(&srv.origin, 0)?,
            clock_at(TODAY_2024_02_20)?,
            deadline_5s()?,
            runtime()?,
        );
        let schema = rt.block_on(ib.option_contracts(
            Mode::Demo,
            8314,
            ("MAR24", dec("105")?, IbkrOptionRight::Put),
            &clk,
            dl,
        ))?;
        assert_eq!(
            schema
                .first()
                .map(|s| (s.maturity, s.maturity_raw.as_deref())),
            Some((None, Some("")))
        );
        Ok(())
    }

    #[test]
    fn scene2_history_volume_none_for_bid_ask_and_midpoint() -> TestResult {
        let bar_json = r#"{"data":[{"t":1747229400000,"o":212.43,"h":213.94,"l":210.58,"c":212.33,"v":266616.18}]}"#;
        let zero_v_json =
            r#"{"data":[{"t":1747229400000,"o":212.00,"h":213.00,"l":210.00,"c":212.11,"v":0}]}"#;
        let srv = LoopbackServer::start(vec![
            MockResponse::json(200, bar_json),
            MockResponse::json(200, zero_v_json),
            MockResponse::json(200, bar_json),
            MockResponse::json(200, r#"{"unsubscribed":true}"#),
        ])?;
        let ib = client_for(&srv.origin, 0)?;
        let clk = clock_at(TODAY_2024_02_20)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;

        let last_bars = rt.block_on(ib.history(
            Mode::Demo,
            7001,
            ("3m", "1h", &IbkrHistorySource::Last, false),
            &clk,
            dl,
        ))?;
        assert_eq!(
            last_bars.first().and_then(|b| b.volume),
            Some(dec("266616.18")?)
        );

        let ba_bars = rt.block_on(ib.history(
            Mode::Demo,
            7001,
            ("1w", "1d", &IbkrHistorySource::BidAsk, false),
            &clk,
            dl,
        ))?;
        assert_eq!(
            ba_bars.first().map(|b| (b.close, b.volume)),
            Some((dec("212.11")?, None))
        );

        let mid_bars = rt.block_on(ib.history(
            Mode::Demo,
            7001,
            ("1w", "1d", &IbkrHistorySource::Midpoint, true),
            &clk,
            dl,
        ))?;
        assert_eq!(mid_bars.first().and_then(|b| b.volume), None);

        assert!(rt.block_on(ib.unsubscribe_all(Mode::Demo, dl))?);
        Ok(())
    }

    #[test]
    fn scene3_retries_pending_only_and_not_subscribed() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(200, r#"[{"conid":7001,"84":"0.10"},{"conid":7002}]"#),
            MockResponse::json(200, r#"[{"conid":7002}]"#),
            MockResponse::json(200, r#"[{"conid":7001,"6509":"NpB"}]"#),
            MockResponse::json(200, r#"[{"conid":7001,"6509":"NpB"}]"#),
        ])?;
        let ib = client_for(&srv.origin, 1)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        let too_many: Vec<i64> = (1..=101).collect();
        assert!(matches!(
            rt.block_on(ib.snapshot_with_wait(Mode::Demo, &too_many, None, |_| {}, dl)),
            Err(IbkrOptionError::InvalidInput { .. })
        ));
        let mut waits = Vec::new();
        let qs = rt.block_on(ib.snapshot_with_wait(
            Mode::Demo,
            &[7001, 7002],
            Some(&["bid"]),
            |ms| waits.push(ms),
            dl,
        ))?;
        assert_eq!(waits, vec![500]);
        assert!(qs.first().is_some_and(|q| q.has_data));
        assert!(qs.get(1).is_some_and(|q| !q.has_data && q.bid.is_none()));
        assert!(srv
            .requests()
            .get(1)
            .is_some_and(|r| r.query().contains("conids=7002")));
        let unsub = rt.block_on(ib.snapshot_with_wait(Mode::Demo, &[7001], None, |_| {}, dl));
        assert!(
            matches!(unsub, Err(IbkrOptionError::MarketDataNotSubscribed { ref conids }) if conids == &[7001])
        );
        Ok(())
    }

    #[test]
    fn scene4_past_month_expired_and_http_errors() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"[{"conid":7005,"ticker":"IBM","right":"C","strike":100,"maturityDate":"20240216"}]"#,
            ),
            MockResponse::json(401, r#"{"error":"not authenticated"}"#),
            MockResponse::json(400, r#"{"error":"Bad Request: period"}"#),
            MockResponse::json(503, r#"{}"#),
            MockResponse::DropTcp,
        ])?;
        let ib = client_for(&srv.origin, 0)?;
        let clk = clock_at(TODAY_2024_02_20)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        assert!(matches!(
            rt.block_on(ib.strikes(Mode::Demo, 8314, "JAN24", "SMART", &clk, dl)),
            Err(IbkrOptionError::ExpiredContract { .. })
        ));
        assert!(srv.requests().is_empty());
        assert!(matches!(
            rt.block_on(ib.option_contracts(
                Mode::Demo,
                8314,
                ("FEB24", dec("100")?, IbkrOptionRight::Call),
                &clk,
                dl
            )),
            Err(IbkrOptionError::ExpiredContract { .. })
        ));
        let before = srv.requests().len();
        assert!(matches!(
            rt.block_on(ib.history(
                Mode::Demo,
                7005,
                ("1m", "1d", &IbkrHistorySource::Last, false),
                &clk,
                dl
            )),
            Err(IbkrOptionError::ExpiredContract { .. })
        ));
        assert_eq!(srv.requests().len(), before);
        assert!(matches!(
            rt.block_on(ib.strikes(Mode::Demo, 8314, "MAR24", "SMART", &clk, dl)),
            Err(IbkrOptionError::NotAuthenticated)
        ));
        assert!(matches!(
            rt.block_on(ib.strikes(Mode::Demo, 8314, "MAR24", "SMART", &clk, dl)),
            Err(IbkrOptionError::RequestError { status: 400, .. })
        ));
        assert!(matches!(
            rt.block_on(ib.strikes(Mode::Demo, 8314, "MAR24", "SMART", &clk, dl)),
            Err(IbkrOptionError::Transport { .. })
        ));
        assert!(matches!(
            rt.block_on(ib.strikes(Mode::Demo, 8314, "MAR24", "SMART", &clk, dl)),
            Err(IbkrOptionError::Transport { .. })
        ));
        Ok(())
    }

    #[test]
    fn tws_rules_use_exact_decimals() -> TestResult {
        assert_eq!(ibkr_canonical_decimal("0010.500").as_deref(), Some("10.5"));
        assert_eq!(
            ibkr_classify_tws_notice(201),
            IbkrTwsNoticeClass::DefinitiveReject
        );
        assert_eq!(
            ibkr_classify_tws_notice(100),
            IbkrTwsNoticeClass::RateLimitedUnknown
        );
        assert_eq!(
            ibkr_classify_tws_notice(202),
            IbkrTwsNoticeClass::CancelAcknowledged
        );
        assert_eq!(ibkr_classify_tws_notice(399), IbkrTwsNoticeClass::Unknown);
        assert_eq!(ibkr_classify_tws_notice(2109), IbkrTwsNoticeClass::Unknown);

        assert!(
            ibkr_validate_stock_order_terms("AAPL", "SMART", "USD", 10, Some(dec("185.25")?))
                .is_ok()
        );
        assert!(ibkr_validate_stock_order_terms("AAPL", "ISLAND", "USD", 10, None).is_err());
        assert!(ibkr_validate_stock_order_terms(
            "AAPL",
            "SMART",
            "USD",
            IBKR_MAX_SAFE_INT_QTY + 1,
            None
        )
        .is_err());

        let mut st = IbkrTwsOrderState {
            client_id: 7,
            vendor_id: "100".to_owned(),
            perm_id: None,
            quantity: dec("10")?,
            status: IbkrTwsNormalizedStatus::Accepted,
            filled: None,
            remaining: None,
            average_fill_price: None,
        };
        let u1 = IbkrTwsStatusUpdate {
            client_id: 7,
            order_id: 100,
            perm_id: 555,
            kind: IbkrTwsOrderStatusKind::Submitted,
            filled: dec("4")?,
            remaining: dec("6")?,
            average_fill_price: Some(dec("190.5")?),
        };
        ibkr_apply_tws_status_update(&mut st, &u1).map_err(std::io::Error::other)?;
        assert_eq!(st.status, IbkrTwsNormalizedStatus::PartiallyFilled);
        assert_eq!(st.perm_id, Some(555));

        // Conservation mismatch & fill regression rejected.
        let mut bad_sum = u1.clone();
        bad_sum.remaining = dec("7")?;
        assert!(ibkr_apply_tws_status_update(&mut st, &bad_sum).is_err());

        let mut regress = u1.clone();
        regress.filled = dec("2")?;
        regress.remaining = dec("8")?;
        assert!(ibkr_apply_tws_status_update(&mut st, &regress).is_err());

        // Filled requires remaining == 0 and locks terminal status.
        let mut done = u1;
        done.kind = IbkrTwsOrderStatusKind::Filled;
        done.filled = dec("10")?;
        done.remaining = Decimal::ZERO;
        ibkr_apply_tws_status_update(&mut st, &done).map_err(std::io::Error::other)?;
        assert_eq!(st.status, IbkrTwsNormalizedStatus::Filled);

        done.kind = IbkrTwsOrderStatusKind::Cancelled;
        assert!(ibkr_apply_tws_status_update(&mut st, &done).is_err());
        Ok(())
    }
}
