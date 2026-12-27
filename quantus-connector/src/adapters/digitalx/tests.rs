//! Offline `127.0.0.1` loopback read & guard tests for DigitalX Open API v2.
#[cfg(test)]
pub(crate) mod cases {
    use hmac::{Hmac, Mac};
    use qb_types::{Observed, Secret};
    use rust_decimal::Decimal;
    use sha2::Sha256;

    use crate::{
        adapters::digitalx::{
            auth::{DigitalXAuthType, DigitalXCredentials},
            env::DIGITALX_PROD_BASE_URL,
            order::DigitalXOrderError,
            order_client::DigitalXOrderClient,
            read::DigitalXReadClient,
            test_support::inner::{
                clock_at, deadline_5s, runtime, LoopbackServer, MockResponse, TestResult,
            },
            types::{
                digitalx_from_native_symbol, digitalx_is_valid_client_order_id,
                digitalx_to_native_symbol, DigitalXCandleInterval, DigitalXConfig,
                DigitalXOrderLookup, DigitalXOrderStatus,
            },
        },
        core::{ConnectorError, Mode},
    };

    type HmacSha256 = Hmac<Sha256>;
    pub(crate) const KEY: &str = "synth-dx-key-001";
    pub(crate) const SECRET: &str = "synth-dx-secret-xyz-999";
    pub(crate) const TS_SECS: i64 = 1_761_400_000;

