//! Partner contracts over loopback. Reuse the venue suites' wire schemas, fixed clocks,
//! synthetic signers and ledgers so the same guards apply in both suites.

#[path = "nh_orders/fixtures.rs"]
pub mod fixtures;
#[path = "nh_read/schemas.rs"]
pub mod nh_schemas;
#[path = "nh_orders/server.rs"]
pub mod nh_server;
use nh_schemas as order_schemas;
#[path = "common/pg_faithful_ledger.rs"]
pub mod pg_faithful_ledger;

#[path = "grvt_orders/server.rs"]
pub mod grvt_server;
#[path = "grvt_orders/support.rs"]
#[expect(dead_code, reason = "the venue suite uses additional fixture helpers")]
mod grvt_support;
#[path = "grvt_orders/ledger.rs"]
pub mod ledger;

#[path = "hyperliquid/exposure_harness.rs"]
#[expect(dead_code, reason = "the venue suite uses additional fixture helpers")]
mod exposure_harness;
#[path = "hyperliquid/mock_server.rs"]
#[expect(dead_code, reason = "the venue suite uses additional fixture helpers")]
mod mock_server;
#[path = "hyperliquid/support.rs"]
pub mod support;
#[path = "hyperliquid/test_ledger.rs"]
#[expect(dead_code, reason = "the venue suite uses additional fixture helpers")]
mod test_ledger;
#[path = "hyperliquid/test_ledger_cancel.rs"]
mod test_ledger_cancel;

use quantus_connector::{GrvtTerminalOrderGate, HlTerminalOrderGate};
use serde_json::{json, Value};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn closed_env(name: &str) -> Option<String> {
    assert_eq!(name, "ALLOW_REAL_ORDERS");
    Some("false".to_owned())
}

#[test]
fn terminal_gates_default_to_denied() {
    assert!(!GrvtTerminalOrderGate::from_env_lookup(|_| None).allow_real_orders());
    assert!(!HlTerminalOrderGate::from_env_lookup(|_| None).allow_real_orders);
    assert!(!GrvtTerminalOrderGate::from_env_lookup(closed_env).allow_real_orders());
    assert!(!HlTerminalOrderGate::from_env_lookup(closed_env).allow_real_orders);
}

fn call(name: &str, arguments: Value) -> String {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })
    .to_string()
}

fn assert_preview(reply: &Value) -> Result {
    let result = reply
        .pointer("/result/structuredContent")
        .ok_or("missing preview")?;
    assert_eq!(result.get("dry_run"), Some(&json!(true)));
    assert_eq!(result.get("submitted"), Some(&json!(false)));
    assert_eq!(result.get("env"), Some(&json!("testnet")));
    Ok(())
}

mod nh {
    use super::{nh_server::*, order_schemas::*, Result};
    use qb_types::{Observed, Secret};
    use quantus_connector::{
        issue_nh_token, Broker, BrokerConfig, LedgerState, Market, Mode, NhConfig, NhCredentials,
        NhOrderClient, NhOrderDispatchOutcome, NhOrderError, NhOrderSubmitOutcome,
        NhTokenIssueRequest, OrderSide,
    };

    #[test]
    fn oauth_credentials_reach_the_balance_request() -> Result {
        let server = OrderLoopbackServer::start(vec![
            json_reply(200, &NhTokenResp::bearer(TEST_TOKEN, 3600))?,
            json_paged(
                &NhEnvelope::with_outputs(
                    "00000",
                    NhKrBalanceOutput0::summary("5000", "3200", Some("4100"), "7200"),
                    Vec::<NhKrPositionRow>::new(),
                ),
                "N",
                None,
            )?,
        ])?;
        let (clock, _) = fixed_clock()?;
        let rt = runtime()?;
        let app = || Secret::new(TEST_APP_KEY.to_owned());
        let request =
            NhTokenIssueRequest::mock(&server.origin, app(), Secret::new("fixture".into()));
        let issued = expect_known(
            rt.block_on(issue_nh_token(&request, &clock, deadline()?))?,
            "oauth",
        )?;
        let config = NhConfig::new(
            &server.origin,
            Secret::new(TEST_ACCOUNT_NO.into()),
            issued.into_credentials(app()),
        )
        .with_bound_account_ref(TEST_ACCOUNT_REF);
        let broker = Broker::read_only(BrokerConfig::new().with_nh(config))?;
        let scope = nh_scope(Market::Kr, Mode::Demo);
        let balance = expect_known(
            rt.block_on(broker.balances(&scope, &clock, deadline()?))?,
            "balance",
        )?;
        let entry = balance.entries.first().ok_or("missing balance")?;
        assert_eq!(
            (entry.asset.as_str(), entry.free.amount().as_str()),
            ("KRW", "3200")
        );
        let seen = server.finish()?;
        let [login, read] = seen.as_slice() else {
            return Err("expected login and balance".into());
        };
        assert_eq!(login.path, "/oauth2/token");
        assert_eq!(read.path, "/krstock/inquiry/v1/balance");
        assert!(read.header("authorization") == Some(format!("Bearer {TEST_TOKEN}").as_str()));
        assert!(read.header("x-client-id") == Some(TEST_APP_KEY));
        Ok(())
    }

