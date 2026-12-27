use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
    time::Duration,
};

use qb_types::{
    time::{Clock, Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    ApprovalRecord, Broker, BrokerConfig, HlAccountBinding, HlBuilderApprovalEvidence,
    HlBuilderConfig, HlConfig, HlEnv, HlExposureEvidence, HlFeatureGate, HlK256Signer,
    HlMarginMode, HlMarginModeEvidence, HlMarketPriceRef, HlPerpCatalog, HlSignerConfig,
    InMemoryHlSignerKeyStore, IntentKey, Market, Mode, OrderSide, PayloadFingerprint,
    PolicySnapshot, Product, Scope, Venue,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use time::OffsetDateTime;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Official Hyperliquid Python SDK deterministic test private key (`tests/signing_test.py`).
/// Publicly documented test vector key; never used outside tests.
pub const HL_SDK_TEST_KEY: &str =
    "0x0123456789012345678901234567890123456789012345678901234567890123";
pub const HL_SDK_TEST_ADDR: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";
pub const HL_ALT_TEST_KEY: &str =
    "0xabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd";
pub const TEST_USER_ADDR: &str = "0x3333333333333333333333333333333333333333";
pub const TEST_VAULT_ADDR: &str = "0x4444444444444444444444444444444444444444";
pub const TEST_BUILDER_ADDR: &str = "0x2222222222222222222222222222222222222222";
pub const NOW_SECS: i64 = 1_763_769_600;
pub const NOW_MS: u64 = 1_763_769_600_000;
pub const EXPIRES_SECS: i64 = 1_763_773_200;

pub fn dec(raw: &str) -> TestResult<Decimal> {
    Ok(Decimal::from_str_exact(raw)?)
}

pub fn instant_at(unix_secs: i64) -> TestResult<UtcInstant> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(unix_secs)?,
    )?)
}

pub fn now_instant() -> TestResult<UtcInstant> {
    instant_at(NOW_SECS)
}

pub fn test_clock() -> TestResult<FixedClock> {
    Ok(FixedClock(now_instant()?))
}

/// Sequence clock returning successive timestamps on each `now()` call (for expiry & rollback tests).
pub struct SequenceClock {
    times: Mutex<Vec<UtcInstant>>,
    idx: AtomicUsize,
}

impl SequenceClock {
    pub fn from_unix_secs(secs: &[i64]) -> TestResult<Self> {
        let mut out = Vec::with_capacity(secs.len());
        for &s in secs {
            out.push(instant_at(s)?);
        }
        Ok(Self {
            times: Mutex::new(out),
            idx: AtomicUsize::new(0),
        })
    }
}

impl Clock for SequenceClock {
    fn now(&self) -> Result<UtcInstant, ::time::error::ComponentRange> {
        let fallback = UtcInstant::from_offset(OffsetDateTime::UNIX_EPOCH)?;
        let Ok(guard) = self.times.lock() else {
            return Ok(fallback);
        };
        let i = self.idx.fetch_add(1, Ordering::AcqRel);
        Ok(guard
            .get(i)
            .or_else(|| guard.last())
            .copied()
            .unwrap_or(fallback))
    }
}

pub fn test_deadline() -> TestResult<Deadline> {
    Deadline::after(Duration::from_secs(5)).ok_or_else(|| "deadline overflow".into())
}

pub fn hl_scope(mode: Mode) -> Scope {
    Scope {
        venue: Venue::Hyperliquid,
        account_ref: "acct-hl-01".to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode,
        request_id: "req-hl-test-01".to_owned(),
    }
}

pub fn hl_account(env: HlEnv, vault: Option<&str>) -> TestResult<HlAccountBinding> {
    Ok(HlAccountBinding::new(
        "acct-hl-01",
        env,
        TEST_USER_ADDR,
        HL_SDK_TEST_ADDR,
        vault,
    )?)
}

/// Fetches a genuine, sealed, origin-bound `HlPerpCatalog` through `Broker::hl_fetch_perp_catalog`
/// against `origin` (which MUST serve one `sample_meta_and_ctxs_fixture()` reply on `/info`).
pub fn fetch_hl_catalog(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    env: HlEnv,
    clock: &dyn Clock,
) -> TestResult<HlPerpCatalog> {
    let gate = match env {
        HlEnv::Testnet => HlFeatureGate::read_only_enabled(),
        HlEnv::Mainnet => HlFeatureGate::read_only_enabled().with_allow_mainnet_live(true),
    };
    let mode = match env {
        HlEnv::Testnet => Mode::Demo,
        HlEnv::Mainnet => Mode::Live,
    };
    let cfg = HlConfig::new(env)
        .with_feature_gate(gate)
        .with_user_address(TEST_USER_ADDR)
        .with_base_url_override(origin);
    let broker = Broker::read_only(BrokerConfig::new().with_hyperliquid(cfg))?;
    let obs =
        rt.block_on(broker.hl_fetch_perp_catalog(&hl_scope(mode), clock, test_deadline()?))?;
    match obs {
        qb_types::Observed::Known(cat) => Ok(cat),
        qb_types::Observed::Unknown { reason } => {
            Err(format!("catalog fetch failed: {reason}").into())
        }
    }
}

pub fn hl_market_ref(env: HlEnv, coin: &str, px: &str) -> TestResult<HlMarketPriceRef> {
    Ok(HlMarketPriceRef::new(env, coin, dec(px)?, now_instant()?)?)
}

