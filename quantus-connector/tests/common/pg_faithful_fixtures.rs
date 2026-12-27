//! Shared deterministic builders for `PgFaithfulTestLedger` self-tests and adapter tests.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Currency, Price, Qty};
use quantus_connector::{
    AttemptOutcome, ClaimRequest, IntentKey, LedgerError, OrderSide, PayloadFingerprint,
    ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill,
};
use time::OffsetDateTime;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const BASE_SECS: i64 = 1_795_000_000;

pub fn rt() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn ts(offset_secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(BASE_SECS + offset_secs)?,
    )?)
}

pub fn key(acct: &str, leg: u32) -> IntentKey {
    IntentKey {
        round_id: "round-ledger-01".to_owned(),
        account_id: acct.to_owned(),
        strategy_run_id: "strat-ledger-01".to_owned(),
        instrument_id: "005930".to_owned(),
        side: OrderSide::Buy,
        leg_seq: leg,
    }
}

pub fn claim(
    k: &IntentKey,
    fp_ch: char,
    qty: &str,
    gen: u64,
    at: UtcInstant,
) -> Result<ClaimRequest, Box<dyn std::error::Error>> {
    let hex_fp: String = std::iter::repeat_n(fp_ch, 64).collect();
    Ok(ClaimRequest {
        intent_key: k.clone(),
        fingerprint: PayloadFingerprint::parse_hex(hex_fp)?,
        client_order_id: k.client_order_id(),
        requested_qty: Qty::parse(qty)?,
        order_currency: Currency::new("KRW")?,
        generation: gen,
        claimed_at: at,
    })
}

pub fn err(reason: &str) -> LedgerError {
    LedgerError::new(reason)
}

pub fn expect_err<T: std::fmt::Debug>(res: Result<T, LedgerError>, reason: &str) {
    assert_eq!(res.err(), Some(err(reason)));
}

pub fn accepted(
    vendor: &str,
    qty: &str,
    at: UtcInstant,
) -> Result<AttemptOutcome, Box<dyn std::error::Error>> {
    Ok(AttemptOutcome::Accepted {
        vendor_id: vendor.to_owned(),
        accepted_qty: Qty::parse(qty)?,
        observed_at: at,
    })
}

pub fn rejected(reason: &str, at: UtcInstant) -> AttemptOutcome {
    AttemptOutcome::Rejected {
        reason: reason.to_owned(),
        observed_at: at,
    }
}

pub fn unknown(reason: &str, at: UtcInstant) -> AttemptOutcome {
    AttemptOutcome::Unknown {
        reason: reason.to_owned(),
        observed_at: at,
    }
}

pub fn fill(
    id: &str,
    qty: &str,
    px: &str,
    seq: u64,
) -> Result<RecordedFill, Box<dyn std::error::Error>> {
    Ok(RecordedFill {
        execution_id: id.to_owned(),
        qty: Qty::parse(qty)?,
        price: Price::parse(px, Currency::new("KRW")?)?,
        sequence: seq,
        occurred_at_unix_secs: BASE_SECS,
    })
}

pub fn cancel(id: &str, qty: &str, seq: u64) -> Result<RecordedCancel, Box<dyn std::error::Error>> {
    Ok(RecordedCancel {
        cancel_id: id.to_owned(),
        qty: Qty::parse(qty)?,
        sequence: seq,
        occurred_at_unix_secs: BASE_SECS,
    })
}

pub fn snap(
    k: &IntentKey,
    vendor: &str,
    qtys: (&str, &str, &str, &str),
    status: ReconcileStatus,
    at: UtcInstant,
    fills: Vec<RecordedFill>,
    cancels: Vec<RecordedCancel>,
) -> Result<ReconcileSnapshot, Box<dyn std::error::Error>> {
    let mut fill_map = BTreeMap::new();
    for f in fills {
        fill_map.insert(f.execution_id.clone(), f);
    }
    let mut cancel_map = BTreeMap::new();
    for c in cancels {
        cancel_map.insert(c.cancel_id.clone(), c);
    }
    Ok(ReconcileSnapshot {
        account_id: k.account_id.clone(),
        client_order_id: k.client_order_id(),
        vendor_id: vendor.to_owned(),
        accepted_qty: Qty::parse(qtys.0)?,
        cumulative_filled: Qty::parse(qtys.1)?,
        confirmed_cancelled: Qty::parse(qtys.2)?,
        open_remaining: Qty::parse(qtys.3)?,
        fills: fill_map,
        cancels: cancel_map,
        status,
        pages_fetched: 1,
        last_observed_at: at,
    })
}

pub fn summary_snap(
    k: &IntentKey,
    vendor: &str,
    qtys: (&str, &str, &str, &str),
    status: ReconcileStatus,
    at: UtcInstant,
) -> Result<ReconcileSnapshot, Box<dyn std::error::Error>> {
    snap(k, vendor, qtys, status, at, Vec::new(), Vec::new())
}

pub fn fill_snap(
    k: &IntentKey,
    vendor: &str,
    qtys: (&str, &str, &str, &str),
    status: ReconcileStatus,
    at: UtcInstant,
    item: RecordedFill,
) -> Result<ReconcileSnapshot, Box<dyn std::error::Error>> {
    snap(k, vendor, qtys, status, at, vec![item], Vec::new())
}

pub fn cancel_snap(
    k: &IntentKey,
    vendor: &str,
    qtys: (&str, &str, &str, &str),
    status: ReconcileStatus,
    at: UtcInstant,
    item: RecordedCancel,
) -> Result<ReconcileSnapshot, Box<dyn std::error::Error>> {
    snap(k, vendor, qtys, status, at, Vec::new(), vec![item])
}