    #[test]
    fn unauthorized_token_is_unknown_without_retry() -> Result {
        let server = OrderLoopbackServer::start(vec![json_reply(
            401,
            &NhTokenErrResp {
                error: "invalid_client",
            },
        )?])?;
        let request = NhTokenIssueRequest::mock(
            &server.origin,
            Secret::new(TEST_APP_KEY.into()),
            Secret::new("fixture".into()),
        );
        let observed =
            runtime()?.block_on(issue_nh_token(&request, &fixed_clock()?.0, deadline()?))?;
        assert!(
            matches!(observed, Observed::Unknown { reason } if reason == "nh_token_http_status_401")
        );
        assert_eq!(server.finish()?.len(), 1);
        Ok(())
    }

    #[test]
    fn default_config_blocks_before_claim_or_http() -> Result {
        let server = OrderLoopbackServer::start(vec![])?;
        let (clock, now) = fixed_clock()?;
        let config = NhConfig::new(
            &server.origin,
            Secret::new(TEST_ACCOUNT_NO.into()),
            NhCredentials::new(
                Secret::new(TEST_APP_KEY.into()),
                Secret::new(TEST_TOKEN.into()),
            ),
        )
        .with_bound_account_ref(TEST_ACCOUNT_REF);
        let client = NhOrderClient::new(config)?;
        let ledger = ledger_with_gen(1)?;
        let scope = nh_scope(Market::Kr, Mode::Demo);
        let policy = policy(Market::Kr, Mode::Demo, 1, "500000")?;
        let key = intent("005930", OrderSide::Buy, 1);
        let order = kr_limit_req(OrderSide::Buy, "1", "72000", None)?;
        let approval = order_approval(&scope, &key, &order, 1, now)?;
        let result = runtime()?.block_on(client.submit_order(
            &guard(&policy, &approval, &key, &scope),
            &order,
            &ledger,
            &clock,
            deadline()?,
        ));
        assert!(
            matches!(result, Err(NhOrderError::PolicyRejected { reason }) if reason == "nh_dry_run_active")
        );
        assert_eq!(ledger.claim_calls(), 0);
        assert!(server.finish()?.is_empty());
        Ok(())
    }

    #[test]
    fn rejection_is_durable_and_changed_quantity_conflicts() -> Result {
        let server = OrderLoopbackServer::start(vec![json_reply(
            200,
            &NhEnvelope::<()>::empty("IGW40012", "invalid parameter"),
        )?])?;
        let client = NhOrderClient::new(unlocked_nh_config(&server.origin, false)?)?;
        let (clock, now) = fixed_clock()?;
        let rt = runtime()?;
        let ledger = ledger_with_gen(1)?;
        let scope = nh_scope(Market::Kr, Mode::Demo);
        let policy = policy(Market::Kr, Mode::Demo, 1, "500000")?;
        let key = intent("005930", OrderSide::Buy, 1);
        let submit = |qty| -> Result<_> {
            let order = kr_limit_req(OrderSide::Buy, qty, "72000", None)?;
            let approval = order_approval(&scope, &key, &order, 1, now)?;
            Ok(rt.block_on(client.submit_order(
                &guard(&policy, &approval, &key, &scope),
                &order,
                &ledger,
                &clock,
                deadline()?,
            )))
        };
        assert!(matches!(submit("1")??, NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Rejected { code }, ..
        } if code == "IGW40012"));
        assert!(
            matches!(submit("1")??, NhOrderSubmitOutcome::AlreadyRecorded {record}
            if matches!(record.state, LedgerState::Rejected { .. }))
        );
        assert!(matches!(submit("2")?, Err(NhOrderError::Conflict(_))));
        let seen = server.finish()?;
        assert!(matches!(seen.as_slice(), [only] if only.path == "/krstock/order/v1/cashBuy"));
        Ok(())
    }
}