pub fn hl_exposure(
    env: HlEnv,
    equity: &str,
    gross: &str,
    coin_pos: &str,
    open_orders: &str,
) -> TestResult<HlExposureEvidence> {
    Ok(HlExposureEvidence {
        env,
        account_id: "acct-hl-01".to_owned(),
        trading_user_address: TEST_USER_ADDR.to_owned(),
        coin: "BTC".to_owned(),
        equity_usd: dec(equity)?,
        current_gross_notional_usd: dec(gross)?,
        current_coin_position_sz: dec(coin_pos)?,
        open_orders_notional_usd: dec(open_orders)?,
        reduce_only_open_sz: BTreeMap::new(),
        observed_at: now_instant()?,
        exchange_time_ms: NOW_MS,
    })
}

/// Fresh isolated-margin evidence of `wallet` for `coin`.
pub fn hl_isolated(env: HlEnv, wallet: &str, coin: &str) -> TestResult<HlMarginModeEvidence> {
    Ok(HlMarginModeEvidence::new(
        env,
        wallet,
        coin,
        HlMarginMode::Isolated,
        1,
        now_instant()?,
    )?)
}

pub fn hl_intent(coin: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-test-01".to_owned(),
        account_id: "acct-hl-01".to_owned(),
        strategy_run_id: "run-test-01".to_owned(),
        instrument_id: coin.to_owned(),
        side,
        leg_seq,
    }
}

pub fn hl_policy(mode: Mode, max_notional_usd: &str) -> TestResult<PolicySnapshot> {
    let usdc = Currency::new("USDC")?;
    let expires_at = instant_at(EXPIRES_SECS)?;
    Ok(PolicySnapshot {
        account_id: "acct-hl-01".to_owned(),
        venue: Venue::Hyperliquid,
        market: Market::Crypto,
        product: Product::Linear,
        mode,
        generation: 1,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        max_notional: Money::parse(max_notional_usd, usdc)?,
        expires_at,
    })
}

pub fn hl_approval(intent: &IntentKey, fp: &PayloadFingerprint) -> TestResult<ApprovalRecord> {
    Ok(ApprovalRecord {
        intent_key: intent.clone(),
        fingerprint: fp.clone(),
        generation: 1,
        approval_ref: "approval-test-01".to_owned(),
        approved_at: now_instant()?,
    })
}

pub fn test_builder(env: HlEnv, fee_tenths_bp: u32) -> TestResult<HlBuilderConfig> {
    let ev = HlBuilderApprovalEvidence::new(
        env,
        TEST_USER_ADDR,
        TEST_BUILDER_ADDR,
        fee_tenths_bp.max(10),
        now_instant()?,
    )?;
    Ok(HlBuilderConfig::new(TEST_BUILDER_ADDR, fee_tenths_bp)?.with_approval_evidence(ev)?)
}

pub fn test_signer(allow_mainnet: bool) -> TestResult<HlK256Signer<InMemoryHlSignerKeyStore>> {
    let store = InMemoryHlSignerKeyStore::new()
        .with_hex_key("agent-key-1", &Secret::new(HL_SDK_TEST_KEY.to_owned()))?
        .with_hex_key("wrong-key", &Secret::new(HL_ALT_TEST_KEY.to_owned()))?
        .with_hex_key("main-wallet-1", &Secret::new(HL_SDK_TEST_KEY.to_owned()))?;
    Ok(HlK256Signer::with_config(
        store,
        HlSignerConfig::new().with_allow_mainnet_signing(allow_mainnet),
    ))
}

/// Real-shape `/info metaAndAssetCtxs` response (`[ { universe: [...] }, [ assetCtx, ... ] ]`)
/// for six sample perpetual contracts.
pub fn sample_meta_and_ctxs_fixture() -> Value {
    json!([
        {
            "universe": [
                { "name": "BTC", "szDecimals": 5, "maxLeverage": 40, "onlyIsolated": false },
                { "name": "ETH", "szDecimals": 4, "maxLeverage": 25, "onlyIsolated": false },
                { "name": "SOL", "szDecimals": 2, "maxLeverage": 20, "onlyIsolated": false },
                { "name": "BNB", "szDecimals": 3, "maxLeverage": 10, "onlyIsolated": false },
                { "name": "DOGE", "szDecimals": 0, "maxLeverage": 10, "onlyIsolated": false },
                { "name": "XRP", "szDecimals": 0, "maxLeverage": 20, "onlyIsolated": false }
            ]
        },
        [
            { "markPx": "47625.5", "midPx": "47625.0", "oraclePx": "47624.8", "funding": "0.0000125", "openInterest": "2500.5", "dayNtlVlm": "500000000" },
            { "markPx": "2540.2", "midPx": "2540.0", "oraclePx": "2540.1", "funding": "0.0000100", "openInterest": "12000.0", "dayNtlVlm": "300000000" },
            { "markPx": "142.55", "midPx": "142.50", "oraclePx": "142.52", "funding": "0.0000150", "openInterest": "80000.0", "dayNtlVlm": "120000000" },
            { "markPx": "580.4", "midPx": "580.3", "oraclePx": "580.35", "funding": "0.0000080", "openInterest": "9000.0", "dayNtlVlm": "45000000" },
            { "markPx": "0.1425", "midPx": "0.14245", "oraclePx": "0.14248", "funding": "0.0000200", "openInterest": "90000000", "dayNtlVlm": "60000000" },
            { "markPx": "1.125", "midPx": "1.1248", "oraclePx": "1.1249", "funding": "0.0000110", "openInterest": "45000000", "dayNtlVlm": "95000000" }
        ]
    ])
}
