//! Offline `127.0.0.1` loopback read, guard, pagination, and OAuth refresh tests for Saxo.
#[cfg(test)]
pub(crate) mod cases {
    use std::collections::BTreeMap;

    use qb_types::{Observed, Secret};
    use rust_decimal::Decimal;

    use crate::{
        adapters::{
            digitalx::test_support::inner::{
                clock_at, deadline_5s, runtime, LoopbackServer, MockResponse, TestResult,
            },
            saxo::{
                env::{
                    SAXO_LIVE_BASE_URL, SAXO_LIVE_TOKEN_URL, SAXO_SIM_BASE_URL, SAXO_SIM_TOKEN_URL,
                },
                http::SaxoTransport,
                order::SaxoOrderError,
                order_client::SaxoOrderClient,
                read::{closed_by_last_activity, find_saxo_order_row, SaxoReadClient},
                reject_codes::{
                    saxo_classify_write_failure, SaxoRejectKind, SaxoWriteFailure,
                    SAXO_DEFINITIVE_BUSINESS_REJECTS, SAXO_UNKNOWN_CODES,
                },
                types::{
                    saxo_external_reference, SaxoAssetType, SaxoConfig, SaxoCredentials,
                    SaxoInstrument, SaxoMarket, SaxoOrderStatus,
                },
            },
        },
        core::{ConnectorError, Mode},
    };

    pub(crate) const NOW_SECS: i64 = 1_761_600_000;

