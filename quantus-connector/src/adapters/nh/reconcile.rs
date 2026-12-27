//! Read-only NH paginated order reconciliation verifying exact conservation, direct/unique KR
//! linkage, and `vendor_id` invariance.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::nh::{
        calendar::{is_valid_yyyymmdd, kst_today_yyyymmdd},
        env::validate_nh_read_scope,
        http::NhTransport,
        mock_origin::validate_nh_reconcile_origins,
        order::NhNewOrderRequest,
        order_fingerprint::nh_order_fingerprint,
        order_ledger::is_nh_cancel_record,
        order_parse::parse_positive_whole_qty,
        read_orders::fetch_us_unexecuted_rows,
        read_parse::{currency_for_market, normalize_input_symbol},
        reconcile_eval::{evaluate_us_reconcile_rows, EvaluatedNhReconcile, KrReconcileCriteria},
        reconcile_kr_scope::{parse_order_id_match, OrderIdMatch},
        reconcile_snapshot::{build_nh_reconcile_snapshot, NhSnapshotCtx},
        types::NhReconcileTarget,
    },
    core::{parse_strict_decimal, ConnectorError, Market, Scope},
    order::{LedgerRecord, LedgerState, OrderLedgerPort, OrderType},
    reconcile::ReconcileSnapshot,
};

