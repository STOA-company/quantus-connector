use qb_types::{Currency, Qty, Secret};
use quantus_connector::{
    grvt_client_order_id, grvt_order_fingerprint, GrvtAttachedTpSl, GrvtCancelOrderRequest,
    GrvtEndpointOverrides, GrvtEnv, GrvtLinkRecord, GrvtLinkStatus, GrvtMarginMode,
    GrvtNewOrderRequest, GrvtOrderClient, GrvtOrderClientConfig, GrvtOrderDispatchOutcome,
    GrvtOrderError, GrvtOrderKind, GrvtOrderPorts, GrvtOrderSubmitOutcome, GrvtTimeInForce,
    GrvtWriteGuard, LedgerRecord, LedgerState, Mode, OrderSide,
};

use crate::{
    server::{MockGrvtOrderServer, ServerReply},
    support::{
        base_limit_order, cancel_approval, clock, deadline, dec, demo_scope, instant, intent_for,
        order_approval, order_client, policy_with_max, runtime, valid_link_record,
        ConfigurableLinkStore, OrderTestLedger, RecordingSigner, TestResult, BUILDER_ADDR,
        FIXED_UNIX_SECS, SIGNER_ADDR, SUB_ACCOUNT_ID, SYNTH_API_KEY, SYNTH_SIGNER_REF,
    },
};

fn bad_link_variants() -> Result<Vec<Option<GrvtLinkRecord>>, Box<dyn std::error::Error>> {
    let mut expired = valid_link_record()?;
    expired.key_expires_at = instant(FIXED_UNIX_SECS - 1)?;
    let mut disconnected = valid_link_record()?;
    disconnected.status = GrvtLinkStatus::Disconnected;
    let mut unknown = valid_link_record()?;
    unknown.status = GrvtLinkStatus::AuthorizationUnknown;
    let mut bad_acct = valid_link_record()?;
    bad_acct.account_ref = "other-acct".to_owned();
    let mut bad_mode = valid_link_record()?;
    bad_mode.mode = Mode::Paper;
    let mut bad_env = valid_link_record()?;
    bad_env.env = GrvtEnv::Prod;
    let mut bad_sub = valid_link_record()?;
    bad_sub.sub_account_id = "999999999999".to_owned();
    let mut bad_builder = valid_link_record()?;
    bad_builder.builder_account_id = "0x8888888888888888888888888888888888888888".to_owned();
    let mut bad_signer = valid_link_record()?;
    bad_signer.signer_address = "0x7777777777777777777777777777777777777777".to_owned();
    let mut bad_perm = valid_link_record()?;
    bad_perm.permissions = "Withdraw".to_owned();
    let mut bad_fee = valid_link_record()?;
    bad_fee.max_futures_fee_rate = 1;
    Ok(vec![
        None,
        Some(expired),
        Some(disconnected),
        Some(unknown),
        Some(bad_acct),
        Some(bad_mode),
        Some(bad_env),
        Some(bad_sub),
        Some(bad_builder),
        Some(bad_signer),
        Some(bad_perm),
        Some(bad_fee),
    ])
}

#[test]
fn live_mode_and_invalid_link_states_blocked_with_zero_http_and_zero_claim() -> TestResult {
    let server = MockGrvtOrderServer::start(Vec::new())?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let ledger = OrderTestLedger::new();
    let signer = RecordingSigner::new();
    let req = base_limit_order()?;
    let intent = intent_for(1, OrderSide::Buy);

    let mut live_scope = demo_scope();
    live_scope.mode = Mode::Live;
    let live_policy = policy_with_max(&live_scope, "50000")?;
    let live_approval = order_approval(&live_scope, &intent, &req)?;
    let live_guard = GrvtWriteGuard {
        policy: &live_policy,
        approval: &live_approval,
        intent_key: &intent,
        scope: &live_scope,
    };
    let ok_links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let live_ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &ok_links,
        signer: &signer,
    };
    let live_res =
        rt.block_on(client.submit_order(&live_guard, &req, &live_ports, &clk, deadline()?));
    assert!(matches!(
        live_res,
        Err(GrvtOrderError::PreSendRejected { .. })
    ));

    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let approval = order_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    for variant in bad_link_variants()? {
        let links = ConfigurableLinkStore::with(variant);
        let ports = GrvtOrderPorts {
            ledger: &ledger,
            links: &links,
            signer: &signer,
        };
        let res = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?));
        assert!(matches!(res, Err(GrvtOrderError::PreSendRejected { .. })));
    }
    assert_eq!(ledger.claim_count(), 0);
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}

