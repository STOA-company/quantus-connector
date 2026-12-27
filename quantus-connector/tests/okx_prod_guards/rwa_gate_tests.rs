use quantus_connector::{
    Mode, OkxBrokerCode, OkxOAuthOrderBinding, OkxOAuthOrderGate, OkxOrderClient,
    OkxOrderDispatchOutcome, OkxOrderError, OkxOrderRowOutcome, OkxOrderSubmitOutcome,
    OkxRwaOrderSpec, OrderSide, Product, RwaInstrumentKey, RwaRegistry, RwaTradingState, Venue,
};
use serde_json::Value;

use crate::{
    ledger::CountingLedger,
    oauth_gate_tests::seed_active_oauth_connection,
    oauth_store::TestOAuthStore,
    support::{
        api_order_client, approval_single, clock_at, deadline, dec, instant, intent_key,
        make_guard, policy, runtime, scope, swap_req, MockLoopback, TestResult, BASE_TS,
        TEST_BROKER_CODE,
    },
};

fn samsung_spec(
    revision: u64,
    ct_val: &str,
) -> Result<OkxRwaOrderSpec, Box<dyn std::error::Error>> {
    Ok(OkxRwaOrderSpec {
        expected_revision: revision,
        expected_tick_sz: dec("0.01")?,
        expected_lot_sz: dec("0.01")?,
        expected_ct_val: dec(ct_val)?,
    })
}

fn submit_one(
    rt: &tokio::runtime::Runtime,
    client: &OkxOrderClient,
    ledger: &CountingLedger,
    req: &quantus_connector::OkxNewOrderRequest,
    max_notional: &str,
    now_secs: i64,
    leg: u32,
) -> Result<Result<OkxOrderSubmitOutcome, OkxOrderError>, Box<dyn std::error::Error>> {
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, max_notional, now_secs + 600)?;
    let key = intent_key(&req.inst_id, OrderSide::Buy, leg);
    let app = approval_single(&sc, &key, req)?;
    let g = make_guard(&pol, &app, &key, &sc);
    Ok(rt.block_on(client.submit_order(&g, req, None, ledger, &clock_at(now_secs)?, deadline()?)))
}

#[test]
fn rwa_guard_allows_valid_samsung_and_regular_btc_swap_omitting_rwa_spec_from_wire() -> TestResult {
    let server = MockLoopback::start(vec![
        (
            200,
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-sam-1","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
                .to_owned(),
        ),
        (
            200,
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-btc-1","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
                .to_owned(),
        ),
    ])?;
    let registry = RwaRegistry::okx_observed_kr_equities(instant(BASE_TS)?, 1)?;
    assert_eq!(
        api_order_client(&server.origin)?
            .with_rwa_guard(registry.clone(), 0)
            .err(),
        Some(OkxOrderError::InvalidConfig {
            reason: "rwa_invalid_max_snapshot_age".to_owned()
        })
    );
    let client = api_order_client(&server.origin)?.with_rwa_guard(registry, 60)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;

    let sam_req = swap_req(
        "SAMSUNG-USDT-SWAP",
        "0.25",
        "42.35",
        None,
        Some(samsung_spec(1, "1")?),
    )?;
    let sam_out = submit_one(&rt, &client, &ledger, &sam_req, "1000", BASE_TS + 10, 1)??;
    assert!(matches!(
        sam_out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted { ref ord_id, .. }),
            ..
        } if ord_id == "ord-sam-1"
    ));

    let btc_req = swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?;
    let btc_out = submit_one(&rt, &client, &ledger, &btc_req, "100000", BASE_TS + 10, 2)??;
    assert!(matches!(
        btc_out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted { ref ord_id, .. }),
            ..
        } if ord_id == "ord-btc-1"
    ));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    assert_eq!(ledger.claim_calls(), 2);
    let sam_json: Value = serde_json::from_slice(&seen.first().ok_or("missing sam")?.raw_body)?;
    assert_eq!(
        sam_json.get("instId").and_then(Value::as_str),
        Some("SAMSUNG-USDT-SWAP")
    );
    assert_eq!(
        sam_json.get("tag").and_then(Value::as_str),
        Some(TEST_BROKER_CODE)
    );
    assert!(sam_json.get("rwa_spec").is_none());
    Ok(())
}

