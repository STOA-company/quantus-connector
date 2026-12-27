//! One wallet on a loopback mock exchange, used by the exposure, margin-mode, and cancel tests.
//! Every client uses the default process-wide tracker of its wallet unless a test injects one, so
//! each test must use its own wallet address.
use std::{collections::BTreeMap, sync::Arc};

use qb_types::{
    time::{FixedClock, UtcInstant},
    Observed, Qty,
};
use quantus_connector::{
    hl_cancel_by_cloid_fingerprint, hl_cancel_fingerprint, hl_derive_cloid, hl_order_fingerprint,
    hl_reference_specs, Broker, BrokerConfig, HlAccountBinding, HlCancelByCloidRequest,
    HlCancelRequest, HlCancelSubmitOutcome, HlConfig, HlEnv, HlError, HlErrorKind,
    HlExposureEvidence, HlFeatureGate, HlGrouping, HlK256Signer, HlMarginMode,
    HlMarginModeEvidence, HlMarketPriceRef, HlNewOrderRequest, HlNoncePool, HlOrderClient,
    HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlPerpCatalog, HlReconcileTarget,
    HlTimeInForce, HlWriteGuard, InMemoryHlSignerKeyStore, IntentKey, Mode, OrderSide,
    ReconcileSnapshot,
};
use serde_json::{json, Value};
use tokio::runtime::{Builder, Runtime};

use crate::{
    mock_server::{CapturedHlRequest, HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_approval, hl_intent, hl_policy, hl_scope, instant_at,
        sample_meta_and_ctxs_fixture, test_clock, test_deadline, test_signer, TestResult,
        HL_SDK_TEST_ADDR, NOW_MS, NOW_SECS,
    },
};

pub type TestClient = HlOrderClient<HlK256Signer<InMemoryHlSignerKeyStore>>;

/// Wallet snapshot taken `at` seconds after `NOW_SECS`, on both our clock and the exchange's.
#[derive(Clone, Copy)]
pub struct Snap {
    pub equity: &'static str,
    pub gross: &'static str,
    pub position: &'static str,
    pub open_orders: &'static str,
    pub at: i64,
}

impl Snap {
    pub const fn flat(equity: &'static str) -> Self {
        Self {
            equity,
            gross: "0",
            position: "0",
            open_orders: "0",
            at: 0,
        }
    }

    pub const fn holding(
        equity: &'static str,
        gross: &'static str,
        position: &'static str,
    ) -> Self {
        Self {
            equity,
            gross,
            position,
            open_orders: "0",
            at: 0,
        }
    }

    pub const fn at(self, at: i64) -> Self {
        Self { at, ..self }
    }
}

pub struct Rig {
    pub rt: Runtime,
    pub server: MockHlServer,
    pub ledger: HlTestLedger,
    pub acct: HlAccountBinding,
    pub catalog: HlPerpCatalog,
    /// Own pool: tests at later clock times must not raise the nonce floor of other tests.
    nonces: Arc<HlNoncePool>,
}

