//! Claim, outcome, seed and exact decimal validation for the in-memory ledger.
use std::cmp::Ordering;

use qb_types::{time::UtcInstant, Currency, Qty};
use quantus_connector::{
    AttemptOutcome, ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState,
    PayloadFingerprint,
};
use rust_decimal::Decimal;

use super::reconcile::{is_clean_nonempty, parse_qty_dec, validate_intent_key};

pub const ERR_ACCEPTED_EXCEEDS_REQUESTED: &str = "accepted_exceeds_requested";

fn split_nonneg_decimal(raw: &str) -> Option<(&str, &str)> {
    let (int_raw, frac_raw) = raw.split_once('.').unwrap_or((raw, ""));
    let all_digits =
        int_raw.bytes().all(|b| b.is_ascii_digit()) && frac_raw.bytes().all(|b| b.is_ascii_digit());
    if !all_digits || (int_raw.is_empty() && frac_raw.is_empty()) {
        return None;
    }
    let int_part = int_raw.trim_start_matches('0');
    let frac_part = frac_raw.trim_end_matches('0');
    Some((if int_part.is_empty() { "0" } else { int_part }, frac_part))
}

pub(crate) fn exact_decimal_cmp(left: &str, right: &str) -> Option<Ordering> {
    let (li, lf) = split_nonneg_decimal(left)?;
    let (ri, rf) = split_nonneg_decimal(right)?;
    Some(
        li.len()
            .cmp(&ri.len())
            .then_with(|| li.cmp(ri))
            .then_with(|| lf.cmp(rf)),
    )
}

pub(crate) fn exact_decimal_add(left: &str, right: &str) -> Option<String> {
    let (li, lf) = split_nonneg_decimal(left)?;
    let (ri, rf) = split_nonneg_decimal(right)?;
    let frac_len = lf.len().max(rf.len());
    let mut frac_rev = Vec::with_capacity(frac_len);
    let mut carry = 0_u8;
    for idx in (0..frac_len).rev() {
        let lb = lf.as_bytes().get(idx).copied().unwrap_or(b'0');
        let rb = rf.as_bytes().get(idx).copied().unwrap_or(b'0');
        let sum = lb.saturating_sub(b'0') + rb.saturating_sub(b'0') + carry;
        frac_rev.push(b'0' + (sum % 10));
        carry = sum / 10;
    }
    let (mut li_rev, mut ri_rev) = (li.bytes().rev(), ri.bytes().rev());
    let mut int_rev = Vec::with_capacity(li.len().max(ri.len()) + 1);
    loop {
        match (li_rev.next(), ri_rev.next()) {
            (None, None) if carry == 0 => break,
            (lb, rb) => {
                let sum = lb.unwrap_or(b'0').saturating_sub(b'0')
                    + rb.unwrap_or(b'0').saturating_sub(b'0')
                    + carry;
                int_rev.push(b'0' + (sum % 10));
                carry = sum / 10;
            }
        }
    }
    let mut out = String::with_capacity(int_rev.len() + frac_rev.len() + 1);
    for byte in int_rev.into_iter().rev() {
        out.push(char::from(byte));
    }
    frac_rev.reverse();
    while frac_rev.last() == Some(&b'0') {
        frac_rev.pop();
    }
    if !frac_rev.is_empty() {
        out.push('.');
        for byte in frac_rev {
            out.push(char::from(byte));
        }
    }
    Some(out)
}

pub(crate) fn validate_claim_request(request: &ClaimRequest) -> Result<(), LedgerError> {
    validate_intent_key(&request.intent_key)?;
    if !is_clean_nonempty(&request.client_order_id)
        || !is_clean_nonempty(request.order_currency.as_str())
        || i64::try_from(request.generation).is_err()
    {
        return Err(LedgerError::new("invalid_claim_input"));
    }
    let req_qty = parse_qty_dec(&request.requested_qty, "invalid_claim_qty")?;
    if req_qty <= Decimal::ZERO {
        return Err(LedgerError::new("invalid_claim_qty"));
    }
    Ok(())
}

pub(crate) fn build_seeded_accepted(
    key: &IntentKey,
    vendor_id: &str,
    qty: &str,
    currency: &str,
    generation: u64,
    observed_at: UtcInstant,
) -> Result<LedgerRecord, LedgerError> {
    validate_intent_key(key)?;
    if !is_clean_nonempty(vendor_id) || !is_clean_nonempty(currency) {
        return Err(LedgerError::new("invalid_seed_accepted"));
    }
    let parsed_qty = Qty::parse(qty).map_err(|_| LedgerError::new("invalid_seed_qty"))?;
    if parse_qty_dec(&parsed_qty, "invalid_seed_qty")? <= Decimal::ZERO {
        return Err(LedgerError::new("invalid_seed_qty"));
    }
    let order_currency =
        Currency::new(currency).map_err(|_| LedgerError::new("invalid_seed_currency"))?;
    let fingerprint = PayloadFingerprint::parse_hex("a".repeat(64))
        .map_err(|_| LedgerError::new("invalid_seed_fingerprint"))?;
    Ok(LedgerRecord {
        intent_key: key.clone(),
        fingerprint,
        client_order_id: key.client_order_id(),
        requested_qty: parsed_qty.clone(),
        order_currency,
        generation,
        attempt_id: 1,
        state: LedgerState::Accepted {
            vendor_id: vendor_id.to_owned(),
            accepted_qty: parsed_qty,
            observed_at,
        },
        reconciled: None,
    })
}

pub(crate) fn outcome_to_state(
    requested_qty: &Qty,
    outcome: &AttemptOutcome,
) -> Result<LedgerState, LedgerError> {
    match outcome {
        AttemptOutcome::NotSent {
            reason,
            observed_at,
        } => {
            if !is_clean_nonempty(reason) {
                return Err(LedgerError::new("invalid_outcome_reason"));
            }
            Ok(LedgerState::NotSent {
                reason: reason.clone(),
                observed_at: *observed_at,
            })
        }
        AttemptOutcome::Accepted {
            vendor_id,
            accepted_qty,
            observed_at,
        } => {
            if !is_clean_nonempty(vendor_id) {
                return Err(LedgerError::new("invalid_accepted_outcome"));
            }
            let acc_dec = parse_qty_dec(accepted_qty, "invalid_accepted_outcome")?;
            let req_dec = parse_qty_dec(requested_qty, "invalid_requested_qty")?;
            if acc_dec <= Decimal::ZERO {
                return Err(LedgerError::new("invalid_accepted_outcome"));
            }
            if acc_dec > req_dec {
                return Err(LedgerError::new(ERR_ACCEPTED_EXCEEDS_REQUESTED));
            }
            Ok(LedgerState::Accepted {
                vendor_id: vendor_id.clone(),
                accepted_qty: accepted_qty.clone(),
                observed_at: *observed_at,
            })
        }
        AttemptOutcome::Rejected {
            reason,
            observed_at,
        } => {
            if !is_clean_nonempty(reason) {
                return Err(LedgerError::new("invalid_outcome_reason"));
            }
            Ok(LedgerState::Rejected {
                reason: reason.clone(),
                observed_at: *observed_at,
            })
        }
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        } => {
            if !is_clean_nonempty(reason) {
                return Err(LedgerError::new("invalid_outcome_reason"));
            }
            Ok(LedgerState::Unknown {
                reason: reason.clone(),
                observed_at: *observed_at,
            })
        }
    }
}
