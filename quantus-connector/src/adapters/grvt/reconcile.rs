//! Read-only GRVT order + paginated `fill_history` reconciliation orchestration.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::grvt::{
        env::{normalize_grvt_perp_instrument, GrvtPerpInstrument},
        read::{validate_grvt_read_scope, GrvtOrderLookup},
        read_orders_parse::{is_empty_grvt_order_id, parse_fill_history_page, ParsedGrvtFill},
        reconcile_eval::evaluate_grvt_reconcile,
        GrvtAdapter,
    },
    core::{is_clean_text, ConnectorError, Scope},
    order::{IntentKey, LedgerRecord, OrderLedgerPort},
    page::{collect_pages, Page},
    reconcile::ReconcileSnapshot,
};

/// Target GRVT order reconciled via `/full/v1/order` + paginated `/full/v1/fill_history`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtReconcileTarget {
    pub intent_key: IntentKey,
    pub instrument: String,
    pub order_id: Option<String>,
}

impl GrvtReconcileTarget {
    pub fn new(intent_key: IntentKey, instrument: impl Into<String>) -> Self {
        Self {
            intent_key,
            instrument: instrument.into(),
            order_id: None,
        }
    }

    pub fn with_order_id(mut self, order_id: impl Into<String>) -> Self {
        self.order_id = Some(order_id.into());
        self
    }
}

pub(crate) async fn reconcile_grvt_order<L, C>(
    adapter: &GrvtAdapter,
    scope: &Scope,
    target: &GrvtReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_grvt_read_scope(scope, adapter.http().env())?;
    let parsed_inst = validate_reconcile_target(target)?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(Observed::Unknown {
            reason: "grvt_reconcile_account_mismatch".to_owned(),
        });
    }
    let record =
        match load_checked_record(ledger, &target.intent_key, &scope.account_ref, &parsed_inst)
            .await
        {
            Ok(rec) => rec,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
    let lookup = match build_reconcile_lookup(target, &parsed_inst.native, &record) {
        Ok(lkp) => lkp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let order = match adapter
        .order_status(scope, &lookup, clock, deadline)
        .await?
    {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let order_id = match order.order_id.as_deref() {
        Some(oid) if !is_empty_grvt_order_id(Some(oid)) => oid.to_owned(),
        Some(_) | None => {
            return Ok(Observed::Unknown {
                reason: "grvt_reconcile_missing_order_id".to_owned(),
            });
        }
    };
    let fills_collected = collect_pages(adapter.max_pages(), |cursor| {
        fetch_fills_page(adapter, &parsed_inst, &order_id, cursor, clock, deadline)
    })
    .await;
    let fills_pages = match fills_collected {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let total_pages = fills_pages.pages_fetched.saturating_add(1);
    let snapshot = match evaluate_grvt_reconcile(
        &scope.account_ref,
        &record,
        &order,
        &order_id,
        &fills_pages.items,
        total_pages,
        fills_pages.last_observed_at,
    ) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("grvt_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

async fn load_checked_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    account_ref: &str,
    parsed_inst: &GrvtPerpInstrument,
) -> Result<LedgerRecord, String> {
    let record = match ledger.load_record(intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err("grvt_reconcile_intent_not_in_ledger".to_owned()),
        Err(err) => return Err(format!("grvt_reconcile_ledger_load_failed:{}", err.reason)),
    };
    if record.intent_key.account_id != account_ref {
        return Err("grvt_reconcile_account_mismatch".to_owned());
    }
    let rec_inst =
        normalize_grvt_perp_instrument(&record.intent_key.instrument_id).map_err(str::to_owned)?;
    if rec_inst.native != parsed_inst.native {
        return Err("grvt_reconcile_instrument_mismatch".to_owned());
    }
    Ok(record)
}

fn validate_reconcile_target(
    target: &GrvtReconcileTarget,
) -> Result<GrvtPerpInstrument, ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("grvt_reconcile_invalid_intent_key"))?;
    let target_inst =
        normalize_grvt_perp_instrument(&target.instrument).map_err(ConnectorError::unsupported)?;
    let intent_inst = normalize_grvt_perp_instrument(&target.intent_key.instrument_id)
        .map_err(ConnectorError::unsupported)?;
    if target_inst.native != intent_inst.native {
        return Err(ConnectorError::unsupported(
            "grvt_reconcile_instrument_mismatch",
        ));
    }
    if let Some(oid) = &target.order_id {
        if is_empty_grvt_order_id(Some(oid)) || !is_clean_text(oid) {
            return Err(ConnectorError::invalid_config("grvt_invalid_order_id"));
        }
    }
    Ok(target_inst)
}

fn build_reconcile_lookup(
    target: &GrvtReconcileTarget,
    native: &str,
    record: &LedgerRecord,
) -> Result<GrvtOrderLookup, String> {
    if let Some(oid) = &target.order_id {
        return Ok(GrvtOrderLookup::by_order_id(native, oid.clone()));
    }
    if record.client_order_id.is_empty()
        || !record.client_order_id.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("grvt_reconcile_invalid_ledger_client_order_id".to_owned());
    }
    Ok(GrvtOrderLookup::by_client_order_id(
        native,
        record.client_order_id.clone(),
    ))
}

async fn fetch_fills_page<C: Clock + ?Sized>(
    adapter: &GrvtAdapter,
    inst: &GrvtPerpInstrument,
    order_id: &str,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<ParsedGrvtFill>> {
    if let Err(err) = adapter.ensure_session(deadline).await {
        return Observed::Unknown {
            reason: err.to_string(),
        };
    }
    let mut body = Map::new();
    body.insert(
        "sub_account_id".to_owned(),
        Value::String(adapter.sub_account_id().to_owned()),
    );
    body.insert("kind".to_owned(), json!(["PERPETUAL"]));
    body.insert("base".to_owned(), json!([inst.base]));
    body.insert("quote".to_owned(), json!([inst.quote]));
    body.insert("order_id".to_owned(), Value::String(order_id.to_owned()));
    if let Some(cur) = cursor {
        body.insert("cursor".to_owned(), Value::String(cur));
    }
    let reply = match adapter
        .http()
        .post_authed("/full/v1/fill_history", &Value::Object(body), deadline)
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return Observed::Unknown {
                reason: err.to_string(),
            };
        }
    };
    let Ok(observed_at) = clock.now() else {
        return Observed::Unknown {
            reason: "grvt_reconcile_clock_failure".to_owned(),
        };
    };
    parse_fill_history_page(&reply, adapter.sub_account_id(), observed_at)
}