fn bad_order_requests() -> Result<Vec<GrvtNewOrderRequest>, Box<dyn std::error::Error>> {
    let mut cross = base_limit_order()?;
    cross.margin_mode = GrvtMarginMode::Cross;
    let mut ro_tpsl = base_limit_order()?;
    ro_tpsl.reduce_only = true;
    ro_tpsl.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: Some(dec("75000")?),
        sl_price: None,
    });
    let mut off_step = base_limit_order()?;
    off_step.size = dec("0.015")?;
    let mut below_min = base_limit_order()?;
    below_min.size = dec("0.005")?;
    let mut off_tick = base_limit_order()?;
    off_tick.kind = GrvtOrderKind::Limit {
        limit_price: dec("70000.3")?,
        time_in_force: GrvtTimeInForce::GoodTillTime,
    };
    let mut nonzero_fee = base_limit_order()?;
    nonzero_fee.builder_fee_override = Some("0.001".to_owned());
    let mut bad_tp = base_limit_order()?;
    bad_tp.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: Some(dec("69000")?),
        sl_price: None,
    });
    let mut bad_sl = base_limit_order()?;
    bad_sl.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: None,
        sl_price: Some(dec("71000")?),
    });
    Ok(vec![
        cross,
        ro_tpsl,
        off_step,
        below_min,
        off_tick,
        nonzero_fee,
        bad_tp,
        bad_sl,
    ])
}

#[test]
fn cross_margin_reduce_only_tpsl_grid_and_nonzero_builder_fee_blocked() -> TestResult {
    let server = MockGrvtOrderServer::start(Vec::new())?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let intent = intent_for(2, OrderSide::Buy);

    for bad_req in bad_order_requests()? {
        let approval = order_approval(&scope, &intent, &bad_req)?;
        let guard = GrvtWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &intent,
            scope: &scope,
        };
        let res = rt.block_on(client.submit_order(&guard, &bad_req, &ports, &clk, deadline()?));
        assert!(matches!(res, Err(GrvtOrderError::PreSendRejected { .. })));
    }
    assert_eq!(ledger.claim_count(), 0);
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}

#[test]
fn protected_market_ioc_notional_and_approval_tampering_rejected() -> TestResult {
    let server = MockGrvtOrderServer::start(Vec::new())?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let scope = demo_scope();
    let intent = intent_for(3, OrderSide::Buy);

    let mut missing_ref = base_limit_order()?;
    missing_ref.kind = GrvtOrderKind::ProtectedMarketIoc {
        slippage_bps: Some(50),
    };
    missing_ref.market_reference_price = None;
    let p_big = policy_with_max(&scope, "50000")?;
    let a_missing = order_approval(&scope, &intent, &missing_ref)?;
    let g_missing = GrvtWriteGuard {
        policy: &p_big,
        approval: &a_missing,
        intent_key: &intent,
        scope: &scope,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g_missing, &missing_ref, &ports, &clk, deadline()?)),
        Err(GrvtOrderError::PolicyRejected { .. })
    ));

    // size=0.1, ref=70000 -> ref_notional=7000 <= 7010, BUT bound=70350 (+50bps) -> bound_notional=7035 > 7010!
    let mut ioc_req = missing_ref;
    ioc_req.market_reference_price = Some(dec("70000")?);
    let p_tight = policy_with_max(&scope, "7010")?;
    let a_ioc = order_approval(&scope, &intent, &ioc_req)?;
    let g_tight = GrvtWriteGuard {
        policy: &p_tight,
        approval: &a_ioc,
        intent_key: &intent,
        scope: &scope,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g_tight, &ioc_req, &ports, &clk, deadline()?)),
        Err(GrvtOrderError::PolicyRejected { .. })
    ));

    // Tamper market_reference_price after approval -> ApprovalRejected
    let mut tampered_ref = ioc_req;
    tampered_ref.market_reference_price = Some(dec("70001")?);
    let g_tamper = GrvtWriteGuard {
        policy: &p_big,
        approval: &a_ioc,
        intent_key: &intent,
        scope: &scope,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g_tamper, &tampered_ref, &ports, &clk, deadline()?)),
        Err(GrvtOrderError::ApprovalRejected { .. })
    ));

    assert_eq!(ledger.claim_count(), 0);
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}

