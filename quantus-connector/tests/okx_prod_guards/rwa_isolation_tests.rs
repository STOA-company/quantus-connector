use quantus_connector::{
    ApprovalRecord, Mode, OkxOrderDispatchOutcome, OkxOrderError, OkxOrderRowOutcome,
    OkxOrderSubmitOutcome, OkxRwaOrderSpec, OrderSide, PayloadFingerprint, Product,
    RwaInstrumentKey, RwaRegistry, RwaTradingState, Venue,
};

use crate::{
    ledger::CountingLedger,
    support::{
        api_order_client, approval_single, clock_at, deadline, dec, instant, intent_key,
        make_guard, policy, runtime, scope, swap_req, MockLoopback, TestResult, BASE_TS,
    },
};

fn spec_for(
    revision: u64,
    tick: &str,
    lot: &str,
) -> Result<OkxRwaOrderSpec, Box<dyn std::error::Error>> {
    Ok(OkxRwaOrderSpec {
        expected_revision: revision,
        expected_tick_sz: dec(tick)?,
        expected_lot_sz: dec(lot)?,
        expected_ct_val: dec("1")?,
    })
}

fn try_submit(
    rt: &tokio::runtime::Runtime,
    client: &quantus_connector::OkxOrderClient,
    ledger: &CountingLedger,
    req: &quantus_connector::OkxNewOrderRequest,
    now_secs: i64,
    leg: u32,
) -> Result<Result<OkxOrderSubmitOutcome, OkxOrderError>, Box<dyn std::error::Error>> {
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "100000", now_secs + 600)?;
    let key = intent_key(&req.inst_id, OrderSide::Buy, leg);
    let app = approval_single(&sc, &key, req)?;
    let g = make_guard(&pol, &app, &key, &sc);
    Ok(rt.block_on(client.submit_order(&g, req, None, ledger, &clock_at(now_secs)?, deadline()?)))
}

fn try_submit_with_placeholder_approval(
    rt: &tokio::runtime::Runtime,
    client: &quantus_connector::OkxOrderClient,
    ledger: &CountingLedger,
    req: &quantus_connector::OkxNewOrderRequest,
    now_secs: i64,
    leg: u32,
) -> Result<Result<OkxOrderSubmitOutcome, OkxOrderError>, Box<dyn std::error::Error>> {
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "100000", now_secs + 600)?;
    let key = intent_key(&req.inst_id, OrderSide::Buy, leg);
    let app = ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: PayloadFingerprint::parse_hex("0".repeat(64))?,
        generation: 1,
        approval_ref: "app-confused-01".to_owned(),
        approved_at: instant(BASE_TS)?,
    };
    let g = make_guard(&pol, &app, &key, &sc);
    Ok(rt.block_on(client.submit_order(&g, req, None, ledger, &clock_at(now_secs)?, deadline()?)))
}

fn registry_with_stale_samsung() -> Result<RwaRegistry, Box<dyn std::error::Error>> {
    let mut registry = RwaRegistry::okx_observed_kr_equities(instant(BASE_TS)?, 1)?;
    let sam_key = RwaInstrumentKey::new(Venue::Okx, "SAMSUNG-USDT-SWAP", Product::Linear);
    let mut stale_sam = registry.get(&sam_key).ok_or("missing samsung")?.clone();
    stale_sam.observed_at = instant(BASE_TS - 120)?;
    registry.upsert(stale_sam)?;
    for id in ["SKHYNIX-USDT-SWAP", "HYUNDAI-USDT-SWAP"] {
        let key = RwaInstrumentKey::new(Venue::Okx, id, Product::Linear);
        let mut fresh = registry.get(&key).ok_or("missing inst")?.clone();
        fresh.observed_at = instant(BASE_TS + 100)?;
        registry.upsert(fresh)?;
    }
    Ok(registry)
}

fn assert_accepted_ord_id(outcome: &OkxOrderSubmitOutcome, expected: &str) {
    assert!(matches!(
        outcome,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted { ref ord_id, .. }),
            ..
        } if ord_id == expected
    ));
}

