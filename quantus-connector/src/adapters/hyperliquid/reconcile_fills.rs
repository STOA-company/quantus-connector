//! Fill deduplication, cross-poll economic digest retention, and limit-price fill verification.
use std::collections::BTreeMap;

use qb_types::{Currency, Price, Qty};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::hyperliquid::{
        env::hl_normalize_coin, read_types::HlUserFill, reconcile_eval::VerifiedOrderIdentity,
    },
    core::parse_strict_decimal,
    order::{LedgerRecord, OrderSide},
    reconcile::RecordedFill,
};

/// Computes a deterministic execution ID embedding a 96-bit SHA-256 digest of EVERY economic field
/// (`tid`, `oid`, `coin`, `side`, `sz`, `px`, `time_ms`, `fee`, `fee_token`, `closed_pnl`, `cloid`,
/// `crossed`, `hash`) so duplicate-TID economic changes are caught both within and across polls.
pub(crate) fn fill_economic_exec_id(fill: &HlUserFill, norm_coin: &str) -> String {
    let mut hasher = Sha256::new();
    let fields = [
        "hl_fill_v1".to_owned(),
        fill.tid.to_string(),
        fill.oid.to_string(),
        norm_coin.to_owned(),
        fill.side.as_wire_str().to_owned(),
        fill.sz.normalize().to_string(),
        fill.px.normalize().to_string(),
        fill.time_ms.to_string(),
        fill.fee.normalize().to_string(),
        // `None` (omitted by the exchange) must not hash like any reported value.
        fill.fee_token
            .as_deref()
            .map_or_else(|| "-".to_owned(), |t| t.trim().to_ascii_uppercase()),
        fill.closed_pnl
            .map_or_else(|| "-".to_owned(), |v| v.normalize().to_string()),
        fill.cloid.as_deref().unwrap_or("").to_owned(),
        if fill.crossed { "1" } else { "0" }.to_owned(),
        fill.hash.clone(),
    ];
    for f in &fields {
        let bytes = f.as_bytes();
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        hasher.update(len.to_be_bytes());
        hasher.update(bytes);
    }
    let digest = hasher.finalize();
    let prefix = digest.get(0..12).unwrap_or(&[]);
    format!("hl-tid-{}:v1:{}", fill.tid, hex::encode(prefix))
}

fn parse_tid_from_exec_id(exec_id: &str) -> Option<u64> {
    let rest = exec_id.strip_prefix("hl-tid-")?;
    let tid_str = rest.split(':').next()?;
    tid_str.parse::<u64>().ok()
}

pub(crate) fn merge_order_fills(
    record: &LedgerRecord,
    id: &VerifiedOrderIdentity,
    fetched_fills: &[HlUserFill],
) -> Result<(BTreeMap<String, RecordedFill>, Decimal), &'static str> {
    let usdc = Currency::new("USDC").map_err(|_| "hl_reconcile_currency_error")?;
    let mut fills: BTreeMap<String, RecordedFill> = record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let mut tid_to_exec_id: BTreeMap<u64, String> = BTreeMap::new();
    for key in fills.keys() {
        let tid = parse_tid_from_exec_id(key).ok_or("hl_reconcile_invalid_prior_exec_id")?;
        if tid_to_exec_id.insert(tid, key.clone()).is_some() {
            return Err("hl_reconcile_duplicate_prior_tid");
        }
    }
    let mut next_seq = fills
        .values()
        .map(|f| f.sequence)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("hl_reconcile_fill_seq_overflow")?;

    let mut matching: Vec<&HlUserFill> = fetched_fills.iter().filter(|f| f.oid == id.oid).collect();
    matching.sort_by_key(|f| (f.time_ms, f.tid));

    for fill in matching {
        let fill_coin = validate_matching_fill(fill, record.intent_key.side, id)?;
        let qty = Qty::parse(&fill.sz.normalize().to_string())
            .map_err(|_| "hl_reconcile_invalid_fill_qty")?;
        let price = Price::parse(&fill.px.normalize().to_string(), usdc.clone())
            .map_err(|_| "hl_reconcile_invalid_fill_px")?;
        let occurred_at_unix_secs =
            i64::try_from(fill.time_ms / 1_000).map_err(|_| "hl_reconcile_invalid_fill_time")?;
        let exec_id = fill_economic_exec_id(fill, &fill_coin);
        if let Some(prev_exec_id) = tid_to_exec_id.get(&fill.tid) {
            if prev_exec_id != &exec_id {
                return Err("hl_reconcile_conflicting_fill_tid");
            }
            let Some(existing) = fills.get(prev_exec_id) else {
                return Err("hl_reconcile_conflicting_fill_tid");
            };
            if existing.qty != qty
                || existing.price != price
                || existing.occurred_at_unix_secs != occurred_at_unix_secs
            {
                return Err("hl_reconcile_conflicting_fill_tid");
            }
            continue;
        }
        let seq = next_seq;
        next_seq = next_seq
            .checked_add(1)
            .ok_or("hl_reconcile_fill_seq_overflow")?;
        tid_to_exec_id.insert(fill.tid, exec_id.clone());
        fills.insert(
            exec_id.clone(),
            RecordedFill {
                execution_id: exec_id,
                qty,
                price,
                sequence: seq,
                occurred_at_unix_secs,
            },
        );
    }

    let mut filled_sum = Decimal::ZERO;
    for rec in fills.values() {
        let q = parse_strict_decimal(&rec.qty.value()).ok_or("hl_reconcile_invalid_fill_qty")?;
        filled_sum = filled_sum
            .checked_add(q)
            .ok_or("hl_reconcile_fill_sum_overflow")?;
    }
    Ok((fills, filled_sum))
}

fn validate_matching_fill(
    fill: &HlUserFill,
    expected_side: OrderSide,
    id: &VerifiedOrderIdentity,
) -> Result<String, &'static str> {
    let fill_coin = hl_normalize_coin(&fill.coin).map_err(|_| "hl_reconcile_invalid_fill_coin")?;
    if fill_coin != id.expected_coin {
        return Err("hl_reconcile_fill_coin_mismatch");
    }
    if fill.side != expected_side {
        return Err("hl_reconcile_fill_side_mismatch");
    }
    if let Some(ref f_cloid) = fill.cloid {
        if f_cloid != &id.expected_cloid {
            return Err("hl_reconcile_fill_cloid_mismatch");
        }
    }
    if fill.sz <= Decimal::ZERO || fill.px <= Decimal::ZERO || fill.time_ms == 0 {
        return Err("hl_reconcile_non_positive_fill");
    }
    match expected_side {
        OrderSide::Buy => {
            if fill.px > id.expected_limit_px {
                return Err("hl_reconcile_fill_price_exceeds_buy_limit");
            }
        }
        OrderSide::Sell => {
            if fill.px < id.expected_limit_px {
                return Err("hl_reconcile_fill_price_below_sell_limit");
            }
        }
    }
    Ok(fill_coin)
}
