use crate::replies::{ack, us_row, AckTr};

use qb_types::Qty;
use quantus_connector::{
    CancelLedgerPort, CancelLinkState, LedgerState, LsCancelDispatchOutcome, LsCancelOrderRequest,
    LsCancelSubmitOutcome, LsOrderClient, LsOrderError, LsUsVenue, LsWriteGuard, Market, OrderSide,
};
use serde_json::json;

use crate::harness::{
    cancel_approval, client, clock, cosaq_page, deadline, instant, intent, ledger_with_gen,
    order_approval, policy, runtime, scope, us_limit_req, us_page_done, write_cfg,
    MockLsOrderServer, MockReply, TestResult, ACCT_REF, FIXED_UNIX_SECS, ORD_DT,
};

fn us_hist_row(mkt: &str, sym: &str, unerc: u64) -> serde_json::Value {
    json!(us_row(
        "0008901",
        "0",
        ("02", mkt, sym, ACCT_REF),
        (5, 5 - unerc, unerc, 0)
    ))
}

fn cancel_guard<'a>(
    policy: &'a quantus_connector::PolicySnapshot,
    approval: &'a quantus_connector::ApprovalRecord,
    intent_key: &'a quantus_connector::IntentKey,
    scope: &'a quantus_connector::Scope,
) -> LsWriteGuard<'a> {
    LsWriteGuard {
        policy,
        approval,
        intent_key,
        scope,
        market_reference_price: None,
    }
}

fn multi_venue_us_client(origin: &str) -> Result<LsOrderClient, Box<dyn std::error::Error>> {
    let mut cfg = write_cfg(origin);
    cfg.us_venue = None;
    Ok(LsOrderClient::new(cfg)?)
}

fn submit_us_order(
    rt: &tokio::runtime::Runtime,
    cli: &LsOrderClient,
    ledger: &crate::harness::PgFaithfulTestLedger,
    sc: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    key: &quantus_connector::IntentKey,
    req: &quantus_connector::LsNewOrderRequest,
) -> TestResult {
    let appr = order_approval(sc, key, req, None, 1)?;
    let guard = cancel_guard(pol, &appr, key, sc);
    drop(rt.block_on(cli.submit_order(&guard, req, ledger, &clock()?, deadline()?))?);
    Ok(())
}

fn mk_us_cancel_req(
    order_id: &str,
    qty: &str,
    venue: Option<LsUsVenue>,
    orig_key: quantus_connector::IntentKey,
) -> Result<LsCancelOrderRequest, Box<dyn std::error::Error>> {
    Ok(LsCancelOrderRequest {
        order_id: order_id.to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse(qty)?,
        us_venue: venue,
        ord_dt: Some(ORD_DT.to_owned()),
        original_intent_key: orig_key,
    })
}

#[test]
fn kr_cancel_validates_original_ledger_and_records_accepted_cancel_ack() -> TestResult {
    let srv = MockLsOrderServer::start(vec![ack(AckTr::KrCancel, "0009101")])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let (sc, pol) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "500000", "KRW", 1)?,
    );
    let (orig_key, cancel_key) = (
        intent("005930", OrderSide::Buy, 1),
        intent("005930", OrderSide::Buy, 2),
    );
    let req = LsCancelOrderRequest {
        order_id: "0008901".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("5")?,
        us_venue: None,
        ord_dt: None,
        original_intent_key: orig_key.clone(),
    };
    let appr = cancel_approval(&sc, &cancel_key, &req, 1)?;
    let guard = cancel_guard(&pol, &appr, &cancel_key, &sc);

    assert!(matches!(
        rt.block_on(cli.cancel_order(&guard, &req, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_cancel_original_intent_not_found"
    ));
    ledger.seed_accepted(&orig_key, "0008901", "5", "KRW", instant(FIXED_UNIX_SECS)?)?;
    let out = rt.block_on(cli.cancel_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::CancelPendingReconcile {
                ref original_order_id,
                ref cancel_order_id,
                ..
            },
            record: Some(ref rec),
            ..
        } if original_order_id == "8901"
            && cancel_order_id == "9101"
            && rec.client_order_id.starts_with("ls-cxl-")
            && matches!(
                rec.state,
                LedgerState::Accepted { ref vendor_id, ref accepted_qty, .. }
                    if vendor_id == "9101" && accepted_qty.value() == "5"
            )
    ));
    assert_eq!(ledger.unresolved_unknown_count(ACCT_REF), 0);

    let nested_key = intent("005930", OrderSide::Buy, 3);
    let nested_req = LsCancelOrderRequest {
        order_id: "9101".to_owned(),
        original_intent_key: cancel_key.clone(),
        ..req
    };
    let nested_appr = cancel_approval(&sc, &nested_key, &nested_req, 1)?;
    let nested_guard = cancel_guard(&pol, &nested_appr, &nested_key, &sc);
    assert!(matches!(
        rt.block_on(cli.cancel_order(&nested_guard, &nested_req, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_cancel_target_is_cancel_intent"
    ));

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen.first().and_then(|r| r.header("tr_cd")),
        Some("CSPAT00801")
    );
    Ok(())
}