    pub(crate) fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
        Ok(Decimal::from_str_exact(s)?)
    }

    pub(crate) fn creds() -> DigitalXCredentials {
        DigitalXCredentials::new(Secret::new(KEY.to_owned()), Secret::new(SECRET.to_owned()))
    }

    pub(crate) fn verify_hmac_wire(raw: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let Some((payload, sig)) = raw.rsplit_once("&signature=") else {
            return Ok(false);
        };
        let mut mac = HmacSha256::new_from_slice(SECRET.as_bytes())?;
        mac.update(payload.as_bytes());
        Ok(hex::encode(mac.finalize().into_bytes()) == sig)
    }

    #[test]
    fn guards_ed25519_prod_origin_live_mode_and_redaction() -> TestResult {
        const _: () = assert!(!DigitalXOrderClient::SUPPORTS_AMEND);
        assert_eq!(digitalx_to_native_symbol("BTC/KRW")?, "btc_krw");
        assert_eq!(digitalx_from_native_symbol("xrp_usdt")?, "XRP/USDT");
        assert!(digitalx_is_valid_client_order_id("walk:1_a-b.c"));
        assert!(!digitalx_is_valid_client_order_id("bad/slash"));
        assert!(!digitalx_is_valid_client_order_id(&"a".repeat(37)));

        let dbg = format!("{:?}", creds());
        assert!(!dbg.contains(KEY) && !dbg.contains(SECRET) && dbg.contains("[REDACTED]"));

        let ed_cfg = DigitalXConfig::new(
            "http://127.0.0.1:9999",
            creds().with_auth_type(DigitalXAuthType::Ed25519),
        );
        assert!(matches!(
            DigitalXReadClient::new(ed_cfg),
            Err(ConnectorError::Unsupported { .. })
        ));
        assert!(matches!(
            DigitalXReadClient::new(DigitalXConfig::new(DIGITALX_PROD_BASE_URL, creds())),
            Err(ConnectorError::InvalidConfig { .. })
        ));
        assert!(DigitalXReadClient::new(
            DigitalXConfig::new(DIGITALX_PROD_BASE_URL, creds())
                .with_approved_external_read_hosts(true)
        )
        .is_ok());
        assert!(matches!(
            DigitalXOrderClient::new(
                DigitalXConfig::new(DIGITALX_PROD_BASE_URL, creds())
                    .with_approved_external_read_hosts(true)
            ),
            Err(DigitalXOrderError::InvalidConfig { .. })
        ));
        let rc = DigitalXReadClient::new(DigitalXConfig::new("http://127.0.0.1:9", creds()))?;
        let live_res = runtime()?.block_on(rc.currency_pairs(Mode::Live, deadline_5s()?));
        assert!(matches!(
            live_res,
            Err(ConnectorError::WriteDisabled { .. })
        ));
        Ok(())
    }

    #[test]
    fn public_quotation_reads() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"symbol":"btc_krw","baseCurrency":"btc","quoteCurrency":"krw","status":"launched","minOrderValue":"5000"}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"symbol":"btc_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1000"}]}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"close":"100000000","bestBidPrice":"99999000","bestAskPrice":"100001000"}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"timestamp":1761400000000,"open":"100","high":"110","low":"90","close":"105","volume":"5.5"}]}"#,
            ),
        ])?;
        let client = DigitalXReadClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        let Observed::Known(pairs) = rt.block_on(client.currency_pairs(Mode::Demo, dl))? else {
            return Err("expected pairs".into());
        };
        assert_eq!(
            pairs.first().map(|p| (p.symbol.as_str(), p.active)),
            Some(("BTC/KRW", true))
        );
        let Observed::Known(tiers) =
            rt.block_on(client.tick_size_policy(Mode::Demo, "BTC/KRW", dl))?
        else {
            return Err("expected tiers".into());
        };
        assert_eq!(tiers.first().map(|t| t.tick_size), Some(dec("1000")?));
        let Observed::Known(tkr) = rt.block_on(client.ticker(Mode::Demo, "BTC/KRW", dl))? else {
            return Err("expected ticker".into());
        };
        assert_eq!(tkr.close, dec("100000000")?);
        let Observed::Known(cs) = rt.block_on(client.candles(
            Mode::Demo,
            "BTC/KRW",
            DigitalXCandleInterval::H1,
            10,
            (None, None),
            dl,
        ))?
        else {
            return Err("expected candles".into());
        };
        assert_eq!(cs.first().map(|c| c.close), Some(dec("105")?));
        Ok(())
    }

    #[test]
    fn signed_balance_and_ioc_normalization() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"currency":"krw","available":"1000000","tradeInUse":"25000","withdrawalInUse":"5000"}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":{"orderId":"42","clientOrderId":"walk:1","side":"buy","orderType":"market","amt":"200","filledAmt":"50","filledQty":"0.5","status":"filled","createdAt":1}}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":{"orderId":"43","side":"buy","orderType":"market","amt":"200","filledQty":"0.5","status":"filled","createdAt":1}}"#,
            ),
        ])?;
        let client = DigitalXReadClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let clk = clock_at(TS_SECS)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        let Observed::Known(bals) = rt.block_on(client.balances(Mode::Demo, &clk, dl))? else {
            return Err("expected balances".into());
        };
        let krw = bals.first().ok_or("missing krw")?;
        assert_eq!(
            (krw.available, krw.locked),
            (dec("1000000")?, dec("30000")?)
        );

        let Observed::Known(ioc) = rt.block_on(client.order(
            Mode::Demo,
            "BTC/KRW",
            &DigitalXOrderLookup::ClientOrderId("walk:1".to_owned()),
            &clk,
            dl,
        ))?
        else {
            return Err("expected ioc".into());
        };
        assert_eq!(ioc.amount_base, None);
        assert_eq!(ioc.amount_quote, Some(dec("200")?));
        assert_eq!(ioc.status, DigitalXOrderStatus::PartiallyFilledCanceled);
        assert_eq!(ioc.remaining_base, Some(Decimal::ZERO));

        let Observed::Known(no_amt) = rt.block_on(client.order(
            Mode::Demo,
            "BTC/KRW",
            &DigitalXOrderLookup::OrderId("43".to_owned()),
            &clk,
            dl,
        ))?
        else {
            return Err("expected 43".into());
        };
        assert_eq!(no_amt.status, DigitalXOrderStatus::Filled);
        assert_eq!(no_amt.remaining_base, Some(Decimal::ZERO));

        let reqs = srv.requests();
        assert_eq!(reqs.first().and_then(|r| r.header("x-kapi-key")), Some(KEY));
        assert!(verify_hmac_wire(reqs.first().map_or("", |r| r.query()))?);
        let q1 = reqs.get(1).map_or("", |r| r.query());
        assert!(q1.contains("clientOrderId=walk%3A1") && verify_hmac_wire(q1)?);
        Ok(())
    }

    #[test]
    fn tick_size_policy_selects_symbol_row_and_reads_price_gte() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"symbol":"btc_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1000"}]},{"symbol":"xrp_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"0.0001"},{"priceGte":"1","tickSize":"0.001"},{"priceGte":"10","tickSize":"0.01"},{"priceGte":"100","tickSize":"0.1"},{"priceGte":"1000","tickSize":"1"},{"priceGte":"5000","tickSize":"5"},{"priceGte":"10000","tickSize":"10"},{"priceGte":"50000","tickSize":"50"},{"priceGte":"100000","tickSize":"100"},{"priceGte":"500000","tickSize":"500"},{"priceGte":"1000000","tickSize":"1000"}],"orderbookLevels":["0.1","1","10","100"]}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"symbol":"btc_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1000"}]}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"symbol":"xrp_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1"}]},{"symbol":"xrp_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1"}]}]}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"minPrice":"0","tickSize":"1000"}]}"#,
            ),
        ])?;
        let client = DigitalXReadClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        let Observed::Known(tiers) =
            rt.block_on(client.tick_size_policy(Mode::Demo, "XRP/KRW", dl))?
        else {
            return Err("expected xrp tiers".into());
        };
        assert_eq!(tiers.len(), 11);
        assert_eq!(
            tiers
                .first()
                .map(|t| (t.price_from, t.price_to, t.tick_size)),
            Some((dec("0")?, None, dec("0.0001")?))
        );
        assert_eq!(
            tiers.get(4).map(|t| (t.price_from, t.tick_size)),
            Some((dec("1000")?, dec("1")?))
        );
        assert_eq!(
            tiers.last().map(|t| (t.price_from, t.tick_size)),
            Some((dec("1000000")?, dec("1000")?))
        );
        for _ in 0..3 {
            assert!(matches!(
                rt.block_on(client.tick_size_policy(Mode::Demo, "XRP/KRW", dl))?,
                Observed::Unknown { .. }
            ));
        }
        Ok(())
    }
}
