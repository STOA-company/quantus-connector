//! Read-only Kiwoom order status (`kt00007` / `ust21150`) and ledger-verified reconciliation.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed,
};
use serde_json::json;

use crate::{
    adapters::kiwoom::{
        auth::kst_today_yyyymmdd,
        env::{resolve_us_venue, validate_kiwoom_read_scope, KiwoomUsVenue},
        http::KiwoomTransport,
        parse::{is_valid_market_order_no, normalize_input_symbol},
        reconcile_eval::{evaluate_kr_kt00007, evaluate_us_ust21150, EvaluatedKiwoomOrder},
        reconcile_snapshot::build_reconcile_snapshot,
        types::{KiwoomOrderLookup, KiwoomOrderRow, KiwoomReconcileTarget},
    },
    core::{ConnectorError, Market, Scope},
    order::{LedgerRecord, LedgerState, OrderLedgerPort},
    reconcile::ReconcileSnapshot,
};

const KR_ACNT_PATH: &str = "/api/dostk/acnt";
const US_ACNT_PATH: &str = "/api/us/acnt";

struct HistoryQuery<'a> {
    order_id: &'a str,
    symbol: &'a str,
    us_venue: Option<KiwoomUsVenue>,
    required_kr_date: Option<&'a str>,
    /// KST date on which the ledger recorded this order. `None` queries today.
    ledger_kr_date: Option<&'a str>,
}

struct CollectedOrderEval {
    evaluated: EvaluatedKiwoomOrder,
    pages_fetched: usize,
    observed_at: UtcInstant,
}