#[test]
fn us_cancel_local_ledger_blocks_missing_symbol_and_venue_with_zero_http() -> TestResult {
    let setup_srv = MockLsOrderServer::start(vec![
        ack(AckTr::UsOrderOrCancel, "0008901"),
        ack(AckTr::UsOrderOrCancel, "0008902"),
        MockReply::DropTcp,
    ])?;
    let (rt, clk, ledger) = (runtime()?, clock()?, ledger_with_gen(1)?);
    let setup_cli = multi_venue_us_client(&setup_srv.origin)?;
    let (sc, pol) = (
        scope(Market::Us),
        policy(&scope(Market::Us), "5000", "USD", 1)?,
    );

    let (nyse_key, msft_key, unk_key, untagged_key) = (
        intent("AAPL", OrderSide::Buy, 20),
        intent("MSFT", OrderSide::Buy, 21),
        intent("AAPL", OrderSide::Buy, 22),
        intent("AAPL", OrderSide::Buy, 23),
    );
    let mut nyse_req = us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?;
    nyse_req.us_venue = Some(LsUsVenue::Nyse);
    let msft_req = us_limit_req("MSFT", "5", "400.00", Some(ORD_DT))?;
    let unk_req = us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?;
    for (k, r) in [
        (&nyse_key, &nyse_req),
        (&msft_key, &msft_req),
        (&unk_key, &unk_req),
    ] {
        submit_us_order(&rt, &setup_cli, &ledger, &sc, &pol, k, r)?;
    }
    assert_eq!(setup_srv.finish()?.len(), 3);
    ledger.seed_accepted(
        &untagged_key,
        "0008904",
        "5",
        "USD",
        instant(FIXED_UNIX_SECS)?,
    )?;

    let cancel_srv = MockLsOrderServer::start(vec![])?;
    let cancel_cli = multi_venue_us_client(&cancel_srv.origin)?;
    let claims_before = ledger.claim_calls();
    let cancel_key = intent("AAPL", OrderSide::Buy, 29);
    let cases = [
        (
            mk_us_cancel_req(
                "0008901",
                "5",
                Some(LsUsVenue::Nasdaq),
                intent("AAPL", OrderSide::Buy, 999),
            )?,
            "ls_cancel_original_intent_not_found",
        ),
        (
            mk_us_cancel_req("0008903", "5", Some(LsUsVenue::Nasdaq), unk_key)?,
            "ls_cancel_original_order_unconfirmed",
        ),
        (
            mk_us_cancel_req("0008904", "5", Some(LsUsVenue::Nasdaq), untagged_key)?,
            "ls_us_cancel_original_venue_unverified",
        ),
        (
            mk_us_cancel_req("0008902", "5", Some(LsUsVenue::Nasdaq), msft_key)?,
            "ls_cancel_symbol_mismatch",
        ),
        (
            mk_us_cancel_req("0008901", "5", Some(LsUsVenue::Nasdaq), nyse_key)?,
            "ls_us_cancel_venue_mismatch",
        ),
    ];

    for (req, expected_reason) in cases {
        let appr = cancel_approval(&sc, &cancel_key, &req, 1)?;
        let guard = cancel_guard(&pol, &appr, &cancel_key, &sc);
        assert!(matches!(
            rt.block_on(cancel_cli.cancel_order(&guard, &req, &ledger, &clk, deadline()?)),
            Err(LsOrderError::PreSendRejected { ref reason }) if reason == expected_reason
        ));
    }
    assert_eq!(ledger.claim_calls(), claims_before);
    let seen = cancel_srv.finish()?;
    assert_eq!(seen.len(), 0);
    Ok(())
}