    pub(crate) fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
        Ok(Decimal::from_str_exact(s)?)
    }

    pub(crate) fn symbols() -> BTreeMap<String, SaxoInstrument> {
        let mut map = BTreeMap::new();
        map.insert(
            "AAPL".to_owned(),
            SaxoInstrument {
                uic: 9001,
                asset_type: SaxoAssetType::Stock,
                market: SaxoMarket::Us,
            },
        );
        map.insert(
            "D05".to_owned(),
            SaxoInstrument {
                uic: 2050,
                asset_type: SaxoAssetType::Stock,
                market: SaxoMarket::Sg,
            },
        );
        map.insert(
            "EURUSD".to_owned(),
            SaxoInstrument {
                uic: 21,
                asset_type: SaxoAssetType::FxSpot,
                market: SaxoMarket::Fx,
            },
        );
        map
    }

    pub(crate) fn creds() -> SaxoCredentials {
        SaxoCredentials::new(
            Secret::new("opaque-acct-key-secret".to_owned()),
            Secret::new("app-key-secret".to_owned()),
            Secret::new("bearer-tok-secret".to_owned()),
        )
        .with_oauth_refresh(
            Secret::new("app-secret-val".to_owned()),
            Secret::new("refresh-tok-1".to_owned()),
            Some(NOW_SECS + 1200),
        )
    }

    pub(crate) fn demo_cfg(origin: &str) -> SaxoConfig {
        SaxoConfig::new(Mode::Demo, origin, creds()).with_symbol_map(symbols())
    }

    #[test]
    fn external_ref_reject_table_markets_guards_and_redaction() -> TestResult {
        assert_eq!(saxo_external_reference("ord-123"), "ord-123");
        let long_ref = saxo_external_reference(&"x".repeat(60));
        assert!(long_ref.len() == 43 && long_ref.starts_with("ck-"));
        let reserved_ref = saxo_external_reference("ck-short");
        assert!(reserved_ref.len() == 43 && reserved_ref != "ck-short");

        for unk in SAXO_UNKNOWN_CODES {
            assert!(!SAXO_DEFINITIVE_BUSINESS_REJECTS.contains(&unk));
        }

        let dbg = format!("{:?}", creds());
        for needle in [
            "opaque-acct-key-secret",
            "app-key-secret",
            "bearer-tok-secret",
            "app-secret-val",
            "refresh-tok-1",
        ] {
            assert!(!dbg.contains(needle));
        }

        assert!(matches!(
            SaxoOrderClient::new(SaxoConfig::new(Mode::Live, SAXO_LIVE_BASE_URL, creds())),
            Err(SaxoOrderError::PolicyRejected { .. })
        ));
        assert!(matches!(
            SaxoOrderClient::new(
                SaxoConfig::new(Mode::Demo, SAXO_SIM_BASE_URL, creds())
                    .with_approved_external_read_hosts(true)
            ),
            Err(SaxoOrderError::InvalidConfig { .. })
        ));
        assert!(SaxoReadClient::new(
            SaxoConfig::new(Mode::Demo, SAXO_SIM_BASE_URL, creds())
                .with_approved_external_read_hosts(true)
        )
        .is_ok());

        let paper_read = SaxoReadClient::new(
            SaxoConfig::new(Mode::Paper, "", creds()).with_symbol_map(symbols()),
        )?;
        assert_eq!(paper_read.rules("D05")?.currency, "SGD");
        assert_eq!(paper_read.rules("D05")?.timezone, "Asia/Singapore");
        assert_eq!(paper_read.rules("EURUSD")?.timezone, "UTC");
        assert!(paper_read
            .capabilities()
            .asset_types_closed
            .contains(&"CfdOnStock"));
        assert!(matches!(
            paper_read.quote_unsupported(),
            ConnectorError::Unsupported { .. }
        ));
        let clk = clock_at(NOW_SECS)?;
        assert!(matches!(
            runtime()?.block_on(paper_read.balance(&clk, deadline_5s()?)),
            Err(ConnectorError::Unsupported { .. })
        ));
        Ok(())
    }

    #[test]
    fn classification_rules_1_to_3() -> TestResult {
        let insuff: serde_json::Value =
            serde_json::from_str(r#"{"ErrorInfo":{"ErrorCode":"InsufficientCash"}}"#)?;
        for s in [500u16, 502, 503, 504] {
            assert!(matches!(
                saxo_classify_write_failure(s, Some(&insuff)),
                SaxoWriteFailure::Unknown { .. }
            ));
        }
        let with_oid: serde_json::Value = serde_json::from_str(
            r#"{"OrderId":"77","ErrorInfo":{"ErrorCode":"RelatedOrderNotAllowedForInstrument"}}"#,
        )?;
        assert!(matches!(
            saxo_classify_write_failure(400, Some(&with_oid)),
            SaxoWriteFailure::Unknown { observed_order_id: Some(ref id), .. } if id == "77"
        ));
        assert!(matches!(
            saxo_classify_write_failure(400, Some(&insuff)),
            SaxoWriteFailure::Definitive {
                kind: SaxoRejectKind::Rejected,
                ..
            }
        ));
        assert!(matches!(
            saxo_classify_write_failure(202, None),
            SaxoWriteFailure::Unknown { .. }
        ));
        assert!(matches!(
            saxo_classify_write_failure(409, None),
            SaxoWriteFailure::Unknown { .. }
        ));
        assert!(matches!(
            saxo_classify_write_failure(403, None),
            SaxoWriteFailure::Unknown { .. }
        ));
        assert!(matches!(
            saxo_classify_write_failure(401, None),
            SaxoWriteFailure::Definitive {
                kind: SaxoRejectKind::TokenExpired,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn balance_positions_rule4_pagination_and_oauth_refresh() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"{"Currency":"SGD","CashAvailableForTrading":900.5,"TotalValue":1500.0,"CashBalance":1000.0}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[{"PositionBase":{"Uic":2050,"AssetType":"Stock","Amount":10,"OpenPrice":30.0},"PositionView":{"CurrentPrice":35.0}}],"__next":"/port/v1/positions/me?$skip=1"}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[{"PositionBase":{"Uic":2050,"AssetType":"Stock","Amount":10,"OpenPrice":40.0},"PositionView":{"CurrentPrice":36.0}}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[{"PositionBase":{"Uic":2050,"AssetType":"Stock","Amount":-5,"OpenPrice":30.0}}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[{"OrderId":"1","Uic":9001,"AssetType":"Stock","Amount":10,"FilledAmount":0,"Status":"Working","BuySell":"Buy","OpenOrderType":"Limit","Price":190.0},{"OrderId":"2","Uic":9001,"AssetType":"Stock","Amount":10,"FilledAmount":4,"Status":"Working","BuySell":"Buy","OpenOrderType":"Limit","Price":190.0},{"OrderId":"3","Uic":9001,"AssetType":"Stock","Amount":10,"FilledAmount":10,"Status":"Filled","BuySell":"Buy","OpenOrderType":"Limit","Price":190.0},{"OrderId":"4","Uic":9001,"AssetType":"Stock","Amount":10,"FilledAmount":0,"Status":"Cancelled","BuySell":"Buy","OpenOrderType":"Limit","Price":190.0}]}"#,
            ),
            MockResponse::json(200, r#"{"Data":[],"__next":"https://evil.example/steal"}"#),
            MockResponse::json(400, r#"{"error":"invalid_grant"}"#),
            MockResponse::json(
                200,
                r#"{"access_token":"fresh-access-2","expires_in":1200,"refresh_token":"refresh-tok-3"}"#,
            ),
        ])?;
        let rc = SaxoReadClient::new(demo_cfg(&srv.origin))?;
        let clk = clock_at(NOW_SECS)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;

        let Observed::Known(bal) = rt.block_on(rc.balance(&clk, dl))? else {
            return Err("bal".into());
        };
        assert_eq!(
            (
                bal.currency.as_str(),
                bal.cash_available,
                bal.position_value
            ),
            ("SGD", dec("900.5")?, dec("500")?)
        );

        let Observed::Known(pos) = rt.block_on(rc.positions(&clk, dl))? else {
            return Err("pos".into());
        };
        let d05 = pos.first().ok_or("D05")?;
        assert_eq!(
            (d05.market, d05.quantity, d05.average_price),
            (Some(SaxoMarket::Sg), dec("20")?, dec("35")?)
        );
        assert!(matches!(
            rt.block_on(rc.positions(&clk, dl))?,
            Observed::Unknown { .. }
        ));

        let Observed::Known(open) = rt.block_on(rc.list_open_orders(Some("AAPL"), &clk, dl))?
        else {
            return Err("open".into());
        };
        assert_eq!(open.len(), 2);
        assert_eq!(open.first().map(|o| o.status), Some(SaxoOrderStatus::Open));
        assert_eq!(
            open.get(1).map(|o| o.status),
            Some(SaxoOrderStatus::Partial)
        );
        assert!(matches!(
            rt.block_on(rc.list_open_orders(None, &clk, dl))?,
            Observed::Unknown { .. }
        ));

        let rotated =
            rt.block_on(rc.refresh_token(&clk, dl, || Some("refresh-tok-2".to_owned())))?;
        assert_eq!(rotated.access_token.expose(), "fresh-access-2");
        assert_eq!(
            rotated.refresh_token.as_ref().map(|s| s.expose().as_str()),
            Some("refresh-tok-3")
        );
        Ok(())
    }

    #[test]
    fn order_status_and_unverified_helpers_reject_external_host() -> TestResult {
        let (clk, dl, rt) = (clock_at(NOW_SECS)?, deadline_5s()?, runtime()?);
        for (base, tok) in [
            (SAXO_SIM_BASE_URL, SAXO_SIM_TOKEN_URL),
            (SAXO_LIVE_BASE_URL, SAXO_LIVE_TOKEN_URL),
        ] {
            let mk = || {
                SaxoConfig::new(Mode::Demo, base, creds())
                    .with_token_url(tok)
                    .with_symbol_map(symbols())
                    .with_approved_external_read_hosts(true)
            };
            let ext = SaxoReadClient::new(mk())?;
            assert!(matches!(
                rt.block_on(ext.order_status("42", &clk, dl)),
                Err(ConnectorError::Unsupported { ref reason })
                    if reason == "saxo_unverified_order_status_requires_loopback"
            ));
            let tr = SaxoTransport::new_for_read_only(mk())?;
            assert!(matches!(
                rt.block_on(find_saxo_order_row(&tr, "42", true, &clk, dl)),
                Err(ConnectorError::Unsupported { ref reason })
                    if reason == "saxo_unverified_status_all_requires_loopback"
            ));
            assert!(matches!(
                rt.block_on(closed_by_last_activity(&tr, "42", &clk, dl)),
                Err(ConnectorError::Unsupported { ref reason })
                    if reason == "saxo_unverified_order_activity_requires_loopback"
            ));
        }
        let paper = SaxoReadClient::new(SaxoConfig::new(Mode::Paper, "", creds()))?;
        assert!(matches!(
            rt.block_on(paper.order_status("42", &clk, dl)),
            Err(ConnectorError::Unsupported { ref reason })
                if reason == "saxo_paper_mode_never_calls_gateway"
        ));
        Ok(())
    }

    #[test]
    fn pagination_handles_gateway_prefixed_and_absolute_next() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"{"Data":[{"OrderId":"1","Uic":9001,"AssetType":"Stock","Amount":10,"FilledAmount":0,"Status":"Working","BuySell":"Buy","OpenOrderType":"Limit","Price":190.0}],"__next":"/sim/openapi/port/v1/orders/me?$top=100&$skip=1"}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[{"OrderId":"2","Uic":9001,"AssetType":"Stock","Amount":5,"FilledAmount":0,"Status":"Working","BuySell":"Buy","OpenOrderType":"Limit","Price":191.0}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[],"__next":"/openapi/port/v1/orders/me?$top=100&$skip=1"}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[],"__next":"/sim/openapi/../openapi/port/v1/orders/me?$skip=1"}"#,
            ),
            MockResponse::json(
                200,
                r#"{"Data":[],"__next":"/sim/openapi/port/v1/orders/me?$top=100"}"#,
            ),
        ])?;
        let sim_base = format!("{}/sim/openapi", srv.origin);
        let rc = SaxoReadClient::new(demo_cfg(&sim_base))?;
        let (clk, dl, rt) = (clock_at(NOW_SECS)?, deadline_5s()?, runtime()?);
        let Observed::Known(orders) = rt.block_on(rc.list_open_orders(None, &clk, dl))? else {
            return Err("expected 2 orders".into());
        };
        assert_eq!(orders.len(), 2);
        let reqs = srv.requests();
        assert_eq!(
            reqs.get(1).map(|r| r.path()),
            Some("/sim/openapi/port/v1/orders/me")
        );
        assert_eq!(reqs.get(1).map(|r| r.query()), Some("$top=100&$skip=1"));
        for _ in 0..3 {
            assert!(matches!(
                rt.block_on(rc.list_open_orders(None, &clk, dl))?,
                Observed::Unknown { .. }
            ));
        }

        let live_tr = SaxoTransport::new_for_read_only(
            SaxoConfig::new(Mode::Demo, SAXO_LIVE_BASE_URL, creds())
                .with_token_url(SAXO_LIVE_TOKEN_URL)
                .with_approved_external_read_hosts(true),
        )?;
        assert_eq!(
            live_tr.resolve_continuation_next("/openapi/port/v1/orders/me?$skip=2")?,
            "/port/v1/orders/me?$skip=2"
        );
        assert_eq!(
            live_tr.resolve_continuation_next(
                "https://gateway.saxobank.com/openapi/port/v1/positions/me?$skip=3"
            )?,
            "/port/v1/positions/me?$skip=3"
        );
        for bad in [
            "https://evil.example/openapi/port/v1/orders/me?$skip=1",
            "https://gateway.saxobank.com:8443/openapi/port/v1/orders/me?$skip=1",
            "http://gateway.saxobank.com/openapi/port/v1/orders/me?$skip=1",
            "https://user:@gateway.saxobank.com/openapi/port/v1/orders/me?$skip=1",
            "https://gateway.saxobank.com/sim/openapi/port/v1/orders/me?$skip=1",
            "https://gateway.saxobank.com/port/v1/orders/me?$skip=1",
            "//gateway.saxobank.com/openapi/port/v1/orders/me?$skip=1",
            "/openapi2/port/v1/orders/me?$skip=1",
        ] {
            assert!(
                live_tr.resolve_continuation_next(bad).is_err(),
                "expected err for {bad}"
            );
        }
        Ok(())
    }
}
