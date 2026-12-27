use qb_types::{
    time::{FixedClock, UtcInstant},
    Currency, Money, Price, Qty,
};
use quantus_connector::{
    ApprovalRecord, Market, Mode, OrderGate, OrderGateConfig, OrderGateError, OrderRequest,
    OrderSide, OrderType, PayloadFingerprint, PolicySnapshot, Product, TimeInForce, Venue,
};

use crate::{
    broker::MockOrderBroker,
    ledger::{
        deadline, fixed_clock, instant, runtime, sample_intent, sample_request, valid_approval,
        valid_policy, InMemoryOrderLedger, TestResult, BASE_UNIX_SECS,
    },
};

#[test]
fn intent_key_six_fields_and_normalized_payload_fingerprint() -> TestResult {
    let key_a = sample_intent("acct-paper-01", 1);
    let mut key_b = key_a.clone();
    key_b.leg_seq = 2;
    assert_ne!(key_a, key_b);
    assert_ne!(key_a.client_order_id(), key_b.client_order_id());
    assert_eq!(key_a.client_order_id().len(), 32);

    let req_1 = sample_request(key_a.clone(), "10.0", "72000.00", Mode::Paper, "req-001")?;
    let req_2 = sample_request(key_a, "10.000", "72000", Mode::Paper, "req-999")?;
    let fp_1 = PayloadFingerprint::compute(&req_1)?;
    let fp_2 = PayloadFingerprint::compute(&req_2)?;
    assert_eq!(fp_1, fp_2);
    assert_eq!(fp_1.as_str().len(), 64);

    let mut req_price = req_1.clone();
    req_price.price = Price::parse("72100", Currency::new("KRW")?)?;
    assert_ne!(fp_1, PayloadFingerprint::compute(&req_price)?);

    let mut req_qty = req_1.clone();
    req_qty.quantity = Qty::parse("11")?;
    assert_ne!(fp_1, PayloadFingerprint::compute(&req_qty)?);

    let mut req_side = req_1.clone();
    req_side.intent_key.side = OrderSide::Sell;
    assert_ne!(fp_1, PayloadFingerprint::compute(&req_side)?);

    let mut req_type = req_1.clone();
    req_type.order_type = OrderType::Market;
    assert_ne!(fp_1, PayloadFingerprint::compute(&req_type)?);

    let mut req_tif = req_1;
    req_tif.time_in_force = TimeInForce::Ioc;
    assert_ne!(fp_1, PayloadFingerprint::compute(&req_tif)?);
    Ok(())
}

#[test]
fn policy_approval_and_ledger_failures_emit_zero_broker_writes() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let broker = MockOrderBroker::start(Vec::new())?;
    let gate = OrderGate::new(OrderGateConfig::new(broker.origin.clone()))?;
    let ledger = InMemoryOrderLedger::new();
    ledger.set_account_generation("acct-paper-01", 7);
    let rt = runtime()?;

    let req = sample_request(
        sample_intent("acct-paper-01", 1),
        "10",
        "72000",
        Mode::Paper,
        "req-policy-guard",
    )?;
    let base_policy = valid_policy("acct-paper-01", 7, "1000000", expires)?;
    let base_approval = valid_approval(&req, 7, now)?;

    for (pol, expected_reason) in build_policy_rejection_cases(&base_policy, now)? {
        assert_eq!(
            rt.block_on(gate.submit_order(
                &pol,
                &base_approval,
                &req,
                &ledger,
                &clock,
                deadline()?
            )),
            Err(OrderGateError::PolicyRejected {
                reason: expected_reason.to_owned(),
            })
        );
    }

    let live_req = sample_request(
        sample_intent("acct-paper-01", 1),
        "10",
        "72000",
        Mode::Live,
        "req-live",
    )?;
    let live_approval = valid_approval(&live_req, 7, now)?;
    assert_eq!(
        rt.block_on(gate.submit_order(
            &base_policy,
            &live_approval,
            &live_req,
            &ledger,
            &clock,
            deadline()?,
        )),
        Err(OrderGateError::PolicyRejected {
            reason: "live_mode_forbidden".to_owned(),
        })
    );

    assert_approval_and_ledger_rejections(
        &rt,
        &gate,
        &ledger,
        &clock,
        &base_policy,
        &base_approval,
        &req,
    )?;

    let stats = broker.finish()?;
    assert_eq!(stats.received_writes, 0);
    assert_eq!(stats.duplicate_writes, 0);
    Ok(())
}