mod grvt {
    use super::{
        assert_preview, call, closed_env,
        grvt_server::{MockGrvtOrderServer, ServerReply},
        grvt_support::*,
        Result,
    };
    use quantus_connector::{
        grvt_client_order_id, GrvtEip712SignerPort, GrvtEip712TypedData, GrvtEndpointOverrides,
        GrvtErrorKind, GrvtOrderDispatchOutcome as Dispatch, GrvtOrderPorts,
        GrvtOrderSubmitOutcome, GrvtSignError, GrvtSignatureVrs, GrvtSignedDigest,
        GrvtTerminalMcpServer, GrvtTerminalOrderGate, GrvtWriteGuard, LedgerState, OrderSide,
    };
    use serde_json::{json, Value};

    #[test]
    fn terminal_previews_and_refuses_explicit_dispatch() -> Result {
        let mock = MockGrvtOrderServer::start(vec![])?;
        let server = GrvtTerminalMcpServer::new()
            .with_endpoint_overrides(GrvtEndpointOverrides::single(&mock.origin))
            .with_order_gate(GrvtTerminalOrderGate::from_env_lookup(closed_env));
        let rt = runtime()?;
        let invoke = |args| -> Result<Value> {
            let request = call("grvt_testnet_order_submit", args);
            let reply = rt
                .block_on(server.handle_jsonrpc_line(&request, &clock()?, deadline()?))
                .ok_or("missing reply")?;
            Ok(serde_json::from_str(&reply)?)
        };
        let mut args = json!({
            "instrument": "BTC_USDT_Perp", "sub_account_id": SUB_ACCOUNT_ID,
            "side": "buy", "size": "0.1"
        });
        assert_preview(&invoke(args.clone())?)?;
        args.as_object_mut()
            .ok_or("expected order arguments")?
            .insert("dry_run".into(), json!(false));
        assert_eq!(
            invoke(args)?.pointer("/error/message"),
            Some(&json!("grvt_real_orders_disabled"))
        );
        assert!(mock.finish()?.is_empty());
        Ok(())
    }

