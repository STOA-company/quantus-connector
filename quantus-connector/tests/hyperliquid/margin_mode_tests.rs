//! New exposure needs fresh proof of isolated margin for this wallet and coin.
use quantus_connector::{
    hl_order_fingerprint, HlEnv, HlErrorKind, HlMarginMode, HlMarginModeEvidence, HlOrderClient,
    HlOrderSubmitOutcome, HlWriteGuard, LedgerState, Mode, OrderSide,
};

use crate::{
    exposure_harness::{at_secs, filled, order_intent, Rig, Snap},
    support::{
        fetch_hl_catalog, hl_approval, hl_policy, hl_scope, test_builder, test_clock,
        test_deadline, test_signer, SequenceClock, TestResult, NOW_SECS, TEST_USER_ADDR,
    },
};

const WALLET: &str = "0xa400000000000000000000000000000000000001";

fn evidence(
    env: HlEnv,
    wallet: &str,
    coin: &str,
    mode: HlMarginMode,
    at: i64,
) -> TestResult<Option<HlMarginModeEvidence>> {
    Ok(Some(HlMarginModeEvidence::new(
        env,
        wallet,
        coin,
        mode,
        3,
        at_secs(at)?,
    )?))
}

#[test]
fn increase_without_matching_isolated_evidence_never_claims_or_sends() -> TestResult {
    use HlMarginMode::{Cross, Isolated};
    let rig = Rig::new(WALLET, vec![filled(1, "0.01"), filled(2, "0.01")])?;
    let client = rig.client()?;
    let order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;
    let testnet = HlEnv::Testnet;
    for (reason, margin) in [
        ("hl_margin_mode_evidence_missing", None),
        (
            "hl_margin_mode_not_isolated",
            evidence(testnet, WALLET, "BTC", Cross, 0)?,
        ),
        (
            "hl_margin_mode_wallet_mismatch",
            evidence(testnet, TEST_USER_ADDR, "BTC", Isolated, 0)?,
        ),
        (
            "hl_margin_mode_coin_mismatch",
            evidence(testnet, WALLET, "ETH", Isolated, 0)?,
        ),
        (
            "hl_margin_mode_env_mismatch",
            evidence(HlEnv::Mainnet, WALLET, "BTC", Isolated, 0)?,
        ),
    ] {
        let mut bad = order.clone();
        bad.margin_mode = margin;
        assert_eq!(rig.expect_refused(&client, 1, &bad, 0)?, reason);
    }
    for at in [-61, 5] {
        let mut bad = order.clone();
        bad.margin_mode = evidence(testnet, WALLET, "BTC", Isolated, at)?;
        let err = rig.submit(&client, 1, &bad, 0)?.err().ok_or("accepted")?;
        assert_eq!(err.kind, HlErrorKind::InvalidOrderSpec, "{err:?}");
    }
    assert!(HlMarginModeEvidence::new(testnet, WALLET, "BTC", Isolated, 0, at_secs(0)?).is_err());

    // A flat wallet with proof may open; closing needs no proof at all, not even under cross margin.
    rig.expect_sent(&client, 2, &order, 0)?;
    let held = Snap::holding("1000", "500", "0.01").at(5);
    let mut close = rig.btc(OrderSide::Sell, "0.01", held)?;
    close.reduce_only = true;
    close.margin_mode = None;
    rig.expect_sent(&client, 3, &close, 5)?;
    assert_eq!(rig.ledger.claim_calls(), 2);
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}

#[test]
fn exposure_evidence_is_bound_to_wallet_coin_and_exchange_time() -> TestResult {
    let rig = Rig::new("0xa400000000000000000000000000000000000002", vec![])?;
    let client = rig.client()?;
    let order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;

    let mut other_wallet = order.clone();
    other_wallet.exposure.trading_user_address = TEST_USER_ADDR.to_owned();
    let mut other_coin = order.clone();
    other_coin.exposure.coin = "ETH".to_owned();
    let mut lagging = order.clone();
    lagging.exposure.exchange_time_ms -= 60_001;
    let mut leading = order.clone();
    leading.exposure.exchange_time_ms += 5_001;
    for (reason, bad) in [
        ("hl_exposure_wallet_mismatch", other_wallet),
        ("hl_exposure_coin_mismatch", other_coin),
        ("hl_exposure_exchange_time_skew", lagging),
        ("hl_exposure_exchange_time_skew", leading),
    ] {
        assert_eq!(rig.expect_refused(&client, 1, &bad, 0)?, reason);
    }
    assert!(rig.finish()?.is_empty());
    Ok(())
}