fn build_policy_rejection_cases(
    base: &PolicySnapshot,
    now: UtcInstant,
) -> Result<Vec<(PolicySnapshot, &'static str)>, Box<dyn std::error::Error>> {
    let mut cases = Vec::new();

    let mut dry = base.clone();
    dry.dry_run = true;
    cases.push((dry, "policy_dry_run_active"));

    let mut disallow = base.clone();
    disallow.allow_orders = false;
    cases.push((disallow, "policy_orders_disallowed"));

    let mut revoked = base.clone();
    revoked.revoked = true;
    cases.push((revoked, "policy_revoked"));

    let mut expired_eq = base.clone();
    expired_eq.expires_at = now;
    cases.push((expired_eq, "policy_expired"));

    let mut expired_past = base.clone();
    expired_past.expires_at = instant(BASE_UNIX_SECS - 1)?;
    cases.push((expired_past, "policy_expired"));

    let mut wrong_acct = base.clone();
    wrong_acct.account_id = "acct-other".to_owned();
    cases.push((wrong_acct, "policy_account_mismatch"));

    let mut wrong_market = base.clone();
    wrong_market.market = Market::Us;
    cases.push((wrong_market, "policy_market_mismatch"));

    let mut wrong_venue = base.clone();
    wrong_venue.venue = Venue::Binance;
    cases.push((wrong_venue, "policy_venue_mismatch"));

    let mut wrong_product = base.clone();
    wrong_product.product = Product::Linear;
    cases.push((wrong_product, "policy_product_mismatch"));

    let mut wrong_mode = base.clone();
    wrong_mode.mode = Mode::Demo;
    cases.push((wrong_mode, "policy_mode_mismatch"));

    let mut over_limit = base.clone();
    over_limit.max_notional = Money::parse("700000", Currency::new("KRW")?)?;
    cases.push((over_limit, "policy_notional_limit_exceeded"));

    let mut wrong_ccy = base.clone();
    wrong_ccy.max_notional = Money::parse("1000000", Currency::new("USD")?)?;
    cases.push((wrong_ccy, "policy_notional_currency_mismatch"));

    let mut live_policy = base.clone();
    live_policy.mode = Mode::Live;
    cases.push((live_policy, "live_mode_forbidden"));

    let mut zero_gen = base.clone();
    zero_gen.generation = 0;
    cases.push((zero_gen, "policy_invalid_generation"));

    Ok(cases)
}

fn assert_approval_and_ledger_rejections(
    rt: &tokio::runtime::Runtime,
    gate: &OrderGate,
    ledger: &InMemoryOrderLedger,
    clock: &FixedClock,
    policy: &PolicySnapshot,
    approval: &ApprovalRecord,
    req: &OrderRequest,
) -> TestResult {
    let mut bad_intent = approval.clone();
    bad_intent.intent_key = sample_intent("acct-paper-01", 99);
    assert_eq!(
        rt.block_on(gate.submit_order(policy, &bad_intent, req, ledger, clock, deadline()?)),
        Err(OrderGateError::ApprovalRejected {
            reason: "approval_intent_key_mismatch".to_owned(),
        })
    );

    let mut bad_fp = approval.clone();
    bad_fp.fingerprint = PayloadFingerprint::parse_hex("0".repeat(64))?;
    assert_eq!(
        rt.block_on(gate.submit_order(policy, &bad_fp, req, ledger, clock, deadline()?)),
        Err(OrderGateError::ApprovalRejected {
            reason: "approval_fingerprint_mismatch".to_owned(),
        })
    );

    let mut bad_gen = approval.clone();
    bad_gen.generation = 6;
    assert_eq!(
        rt.block_on(gate.submit_order(policy, &bad_gen, req, ledger, clock, deadline()?)),
        Err(OrderGateError::ApprovalRejected {
            reason: "approval_generation_mismatch".to_owned(),
        })
    );

    let mut blank_ref = approval.clone();
    blank_ref.approval_ref = "   ".to_owned();
    assert_eq!(
        rt.block_on(gate.submit_order(policy, &blank_ref, req, ledger, clock, deadline()?)),
        Err(OrderGateError::ApprovalRejected {
            reason: "approval_missing_reference".to_owned(),
        })
    );

    let mut stale_policy = policy.clone();
    stale_policy.generation = 5;
    let mut stale_approval = approval.clone();
    stale_approval.generation = 5;
    assert_eq!(
        rt.block_on(gate.submit_order(
            &stale_policy,
            &stale_approval,
            req,
            ledger,
            clock,
            deadline()?,
        )),
        Err(OrderGateError::PolicyRejected {
            reason: "ledger_generation_mismatch_expected_7_actual_5".to_owned(),
        })
    );

    ledger.inject_next_claim_failure("injected_ledger_claim_failure");
    assert_eq!(
        rt.block_on(gate.submit_order(policy, approval, req, ledger, clock, deadline()?)),
        Err(OrderGateError::LedgerUnavailable {
            reason: "injected_ledger_claim_failure".to_owned(),
        })
    );
    Ok(())
}
