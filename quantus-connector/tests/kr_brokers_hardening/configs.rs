//! Synthetic credentials, configs, scopes, and guard inputs for all eight KR brokers.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Observed, Qty, Secret,
};
use quantus_connector::{
    ApprovalRecord, AssetClass, AttemptOutcome, Broker, BrokerConfig, ClaimDecision, ClaimRequest,
    ConnectorError, DbfiConfig, DbfiUsVenue, Instrument, IntentKey, KbConfig, KbCredentials,
    KbUsVenue, KisAccount, KisConfig, KisCredentials, KisUsVenue, KiwoomConfig, KiwoomCredentials,
    KiwoomEnv, KiwoomPositionQueryType, KiwoomUsVenue, LsConfig, LsUsVenue, Market, MeritzConfig,
    MeritzCredentials, MeritzUsVenue, Mode, NhConfig, NhCredentials, OrderLedgerPort, OrderSide,
    PayloadFingerprint, PolicySnapshot, Product, ReadOnly, ReconcileSnapshot, Scope, TossConfig,
    TossCredentials, TossEnv, Venue,
};
use time::OffsetDateTime;

use crate::{pg_faithful_ledger::PgFaithfulTestLedger, server::TestResult};

/// 2026-11-18 20:06:40 KST.
pub const NOW_SECS: i64 = 1_795_000_000;
pub const TODAY: &str = "20261118";
pub const TOKEN: &str = "synth-test-bearer-value";
pub const APP_KEY: &str = "synth-test-app-key";
pub const APP_SECRET: &str = "synth-test-app-secret";
/// Synthetic account digits: also used as the bound account reference where a broker needs digits.
pub const ACCOUNT: &str = "98765432101";
pub const KIS_CANO: &str = "98765432";

/// The eight KR stock brokers. A closed list, so every matrix below must cover each one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kr {
    Kis,
    Nh,
    Kiwoom,
    Ls,
    Kb,
    Meritz,
    Dbfi,
    Toss,
}

impl Kr {
    pub fn venue(self) -> Venue {
        match self {
            Self::Kis => Venue::Kis,
            Self::Nh => Venue::Nh,
            Self::Kiwoom => Venue::Kiwoom,
            Self::Ls => Venue::Ls,
            Self::Kb => Venue::Kb,
            Self::Meritz => Venue::Meritz,
            Self::Dbfi => Venue::Dbfi,
            Self::Toss => Venue::Toss,
        }
    }
}

pub const KR_BROKERS: [Kr; 8] = [
    Kr::Kis,
    Kr::Nh,
    Kr::Kiwoom,
    Kr::Ls,
    Kr::Kb,
    Kr::Meritz,
    Kr::Dbfi,
    Kr::Toss,
];

fn secret(value: &str) -> Secret<String> {
    Secret::new(value.to_owned())
}

pub fn kis(origin: &str) -> KisConfig {
    KisConfig::new(
        origin,
        KisCredentials::new(secret(TOKEN), secret(APP_KEY), secret(APP_SECRET)),
        KisAccount::new(KIS_CANO, "01"),
    )
    .with_us_venue(KisUsVenue::Nasdaq)
}

pub fn nh(origin: &str) -> NhConfig {
    NhConfig::new(
        origin,
        secret(ACCOUNT),
        NhCredentials::new(secret(APP_KEY), secret(TOKEN)),
    )
    .with_bound_account_ref(ACCOUNT)
    .with_allow_overseas(true)
}

pub fn kiwoom(origin: &str) -> KiwoomConfig {
    let creds =
        KiwoomCredentials::new(secret(TOKEN), secret(APP_KEY)).with_expires_dt("20261231235959");
    KiwoomConfig::new(KiwoomEnv::Mock, origin, creds)
        .with_us_venue(KiwoomUsVenue::Nasdaq)
        .with_position_query_type(KiwoomPositionQueryType::Aggregated)
}