/// Queries a single KR (`kt00007`) or US (`ust21150`) order status across all pages.
pub(crate) async fn fetch_order_status<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    scope: &Scope,
    lookup: &KiwoomOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomOrderRow>, ConnectorError> {
    validate_kiwoom_read_scope(scope)?;
    let norm_symbol = validate_lookup_inputs(scope.market, &lookup.order_id, &lookup.symbol)?;
    let collected = fetch_and_evaluate(
        transport,
        scope.market,
        HistoryQuery {
            order_id: &lookup.order_id,
            symbol: &norm_symbol,
            us_venue: lookup.us_venue,
            required_kr_date: None,
            ledger_kr_date: None,
        },
        clock,
        deadline,
    )
    .await?;
    match collected {
        Observed::Known(res) => Ok(Observed::Known(res.evaluated.row)),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

/// Reconciles one KR (`kt00007`) or US (`ust21150`) order, verifies exact conservation,
/// double-checks account and symbol identity, and persists into `ledger`.
pub(super) async fn reconcile_order<L, C>(
    transport: &KiwoomTransport,
    scope: &Scope,
    target: &KiwoomReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
    receipt: Option<&super::reconcile_cancel::Receipt>,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_kiwoom_read_scope(scope)?;
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_kiwoom_reconcile_intent_key"))?;
    let norm_symbol = validate_lookup_inputs(scope.market, &target.order_id, &target.symbol)?;
    let record = match load_record(ledger, scope, target, &norm_symbol, receipt).await {
        Ok(record) => record,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let ledger_date = match ledger_kr_date(scope.market, &record, receipt.is_some()) {
        Ok(date) => date,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let collected = match fetch_and_evaluate(
        transport,
        scope.market,
        HistoryQuery {
            order_id: &target.order_id,
            symbol: &norm_symbol,
            us_venue: target.us_venue,
            required_kr_date: receipt.map(|ack| ack.trade_date.as_str()),
            ledger_kr_date: ledger_date.as_deref(),
        },
        clock,
        deadline,
    )
    .await?
    {
        Observed::Known(res) => res,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let snapshot = match build_reconcile_snapshot(
        &scope.account_ref,
        scope.market,
        &norm_symbol,
        &record,
        &collected.evaluated,
        collected.pages_fetched,
        collected.observed_at,
    ) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if receipt.is_some_and(|ack| !ack.matches(&collected.evaluated, &record)) {
        return Ok(Observed::Unknown {
            reason: "kiwoom_cancel_history_mismatch".to_owned(),
        });
    }
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("kiwoom_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

/// KST date to search for the order. Order numbers may repeat on another day, so a record that was
/// never sent, was rejected, or has no dispatch time cannot be matched to a broker row.
fn ledger_kr_date(
    market: Market,
    record: &LedgerRecord,
    is_cancel: bool,
) -> Result<Option<String>, String> {
    match &record.state {
        // The cancel path pins its own trade date through `required_kr_date`.
        _ if is_cancel => Ok(None),
        LedgerState::Accepted { observed_at, .. } | LedgerState::Unknown { observed_at, .. } => {
            Ok(Some(kst_today_yyyymmdd(*observed_at)))
        }
        LedgerState::Sending => match &record.reconciled {
            Some(snapshot) => Ok(Some(kst_today_yyyymmdd(snapshot.last_observed_at))),
            None if market == Market::Us => Ok(None),
            None => Err("kiwoom_reconcile_missing_ledger_timestamp".to_owned()),
        },
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            Err("kiwoom_reconcile_non_reconcilable_state".to_owned())
        }
    }
}

async fn load_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    target: &KiwoomReconcileTarget,
    symbol: &str,
    receipt: Option<&super::reconcile_cancel::Receipt>,
) -> Result<LedgerRecord, String> {
    if target.intent_key.account_id != scope.account_ref {
        return Err("kiwoom_reconcile_account_mismatch".to_owned());
    }
    let intent_symbol = normalize_input_symbol(scope.market, &target.intent_key.instrument_id)
        .ok_or_else(|| "kiwoom_reconcile_invalid_intent_symbol".to_owned())?;
    if intent_symbol != symbol {
        return Err("kiwoom_reconcile_symbol_mismatch".to_owned());
    }
    let record = ledger
        .load_record(&target.intent_key)
        .await
        .map_err(|err| format!("kiwoom_reconcile_ledger_load_failed:{}", err.reason))?
        .ok_or_else(|| "kiwoom_reconcile_intent_not_in_ledger".to_owned())?;
    if record.intent_key.account_id != scope.account_ref {
        return Err("kiwoom_reconcile_account_mismatch".to_owned());
    }
    if receipt.is_some_and(|ack| !ack.matches_parent(&record, &target.order_id)) {
        return Err("kiwoom_cancel_parent_mismatch".to_owned());
    }
    Ok(record)
}

fn validate_lookup_inputs(
    market: Market,
    order_id: &str,
    symbol: &str,
) -> Result<String, ConnectorError> {
    if !is_valid_market_order_no(market, order_id) {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_order_no"));
    }
    normalize_input_symbol(market, symbol)
        .ok_or_else(|| ConnectorError::unsupported("kiwoom_invalid_symbol"))
}

async fn fetch_and_evaluate<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    market: Market,
    query: HistoryQuery<'_>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<CollectedOrderEval>, ConnectorError> {
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    match market {
        Market::Kr => {
            // Order numbers may repeat the next KST day. Check the exact date sent
            // to kt00007, including across a midnight clock transition.
            let date = query
                .ledger_kr_date
                .map_or_else(|| kst_today_yyyymmdd(now), str::to_owned);
            if query
                .required_kr_date
                .is_some_and(|required| required != date)
            {
                return Ok(Observed::Unknown {
                    reason: "kiwoom_cancel_day_mismatch".to_owned(),
                });
            }
            fetch_kr_eval(
                transport,
                query.order_id,
                query.symbol,
                &date,
                clock,
                deadline,
            )
            .await
        }
        Market::Us => {
            let venue = resolve_us_venue(transport.us_venue, query.us_venue)?;
            fetch_us_eval(
                transport,
                venue,
                query.order_id,
                query.symbol,
                clock,
                deadline,
            )
            .await
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_eval<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    order_id: &str,
    code: &str,
    today_kst: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<CollectedOrderEval>, ConnectorError> {
    let body = json!({
        "ord_dt": today_kst,
        "qry_tp": "1",
        "stk_bond_tp": "1",
        "sell_tp": "0",
        "stk_cd": code,
        "dmst_stex_tp": "KRX",
    });
    let collected = match transport
        .collect_list_rows(
            KR_ACNT_PATH,
            "kt00007",
            &body,
            "acnt_ord_cntr_prps_dtl",
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let krw = Currency::new("KRW").map_err(|_| ConnectorError::invalid_config("invalid_krw"))?;
    Ok(finalize_eval(
        evaluate_kr_kt00007(&collected.items, order_id, code, &krw),
        collected.pages_fetched,
        collected.last_observed_at,
    ))
}

async fn fetch_us_eval<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    venue: KiwoomUsVenue,
    order_id: &str,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<CollectedOrderEval>, ConnectorError> {
    let body = json!({
        "stex_tp": venue.as_stex_tp(),
        "stk_cd": symbol,
        "ord_dt": "",
        "query_tp": "1",
        "slby_tp": "0",
        "oppo_trde_tp": "%",
        "fr_ord_no": "",
    });
    let collected = match transport
        .collect_list_rows(
            US_ACNT_PATH,
            "ust21150",
            &body,
            "result_list",
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let usd = Currency::new("USD").map_err(|_| ConnectorError::invalid_config("invalid_usd"))?;
    Ok(finalize_eval(
        evaluate_us_ust21150(&collected.items, order_id, symbol, &usd),
        collected.pages_fetched,
        collected.last_observed_at,
    ))
}

fn finalize_eval(
    eval: Result<EvaluatedKiwoomOrder, String>,
    pages_fetched: usize,
    observed_at: UtcInstant,
) -> Observed<CollectedOrderEval> {
    match eval {
        Ok(evaluated) => Observed::Known(CollectedOrderEval {
            evaluated,
            pages_fetched,
            observed_at,
        }),
        Err(reason) => Observed::Unknown { reason },
    }
}