#[test]
fn margin_evidence_is_part_of_the_approval_and_of_its_expiry() -> TestResult {
    let rig = Rig::new("0xa400000000000000000000000000000000000003", vec![])?;
    let wallet = rig.acct.trading_user_address().to_owned();
    let mut order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;
    let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
    let intent = order_intent(1, &order);
    let fp = |o: &_| hl_order_fingerprint(HlEnv::Testnet, &scope, &rig.acct, &intent, o, None);
    let isolated = fp(&order)?;
    let mut cross = order.clone();
    cross.margin_mode = evidence(HlEnv::Testnet, &wallet, "BTC", HlMarginMode::Cross, 0)?;
    let mut absent = order.clone();
    absent.margin_mode = None;
    assert_ne!(isolated, fp(&cross)?);
    assert_ne!(isolated, fp(&absent)?);

    // Valid at the gate, expired two seconds later right before dispatch.
    order.margin_mode = evidence(HlEnv::Testnet, &wallet, "BTC", HlMarginMode::Isolated, -59)?;
    let approval = hl_approval(&intent, &fp(&order)?)?;
    let guard = HlWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
        account: &rig.acct,
        catalog: &rig.catalog,
    };
    let clock = SequenceClock::from_unix_secs(&[NOW_SECS, NOW_SECS + 2])?;
    let client = rig.client()?;
    let out = rig.rt.block_on(client.submit_order(
        &guard,
        &order,
        &rig.ledger,
        &clock,
        test_deadline()?,
    ))?;
    assert!(matches!(
        out,
        HlOrderSubmitOutcome::NotSent { ref record, .. }
            if matches!(record.state, LedgerState::NotSent { .. })
    ));
    assert!(rig.finish()?.is_empty());
    Ok(())
}

#[test]
fn live_mode_requires_declared_single_writer_ownership() -> TestResult {
    let rig = Rig::new(
        TEST_USER_ADDR,
        vec![crate::support::sample_meta_and_ctxs_fixture()],
    )?;
    let env = HlEnv::Mainnet;
    let catalog = fetch_hl_catalog(&rig.rt, &rig.server.origin, env, &test_clock()?)?;
    let builder = test_builder(env, 10)?;
    let mut acct = rig.acct.clone();
    acct.env = env;
    let mut order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;
    order.attach_builder = true;
    order.market_ref.env = env;
    order.exposure.env = env;
    order.margin_mode = evidence(env, TEST_USER_ADDR, "BTC", HlMarginMode::Isolated, 0)?;
    let (scope, policy) = (hl_scope(Mode::Live), hl_policy(Mode::Live, "50000")?);
    let intent = order_intent(1, &order);
    let fp = hl_order_fingerprint(env, &scope, &acct, &intent, &order, Some(&builder))?;
    let approval = hl_approval(&intent, &fp)?;
    let guard = HlWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let mut cfg = rig.config().with_builder(builder);
    cfg.env = env;
    cfg.account = acct.clone();
    cfg.feature_gate = cfg.feature_gate.with_allow_mainnet_live(true);
    let client = HlOrderClient::new(cfg, test_signer(true)?)?;
    let err = rig
        .rt
        .block_on(client.submit_order(
            &guard,
            &order,
            &rig.ledger,
            &test_clock()?,
            test_deadline()?,
        ))
        .err()
        .ok_or("live order without ownership was accepted")?;
    assert_eq!(err.kind, HlErrorKind::LiveModeForbidden);
    assert_eq!(err.reason, "hl_live_requires_exposure_owner_since");
    assert_eq!(rig.ledger.claim_calls(), 0);
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}
