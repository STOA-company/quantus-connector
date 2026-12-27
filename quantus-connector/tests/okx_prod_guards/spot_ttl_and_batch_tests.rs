use qb_types::{Observed, Secret};
use quantus_connector::{
    okx_batch_row_cl_ord_id, Mode, OkxAccountConfig, OkxAccountLevel, OkxApiKeyCredentials,
    OkxAuthProfile, OkxBrokerCode, OkxConfig, OkxOrderClient, OkxOrderDispatchOutcome,
    OkxOrderError, OkxOrderSubmitOutcome, OkxOrderType, OkxSpotTdMode, OkxSpotTgtCcy, OrderSide,
    Product, DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS,
};
use serde_json::Value;

use crate::{
    ledger::CountingLedger,
    support::{
        api_order_client, approval_batch, approval_single, clock_at, deadline, dec, instant,
        intent_key, make_guard, policy, runtime, scope, spot_req, swap_req, MockLoopback,
        TestResult, BASE_TS, TEST_BROKER_CODE,
    },
};

fn spot_cfg(observed_secs: i64) -> Result<Observed<OkxAccountConfig>, Box<dyn std::error::Error>> {
    Ok(Observed::Known(OkxAccountConfig {
        account_level: OkxAccountLevel::MultiCurrencyMargin,
        spot_td_mode: OkxSpotTdMode::Cross,
        pos_mode: Some("net_mode".to_owned()),
        perm: Some("read_only,trade".to_owned()),
        observed_at: instant(observed_secs)?,
    }))
}

#[test]
fn spot_config_ttl_rejects_non_positive_config_and_stale_or_future_snapshots_zero_http(
) -> TestResult {
    assert_eq!(DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS, 300);
    let server = MockLoopback::start(Vec::new())?;
    for bad_ttl in [0, -1, -300] {
        let auth = OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
            Secret::new("k".to_owned()),
            Secret::new("s".to_owned()),
            Secret::new("p".to_owned()),
        ));
        let cfg = OkxConfig::new(&server.origin, auth)
            .with_broker_code(OkxBrokerCode::parse(TEST_BROKER_CODE)?)
            .with_spot_config_max_age_secs(bad_ttl);
        assert_eq!(
            OkxOrderClient::new(cfg).err(),
            Some(OkxOrderError::InvalidConfig {
                reason: "invalid_okx_spot_config_max_age_secs".to_owned()
            })
        );
    }

    let client = api_order_client(&server.origin)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Demo);
    let pol = policy(&sc, "100000", BASE_TS + 10_000)?;
    let req = spot_req(
        OrderSide::Buy,
        OkxOrderType::Limit,
        "0.5",
        Some("50000"),
        None,
        None,
    )?;
    let key = intent_key("BTC-USDT", OrderSide::Buy, 1);
    let app = approval_single(&sc, &key, &req)?;
    let g = make_guard(&pol, &app, &key, &sc);

    let cfg_t0 = spot_cfg(BASE_TS)?;
    assert_eq!(
        rt.block_on(client.submit_order(
            &g,
            &req,
            Some(&cfg_t0),
            &ledger,
            &clock_at(BASE_TS + 301)?,
            deadline()?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_spot_config_stale".to_owned()
        })
    );
    let future_cfg = spot_cfg(BASE_TS + 5)?;
    assert_eq!(
        rt.block_on(client.submit_order(
            &g,
            &req,
            Some(&future_cfg),
            &ledger,
            &clock_at(BASE_TS)?,
            deadline()?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_spot_config_future_timestamp".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn spot_config_ttl_accepts_fresh_and_exact_boundary_without_config_get() -> TestResult {
    let server = MockLoopback::start(vec![(
        200,
        r#"{"code":"0","msg":"","data":[{"ordId":"ord-sp-ok","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
            .to_owned(),
    )])?;
    let client = api_order_client(&server.origin)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Demo);
    let pol = policy(&sc, "100000", BASE_TS + 10_000)?;
    let req = spot_req(
        OrderSide::Buy,
        OkxOrderType::Limit,
        "0.5",
        Some("50000"),
        None,
        None,
    )?;
    let key = intent_key("BTC-USDT", OrderSide::Buy, 2);
    let app = approval_single(&sc, &key, &req)?;
    let g = make_guard(&pol, &app, &key, &sc);

    let cfg_t0 = spot_cfg(BASE_TS)?;
    let out = rt.block_on(client.submit_order(
        &g,
        &req,
        Some(&cfg_t0),
        &ledger,
        &clock_at(BASE_TS + 300)?,
        deadline()?,
    ))?;
    assert!(matches!(
        out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(_),
            ..
        }
    ));
    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(ledger.claim_calls(), 1);
    let post = seen.first().ok_or("missing spot post")?;
    assert_eq!(post.path, "/api/v5/trade/order");
    let body: Value = serde_json::from_slice(&post.raw_body)?;
    assert_eq!(body.get("tdMode").and_then(Value::as_str), Some("cross"));
    Ok(())
}