/// Reconciles one NH KR (`dailyOrderExecution`) or US (`unexecuted`) original order across all
/// `cts_flag`-complete pages, rejecting any structurally tagged cancel record (`0` saves).
pub(crate) async fn reconcile_order<L, C>(
    transport: &NhTransport,
    scope: &Scope,
    target: &NhReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_nh_reconcile_origins(
        transport.env,
        transport.brand,
        &transport.origin,
        &transport.auth_origin,
        transport.allow_official_mock_server,
    )?;
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_account_ref(scope) {
        return Ok(Observed::Unknown { reason });
    }
    let mut validated = validate_target_inputs(scope, target)?;
    if let Err(reason) = verify_target_scope_match(scope, target, &validated.norm_symbol) {
        return Ok(Observed::Unknown { reason });
    }
    let record = match ledger.load_record(&target.intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Ok(Observed::Unknown {
                reason: "nh_reconcile_intent_not_in_ledger".to_owned(),
            });
        }
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: format!("nh_reconcile_ledger_load_failed:{}", err.reason),
            });
        }
    };
    if let Err(reason) = verify_record(scope, target, &record, &mut validated) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let (evaluated, pages_fetched, observed_at) = match fetch_and_evaluate(
        transport, ledger, target, &validated, &record, clock, deadline,
    )
    .await?
    {
        Observed::Known(t) => t,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let ctx = NhSnapshotCtx {
        account_ref: &scope.account_ref,
        market: scope.market,
        expected_symbol: &validated.norm_symbol,
        record: &record,
        pages_fetched,
        observed_at,
    };
    let snapshot = match build_nh_reconcile_snapshot(&ctx, &evaluated) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let save = if matches!(validated.id_match, OrderIdMatch::UnknownByScope { .. }) {
        ledger
            .save_nh_kr_recovery(&target.intent_key, &snapshot, &record.fingerprint)
            .await
    } else {
        ledger.save_reconcile(&target.intent_key, &snapshot).await
    };
    if let Err(err) = save {
        return Ok(Observed::Unknown {
            reason: format!("nh_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn verify_record(
    scope: &Scope,
    target: &NhReconcileTarget,
    record: &LedgerRecord,
    validated: &mut ValidatedReconcileTarget,
) -> Result<(), &'static str> {
    if is_nh_cancel_record(record) {
        return Err("nh_reconcile_cancel_record_forbidden");
    }
    if matches!(
        record.state,
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. }
    ) {
        return Err("nh_reconcile_non_reconcilable_state");
    }
    if matches!(validated.id_match, OrderIdMatch::UnknownByScope { .. }) {
        let terms_match = original_terms_match(scope, target, record);
        // If the reply from the gateway itself was lost, use its durable exchange
        // number. Never switch an accepted order to a heuristic day-list lookup.
        if let LedgerState::Accepted { vendor_id, .. } = &record.state {
            if target.order_id.is_empty() && terms_match {
                validated.id_match = parse_order_id_match(Market::Kr, vendor_id)
                    .map_err(|_| "nh_reconcile_kr_order_id_required")?;
            }
        } else if !terms_match {
            return Err("nh_reconcile_fingerprint_mismatch");
        }
    }
    if !validated.id_match.permits_ledger_state(&record.state) {
        return Err("nh_reconcile_kr_order_id_required");
    }
    Ok(())
}

fn original_terms_match(scope: &Scope, target: &NhReconcileTarget, record: &LedgerRecord) -> bool {
    let (Some(side), Some(quantity)) = (target.side, target.quantity.as_ref()) else {
        return false;
    };
    let request = NhNewOrderRequest {
        symbol: target.symbol.clone(),
        side,
        order_type: OrderType::Limit,
        quantity: quantity.clone(),
        price: target.price.clone(),
        kr_venue: target.kr_venue,
    };
    nh_order_fingerprint(scope, &target.intent_key, &request)
        .is_ok_and(|fingerprint| fingerprint == record.fingerprint)
}

pub(crate) struct ValidatedReconcileTarget {
    market: Market,
    pub(crate) id_match: OrderIdMatch,
    pub(crate) norm_symbol: String,
}

pub(crate) fn validate_target_inputs(
    scope: &Scope,
    target: &NhReconcileTarget,
) -> Result<ValidatedReconcileTarget, ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_nh_reconcile_intent_key"))?;
    let id_match = parse_order_id_match(scope.market, &target.order_id)?;
    let norm_symbol = normalize_input_symbol(scope.market, &target.symbol)
        .ok_or_else(|| ConnectorError::unsupported("nh_invalid_symbol"))?;
    if let Some(dt) = &target.trade_date {
        if !is_valid_yyyymmdd(dt) {
            return Err(ConnectorError::invalid_config("nh_invalid_trade_date"));
        }
    }
    Ok(ValidatedReconcileTarget {
        market: scope.market,
        id_match,
        norm_symbol,
    })
}

pub(crate) fn verify_target_scope_match(
    scope: &Scope,
    target: &NhReconcileTarget,
    norm_symbol: &str,
) -> Result<(), String> {
    if target.intent_key.account_id != scope.account_ref {
        return Err("nh_reconcile_account_mismatch".to_owned());
    }
    let Some(intent_sym) = normalize_input_symbol(scope.market, &target.intent_key.instrument_id)
    else {
        return Err("nh_reconcile_invalid_intent_symbol".to_owned());
    };
    if intent_sym != norm_symbol {
        return Err("nh_reconcile_symbol_mismatch".to_owned());
    }
    Ok(())
}

async fn fetch_and_evaluate<C: Clock + ?Sized>(
    transport: &NhTransport,
    ledger: &(impl OrderLedgerPort + ?Sized),
    target: &NhReconcileTarget,
    validated: &ValidatedReconcileTarget,
    record: &LedgerRecord,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<(EvaluatedNhReconcile, usize, UtcInstant)>, ConnectorError> {
    match validated.market {
        Market::Kr => {
            let trade_date = match resolve_kr_trade_date(target, record) {
                Ok(dt) => dt,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            let criteria =
                match extract_kr_criteria(transport, target, validated, record, &trade_date) {
                    Ok(c) => c,
                    Err(reason) => return Ok(Observed::Unknown { reason }),
                };
            super::reconcile_kr_daily::evaluate_daily(
                transport, &criteria, record, ledger, clock, deadline,
            )
            .await
        }
        Market::Us => {
            let (rows, pages_fetched, observed_at) = match fetch_us_unexecuted_rows(
                transport,
                Some(&validated.norm_symbol),
                target.trade_date.as_deref(),
                clock,
                deadline,
            )
            .await?
            {
                Observed::Known(t) => t,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
            let (Some(exact_order_id), Some(order_no_u64)) = (
                validated.id_match.exact_order_id(),
                validated.id_match.exact_order_no(),
            ) else {
                return Err(ConnectorError::invalid_config(
                    "nh_invalid_reconcile_order_id",
                ));
            };
            match evaluate_us_reconcile_rows(
                exact_order_id,
                order_no_u64,
                &validated.norm_symbol,
                target.intent_key.side,
                &rows,
            ) {
                Ok(eval) => Ok(Observed::Known((eval, pages_fetched, observed_at))),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

fn resolve_kr_trade_date(
    target: &NhReconcileTarget,
    record: &LedgerRecord,
) -> Result<String, String> {
    let observed_at = match &record.state {
        LedgerState::Accepted { observed_at, .. } | LedgerState::Unknown { observed_at, .. } => {
            *observed_at
        }
        LedgerState::Sending => match &record.reconciled {
            Some(snap) => snap.last_observed_at,
            None => return Err("nh_kr_reconcile_missing_ledger_timestamp".to_owned()),
        },
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            return Err("nh_reconcile_non_reconcilable_state".to_owned());
        }
    };
    let expected = kst_today_yyyymmdd(observed_at)
        .ok_or_else(|| "nh_kr_reconcile_invalid_ledger_timestamp".to_owned())?;
    if let Some(caller_dt) = target.trade_date.as_deref() {
        if caller_dt != expected {
            return Err("nh_kr_reconcile_trade_date_mismatch".to_owned());
        }
    }
    Ok(expected)
}

fn extract_kr_criteria<'a>(
    transport: &'a NhTransport,
    target: &'a NhReconcileTarget,
    validated: &'a ValidatedReconcileTarget,
    record: &LedgerRecord,
    trade_date: &'a str,
) -> Result<KrReconcileCriteria<'a>, String> {
    let Some(side) = target.side else {
        return Err("nh_kr_reconcile_missing_side".to_owned());
    };
    if side != target.intent_key.side || side != record.intent_key.side {
        return Err("nh_kr_reconcile_side_mismatch".to_owned());
    }
    let ledger_qty = match &record.state {
        LedgerState::Accepted { accepted_qty, .. } => {
            parse_positive_whole_qty(accepted_qty, "nh_kr_reconcile_corrupt_ledger_qty")?
        }
        LedgerState::Sending | LedgerState::Unknown { .. } => {
            parse_positive_whole_qty(&record.requested_qty, "nh_kr_reconcile_corrupt_ledger_qty")?
        }
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            return Err("nh_reconcile_non_reconcilable_state".to_owned());
        }
    };
    let Some(qty) = &target.quantity else {
        return Err("nh_kr_reconcile_missing_quantity".to_owned());
    };
    let quantity = parse_positive_whole_qty(qty, "nh_kr_reconcile_invalid_quantity")?;
    if quantity != ledger_qty {
        return Err("nh_kr_reconcile_ledger_qty_mismatch".to_owned());
    }
    let Some(price) = &target.price else {
        return Err("nh_kr_reconcile_missing_price".to_owned());
    };
    if price.currency() != &currency_for_market(Market::Kr)? {
        return Err("nh_kr_reconcile_price_currency_mismatch".to_owned());
    }
    let price_dec = parse_strict_decimal(&price.amount())
        .filter(|d| *d > Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| "nh_kr_reconcile_invalid_price".to_owned())?;
    let kr_venue = target.kr_venue.unwrap_or(transport.kr_venue);
    Ok(KrReconcileCriteria {
        id_match: &validated.id_match,
        account_no: transport.account_no(),
        symbol: &validated.norm_symbol,
        side,
        quantity,
        price: price_dec,
        kr_venue,
        trade_date,
    })
}
