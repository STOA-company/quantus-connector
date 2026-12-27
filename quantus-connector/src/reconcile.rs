//! Read-only paginated order reconciliation client (`GET` + `collect_pages`).
use std::collections::BTreeMap;

use qb_http_client::{header::HeaderMap, Method, NoRetry, StatusCode};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Price, Qty,
};
use serde::{Deserialize, Serialize};

use crate::{
    core::{
        classify_http_error, is_safe_identifier, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
    mock_origin::normalize_mock_origin,
    order::{IntentKey, OrderLedgerPort},
    page::{collect_pages, Page},
    reconcile_eval::evaluate_pages,
};

pub(crate) const RECONCILE_PATH: &str = "/api/v1/orders/reconcile";

/// Configuration for the read-only reconciliation client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileConfig {
    pub base_url: String,
    pub max_pages: usize,
}

impl ReconcileConfig {
    pub fn new(base_url: impl Into<String>, max_pages: usize) -> Self {
        Self {
            base_url: base_url.into(),
            max_pages,
        }
    }
}

/// Target order identifier queried over the read-only reconciliation GET path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileTarget {
    pub intent_key: IntentKey,
    pub client_order_id: String,
    pub vendor_id: Option<String>,
}

/// Reconciliation lifecycle status; transitions to `Closed` only when `open_remaining == 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileStatus {
    Open,
    Closed,
}

/// Confirmed, deduplicated execution fill record keyed by `execution_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedFill {
    pub execution_id: String,
    pub qty: Qty,
    pub price: Price,
    pub sequence: u64,
    pub occurred_at_unix_secs: i64,
}

/// Confirmed, deduplicated cancel record keyed by `cancel_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCancel {
    pub cancel_id: String,
    pub qty: Qty,
    pub sequence: u64,
    pub occurred_at_unix_secs: i64,
}

/// Verified reconciliation snapshot obeying `accepted == filled + cancelled + remaining`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileSnapshot {
    pub account_id: String,
    pub client_order_id: String,
    pub vendor_id: String,
    pub accepted_qty: Qty,
    pub cumulative_filled: Qty,
    pub confirmed_cancelled: Qty,
    pub open_remaining: Qty,
    pub fills: BTreeMap<String, RecordedFill>,
    pub cancels: BTreeMap<String, RecordedCancel>,
    pub status: ReconcileStatus,
    pub pages_fetched: usize,
    pub last_observed_at: UtcInstant,
}

/// Single paginated wire response returned by `GET /api/v1/orders/reconcile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileWirePage {
    pub account_id: String,
    pub client_order_id: String,
    pub vendor_id: String,
    pub accepted_qty: String,
    pub open_remaining: String,
    pub events: Vec<ReconcileWireEvent>,
    pub end: bool,
    pub next_cursor: Option<String>,
}

/// Wire reconciliation event representing either a partial/full fill or confirmed cancel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReconcileWireEvent {
    Fill {
        execution_id: String,
        account_id: String,
        client_order_id: String,
        vendor_id: String,
        qty: String,
        price: String,
        currency: String,
        sequence: u64,
        occurred_at_unix_secs: i64,
    },
    Cancel {
        cancel_id: String,
        account_id: String,
        client_order_id: String,
        vendor_id: String,
        qty: String,
        sequence: u64,
        occurred_at_unix_secs: i64,
    },
}

/// Read-only reconciliation client (`GET` + `collect_pages`, zero write capability).
pub struct OrderReconciler {
    origin: String,
    max_pages: usize,
    http: NoRetry,
}