#[test]
fn rwa_guard_blocks_grid_stale_revision_missing_spec_and_krx_confusion_zero_http() -> TestResult {
    let server = MockLoopback::start(Vec::new())?;
    let registry = RwaRegistry::okx_observed_kr_equities(instant(BASE_TS)?, 1)?;
    let client = api_order_client(&server.origin)?.with_rwa_guard(registry, 60)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;
    let spec = Some(samsung_spec(1, "1")?);

    let cases = [
        (
            swap_req("SAMSUNG-USDT-SWAP", "0.005", "42.35", None, spec.clone())?,
            BASE_TS + 10,
            "rwa_below_min_sz",
        ),
        (
            swap_req("SAMSUNG-USDT-SWAP", "0.02", "42.355", None, spec.clone())?,
            BASE_TS + 10,
            "rwa_price_tick_grid_mismatch",
        ),
        (
            swap_req("SAMSUNG-USDT-SWAP", "0.015", "42.35", None, spec.clone())?,
            BASE_TS + 10,
            "rwa_qty_lot_grid_mismatch",
        ),
        (
            swap_req("SAMSUNG-USDT-SWAP", "0.02", "42.35", None, spec)?,
            BASE_TS + 61,
            "rwa_snapshot_stale",
        ),
        (
            swap_req(
                "SAMSUNG-USDT-SWAP",
                "0.02",
                "42.35",
                None,
                Some(samsung_spec(2, "1")?),
            )?,
            BASE_TS + 10,
            "rwa_revision_changed",
        ),
        (
            swap_req("SAMSUNG-USDT-SWAP", "0.02", "42.35", None, None)?,
            BASE_TS + 10,
            "rwa_missing_order_spec",
        ),
        (
            swap_req("005930", "1", "42.35", None, None)?,
            BASE_TS + 10,
            "rwa_symbol_confusion_krx_spot_symbol",
        ),
    ];
    for (idx, (req, ts, expected)) in cases.into_iter().enumerate() {
        assert_eq!(
            submit_one(
                &rt,
                &client,
                &ledger,
                &req,
                "10000",
                ts,
                u32::try_from(idx + 1)?
            )?,
            Err(OkxOrderError::PreSendRejected {
                reason: expected.to_owned()
            })
        );
    }
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn rwa_guard_blocks_notional_limit_and_oauth_gate_rwa_confusion_zero_http() -> TestResult {
    let server = MockLoopback::start(Vec::new())?;
    let mut registry = RwaRegistry::okx_observed_kr_equities(instant(BASE_TS)?, 1)?;
    let key = RwaInstrumentKey::new(Venue::Okx, "SAMSUNG-USDT-SWAP", Product::Linear);
    let mut mult_snap = registry.get(&key).ok_or("missing samsung")?.clone();
    mult_snap.ct_val = dec("10")?;
    registry.upsert(mult_snap)?;
    let client = api_order_client(&server.origin)?.with_rwa_guard(registry.clone(), 60)?;
    let ledger = CountingLedger::new();
    let rt = runtime()?;

    let notional_req = swap_req(
        "SAMSUNG-USDT-SWAP",
        "5",
        "50",
        None,
        Some(samsung_spec(1, "10")?),
    )?;
    assert_eq!(
        submit_one(
            &rt,
            &client,
            &ledger,
            &notional_req,
            "1000",
            BASE_TS + 10,
            20
        )?,
        Err(OkxOrderError::PreSendRejected {
            reason: "rwa_notional_limit_exceeded".to_owned()
        })
    );

    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-rwa", "tok-rwa")?;
    let oauth_gate =
        OkxOAuthOrderGate::new(&server.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?
            .with_rwa_guard(registry, 60)?;
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "1000", BASE_TS + 10_000)?;
    let ikey = intent_key("SAMSUNG-USDT-SWAP", OrderSide::Buy, 21);
    let app = approval_single(&sc, &ikey, &notional_req)?;
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-rwa",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };
    assert_eq!(
        rt.block_on(oauth_gate.submit_order(
            &bind,
            &make_guard(&pol, &app, &ikey, &sc),
            &notional_req,
            None,
            &ledger,
            &clock_at(BASE_TS + 10)?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "rwa_notional_limit_exceeded".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn rwa_guard_blocks_suspended_and_delisted_instruments_with_zero_http_and_zero_claims() -> TestResult
{
    let server = MockLoopback::start(Vec::new())?;
    let mut registry = RwaRegistry::okx_observed_kr_equities(instant(BASE_TS)?, 1)?;
    let key = RwaInstrumentKey::new(Venue::Okx, "SAMSUNG-USDT-SWAP", Product::Linear);
    let ledger = CountingLedger::new();
    let rt = runtime()?;
    let req = swap_req(
        "SAMSUNG-USDT-SWAP",
        "0.05",
        "42.35",
        None,
        Some(samsung_spec(1, "1")?),
    )?;

    for (state, expected) in [
        (RwaTradingState::Suspended, "rwa_instrument_suspended"),
        (RwaTradingState::Delisted, "rwa_instrument_delisted"),
    ] {
        let mut snap = registry.get(&key).ok_or("missing samsung")?.clone();
        snap.state = state;
        registry.upsert(snap)?;
        let client = api_order_client(&server.origin)?.with_rwa_guard(registry.clone(), 60)?;
        assert_eq!(
            submit_one(&rt, &client, &ledger, &req, "10000", BASE_TS + 10, 1)?,
            Err(OkxOrderError::PreSendRejected {
                reason: expected.to_owned()
            })
        );
    }
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}
