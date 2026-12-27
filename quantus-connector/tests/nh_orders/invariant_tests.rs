use crate::wire_fixtures::{kr_ack, kr_inquiry, kr_parent_row, us_inquiry, KrInquiryRow};
use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    AttemptOutcome, Broker, BrokerConfig, ClaimRequest, Market, Mode, NhKrVenue, NhOrderClient,
    NhOrderDispatchOutcome, NhOrderSubmitOutcome, NhReconcileTarget, OrderLedgerPort, OrderSide,
    PayloadFingerprint, ReconcileStatus,
};

use crate::{
    pg_faithful_ledger::{
        PgFaithfulTestLedger, ERR_ACCEPTED_EXCEEDS_REQUESTED, ERR_ACCOUNT_MISMATCH,
        ERR_RECONCILE_CONFLICT,
    },
    server::{
        deadline, expect_known, fixed_clock, guard, intent, kr_limit_req, ledger_with_gen,
        nh_scope, order_approval, policy, runtime, unlocked_nh_config, us_unexec_row,
        OrderLoopbackServer, TestResult,
    },
};

fn kr_daily_row(itg_no: &'static str, filled: &'static str, rem: &'static str) -> KrInquiryRow {
    kr_parent_row(itg_no, None, "72000", ["10", filled, "0", rem])
}

fn assert_pg_faithful_vendor_and_qty_guards(
    rt: &tokio::runtime::Runtime,
    ledger: &PgFaithfulTestLedger,
    key: &quantus_connector::IntentKey,
    base_snap: &quantus_connector::ReconcileSnapshot,
    now: qb_types::time::UtcInstant,
) -> TestResult {
    let mut wrong_vendor = base_snap.clone();
    wrong_vendor.vendor_id = "itg:0090001".to_owned();
    assert!(matches!(
        rt.block_on(ledger.save_reconcile(key, &wrong_vendor)),
        Err(ref e) if e.reason == ERR_RECONCILE_CONFLICT
    ));
    let mut wrong_acct = base_snap.clone();
    wrong_acct.account_id = "acct-other".to_owned();
    assert!(matches!(
        rt.block_on(ledger.save_reconcile(key, &wrong_acct)),
        Err(ref e) if e.reason == ERR_ACCOUNT_MISMATCH
    ));

    let k_over = intent("005930", OrderSide::Buy, 99);
    let claim = ClaimRequest {
        intent_key: k_over.clone(),
        fingerprint: PayloadFingerprint::parse_hex(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )?,
        client_order_id: k_over.client_order_id(),
        requested_qty: Qty::parse("5")?,
        order_currency: Currency::new("KRW")?,
        generation: 1,
        claimed_at: now,
    };
    rt.block_on(ledger.claim_sending(&claim))?;
    let over = AttemptOutcome::Accepted {
        vendor_id: "mkt:0009999".to_owned(),
        accepted_qty: Qty::parse("6")?,
        observed_at: now,
    };
    assert!(matches!(
        rt.block_on(ledger.record_outcome(&k_over, 1, &over)),
        Err(ref e) if e.reason == ERR_ACCEPTED_EXCEEDS_REQUESTED
    ));
    Ok(())
}

fn inv1_replies() -> Result<Vec<crate::server::MockReply>, serde_json::Error> {
    Ok(vec![
        kr_ack("0008901")?,
        kr_inquiry(&[kr_daily_row("0090001", "4", "6")])?,
        kr_inquiry(&[kr_daily_row("0090001", "4", "6")])?,
        kr_inquiry(&[kr_daily_row("0090001", "10", "0")])?,
        kr_inquiry(&[kr_daily_row("0090001", "10", "0")])?,
    ])
}

#[test]
fn invariant_1_and_5_kr_leading_zero_vendor_id_reconcile_zero_conflicts() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(inv1_replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let (kr_sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );

    let key = intent("005930", OrderSide::Buy, 1);
    let req = kr_limit_req(OrderSide::Buy, "10", "72000", Some(NhKrVenue::Krx))?;
    let app = order_approval(&kr_sc, &key, &req, 1, now)?;
    let sub = rt.block_on(client.submit_order(
        &guard(&pol, &app, &key, &kr_sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(sub, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Accepted(ref r), .. } if r.order_id == "mkt:0008901")
    );

    let krw = Price::parse("72000", Currency::new("KRW")?)?;
    let target = NhReconcileTarget::kr(
        key.clone(),
        "mkt:0008901",
        "005930",
        OrderSide::Buy,
        Qty::parse("10")?,
        krw.clone(),
    )
    .with_kr_venue(NhKrVenue::Krx)
    .with_trade_date("20261127");

    ledger.inject_fail_next_save_reconcile("injected_save_reconcile_err");
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));

    let snap1 = expect_known(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &target, &ledger, &clock, deadline()?))?,
        "partial",
    )?;
    assert_eq!(
        (
            snap1.vendor_id.as_str(),
            snap1.status,
            snap1.cumulative_filled.value().as_str()
        ),
        ("mkt:0008901", ReconcileStatus::Open, "4")
    );
    assert_pg_faithful_vendor_and_qty_guards(&rt, &ledger, &key, &snap1, now)?;

    let snap2 = expect_known(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &target, &ledger, &clock, deadline()?))?,
        "full",
    )?;
    assert_eq!(
        (
            snap2.vendor_id.as_str(),
            snap2.status,
            snap2.open_remaining.value().as_str()
        ),
        ("mkt:0008901", ReconcileStatus::Closed, "0")
    );

    let stripped = NhReconcileTarget::kr(
        key,
        "mkt:8901",
        "005930",
        OrderSide::Buy,
        Qty::parse("10")?,
        krw,
    )
    .with_trade_date("20261127");
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &stripped, &ledger, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}

#[test]
fn invariant_2_ambiguous_kr_and_us_candidates_fail_closed_zero_save() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![
        kr_inquiry(&[
            kr_daily_row("90101", "4", "6"),
            kr_daily_row("90102", "10", "0"),
        ])?,
        us_inquiry(&[
            us_unexec_row("0007701", "2", "0", "0", "2"),
            us_unexec_row("0007701", "2", "2", "0", "0"),
        ])?,
    ])?;

    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, true)?))?;
    let ledger = ledger_with_gen(1)?;

    let k_kr = intent("005930", OrderSide::Buy, 11);
    ledger.seed_accepted(&k_kr, "mkt:0008911", "10", "KRW", now)?;
    let kr_target = NhReconcileTarget::kr(
        k_kr,
        "mkt:0008911",
        "005930",
        OrderSide::Buy,
        Qty::parse("10")?,
        Price::parse("72000", Currency::new("KRW")?)?,
    )
    .with_trade_date("20261127");
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&nh_scope(Market::Kr, Mode::Demo), &kr_target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_kr_order_linkage_ambiguous"
    ));

    let k_us = intent("AAPL", OrderSide::Buy, 12);
    ledger.seed_accepted(&k_us, "us:0007701", "2", "USD", now)?;
    let us_target = NhReconcileTarget::us(k_us, "us:0007701", "AAPL").with_trade_date("20261127");
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&nh_scope(Market::Us, Mode::Demo), &us_target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_reconcile_ambiguous_us_candidates"
    ));
    assert_eq!((ledger.save_reconcile_calls(), srv.finish()?.len()), (0, 2));
    Ok(())
}