impl Rig {
    /// Starts a mock exchange that answers the catalog read and then `replies` in order.
    pub fn new(wallet: &str, replies: Vec<Value>) -> TestResult<Self> {
        let mut all = vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())];
        all.extend(replies.into_iter().map(MockHlReply::ok));
        let server = MockHlServer::start_rejecting_duplicate_nonces(all)?;
        let rt = Builder::new_current_thread().enable_all().build()?;
        let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &test_clock()?)?;
        let acct =
            HlAccountBinding::new("acct-hl-01", HlEnv::Testnet, wallet, HL_SDK_TEST_ADDR, None)?;
        Ok(Self {
            rt,
            server,
            ledger: HlTestLedger::new(),
            acct,
            catalog,
            nonces: Arc::new(HlNoncePool::new()),
        })
    }

    pub fn config(&self) -> HlOrderClientConfig {
        HlOrderClientConfig::new(HlEnv::Testnet, self.acct.clone(), "agent-key-1")
            .with_feature_gate(
                HlFeatureGate::disabled()
                    .with_adapter_enabled(true)
                    .with_allow_real_orders(true),
            )
            .with_nonce_pool(Arc::clone(&self.nonces))
            .with_base_url_override(&self.server.origin)
    }

    pub fn client(&self) -> TestResult<TestClient> {
        Ok(HlOrderClient::new(self.config(), test_signer(false)?)?)
    }

    /// Non-reduce-only BTC limit order at 50,000 with isolated-margin evidence.
    pub fn btc(&self, side: OrderSide, size: &str, snap: Snap) -> TestResult<HlNewOrderRequest> {
        self.order("BTC", "50000", side, size, snap)
    }

    pub fn order(
        &self,
        coin: &str,
        px: &str,
        side: OrderSide,
        size: &str,
        snap: Snap,
    ) -> TestResult<HlNewOrderRequest> {
        let env = HlEnv::Testnet;
        let wallet = self.acct.trading_user_address();
        let at = instant_at(NOW_SECS + snap.at)?;
        Ok(HlNewOrderRequest {
            spec: hl_reference_specs()
                .iter()
                .find(|s| s.coin == coin)
                .ok_or("unknown coin")?
                .clone(),
            side,
            size: dec(size)?,
            limit_px: dec(px)?,
            market_ref: HlMarketPriceRef::new(env, coin, dec(px)?, at)?,
            exposure: HlExposureEvidence {
                env,
                account_id: self.acct.account_id.clone(),
                trading_user_address: wallet.to_owned(),
                coin: coin.to_owned(),
                equity_usd: dec(snap.equity)?,
                current_gross_notional_usd: dec(snap.gross)?,
                current_coin_position_sz: dec(snap.position)?,
                open_orders_notional_usd: dec(snap.open_orders)?,
                reduce_only_open_sz: BTreeMap::new(),
                observed_at: at,
                exchange_time_ms: NOW_MS.saturating_add_signed(snap.at * 1_000),
            },
            margin_mode: Some(HlMarginModeEvidence::new(
                env,
                wallet,
                coin,
                HlMarginMode::Isolated,
                1,
                at,
            )?),
            order_type: HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Gtc,
            },
            reduce_only: false,
            grouping: HlGrouping::Na,
            cloid_override: None,
            attach_builder: false,
        })
    }

    /// Approves and submits `order` as leg `leg` at `NOW_SECS + at`.
    pub fn submit(
        &self,
        client: &TestClient,
        leg: u32,
        order: &HlNewOrderRequest,
        at: i64,
    ) -> TestResult<Result<HlOrderSubmitOutcome, HlError>> {
        let rt = Builder::new_current_thread().enable_all().build()?;
        let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
        let intent = order_intent(leg, order);
        let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &self.acct, &intent, order, None)?;
        let approval = hl_approval(&intent, &fp)?;
        let guard = HlWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &intent,
            scope: &scope,
            account: &self.acct,
            catalog: &self.catalog,
        };
        let clock = clock_at(at)?;
        Ok(rt.block_on(client.submit_order(&guard, order, &self.ledger, &clock, test_deadline()?)))
    }

    pub fn expect_sent(
        &self,
        client: &TestClient,
        leg: u32,
        order: &HlNewOrderRequest,
        at: i64,
    ) -> TestResult {
        match self.submit(client, leg, order, at)? {
            Ok(HlOrderSubmitOutcome::Dispatched { .. }) => Ok(()),
            other => Err(format!("leg {leg}: expected Dispatched, got {other:?}").into()),
        }
    }

    /// Requires a leverage-limit refusal that neither claimed the ledger nor reached the exchange.
    pub fn expect_refused(
        &self,
        client: &TestClient,
        leg: u32,
        order: &HlNewOrderRequest,
        at: i64,
    ) -> TestResult<String> {
        let claims = self.ledger.claim_calls();
        let err = match self.submit(client, leg, order, at)? {
            Err(err) => err,
            Ok(out) => return Err(format!("leg {leg}: expected refusal, got {out:?}").into()),
        };
        assert_eq!(err.kind, HlErrorKind::LeverageLimitExceeded, "{err:?}");
        assert_eq!(self.ledger.claim_calls(), claims, "refusal must not claim");
        Ok(err.reason)
    }

    pub fn reconcile(
        &self,
        leg: u32,
        order: &HlNewOrderRequest,
        at: i64,
    ) -> TestResult<ReconcileSnapshot> {
        let broker = Broker::read_only(
            BrokerConfig::new().with_hyperliquid(
                HlConfig::new(HlEnv::Testnet)
                    .with_feature_gate(HlFeatureGate::read_only_enabled())
                    .with_user_address(self.acct.trading_user_address())
                    .with_base_url_override(&self.server.origin),
            ),
        )?;
        let target = self.target(leg, order);
        let observed = self.rt.block_on(broker.hl_reconcile_order(
            &hl_scope(Mode::Demo),
            &target,
            &self.ledger,
            &clock_at(at)?,
            test_deadline()?,
        ))?;
        match observed {
            Observed::Known(snap) => Ok(snap),
            Observed::Unknown { reason } => Err(format!("reconcile unknown: {reason}").into()),
        }
    }

    pub fn target(&self, leg: u32, order: &HlNewOrderRequest) -> HlReconcileTarget {
        HlReconcileTarget {
            intent_key: order_intent(leg, order),
            account: self.acct.clone(),
            original_request: order.clone(),
            builder: None,
            oid: None,
        }
    }

    pub fn cancel_by_oid(
        &self,
        client: &TestClient,
        (leg, parent): (u32, &IntentKey),
        qty: &str,
        oid: u64,
    ) -> TestResult<Result<HlCancelSubmitOutcome, HlError>> {
        let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
        let key = hl_intent("BTC", parent.side, leg);
        let req = HlCancelRequest {
            parent_intent_key: parent.clone(),
            full_remaining_qty: Qty::parse(qty)?,
            asset_index: 0,
            coin: "BTC".to_owned(),
            oid,
        };
        let fp = hl_cancel_fingerprint(HlEnv::Testnet, &scope, &self.acct, &key, &req)?;
        let approval = hl_approval(&key, &fp)?;
        let guard = HlWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &key,
            scope: &scope,
            account: &self.acct,
            catalog: &self.catalog,
        };
        Ok(self.rt.block_on(client.cancel_order(
            &guard,
            &req,
            &self.ledger,
            &test_clock()?,
            test_deadline()?,
        )))
    }

    pub fn cancel_by_cloid(
        &self,
        client: &TestClient,
        (leg, parent): (u32, &IntentKey),
        qty: &str,
    ) -> TestResult<Result<HlCancelSubmitOutcome, HlError>> {
        let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
        let key = hl_intent("BTC", parent.side, leg);
        let req = HlCancelByCloidRequest {
            parent_intent_key: parent.clone(),
            full_remaining_qty: Qty::parse(qty)?,
            asset_index: 0,
            coin: "BTC".to_owned(),
            cloid: hl_derive_cloid(parent)?,
        };
        let fp = hl_cancel_by_cloid_fingerprint(HlEnv::Testnet, &scope, &self.acct, &key, &req)?;
        let approval = hl_approval(&key, &fp)?;
        let guard = HlWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &key,
            scope: &scope,
            account: &self.acct,
            catalog: &self.catalog,
        };
        Ok(self.rt.block_on(client.cancel_by_cloid(
            &guard,
            &req,
            &self.ledger,
            &test_clock()?,
            test_deadline()?,
        )))
    }

    /// Stops the mock and returns the requests after the catalog read.
    pub fn finish(self) -> TestResult<Vec<CapturedHlRequest>> {
        let mut seen = self.server.finish()?;
        seen.remove(0);
        Ok(seen)
    }
}

