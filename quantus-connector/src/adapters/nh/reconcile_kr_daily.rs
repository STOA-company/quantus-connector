//! Numberless KR originals: use all pages and the durable account/day assignments.
use std::collections::BTreeSet;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use sha2::{Digest, Sha256};

use super::{
    http::NhTransport,
    json::NhJsonObject,
    read_orders::fetch_kr_daily_rows,
    read_orders_parse::parse_kr_order_rows,
    reconcile_eval::{evaluate_kr_reconcile_rows, EvaluatedNhReconcile, KrReconcileCriteria},
    reconcile_kr_scope::{KrNumber, OrderIdMatch},
};
use crate::{
    core::ConnectorError,
    order::{LedgerRecord, LedgerState, OrderLedgerPort},
};

// A conservative demo cutoff shared by KRX and NXT. Allow 30 minutes after the
// 20:00 KST extended session. This is a local policy, not an NH finality flag.
// Never infer absence from an inquiry started before cutoff, even if it ran late.
fn after_close(submitted: UtcInstant, started: UtcInstant) -> bool {
    let (Some((day, time)), Some((today, now))) = (submitted.kst(), started.kst()) else {
        return false;
    };
    today.date() > day.date()
        || (today == day && time.time().hour() < 20 && now.time().as_hms() >= (20, 30, 0))
}

fn complete_rows(rows: &[NhJsonObject], linked: &BTreeSet<KrNumber>) -> bool {
    let Ok(orders) = parse_kr_order_rows(rows, None) else {
        return false;
    };
    // A missing known original or an orphan correction makes absence inconclusive.
    let mut originals = BTreeSet::new();
    for order in &orders {
        if order.side.is_none() || order.kr_venue.is_none() {
            return false;
        }
        if order.original_order_id.is_none() {
            originals.extend(KrNumber::parse(&order.order_id));
            originals.extend(order.market_order_id.as_deref().and_then(KrNumber::parse));
        }
    }
    linked.is_subset(&originals)
        && orders.iter().all(|o| {
            o.original_order_id.as_deref().is_none_or(|id| {
                KrNumber::parse(id).is_some_and(|number| originals.contains(&number))
            })
        })
}

async fn linked_ids(
    ledger: &(impl OrderLedgerPort + ?Sized),
    record: &LedgerRecord,
) -> Result<BTreeSet<KrNumber>, String> {
    let LedgerState::Unknown { observed_at, .. } = record.state else {
        return Err("nh_kr_order_linkage_ambiguous".to_owned());
    };
    let ids = ledger
        .nh_kr_linked_ids(&record.intent_key, observed_at)
        .await
        .map_err(|_| "nh_reconcile_ledger_load_failed".to_owned())?;
    ids.iter()
        .map(|id| {
            KrNumber::parse(id).ok_or_else(|| "nh_reconcile_ledger_invalid_order_id".to_owned())
        })
        .collect()
}

pub(super) async fn evaluate_daily<C: Clock + ?Sized>(
    transport: &NhTransport,
    criteria: &KrReconcileCriteria<'_>,
    record: &LedgerRecord,
    ledger: &(impl OrderLedgerPort + ?Sized),
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<(EvaluatedNhReconcile, usize, UtcInstant)>, ConnectorError> {
    let by_scope = matches!(criteria.id_match, OrderIdMatch::UnknownByScope { .. });
    let started = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let date = criteria.trade_date;
    let (rows, pages, observed) =
        match fetch_kr_daily_rows(transport, Some(date), clock, deadline, by_scope).await? {
            Observed::Known(result) => result,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let linked = if by_scope {
        match linked_ids(ledger, record).await {
            Ok(ids) => ids,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    } else {
        BTreeSet::new()
    };
    match evaluate_kr_reconcile_rows(criteria, &rows, &linked) {
        Ok(Some(eval)) => return Ok(Observed::Known((eval, pages, observed))),
        Err(reason) => return Ok(Observed::Unknown { reason }),
        Ok(None) => {}
    }
    if let LedgerState::Unknown { observed_at, .. } = record.state {
        if by_scope
            && record.reconciled.is_none()
            && pages > 0
            && observed.utc() >= started.utc()
            && after_close(observed_at, started)
            && complete_rows(&rows, &linked)
        {
            // Hash the ordered list of typed rows (sorted map keys and original number tokens).
            // Only this digest, query times and counts enter the append-only audit trail.
            let encoded = serde_json::to_vec(&rows)
                .map_err(|_| ConnectorError::invalid_config("nh_daily_evidence_encoding"))?;
            let hash = hex::encode(Sha256::digest(encoded));
            let evidence = format!(
                "dailyOrderExecution/{date}/start={}/last={}/pages={pages}/rows={}/sha256={hash}",
                started.rfc3339_utc(),
                observed.rfc3339_utc(),
                rows.len()
            );
            if ledger
                .resolve_nh_kr_not_sent(
                    &record.intent_key,
                    &record.fingerprint,
                    "nh_kr_reconcile",
                    &evidence,
                    observed,
                )
                .await
                .is_err()
            {
                return Ok(Observed::Unknown {
                    reason: "nh_reconcile_ledger_save_failed".to_owned(),
                });
            }
        }
    }
    // No positive execution snapshot exists. The gateway reports non-submission
    // only after independently reading the committed resolution.
    Ok(Observed::Unknown {
        reason: "nh_reconcile_order_not_found".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::OffsetDateTime;

    #[test]
    fn empty_list_cannot_disprove_a_known_acceptance() {
        let linked = BTreeSet::from([KrNumber::Market(1)]);
        assert!(!complete_rows(&[], &linked));
        assert!(complete_rows(&[], &BTreeSet::new()));
    }

    #[test]
    fn finality_uses_kst_and_start_of_query() -> Result<(), Box<dyn std::error::Error>> {
        let at = |secs| UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(secs)?);
        let sent = at(3600)?;
        assert!(!after_close(sent, at(41_399)?));
        assert!(after_close(sent, at(41_400)?));
        assert!(!after_close(at(41_410)?, at(41_411)?));
        assert!(after_close(sent, at(54_000)?));
        assert!(!after_close(sent, at(-54_000)?));
        Ok(())
    }
}
