use quantus_connector::{
    okx_order_fingerprint, Mode, OkxOrderError, OkxOrderType, OkxSpotTdMode, OkxSpotTgtCcy,
    OkxWriteGuard, OrderSide, Product,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{okx_batch_approval, okx_intent, okx_order_approval, okx_policy, InMemoryOrderLedger},
    market_notional_tests::{
        policy_err, pre_send_err, spot_base_market, submit_single, swap_market,
    },
    server::{MockOkxOrderServer, TEST_BROKER_CODE},
    wire_tests::{
        api_client, deadline, dec, fixed_clock, okx_scope, runtime, spot_order, swap_order,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn market_reference_px_rejects_missing_non_positive_and_overflow_with_zero_http() -> TestResult {
    let server = MockOkxOrderServer::start(Vec::new())?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let spot = okx_scope(Product::Spot, Mode::Paper);
    let spot_pol = okx_policy(&spot, "500000", 1)?;
    let swap = okx_scope(Product::Linear, Mode::Paper);
    let swap_pol = okx_policy(&swap, "500000", 1)?;

    let req_err = policy_err("policy_market_reference_px_required");
    let non_pos_err = policy_err("policy_non_positive_market_reference_px");
    let sell_none = spot_order(OrderSide::Sell, OkxOrderType::Market, "1", None, None, "sn")?;
    let mut ovf = spot_base_market("2", Some("2"), "ovf")?;
    ovf.sz = Decimal::MAX;

    assert_eq!(
        submit_single(
            &client,
            &ledger,
            &spot,
            &spot_pol,
            &spot_base_market("1", None, "spn")?,
            1
        )?,
        req_err
    );
    assert_eq!(
        submit_single(&client, &ledger, &spot, &spot_pol, &sell_none, 2)?,
        req_err
    );
    assert_eq!(
        submit_single(
            &client,
            &ledger,
            &swap,
            &swap_pol,
            &swap_market("1", None, "swn")?,
            3
        )?,
        req_err
    );
    assert_eq!(
        submit_single(
            &client,
            &ledger,
            &spot,
            &spot_pol,
            &spot_base_market("1", Some("0"), "spz")?,
            4
        )?,
        non_pos_err
    );
    assert_eq!(
        submit_single(
            &client,
            &ledger,
            &swap,
            &swap_pol,
            &swap_market("1", Some("-10"), "swn2")?,
            5
        )?,
        non_pos_err
    );
    assert_eq!(
        submit_single(&client, &ledger, &spot, &spot_pol, &ovf, 6)?,
        pre_send_err("okx_order_notional_overflow")
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

fn with_ref_px(
    mut req: quantus_connector::OkxNewOrderRequest,
    ref_px: &str,
) -> Result<quantus_connector::OkxNewOrderRequest, Box<dyn std::error::Error>> {
    req.market_reference_px = Some(dec(ref_px)?);
    Ok(req)
}

fn assert_ref_px_forbidden(
    client: &quantus_connector::OkxOrderClient,
    ledger: &InMemoryOrderLedger,
    scope: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    req: &quantus_connector::OkxNewOrderRequest,
    td_mode: Option<OkxSpotTdMode>,
    reason: &str,
) -> TestResult {
    assert_eq!(
        submit_single(client, ledger, scope, pol, req, 1)?,
        pre_send_err(reason)
    );
    assert_eq!(
        client.build_single_order_wire(req, td_mode),
        Err(OkxOrderError::PreSendRejected {
            reason: reason.to_owned()
        })
    );
    Ok(())
}

#[test]
fn limit_ioc_and_quote_ccy_market_forbid_reference_px_with_zero_http() -> TestResult {
    let server = MockOkxOrderServer::start(Vec::new())?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let spot = okx_scope(Product::Spot, Mode::Paper);
    let spot_pol = okx_policy(&spot, "500000", 1)?;
    let swap = okx_scope(Product::Linear, Mode::Paper);
    let swap_pol = okx_policy(&swap, "500000", 1)?;

    let limit_ref = with_ref_px(
        spot_order(
            OrderSide::Buy,
            OkxOrderType::Limit,
            "1",
            Some("50000"),
            None,
            "lr",
        )?,
        "50000",
    )?;
    let ioc_ref = with_ref_px(
        swap_order(
            OkxOrderType::Ioc,
            Some("50000"),
            false,
            Some("ir"),
            Vec::new(),
        )?,
        "50000",
    )?;
    let quote_ref = with_ref_px(
        spot_order(
            OrderSide::Buy,
            OkxOrderType::Market,
            "100",
            None,
            Some(OkxSpotTgtCcy::QuoteCcy),
            "qr",
        )?,
        "70000",
    )?;
    let buy_default_ref = with_ref_px(
        spot_order(
            OrderSide::Buy,
            OkxOrderType::Market,
            "100",
            None,
            None,
            "br",
        )?,
        "70000",
    )?;

    let priced = "okx_priced_order_forbids_reference_px";
    let quoted = "okx_quote_ccy_market_forbids_reference_px";
    let cash = Some(OkxSpotTdMode::Cash);
    assert_ref_px_forbidden(&client, &ledger, &spot, &spot_pol, &limit_ref, cash, priced)?;
    assert_ref_px_forbidden(&client, &ledger, &swap, &swap_pol, &ioc_ref, None, priced)?;
    assert_ref_px_forbidden(&client, &ledger, &spot, &spot_pol, &quote_ref, cash, quoted)?;
    assert_ref_px_forbidden(
        &client,
        &ledger,
        &spot,
        &spot_pol,
        &buy_default_ref,
        cash,
        quoted,
    )?;
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn lowering_market_reference_px_after_approval_fails_fingerprint_with_zero_http() -> TestResult {
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let server = MockOkxOrderServer::start(Vec::new())?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let mismatch = Err(OkxOrderError::ApprovalRejected {
        reason: "approval_fingerprint_mismatch".to_owned(),
    });

    let spot = okx_scope(Product::Spot, Mode::Paper);
    let spot_pol = okx_policy(&spot, "500000", 1)?;
    let approved_req = spot_base_market("10", Some("70000"), "tamper1")?;
    let canonical = spot_base_market("10", Some("70000.00"), "tamper1")?;
    assert_eq!(
        okx_order_fingerprint(&spot, &approved_req)?,
        okx_order_fingerprint(&spot, &canonical)?
    );
    let key = okx_intent(&spot.account_ref, "BTC-USDT", OrderSide::Buy, 1);
    let app = okx_order_approval(&spot, &key, &approved_req, 1)?;
    let mut tampered = approved_req;
    tampered.market_reference_px = Some(dec("1")?);
    let guard = OkxWriteGuard {
        policy: &spot_pol,
        approval: &app,
        intent_key: &key,
        scope: &spot,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&guard, &tampered, None, &ledger, &clock, deadline()?)),
        mismatch
    );

    let swap = okx_scope(Product::Linear, Mode::Paper);
    let swap_pol = okx_policy(&swap, "500000", 1)?;
    let bkey = okx_intent(&swap.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 2);
    let bapp = okx_batch_approval(&swap, &bkey, &[swap_market("10", Some("70000"), "bt")?], 1)?;
    let bguard = OkxWriteGuard {
        policy: &swap_pol,
        approval: &bapp,
        intent_key: &bkey,
        scope: &swap,
    };
    assert_eq!(
        rt.block_on(client.submit_batch_orders(
            &bguard,
            &[swap_market("10", Some("1"), "bt")?],
            None,
            &ledger,
            &clock,
            deadline()?
        )),
        mismatch
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}
