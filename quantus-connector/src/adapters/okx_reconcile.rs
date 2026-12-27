//! Read-only OKX V5 order status, pending orders, and conservation-verified fill reconciliation.
mod target;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Price, Qty,
};

use crate::{
    adapters::{
        okx::{validate_okx_read_scope, OkxAdapter},
        okx_reconcile::target::{
            build_fills_target, build_open_orders_target, build_order_status_target,
            build_reconcile_lookup, validate_inst_for_product, validate_order_lookup,
            validate_reconcile_target, verify_order_against_intent,
        },
        okx_reconcile_eval::evaluate_okx_reconcile,
        okx_reconcile_parse::{
            dedup_open_orders, parse_fills_page, parse_open_orders_page, parse_single_order_status,
            ParsedOkxFill,
        },
    },
    core::{ConnectorError, Scope},
    order::{IntentKey, LedgerRecord, OrderLedgerPort, OrderSide},
    page::{collect_pages, Page},
    reconcile::ReconcileSnapshot,
};

pub(crate) const OKX_TRADE_ORDER_PATH: &str = "/api/v5/trade/order";
pub(crate) const OKX_TRADE_ORDERS_PENDING_PATH: &str = "/api/v5/trade/orders-pending";
pub(crate) const OKX_TRADE_FILLS_PATH: &str = "/api/v5/trade/fills";

/// Exchange-reported lifecycle state of an OKX V5 order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxExchangeOrderState {
    Live,
    PartiallyFilled,
    Filled,
    Canceled,
    MmpCanceled,
}

/// Lookup identifier for `GET /api/v5/trade/order` (`instId` + `ordId` and/or `clOrdId`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxOrderLookup {
    pub inst_id: String,
    pub ord_id: Option<String>,
    pub cl_ord_id: Option<String>,
}

impl OkxOrderLookup {
    pub fn by_cl_ord_id(inst_id: impl Into<String>, cl_ord_id: impl Into<String>) -> Self {
        Self {
            inst_id: inst_id.into(),
            ord_id: None,
            cl_ord_id: Some(cl_ord_id.into()),
        }
    }

    pub fn by_ord_id(inst_id: impl Into<String>, ord_id: impl Into<String>) -> Self {
        Self {
            inst_id: inst_id.into(),
            ord_id: Some(ord_id.into()),
            cl_ord_id: None,
        }
    }
}

/// Read-only snapshot of an OKX order returned by `GET /api/v5/trade/order` or `orders-pending`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxOrderStatusSnapshot {
    pub ord_id: String,
    pub cl_ord_id: Option<String>,
    pub inst_id: String,
    pub state: OkxExchangeOrderState,
    pub sz: Qty,
    pub acc_fill_sz: Qty,
    /// `true` when `sz` is a quote-currency budget (spot market buy) while `acc_fill_sz` is base.
    pub sz_in_quote_ccy: bool,
    pub side: Option<OrderSide>,
    pub avg_px: Option<Price>,
    pub observed_at: UtcInstant,
}

/// Target order reconciled from OKX `order` + `fills` into [`OrderLedgerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxReconcileTarget {
    pub intent_key: IntentKey,
    pub inst_id: String,
    pub ord_id: Option<String>,
}

impl OkxReconcileTarget {
    pub fn new(intent_key: IntentKey, inst_id: impl Into<String>) -> Self {
        Self {
            intent_key,
            inst_id: inst_id.into(),
            ord_id: None,
        }
    }

    pub fn with_ord_id(mut self, ord_id: impl Into<String>) -> Self {
        self.ord_id = Some(ord_id.into());
        self
    }
}