#[test]
fn rwa_stale_and_krx_confusion_hold_only_affected_symbol_while_skhynix_and_hyundai_dispatch(
) -> TestResult {
    let server = MockLoopback::start(vec![
        (
            200,
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-sk-ok","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
                .to_owned(),
        ),
        (
            200,
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-hy-ok","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
                .to_owned(),
        ),
    ])?;
    let rt = runtime()?;
    let ledger = CountingLedger::new();
    let client =
        api_order_client(&server.origin)?.with_rwa_guard(registry_with_stale_samsung()?, 60)?;

    let sam_req = swap_req(
        "SAMSUNG-USDT-SWAP",
        "0.05",
        "42.35",
        None,
        Some(spec_for(1, "0.01", "0.01")?),
    )?;
    assert_eq!(
        try_submit(&rt, &client, &ledger, &sam_req, BASE_TS + 120, 1)?,
        Err(OkxOrderError::PreSendRejected {
            reason: "rwa_snapshot_stale".to_owned()
        })
    );
    for confused in ["005930", "A005930"] {
        let bad = swap_req(confused, "1", "42.35", None, None)?;
        assert_eq!(
            try_submit(&rt, &client, &ledger, &bad, BASE_TS + 120, 2)?,
            Err(OkxOrderError::PreSendRejected {
                reason: "rwa_symbol_confusion_krx_spot_symbol".to_owned()
            })
        );
    }
    let bad_ks = swap_req("005930.KS", "1", "42.35", None, None)?;
    assert_eq!(
        try_submit_with_placeholder_approval(&rt, &client, &ledger, &bad_ks, BASE_TS + 120, 2)?,
        Err(OkxOrderError::PreSendRejected {
            reason: "rwa_symbol_confusion_krx_spot_symbol".to_owned()
        })
    );

    let sk_req = swap_req(
        "SKHYNIX-USDT-SWAP",
        "0.005",
        "135.4",
        None,
        Some(spec_for(1, "0.1", "0.001")?),
    )?;
    assert_accepted_ord_id(
        &try_submit(&rt, &client, &ledger, &sk_req, BASE_TS + 120, 3)??,
        "ord-sk-ok",
    );

    let hy_req = swap_req(
        "HYUNDAI-USDT-SWAP",
        "0.05",
        "180.05",
        None,
        Some(spec_for(1, "0.01", "0.01")?),
    )?;
    assert_accepted_ord_id(
        &try_submit(&rt, &client, &ledger, &hy_req, BASE_TS + 120, 4)??,
        "ord-hy-ok",
    );

    assert_eq!(ledger.claim_calls(), 2);
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn rwa_suspended_delisted_and_unit_changes_hold_only_affected_instrument_zero_http() -> TestResult {
    let server = MockLoopback::start(vec![(
        200,
        r#"{"code":"0","msg":"","data":[{"ordId":"ord-hy-live","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
            .to_owned(),
    )])?;
    let mut registry = RwaRegistry::okx_observed_kr_equities(instant(BASE_TS)?, 1)?;
    let sam_key = RwaInstrumentKey::new(Venue::Okx, "SAMSUNG-USDT-SWAP", Product::Linear);
    let rt = runtime()?;
    let ledger = CountingLedger::new();
    let sam_req = swap_req(
        "SAMSUNG-USDT-SWAP",
        "0.05",
        "42.35",
        None,
        Some(spec_for(1, "0.01", "0.01")?),
    )?;

    let mut snap = registry.get(&sam_key).ok_or("missing samsung")?.clone();
    for (state, expected) in [
        (RwaTradingState::Suspended, "rwa_instrument_suspended"),
        (RwaTradingState::Delisted, "rwa_instrument_delisted"),
    ] {
        snap.state = state;
        registry.upsert(snap.clone())?;
        let client = api_order_client(&server.origin)?.with_rwa_guard(registry.clone(), 60)?;
        assert_eq!(
            try_submit(&rt, &client, &ledger, &sam_req, BASE_TS + 10, 5)?,
            Err(OkxOrderError::PreSendRejected {
                reason: expected.to_owned()
            })
        );
    }

    snap.state = RwaTradingState::Live;
    snap.lot_sz = dec("0.05")?;
    snap.min_sz = dec("0.05")?;
    registry.upsert(snap)?;
    let client = api_order_client(&server.origin)?.with_rwa_guard(registry, 60)?;
    assert_eq!(
        try_submit(&rt, &client, &ledger, &sam_req, BASE_TS + 10, 6)?,
        Err(OkxOrderError::PreSendRejected {
            reason: "rwa_lot_sz_changed".to_owned()
        })
    );

    let hy_req = swap_req(
        "HYUNDAI-USDT-SWAP",
        "0.05",
        "180.05",
        None,
        Some(spec_for(1, "0.01", "0.01")?),
    )?;
    let hy_out = try_submit(&rt, &client, &ledger, &hy_req, BASE_TS + 10, 7)??;
    assert!(matches!(
        hy_out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted { ref ord_id, .. }),
            ..
        } if ord_id == "ord-hy-live"
    ));

    assert_eq!(ledger.claim_calls(), 1);
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
