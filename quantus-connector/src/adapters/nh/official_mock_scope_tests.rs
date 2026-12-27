//! Opt-in official NH mock server: `Prod`, `Mode::Live`, and Layer 2 path-origin pins (0 HTTP).
use qb_types::{Currency, Money, Price, Qty};

use super::official_mock_guard_tests::{
    broker, cfg, clock, deadline, key, other, refused, runtime, scope, token_refused,
    token_request, TestResult, BRANDS, LOOP,
};
use crate::{
    adapters::nh::{
        env::{NhBrand, NhEnv, NH_READ_ONLY_POST_PATHS},
        mock_origin::{
            is_permitted_post_target, validate_nh_reconcile_origins, NH_AUTH_ORIGIN_READ_PATHS,
        },
        order_fingerprint::{nh_cancel_fingerprint, nh_order_fingerprint},
        order_wire::{
            NH_KR_BUY_PATH, NH_KR_CANCEL_PATH, NH_KR_SELL_PATH, NH_US_BUY_PATH, NH_US_CANCEL_PATH,
            NH_US_SELL_PATH,
        },
        types::{NhCancelReconcileTarget, NhReconcileTarget},
    },
    test_support::InMemoryLedger,
    ApprovalRecord, Broker, BrokerConfig, Market, Mode, NhCancelOrderRequest, NhNewOrderRequest,
    NhOrderClient, NhWriteGuard, OrderSide, OrderType, PolicySnapshot, Product, Venue,
};

const LIVE: &str = "nh_live_mode_forbidden";

#[test]
fn prod_is_refused_everywhere_even_with_opt_in() -> TestResult {
    let (ledger, rt, clk) = (InMemoryLedger::default(), runtime()?, clock()?);
    for brand in BRANDS {
        for url in [brand.prod_api_base_url(), brand.mock_order_base_url(), LOOP] {
            let build = || cfg(url, None, brand, NhEnv::Prod, "01");
            assert!(refused(broker(build()), LIVE));
            assert!(refused(NhOrderClient::new(build()), LIVE));
            let req = token_request(url, brand, NhEnv::Prod, true);
            assert!(token_refused(&req, LIVE)?);
            let reconcile = validate_nh_reconcile_origins(NhEnv::Prod, brand, url, url, true);
            assert!(refused(reconcile, LIVE));
        }
        // The operator-approved read-only handle keeps working for reads but never reconciles.
        let url = brand.prod_api_base_url();
        let approved = Broker::read_only_with_operator_approval(
            BrokerConfig::new().with_nh(cfg(url, None, brand, NhEnv::Prod, "01")),
            "TEST-1",
            "true",
        )?;
        let target = NhReconcileTarget::us(key(1), "us:0000012346", "AAPL");
        let cancel = NhCancelReconcileTarget::new(key(2), target.clone());
        let demo = scope(Mode::Demo);
        let order = approved.nh_reconcile_order(&demo, &target, &ledger, &clk, deadline()?);
        assert!(refused(rt.block_on(order), LIVE));
        let unknown =
            approved.nh_reconcile_unknown_cancel(&demo, &cancel, &ledger, &clk, deadline()?);
        assert!(refused(rt.block_on(unknown), LIVE));
        assert_eq!(approved.http_attempts(Venue::Nh), Some(0));
    }
    Ok(())
}