pub fn order_intent(leg: u32, order: &HlNewOrderRequest) -> IntentKey {
    hl_intent(&order.spec.coin, order.side, leg)
}

pub fn clock_at(at: i64) -> TestResult<FixedClock> {
    Ok(FixedClock(at_secs(at)?))
}

pub fn at_secs(at: i64) -> TestResult<UtcInstant> {
    instant_at(NOW_SECS + at)
}

pub fn resting(oid: u64) -> Value {
    json!({ "status": "ok", "response": { "type": "order", "data": { "statuses": [
        { "resting": { "oid": oid } }
    ] } } })
}

pub fn filled(oid: u64, total_sz: &str) -> Value {
    json!({ "status": "ok", "response": { "type": "order", "data": { "statuses": [
        { "filled": { "totalSz": total_sz, "avgPx": "50000", "oid": oid } }
    ] } } })
}

/// `orderStatus` reply of a BTC order at 50,000 with `(original, remaining)` size.
pub fn status(
    leg: u32,
    side: OrderSide,
    oid: u64,
    (orig, remaining): (&str, &str),
    state: &str,
) -> TestResult<Value> {
    let cloid = hl_derive_cloid(&hl_intent("BTC", side, leg))?;
    Ok(json!({ "status": "order", "order": {
        "order": {
            "coin": "BTC", "side": wire_side(side), "limitPx": "50000", "sz": remaining,
            "origSz": orig, "oid": oid, "timestamp": NOW_MS, "cloid": cloid
        },
        "status": state, "statusTimestamp": NOW_MS + 500
    } }))
}

/// One `userFillsByTime` row `at` seconds after `NOW_SECS`.
pub fn fill(side: OrderSide, oid: u64, tid: u64, sz: &str, at: u64) -> Value {
    json!({
        "coin": "BTC", "px": "50000", "sz": sz, "side": wire_side(side),
        "time": NOW_MS + at * 1_000, "oid": oid, "tid": tid, "fee": "0", "feeToken": "USDC",
        "crossed": true, "closedPnl": "0", "hash": "0xfill"
    })
}

fn wire_side(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "B",
        OrderSide::Sell => "A",
    }
}