#[test]
fn duplicate_json_keys_in_exchange_response_rejected_as_unknown() -> TestResult {
    let dup_json =
        r#"{"result":{"order_id":"oid-1","order_id":"oid-2","state":{"status":"OPEN"}}}"#;
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(200, dup_json),
    ])?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let req = base_limit_order()?;
    let intent = intent_for(4, OrderSide::Buy);
    let approval = order_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    let out = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
    assert!(matches!(
        out,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn prod_env_order_client_new_is_rejected_with_zero_http() -> TestResult {
    let server = MockGrvtOrderServer::start(Vec::new())?;
    for cfg in [
        GrvtOrderClientConfig::new(
            GrvtEnv::Prod,
            Secret::new(SYNTH_API_KEY.to_owned()),
            SIGNER_ADDR,
            SYNTH_SIGNER_REF,
            BUILDER_ADDR,
        ),
        GrvtOrderClientConfig::new(
            GrvtEnv::Prod,
            Secret::new(SYNTH_API_KEY.to_owned()),
            SIGNER_ADDR,
            SYNTH_SIGNER_REF,
            BUILDER_ADDR,
        )
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&server.origin)),
    ] {
        assert_eq!(
            GrvtOrderClient::new(cfg).err(),
            Some(GrvtOrderError::InvalidConfig {
                reason: "grvt_live_mode_forbidden".to_owned(),
            })
        );
    }
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}

#[test]
fn prod_demo_link_blocked_on_submit_and_cancel_zero_http_zero_claim() -> TestResult {
    let server = MockGrvtOrderServer::start(Vec::new())?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let req = base_limit_order()?;
    let orig_intent = intent_for(5, OrderSide::Buy);
    let cancel_intent = intent_for(6, OrderSide::Buy);
    let mut prod_link = valid_link_record()?;
    prod_link.env = GrvtEnv::Prod;
    prod_link.mode = Mode::Demo;
    let links = ConfigurableLinkStore::with(Some(prod_link));
    let ledger = OrderTestLedger::new();
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let approval = order_approval(&scope, &orig_intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &orig_intent,
        scope: &scope,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?)),
        Err(GrvtOrderError::PreSendRejected {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );

    ledger.seed_record(LedgerRecord {
        intent_key: orig_intent.clone(),
        fingerprint: grvt_order_fingerprint(&scope, &req)?,
        client_order_id: grvt_client_order_id(&orig_intent.client_order_id()),
        requested_qty: Qty::parse("0.1")?,
        order_currency: Currency::new("USDT")?,
        generation: 1,
        attempt_id: 1,
        state: LedgerState::Accepted {
            vendor_id: "oid-prod-link-1".to_owned(),
            accepted_qty: Qty::parse("0.1")?,
            observed_at: instant(FIXED_UNIX_SECS)?,
        },
        reconciled: None,
    });
    let cancel_req = GrvtCancelOrderRequest {
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        instrument: "BTC_USDT_Perp".to_owned(),
        original_intent_key: orig_intent,
        order_id: "oid-prod-link-1".to_owned(),
    };
    let a_cancel = cancel_approval(&scope, &cancel_intent, &cancel_req)?;
    let g_cancel = GrvtWriteGuard {
        policy: &policy,
        approval: &a_cancel,
        intent_key: &cancel_intent,
        scope: &scope,
    };
    assert_eq!(
        rt.block_on(client.cancel_order(
            &g_cancel,
            &cancel_req,
            &ledger,
            &links,
            &clk,
            deadline()?
        )),
        Err(GrvtOrderError::PreSendRejected {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );
    assert_eq!(ledger.claim_count(), 0);
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}