    // Every scenario replays the same intent and checks the persisted record and exact wire count.
    fn submit_twice(
        signer: &impl GrvtEip712SignerPort,
        reply: Option<ServerReply>,
    ) -> Result<(Dispatch, LedgerState)> {
        let replies = reply
            .map(|r| vec![ServerReply::login_ok(), r])
            .unwrap_or_default();
        let expects_dispatch = !replies.is_empty();
        let server = MockGrvtOrderServer::start(replies)?;
        let client = order_client(&server.origin)?;
        let rt = runtime()?;
        let clk = clock()?;
        let scope = demo_scope();
        let policy = policy_with_max(&scope, "50000")?;
        let ledger = OrderTestLedger::new();
        let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
        let ports = GrvtOrderPorts {
            ledger: &ledger,
            links: &links,
            signer,
        };
        let order = base_limit_order()?;
        let key = intent_for(1, OrderSide::Buy);
        let approval = order_approval(&scope, &key, &order)?;
        let guard = GrvtWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &key,
            scope: &scope,
        };
        let submit = || -> Result<_> {
            Ok(rt.block_on(client.submit_order(&guard, &order, &ports, &clk, deadline()?))?)
        };
        let GrvtOrderSubmitOutcome::Dispatched {
            outcome,
            record: Some(saved),
            ..
        } = submit()?
        else {
            return Err("missing first dispatch record".into());
        };
        let GrvtOrderSubmitOutcome::AlreadyRecorded { record } = submit()? else {
            return Err("replayed intent dispatched twice".into());
        };
        assert_eq!(record, saved);
        let seen = server.finish()?;
        if expects_dispatch {
            let [login, create] = seen.as_slice() else {
                return Err("expected login and one submission".into());
            };
            assert_eq!(login.path, "/auth/api_key/login");
            assert_eq!(create.path, "/full/v1/create_order");
            let wire: Value = serde_json::from_slice(&create.raw_body)?;
            assert!(wire
                .pointer("/order/signature")
                .is_some_and(Value::is_object));
            assert_eq!(
                wire.pointer("/order/metadata/client_order_id"),
                Some(&json!(saved.client_order_id))
            );
        } else {
            assert!(seen.is_empty());
        }
        Ok((outcome, saved.state))
    }

    #[test]
    fn signed_order_is_accepted_once() -> Result {
        let cid = grvt_client_order_id(&intent_for(1, OrderSide::Buy).client_order_id());
        let reply = json!({"result": {
            "order_id": "order-a", "metadata": {"client_order_id": cid },
            "legs": [{"instrument": "BTC_USDT_Perp", "size": "0.1", "is_buying_asset": true}],
            "state": {"status": "OPEN", "traded_size": ["0"]}
        }});
        let signer = RecordingSigner::new();
        let result = submit_twice(&signer, Some(ServerReply::json(200, reply.to_string())))?;
        assert!(
            matches!(result, (Dispatch::Accepted { order_id, client_order_id, .. }, LedgerState::Accepted { .. })
            if order_id == "order-a" && client_order_id == cid)
        );
        assert_eq!(signer.signed_types().len(), 1);
        Ok(())
    }

    #[test]
    fn auth_and_order_limit_are_definite_rejections() -> Result {
        for (status, code, expected) in [
            (401, 1008, GrvtErrorKind::Auth),
            (400, 2090, GrvtErrorKind::OpenOrdersLimit),
        ] {
            let reply = ServerReply::json(
                status,
                json!({"code": code, "message": "fixture detail"}).to_string(),
            );
            let result = submit_twice(&RecordingSigner::new(), Some(reply))?;
            assert!(
                matches!(&result, (Dispatch::Rejected { kind, code: Some(got), .. }, LedgerState::Rejected { .. })
                if *kind == expected && *got == code)
            );
            assert!(!format!("{result:?}").contains("fixture detail"));
        }
        Ok(())
    }

    #[test]
    fn uncertain_execution_stays_unknown_on_replay() -> Result {
        let reply = ServerReply::json(
            400,
            json!({"code": 2012, "message": "uncertain"}).to_string(),
        );
        assert!(matches!(
            submit_twice(&RecordingSigner::new(), Some(reply))?,
            (Dispatch::Unknown { .. }, LedgerState::Unknown { .. })
        ));
        Ok(())
    }

    struct UnavailableSigner;

    impl GrvtEip712SignerPort for UnavailableSigner {
        fn sign_order_typed_data(
            &self,
            _: &GrvtEip712TypedData,
            _: &str,
        ) -> std::result::Result<GrvtSignedDigest, GrvtSignError> {
            Err(GrvtSignError::InvalidSignatureFormat)
        }

        fn recover_wallet_signer(
            &self,
            _: &GrvtEip712TypedData,
            _: &GrvtSignatureVrs,
        ) -> std::result::Result<String, GrvtSignError> {
            Err(GrvtSignError::InvalidSignatureFormat)
        }
    }

    #[test]
    fn signer_failure_is_recorded_as_not_sent() -> Result {
        assert!(matches!(submit_twice(&UnavailableSigner, None)?,
            (Dispatch::Unknown { reason }, LedgerState::NotSent { reason: saved, .. })
            if reason.contains("grvt_sign_failed") && saved == reason));
        Ok(())
    }
}

mod hyperliquid {
    use super::{
        assert_preview, call, closed_env,
        exposure_harness::{order_intent, resting, Rig, Snap},
        mock_server::MockHlServer,
        support::{test_clock, test_deadline},
        Result,
    };
    use quantus_connector::{
        HlCancelSubmitOutcome, HlEnv, HlExchangeOrderStatus as Status,
        HlOrderSubmitOutcome as Submit, HlTerminalMcpConfig, HlTerminalMcpServer,
        HlTerminalOrderGate, LedgerState, OrderSide,
    };
    use serde_json::{json, Value};