pub(crate) async fn fetch_okx_order_status<C: Clock + ?Sized>(
    adapter: &OkxAdapter,
    scope: &Scope,
    lookup: &OkxOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<OkxOrderStatusSnapshot>, ConnectorError> {
    validate_okx_read_scope(scope)?;
    validate_order_lookup(scope, lookup)?;
    let target = build_order_status_target(lookup);
    let (raw_body, observed_at) = match adapter
        .signed_get(scope.mode, &target, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(parse_single_order_status(&raw_body, lookup, observed_at))
}

pub(crate) async fn fetch_okx_open_orders<C: Clock + ?Sized>(
    adapter: &OkxAdapter,
    scope: &Scope,
    inst_id: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<OkxOrderStatusSnapshot>>, ConnectorError> {
    validate_okx_read_scope(scope)?;
    if let Some(id) = inst_id {
        validate_inst_for_product(scope.product, id)?;
    }
    let pages = match collect_pages(adapter.max_pages(), |cursor| {
        fetch_open_orders_page(adapter, scope, inst_id, cursor, clock, deadline)
    })
    .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    Ok(match dedup_open_orders(pages.items) {
        Ok(orders) => Observed::Known(orders),
        Err(reason) => Observed::Unknown { reason },
    })
}

pub(crate) async fn reconcile_okx_order<L, C>(
    adapter: &OkxAdapter,
    scope: &Scope,
    target: &OkxReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_okx_read_scope(scope)?;
    validate_reconcile_target(scope, target)?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(Observed::Unknown {
            reason: "okx_reconcile_account_mismatch".to_owned(),
        });
    }
    if target.intent_key.instrument_id != target.inst_id {
        return Ok(Observed::Unknown {
            reason: "okx_reconcile_inst_id_mismatch".to_owned(),
        });
    }
    let record = match load_ledger_record(
        ledger,
        &target.intent_key,
        &scope.account_ref,
        &target.inst_id,
    )
    .await
    {
        Ok(rec) => rec,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let lookup = match build_reconcile_lookup(target, &record) {
        Ok(lkp) => lkp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let order = match fetch_okx_order_status(adapter, scope, &lookup, clock, deadline).await? {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(reason) = verify_order_against_intent(&record, &order) {
        return Ok(Observed::Unknown { reason });
    }
    let fills_pages = match collect_pages(adapter.max_pages(), |cursor| {
        fetch_order_fills_page(
            adapter,
            scope,
            &order.inst_id,
            &order.ord_id,
            cursor,
            clock,
            deadline,
        )
    })
    .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let total_pages = fills_pages.pages_fetched.saturating_add(1);
    let snapshot = match evaluate_okx_reconcile(
        &scope.account_ref,
        &record,
        &order,
        &fills_pages.items,
        total_pages,
        fills_pages.last_observed_at,
    ) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("okx_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

async fn load_ledger_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    account_ref: &str,
    inst_id: &str,
) -> Result<LedgerRecord, String> {
    let record = match ledger.load_record(intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err("okx_reconcile_intent_not_in_ledger".to_owned()),
        Err(err) => return Err(format!("okx_reconcile_ledger_load_failed:{}", err.reason)),
    };
    if record.intent_key.account_id != account_ref {
        return Err("okx_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != inst_id {
        return Err("okx_reconcile_inst_id_mismatch".to_owned());
    }
    Ok(record)
}

async fn fetch_open_orders_page<C: Clock + ?Sized>(
    adapter: &OkxAdapter,
    scope: &Scope,
    inst_id: Option<&str>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<OkxOrderStatusSnapshot>> {
    let Some(target) = build_open_orders_target(inst_id, cursor.as_deref()) else {
        return Observed::Unknown {
            reason: "okx_open_orders_invalid_cursor".to_owned(),
        };
    };
    let (raw_body, observed_at) = match adapter
        .signed_get(scope.mode, &target, clock, deadline)
        .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(reason)) => return Observed::Unknown { reason },
        Err(err) => {
            return Observed::Unknown {
                reason: err.to_string(),
            }
        }
    };
    parse_open_orders_page(&raw_body, inst_id, observed_at)
}

async fn fetch_order_fills_page<C: Clock + ?Sized>(
    adapter: &OkxAdapter,
    scope: &Scope,
    inst_id: &str,
    ord_id: &str,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<ParsedOkxFill>> {
    let Some(target) = build_fills_target(inst_id, ord_id, cursor.as_deref()) else {
        return Observed::Unknown {
            reason: "okx_fills_invalid_cursor".to_owned(),
        };
    };
    let (raw_body, observed_at) = match adapter
        .signed_get(scope.mode, &target, clock, deadline)
        .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(reason)) => return Observed::Unknown { reason },
        Err(err) => {
            return Observed::Unknown {
                reason: err.to_string(),
            }
        }
    };
    parse_fills_page(&raw_body, observed_at)
}