pub fn ls(origin: &str) -> LsConfig {
    LsConfig::new(origin, secret(TOKEN))
        .with_allow_overseas(true)
        .with_us_venue(LsUsVenue::Nasdaq)
        .with_bound_account(ACCOUNT)
        .with_mac_address("AABBCCDDEEFF")
        .with_order_date(TODAY)
}

pub fn kb(origin: &str) -> KbConfig {
    let creds = KbCredentials::new(secret(APP_KEY), secret(TOKEN));
    KbConfig::mock(origin, ACCOUNT, creds)
        .with_us_venue(KbUsVenue::Nasdaq)
        .with_allow_overseas(true)
        .with_order_date(TODAY)
}

pub fn meritz(origin: &str) -> MeritzConfig {
    let creds = MeritzCredentials::with_token(secret(APP_KEY), secret(TOKEN), "AABBCCDDEEFF")
        .with_app_secret(secret(APP_SECRET))
        .with_expires_at_unix_secs(NOW_SECS + 3_600);
    MeritzConfig::new(origin, creds)
        .with_allow_overseas(true)
        .with_us_venue(MeritzUsVenue::Nasdaq)
        .with_bound_account(ACCOUNT)
}

pub fn dbfi(origin: &str) -> DbfiConfig {
    DbfiConfig::new(origin)
        .with_allow_overseas(true)
        .with_us_venue(DbfiUsVenue::Nasd)
        .with_access_token(secret(TOKEN))
}

pub fn toss(origin: &str) -> TossConfig {
    TossConfig::new(
        TossEnv::Mock,
        origin,
        TossCredentials::new(secret(TOKEN)),
        7,
    )
    .with_allow_us_pilot(true)
}

pub fn config_for(venue: Kr, origin: &str) -> BrokerConfig {
    let cfg = BrokerConfig::new();
    match venue {
        Kr::Kis => cfg.with_kis(kis(origin)),
        Kr::Nh => cfg.with_nh(nh(origin)),
        Kr::Kiwoom => cfg.with_kiwoom(kiwoom(origin)),
        Kr::Ls => cfg.with_ls(ls(origin)),
        Kr::Kb => cfg.with_kb(kb(origin)),
        Kr::Meritz => cfg.with_meritz(meritz(origin)),
        Kr::Dbfi => cfg.with_dbfi(dbfi(origin)),
        Kr::Toss => cfg.with_toss(toss(origin)),
    }
}

pub fn broker(venue: Kr, origin: &str) -> Result<Broker<ReadOnly>, ConnectorError> {
    Broker::read_only(config_for(venue, origin))
}

pub fn scope(venue: Kr, market: Market) -> Scope {
    Scope {
        venue: venue.venue(),
        account_ref: ACCOUNT.to_owned(),
        market,
        product: Product::Spot,
        mode: match venue {
            Kr::Kis | Kr::Ls => Mode::Paper,
            Kr::Nh | Kr::Kiwoom | Kr::Kb | Kr::Meritz | Kr::Dbfi | Kr::Toss => Mode::Demo,
        },
        request_id: "req-test".to_owned(),
    }
}

pub fn instrument(market: Market) -> TestResult<Instrument> {
    let (symbol, exchange, currency) = match market {
        Market::Kr => ("005930", "KRX", "KRW"),
        Market::Us => ("AAPL", "NASDAQ", "USD"),
        Market::Crypto => return Err("no crypto market on KR brokers".into()),
    };
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market,
        symbol: symbol.to_owned(),
        exchange: exchange.to_owned(),
        currency: Currency::new(currency)?,
    })
}

pub fn instant(secs: i64) -> TestResult<UtcInstant> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn clock() -> TestResult<FixedClock> {
    Ok(FixedClock(instant(NOW_SECS)?))
}

pub fn deadline() -> TestResult<Deadline> {
    Ok(Deadline::after(Duration::from_secs(5)).ok_or("deadline overflow")?)
}

pub fn runtime() -> TestResult<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