    #[test]
    fn omitted_dry_run_previews_without_http() -> Result {
        let mock = MockHlServer::start(vec![])?;
        let server = HlTerminalMcpServer::new(
            HlTerminalMcpConfig::new(HlEnv::Testnet)
                .with_base_url_override(&mock.origin)
                .with_order_gate(HlTerminalOrderGate::from_env_lookup(closed_env)),
        )?;
        let request = call(
            "hl_testnet_order_submit",
            json!({
                "asset": 0, "is_buy": true, "limit_px": "47000", "size": "0.01"
            }),
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let reply = rt
            .block_on(server.handle_jsonrpc_line(&request, &test_clock()?, test_deadline()?))
            .ok_or("missing preview")?;
        let value: Value = serde_json::from_str(&reply)?;
        assert_preview(&value)?;
        assert_eq!(
            value.pointer("/result/structuredContent/http_calls"),
            Some(&json!(0))
        );
        assert!(mock.finish()?.is_empty());
        Ok(())
    }

    // The exposure tracker is shared by wallet, so give each scenario its own fixture.
    fn rig(slot: u8, replies: Vec<Value>) -> Result<Rig> {
        Rig::new(&format!("0x{slot:040x}"), replies)
    }

    #[test]
    fn replay_then_full_cancel_sends_two_distinct_actions() -> Result {
        let cancel = json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}});
        let rig = rig(1, vec![resting(77), cancel])?;
        let client = rig.client()?;
        let order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;
        let Submit::Dispatched {
            status: Status::Resting { oid, .. },
            nonce,
            cloid,
            ..
        } = rig.submit(&client, 1, &order, 0)??
        else {
            return Err("expected a resting order".into());
        };
        assert_eq!(oid, 77);
        assert!(
            matches!(rig.submit(&client, 1, &order, 0)??, Submit::IdempotentReplay { cloid: prior, .. } if prior == cloid)
        );
        let parent = order_intent(1, &order);
        assert!(
            matches!(rig.cancel_by_oid(&client, (2, &parent), "0.01", oid)??,
            HlCancelSubmitOutcome::Accepted { nonce: next, .. } if next > nonce)
        );
        let seen = rig.finish()?;
        let [submit, cancel] = seen.as_slice() else {
            return Err("expected only order and cancel".into());
        };
        assert_eq!(
            (submit.path.as_str(), cancel.path.as_str()),
            ("/exchange", "/exchange")
        );
        assert_eq!(submit.body.pointer("/action/type"), Some(&json!("order")));
        assert_eq!(cancel.body.pointer("/action/type"), Some(&json!("cancel")));
        assert_eq!(
            cancel.body.pointer("/action/cancels/0/o"),
            Some(&json!(oid))
        );
        Ok(())
    }

    #[test]
    fn explicit_error_is_a_rejection() -> Result {
        let rig = rig(
            2,
            vec![json!({"status": "err", "response": "Insufficient margin"})],
        )?;
        let order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;
        assert!(matches!(rig.submit(&rig.client()?, 1, &order, 0)??,
            Submit::Dispatched { status: Status::Rejected { reason }, record, .. }
            if reason == "hl_exchange_status_err" && matches!(record.state, LedgerState::Rejected { .. })));
        assert_eq!(rig.finish()?.len(), 1);
        Ok(())
    }

    #[test]
    fn incomplete_ack_needs_reconciliation_without_resubmission() -> Result {
        let rig = rig(
            3,
            vec![json!({"status": "ok", "response": {"type": "order", "data": {}}})],
        )?;
        let client = rig.client()?;
        let order = rig.btc(OrderSide::Buy, "0.01", Snap::flat("1000"))?;
        assert!(matches!(rig.submit(&client, 1, &order, 0)??,
            Submit::Dispatched { status: Status::PendingReconcile { reason }, record, .. }
            if reason == "hl_order_reply_missing_statuses" && matches!(record.state, LedgerState::Unknown { .. })));
        assert!(matches!(rig.submit(&client, 1, &order, 0)??,
            Submit::IdempotentReplay { record, .. } if matches!(record.state, LedgerState::Unknown { .. })));
        assert!(rig.ledger.is_account_frozen(&rig.acct.account_id));
        assert_eq!(rig.finish()?.len(), 1);
        Ok(())
    }
}