impl OrderReconciler {
    /// Builds a read-only reconciler restricted to loopback and mock hosts.
    pub fn new(config: ReconcileConfig) -> Result<Self, ConnectorError> {
        if config.max_pages == 0 {
            return Err(ConnectorError::invalid_config(
                "invalid_reconcile_max_pages",
            ));
        }
        let origin = normalize_mock_origin(&config.base_url, RECONCILE_PATH)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            origin,
            max_pages: config.max_pages,
            http,
        })
    }

    /// Reads all reconciliation pages over `GET`, verifies exact conservation, and saves on success.
    ///
    /// On incomplete pages, transport failures, account/order mismatches, overfills, negative
    /// remaining quantities, or conservation violations, existing confirmed fills in the ledger
    /// are preserved untouched and `Observed::Unknown { reason }` is returned.
    pub async fn reconcile_order<L, C>(
        &self,
        target: &ReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_reconcile_target(target)?;
        let existing = match ledger.load_record(&target.intent_key).await {
            Ok(Some(record)) => record,
            Ok(None) => {
                return Ok(Observed::Unknown {
                    reason: "reconcile_intent_not_in_ledger".to_owned(),
                });
            }
            Err(error) => {
                return Ok(Observed::Unknown {
                    reason: format!("reconcile_ledger_load_failed:{}", error.reason),
                });
            }
        };
        if existing.client_order_id != target.client_order_id {
            return Ok(Observed::Unknown {
                reason: "reconcile_ledger_client_id_mismatch".to_owned(),
            });
        }
        let collected = collect_pages(self.max_pages, |cursor| {
            self.fetch_page(target, cursor, clock, deadline)
        })
        .await;
        let pages = match collected {
            Observed::Known(pages) => pages,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        let snapshot = match evaluate_pages(target, &existing, &pages) {
            Observed::Known(snapshot) => snapshot,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        if let Err(error) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
            return Ok(Observed::Unknown {
                reason: format!("reconcile_ledger_save_failed:{}", error.reason),
            });
        }
        Ok(Observed::Known(snapshot))
    }

    async fn fetch_page<C: Clock + ?Sized>(
        &self,
        target: &ReconcileTarget,
        cursor: Option<String>,
        clock: &C,
        deadline: Deadline,
    ) -> Observed<Page<ReconcileWirePage>> {
        let Some(query_target) = build_reconcile_target(target, cursor.as_deref()) else {
            return Observed::Unknown {
                reason: "reconcile_invalid_cursor".to_owned(),
            };
        };
        if !NoRetry::preserves_target(&self.origin, &query_target) {
            return Observed::Unknown {
                reason: "reconcile_invalid_request_target".to_owned(),
            };
        }
        let url = format!("{}{query_target}", self.origin);
        let mut response = match self
            .http
            .send(deadline, Method::GET, &url, HeaderMap::new(), Vec::new())
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return Observed::Unknown {
                    reason: classify_http_error(error),
                };
            }
        };
        let status = response.status();
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => return Observed::Unknown { reason },
        };
        if status != StatusCode::OK {
            return Observed::Unknown {
                reason: format!("reconcile_http_status_{}", status.as_u16()),
            };
        }
        let Ok(wire) = serde_json::from_slice::<ReconcileWirePage>(&raw_body) else {
            return Observed::Unknown {
                reason: "reconcile_invalid_json".to_owned(),
            };
        };
        let Ok(observed_at) = clock.now() else {
            return Observed::Unknown {
                reason: "reconcile_clock_failure".to_owned(),
            };
        };
        let end = wire.end;
        let next_cursor = wire.next_cursor.clone();
        Observed::Known(Page {
            items: vec![wire],
            end,
            next_cursor,
            observed_at,
        })
    }
}

fn validate_reconcile_target(target: &ReconcileTarget) -> Result<(), ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_reconcile_intent_key"))?;
    if !is_safe_identifier(&target.intent_key.account_id) {
        return Err(ConnectorError::invalid_config(
            "invalid_reconcile_account_id",
        ));
    }
    if !is_safe_identifier(&target.client_order_id) {
        return Err(ConnectorError::invalid_config(
            "invalid_reconcile_client_order_id",
        ));
    }
    if let Some(vendor_id) = &target.vendor_id {
        if !is_safe_identifier(vendor_id) {
            return Err(ConnectorError::invalid_config(
                "invalid_reconcile_vendor_id",
            ));
        }
    }
    Ok(())
}

fn build_reconcile_target(target: &ReconcileTarget, cursor: Option<&str>) -> Option<String> {
    let mut query = format!(
        "{RECONCILE_PATH}?account_id={}&client_order_id={}",
        target.intent_key.account_id, target.client_order_id
    );
    if let Some(vendor_id) = &target.vendor_id {
        query.push_str("&vendor_id=");
        query.push_str(vendor_id);
    }
    if let Some(cursor_val) = cursor {
        if !is_safe_identifier(cursor_val) {
            return None;
        }
        query.push_str("&cursor=");
        query.push_str(cursor_val);
    }
    Some(query)
}