pub fn known<T>(observed: Observed<T>) -> TestResult<T> {
    match observed {
        Observed::Known(value) => Ok(value),
        Observed::Unknown { reason } => {
            Err(format!("expected Known, got Unknown({reason})").into())
        }
    }
}

/// Reason of an `Unknown` observation. A `Known` value is a test failure.
pub fn unknown<T: std::fmt::Debug>(observed: Observed<T>) -> TestResult<String> {
    match observed {
        Observed::Unknown { reason } => Ok(reason),
        Observed::Known(value) => Err(format!("expected Unknown, got Known({value:?})").into()),
    }
}

pub fn intent(symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-test".to_owned(),
        account_id: ACCOUNT.to_owned(),
        strategy_run_id: "strat-test".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn policy(scope: &Scope) -> TestResult<PolicySnapshot> {
    let (cap, currency) = match scope.market {
        Market::Us => ("50000", "USD"),
        Market::Kr | Market::Crypto => ("50000000", "KRW"),
    };
    Ok(PolicySnapshot {
        account_id: scope.account_ref.clone(),
        venue: scope.venue,
        market: scope.market,
        product: scope.product,
        mode: scope.mode,
        generation: 1,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        max_notional: Money::parse(cap, Currency::new(currency)?)?,
        expires_at: instant(NOW_SECS + 60)?,
    })
}

pub fn approval(key: &IntentKey, fingerprint: PayloadFingerprint) -> TestResult<ApprovalRecord> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint,
        generation: 1,
        approval_ref: "approval-test".to_owned(),
        approved_at: instant(NOW_SECS)?,
    })
}

pub fn ledger() -> TestResult<PgFaithfulTestLedger> {
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(ACCOUNT, 1)?;
    Ok(ledger)
}

/// Claims an order that has not been answered yet and returns its attempt id.
pub fn seed_sending(
    rt: &tokio::runtime::Runtime,
    ledger: &PgFaithfulTestLedger,
    key: &IntentKey,
    qty: &str,
    currency: &str,
) -> TestResult<u64> {
    let at = instant(NOW_SECS)?;
    let request = ClaimRequest {
        intent_key: key.clone(),
        fingerprint: PayloadFingerprint::parse_hex("a".repeat(64))?,
        client_order_id: key.client_order_id(),
        requested_qty: Qty::parse(qty)?,
        order_currency: Currency::new(currency)?,
        generation: 1,
        claimed_at: at,
    };
    let ClaimDecision::Claimed { attempt_id } = rt.block_on(ledger.claim_sending(&request))? else {
        return Err("claim was not acquired".into());
    };
    Ok(attempt_id)
}

/// Seeds an order whose submit ended without an answer, so the ledger holds no broker order id.
pub fn seed_unanswered(
    rt: &tokio::runtime::Runtime,
    ledger: &PgFaithfulTestLedger,
    key: &IntentKey,
    qty: &str,
    currency: &str,
) -> TestResult {
    let attempt_id = seed_sending(rt, ledger, key, qty, currency)?;
    let outcome = AttemptOutcome::Unknown {
        reason: "http_transport_error".to_owned(),
        observed_at: instant(NOW_SECS)?,
    };
    rt.block_on(ledger.record_outcome(key, attempt_id, &outcome))?;
    Ok(())
}

/// Asserts that a refused reconcile left no snapshot in the ledger.
pub fn assert_not_saved(ledger: &PgFaithfulTestLedger, key: &IntentKey) -> TestResult {
    let record = ledger.record_for(key).ok_or("missing ledger record")?;
    if record.reconciled.is_some() {
        return Err("a refused reconcile must not be saved".into());
    }
    Ok(())
}

pub fn quantities(snapshot: &ReconcileSnapshot) -> [String; 4] {
    [
        snapshot.accepted_qty.value(),
        snapshot.cumulative_filled.value(),
        snapshot.confirmed_cancelled.value(),
        snapshot.open_remaining.value(),
    ]
}