#[test]
fn invariant2_us_cancel_broker_history_conflict_voids_claim_without_cancel_post() -> TestResult {
    let setup_srv = MockLsOrderServer::start(vec![ack(AckTr::UsOrderOrCancel, "0008901")])?;
    let srv = MockLsOrderServer::start(vec![
        us_page_done(cosaq_page(json!([us_hist_row("81", "AAPL", 5)]))),
        us_page_done(cosaq_page(json!([us_hist_row("82", "MSFT", 5)]))),
        us_page_done(cosaq_page(json!([]))),
    ])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let (sc, pol) = (
        scope(Market::Us),
        policy(&scope(Market::Us), "5000", "USD", 1)?,
    );
    let (orig_key, cancel_key) = (
        intent("AAPL", OrderSide::Buy, 30),
        intent("AAPL", OrderSide::Buy, 31),
    );
    let orig_req = us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?;
    submit_us_order(
        &rt,
        &client(&setup_srv.origin)?,
        &ledger,
        &sc,
        &pol,
        &orig_key,
        &orig_req,
    )?;
    assert_eq!(setup_srv.finish()?.len(), 1);
    let claims_before = ledger.claim_calls();

    let cfg_bad = mk_us_cancel_req("0008901", "5", Some(LsUsVenue::Nyse), orig_key)?;
    let appr_m = cancel_approval(&sc, &cancel_key, &cfg_bad, 1)?;
    let g_m = cancel_guard(&pol, &appr_m, &cancel_key, &sc);
    assert!(matches!(
        rt.block_on(cli.cancel_order(&g_m, &cfg_bad, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_us_venue_mismatch"
    ));

    let missing_venue = LsCancelOrderRequest {
        us_venue: None,
        ..cfg_bad.clone()
    };
    assert!(cancel_approval(&sc, &cancel_key, &missing_venue, 1).is_err());
    assert!(matches!(
        rt.block_on(cli.cancel_order(&g_m, &missing_venue, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_us_venue_required"
    ));

    let req = LsCancelOrderRequest {
        us_venue: Some(LsUsVenue::Nasdaq),
        ..cfg_bad
    };
    assert_us_history_rejections(&rt, &cli, &ledger, &sc, &pol, &req)?;
    assert_eq!(ledger.claim_calls(), claims_before);
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|r| r.header("tr_cd") == Some("COSAQ00102")));
    for req_seen in &seen {
        assert_eq!(
            req_seen.body_json()?.pointer("/COSAQ00102InBlock1/OrdDt"),
            Some(&json!(ORD_DT))
        );
    }
    Ok(())
}

fn assert_us_history_rejections(
    rt: &tokio::runtime::Runtime,
    cli: &LsOrderClient,
    ledger: &crate::harness::PgFaithfulTestLedger,
    sc: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    req: &LsCancelOrderRequest,
) -> TestResult {
    let clk = clock()?;
    for (leg, expected_reason) in [
        (32, "ls_us_cancel_venue_mismatch"),
        (33, "ls_us_cancel_symbol_mismatch"),
        (34, "ls_us_cancel_original_order_not_found"),
    ] {
        let key = intent("AAPL", OrderSide::Buy, leg);
        let appr = cancel_approval(sc, &key, req, 1)?;
        let guard = cancel_guard(pol, &appr, &key, sc);
        assert!(matches!(
            rt.block_on(cli.cancel_order(&guard, req, ledger, &clk, deadline()?))?,
            LsCancelSubmitOutcome::Dispatched {
                outcome: LsCancelDispatchOutcome::NotSent { ref reason }, ..
            } if reason.contains(expected_reason)
        ));
        let link = rt
            .block_on(ledger.load_cancel_link(&key))?
            .ok_or("missing cancel link")?;
        assert_eq!(link.link_state, CancelLinkState::VoidNotSent);
        assert!(link.lease_until.is_none());
        assert!(matches!(
            rt.block_on(cli.cancel_order(&guard, req, ledger, &clk, deadline()?))?,
            LsCancelSubmitOutcome::AlreadyRecorded { .. }
        ));
    }
    Ok(())
}

#[test]
fn invariant2_us_cancel_succeeds_when_venue_symbol_and_open_qty_verified() -> TestResult {
    let srv = MockLsOrderServer::start(vec![
        ack(AckTr::UsOrderOrCancel, "0008901"),
        us_page_done(cosaq_page(json!([us_hist_row("82", "AAPL", 3)]))),
        ack(AckTr::UsOrderOrCancel, "0009902"),
    ])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let (sc, pol) = (
        scope(Market::Us),
        policy(&scope(Market::Us), "5000", "USD", 1)?,
    );
    let (orig_key, cancel_key) = (
        intent("AAPL", OrderSide::Buy, 40),
        intent("AAPL", OrderSide::Buy, 41),
    );
    let orig_req = us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?;
    submit_us_order(&rt, &cli, &ledger, &sc, &pol, &orig_key, &orig_req)?;

    let req = mk_us_cancel_req("0008901", "3", Some(LsUsVenue::Nasdaq), orig_key)?;
    let appr = cancel_approval(&sc, &cancel_key, &req, 1)?;
    let guard = cancel_guard(&pol, &appr, &cancel_key, &sc);

    let out = rt.block_on(cli.cancel_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::CancelPendingReconcile {
                ref original_order_id,
                ref cancel_order_id,
                ..
            },
            record: Some(ref rec),
            ..
        } if original_order_id == "8901"
            && cancel_order_id == "9902"
            && rec.client_order_id.starts_with("ls-cxl-")
            && matches!(
                rec.state,
                LedgerState::Accepted { ref vendor_id, ref accepted_qty, .. }
                    if vendor_id == "9902" && accepted_qty.value() == "3"
            )
    ));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 3);
    let post = seen.get(2).ok_or("missing cancel post")?;
    assert_eq!(
        (
            post.method.as_str(),
            post.path.as_str(),
            post.header("tr_cd")
        ),
        ("POST", "/overseas-stock/order", Some("COSAT00301"))
    );
    let body = post.body_json()?;
    assert_eq!(
        body.pointer("/COSAT00301InBlock1/OrdPtnCode"),
        Some(&json!("08"))
    );
    assert_eq!(
        body.pointer("/COSAT00301InBlock1/OrgOrdNo"),
        Some(&json!(8901))
    );
    assert_eq!(
        body.pointer("/COSAT00301InBlock1/BrkTpCode"),
        Some(&json!(""))
    );
    Ok(())
}