fn assert_batch_rejected(
    rt: &tokio::runtime::Runtime,
    client: &OkxOrderClient,
    ledger: &CountingLedger,
    sc: &quantus_connector::Scope,
    rows: &[quantus_connector::OkxNewOrderRequest],
    spot_cfg_opt: Option<&Observed<OkxAccountConfig>>,
    expected: &str,
) -> TestResult {
    let pol = policy(sc, "500000", BASE_TS + 10_000)?;
    let key = intent_key(
        rows.first().map_or("BTC-USDT-SWAP", |r| r.inst_id.as_str()),
        OrderSide::Buy,
        1,
    );
    let app = approval_batch(sc, &key, rows)?;
    assert_eq!(
        rt.block_on(client.submit_batch_orders(
            &make_guard(&pol, &app, &key, sc),
            rows,
            spot_cfg_opt,
            ledger,
            &clock_at(BASE_TS)?,
            deadline()?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: expected.to_owned()
        })
    );
    Ok(())
}

#[test]
fn batch_rejects_heterogeneous_unit_or_inst_and_duplicate_cl_ord_id_zero_http() -> TestResult {
    let server = MockLoopback::start(Vec::new())?;
    let client = api_order_client(&server.origin)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;

    let spot_sc = scope(Product::Spot, Mode::Paper);
    let mut base_mkt = spot_req(
        OrderSide::Buy,
        OkxOrderType::Market,
        "1",
        None,
        Some(OkxSpotTgtCcy::BaseCcy),
        None,
    )?;
    base_mkt.market_reference_px = Some(dec("50000")?);
    let quote_mkt = spot_req(
        OrderSide::Buy,
        OkxOrderType::Market,
        "500",
        None,
        Some(OkxSpotTgtCcy::QuoteCcy),
        None,
    )?;
    let cfg = spot_cfg(BASE_TS)?;
    assert_batch_rejected(
        &rt,
        &client,
        &ledger,
        &spot_sc,
        &[quote_mkt, base_mkt],
        Some(&cfg),
        "okx_batch_heterogeneous_unit_or_inst",
    )?;

    let swap_sc = scope(Product::Linear, Mode::Paper);
    let mixed_inst = [
        swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?,
        swap_req("ETH-USDT-SWAP", "1", "3000", None, None)?,
    ];
    assert_batch_rejected(
        &rt,
        &client,
        &ledger,
        &swap_sc,
        &mixed_inst,
        None,
        "okx_batch_heterogeneous_unit_or_inst",
    )?;

    let dup_rows = [
        swap_req("BTC-USDT-SWAP", "1", "50000", Some("sameid1"), None)?,
        swap_req("BTC-USDT-SWAP", "1", "50100", Some("sameid1"), None)?,
    ];
    assert_batch_rejected(
        &rt,
        &client,
        &ledger,
        &swap_sc,
        &dup_rows,
        None,
        "okx_batch_duplicate_cl_ord_id",
    )?;
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn batch_injects_deterministic_unique_row_cl_ord_ids_and_detects_auto_collision() -> TestResult {
    let server = MockLoopback::start(vec![(
        200,
        r#"{"code":"0","msg":"","data":[{"ordId":"b1","clOrdId":"x1","sCode":"0","sMsg":""},{"ordId":"b2","clOrdId":"x2","sCode":"0","sMsg":""}]}"#
            .to_owned(),
    )])?;
    let client = api_order_client(&server.origin)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "500000", BASE_TS + 10_000)?;

    let k_col = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 30);
    let auto0 = okx_batch_row_cl_ord_id(&k_col, 0);
    let col_rows = [
        swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?,
        swap_req("BTC-USDT-SWAP", "1", "50100", Some(&auto0), None)?,
    ];
    let a_col = approval_batch(&sc, &k_col, &col_rows)?;
    assert_eq!(
        rt.block_on(client.submit_batch_orders(
            &make_guard(&pol, &a_col, &k_col, &sc),
            &col_rows,
            None,
            &ledger,
            &clock_at(BASE_TS)?,
            deadline()?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_batch_duplicate_cl_ord_id".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);

    let ok_rows = [
        swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?,
        swap_req("BTC-USDT-SWAP", "2", "50100", None, None)?,
    ];
    let k_ok = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 31);
    let a_ok = approval_batch(&sc, &k_ok, &ok_rows)?;
    drop(rt.block_on(client.submit_batch_orders(
        &make_guard(&pol, &a_ok, &k_ok, &sc),
        &ok_rows,
        None,
        &ledger,
        &clock_at(BASE_TS)?,
        deadline()?,
    ))?);

    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(ledger.claim_calls(), 1);
    let rows_json: Vec<Value> =
        serde_json::from_slice(&seen.first().ok_or("missing batch")?.raw_body)?;
    let id0 = okx_batch_row_cl_ord_id(&k_ok, 0);
    let id1 = okx_batch_row_cl_ord_id(&k_ok, 1);
    assert_eq!(id0.len(), 32);
    assert_ne!(id0, id1);
    assert_eq!(
        rows_json
            .first()
            .and_then(|r| r.get("clOrdId"))
            .and_then(Value::as_str),
        Some(id0.as_str())
    );
    assert_eq!(
        rows_json
            .get(1)
            .and_then(|r| r.get("clOrdId"))
            .and_then(Value::as_str),
        Some(id1.as_str())
    );
    Ok(())
}