fn live_write_refused(brand: NhBrand) -> TestResult {
    let (rt, ledger) = (runtime()?, InMemoryLedger::default());
    let client = NhOrderClient::new(cfg(
        brand.mock_order_base_url(),
        None,
        brand,
        NhEnv::Mock,
        "03",
    ))?;
    let (live, krw, clk) = (scope(Mode::Live), Currency::new("KRW")?, clock()?);
    let now = clk.0;
    let (new_key, cancel_key) = (key(3), key(4));
    let request = NhNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: OrderType::Limit,
        quantity: Qty::parse("10")?,
        price: Some(Price::parse("72000", krw.clone())?),
        kr_venue: None,
    };
    let cancel = NhCancelOrderRequest {
        order_id: "mkt:0000012345".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("10")?,
        original_intent_key: new_key.clone(),
    };
    let policy = PolicySnapshot {
        account_id: super::official_mock_guard_tests::ALIAS.to_owned(),
        venue: Venue::Nh,
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Demo,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("10000000", krw)?,
        expires_at: now,
    };
    let approval = |intent: &crate::IntentKey, fingerprint| ApprovalRecord {
        intent_key: intent.clone(),
        fingerprint,
        generation: 1,
        approval_ref: "apr-nh-open".to_owned(),
        approved_at: now,
    };
    let new_approval = approval(&new_key, nh_order_fingerprint(&live, &new_key, &request)?);
    let new_guard = NhWriteGuard {
        policy: &policy,
        approval: &new_approval,
        intent_key: &new_key,
        scope: &live,
    };
    let placed = client.submit_order(&new_guard, &request, &ledger, &clk, deadline()?);
    assert!(refused(rt.block_on(placed), LIVE));
    let cancel_approval = approval(
        &cancel_key,
        nh_cancel_fingerprint(&live, &cancel_key, &cancel)?,
    );
    let cancel_guard = NhWriteGuard {
        policy: &policy,
        approval: &cancel_approval,
        intent_key: &cancel_key,
        scope: &live,
    };
    let cancelled = client.cancel_order(&cancel_guard, &cancel, &ledger, &clk, deadline()?);
    assert!(refused(rt.block_on(cancelled), LIVE));
    assert_eq!(client.http_attempts(), 0);
    Ok(())
}

#[test]
fn live_mode_is_refused_before_any_http_with_opt_in() -> TestResult {
    let (rt, ledger, clk) = (runtime()?, InMemoryLedger::default(), clock()?);
    for brand in BRANDS {
        let handle = broker(cfg(
            brand.mock_order_base_url(),
            None,
            brand,
            NhEnv::Mock,
            "03",
        ))?;
        let target = NhReconcileTarget::us(key(1), "us:0000012346", "AAPL");
        let cancel = NhCancelReconcileTarget::new(key(2), target.clone());
        let live = scope(Mode::Live);
        let order = handle.nh_reconcile_order(&live, &target, &ledger, &clk, deadline()?);
        assert!(refused(rt.block_on(order), LIVE));
        let unknown =
            handle.nh_reconcile_unknown_cancel(&live, &cancel, &ledger, &clk, deadline()?);
        assert!(refused(rt.block_on(unknown), LIVE));
        assert_eq!(handle.http_attempts(Venue::Nh), Some(0));
        live_write_refused(brand)?;
    }
    Ok(())
}

#[test]
fn layer2_pins_api_origin_to_three_auth_read_paths() {
    let writes = [
        NH_KR_BUY_PATH,
        NH_KR_SELL_PATH,
        NH_KR_CANCEL_PATH,
        NH_US_BUY_PATH,
        NH_US_SELL_PATH,
        NH_US_CANCEL_PATH,
    ];
    assert_eq!(NH_AUTH_ORIGIN_READ_PATHS.len(), 3);
    for brand in BRANDS {
        let (mock, api) = (brand.mock_order_base_url(), brand.prod_api_base_url());
        let foreign = other(brand).mock_order_base_url();
        for path in NH_READ_ONLY_POST_PATHS.iter().copied().chain(writes) {
            let auth_read = NH_AUTH_ORIGIN_READ_PATHS.contains(&path);
            let permit = |env, origin, allow| {
                is_permitted_post_target(env, brand, origin, path, false, allow)
            };
            assert!(permit(NhEnv::Mock, mock, true), "{path}");
            assert_eq!(permit(NhEnv::Mock, api, true), auth_read, "{path}");
            assert!(!permit(NhEnv::Mock, foreign, true), "{path}");
            assert!(!permit(NhEnv::Mock, mock, false), "{path}");
            assert!(!permit(NhEnv::Mock, api, false), "{path}");
            assert!(!permit(NhEnv::Prod, mock, true), "{path}");
            assert!(!permit(NhEnv::Prod, api, true), "{path}");
            assert!(permit(NhEnv::Mock, LOOP, false), "{path}");
        }
    }
}
