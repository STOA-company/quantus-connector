//! Exact-Decimal Hyperliquid order reconciliation over `orderStatus` + overlap-paginated `userFillsByTime`.
use std::collections::{BTreeMap, BTreeSet};

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_cloid, hl_normalize_coin},
        errors::HlError,
        exposure::HlExposureTracker,
        order::HlReconcileTarget,
        order_fingerprint::{hl_order_fingerprint, hl_resolve_order_cloid},
        read::HlAdapter,
        read_types::{
            HlOrderStatusSnapshot, HlUserFill, HL_USER_FILLS_PAGE_LIMIT,
            HL_USER_FILLS_RETENTION_LIMIT,
        },
        reconcile_eval::{
            evaluate_hl_reconcile, fill_economic_exec_id, unknown, verify_order_identity,
        },
    },
    core::{parse_strict_decimal, ConnectorError, Market, Product, Scope, Venue},
    order::{IntentKey, LedgerRecord, LedgerState, OrderLedgerPort, PayloadFingerprint},
    reconcile::ReconcileSnapshot,
};

/// Upper bound on sequential `userFillsByTime` pages (`5 * 2,000 = 10,000`, Hyperliquid retention cap).
const HL_RECONCILE_MAX_FILL_PAGES: usize = 5;

/// Reconciles one Hyperliquid order against the exchange while enforcing:
/// - Strict adapter-configured wallet binding (target can NEVER override adapter's configured user)
/// - Independent cryptographic fingerprint recomputation against `env + mode + account + request`
/// - USDC currency & canonical CLOID verification before querying or writing the ledger
/// - Overlap-boundary `userFillsByTime` pagination detecting saturated milliseconds & retention caps
/// - Full economic conflict detection across duplicate TIDs & polls, plus limit-price & terminal checks
pub async fn hl_reconcile_order<L, C>(
    adapter: &HlAdapter,
    scope: &Scope,
    target: &HlReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (user_addr, expected_fp, expected_cloid, expected_coin) =
        match verify_target_and_binding(adapter, scope, target)? {
            Observed::Known(v) => v,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };

    let record = match load_and_verify_record(
        ledger,
        target,
        &scope.account_ref,
        &expected_fp,
        &expected_cloid,
        &expected_coin,
    )
    .await
    {
        Ok(rec) => rec,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };

    let order_snap = match fetch_target_order_status(
        adapter, scope, &user_addr, target, &record, clock, deadline,
    )
    .await?
    {
        Observed::Known(s) => s,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let identity = match verify_order_identity(
        &record,
        &expected_coin,
        target.original_request.limit_px,
        target.oid,
        Some(&expected_cloid),
        &order_snap,
    ) {
        Ok(id) => id,
        Err(reason) => return Ok(unknown(reason)),
    };

    let Some(start_ms) = order_snap.order_timestamp_ms else {
        return Ok(unknown("hl_reconcile_missing_order_timestamp"));
    };
    let (fetched_fills, fill_pages) =
        match fetch_fills_covering_order(adapter, scope, &user_addr, start_ms, deadline).await? {
            Observed::Known(res) => res,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };

    let total_pages = fill_pages.saturating_add(1);
    let snapshot = match evaluate_hl_reconcile(
        &scope.account_ref,
        &record,
        &identity,
        &order_snap,
        &fetched_fills,
        total_pages,
    ) {
        Observed::Known(s) => s,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };

    let persisted =
        persist_hl_reconcile_snapshot(ledger, &target.intent_key, &record, &expected_fp, snapshot)
            .await;
    if let Observed::Known(ref snap) = persisted {
        // Releases only what can no longer fill; fills stay counted until a wallet snapshot shows them.
        let tracked = HlExposureTracker::shared_for_wallet(adapter.env(), &user_addr)
            .and_then(|tracker| tracker.apply_reconciled(target, snap));
        if let Err(err) = tracked {
            return Ok(Observed::Unknown { reason: err.reason });
        }
    }
    Ok(persisted)
}

fn verify_target_and_binding(
    adapter: &HlAdapter,
    scope: &Scope,
    target: &HlReconcileTarget,
) -> Result<Observed<(String, PayloadFingerprint, String, String)>, ConnectorError> {
    if scope.venue != Venue::Hyperliquid
        || scope.market != Market::Crypto
        || scope.product != Product::Linear
    {
        return Err(ConnectorError::unsupported("hl_reconcile_scope_mismatch"));
    }
    let account = target
        .account
        .normalized()
        .map_err(HlError::into_connector_error)?;
    if account.env != adapter.env() {
        return Ok(unknown("hl_reconcile_env_mismatch"));
    }
    if account.account_id != scope.account_ref || account.account_id != target.intent_key.account_id
    {
        return Ok(unknown("hl_reconcile_account_mismatch"));
    }
    let Some(configured_user) = adapter.configured_user_address() else {
        return Ok(unknown("hl_reconcile_adapter_user_not_configured"));
    };
    let trading_user = account.trading_user_address();
    if trading_user != configured_user {
        return Ok(unknown("hl_reconcile_adapter_user_mismatch"));
    }
    let expected_coin = match hl_normalize_coin(&target.original_request.spec.coin) {
        Ok(c) => c,
        Err(_) => return Ok(unknown("hl_reconcile_invalid_request_coin")),
    };
    let expected_cloid = match hl_resolve_order_cloid(
        &target.intent_key,
        target.original_request.cloid_override.as_deref(),
    ) {
        Ok(c) => c,
        Err(_) => return Ok(unknown("hl_reconcile_invalid_expected_cloid")),
    };
    let expected_fp = match hl_order_fingerprint(
        adapter.env(),
        scope,
        &account,
        &target.intent_key,
        &target.original_request,
        target.builder.as_ref(),
    ) {
        Ok(fp) => fp,
        Err(_) => return Ok(unknown("hl_reconcile_fingerprint_build_failed")),
    };
    Ok(Observed::Known((
        trading_user.to_owned(),
        expected_fp,
        expected_cloid,
        expected_coin,
    )))
}

async fn load_and_verify_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    target: &HlReconcileTarget,
    account_id: &str,
    expected_fp: &PayloadFingerprint,
    expected_cloid: &str,
    expected_coin: &str,
) -> Result<LedgerRecord, String> {
    let rec = ledger
        .load_record(&target.intent_key)
        .await
        .map_err(|e| format!("hl_reconcile_ledger_load_failed:{}", e.reason))?
        .ok_or_else(|| "hl_reconcile_ledger_record_missing".to_owned())?;
    if rec.intent_key.account_id != account_id {
        return Err("hl_reconcile_record_account_mismatch".to_owned());
    }
    if rec.order_currency.as_str() != "USDC" {
        return Err("hl_reconcile_record_currency_mismatch".to_owned());
    }
    if rec.fingerprint != *expected_fp {
        return Err("hl_reconcile_binding_fingerprint_mismatch".to_owned());
    }
    if rec.client_order_id != expected_cloid {
        return Err("hl_reconcile_record_cloid_mismatch".to_owned());
    }
    let rec_coin = hl_normalize_coin(&rec.intent_key.instrument_id)
        .map_err(|_| "hl_reconcile_invalid_intent_coin".to_owned())?;
    if rec_coin != expected_coin || rec.intent_key.side != target.original_request.side {
        return Err("hl_reconcile_record_instrument_or_side_mismatch".to_owned());
    }
    let rec_qty = parse_strict_decimal(&rec.requested_qty.value())
        .ok_or_else(|| "hl_reconcile_invalid_requested_qty".to_owned())?;
    if rec_qty != target.original_request.size.normalize() {
        return Err("hl_reconcile_record_qty_mismatch".to_owned());
    }
    if matches!(
        rec.state,
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. }
    ) {
        return Err("hl_reconcile_terminal_non_accepted_state".to_owned());
    }
    Ok(rec)
}

async fn persist_hl_reconcile_snapshot<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    record: &LedgerRecord,
    expected_fp: &PayloadFingerprint,
    snapshot: ReconcileSnapshot,
) -> Observed<ReconcileSnapshot> {
    let save_res = match record.state {
        LedgerState::Unknown { .. } | LedgerState::Sending => {
            ledger
                .save_verified_hl_reconcile(intent_key, &snapshot, expected_fp)
                .await
        }
        LedgerState::Accepted { .. } => ledger.save_reconcile(intent_key, &snapshot).await,
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            return unknown("hl_reconcile_terminal_non_accepted_state");
        }
    };
    if let Err(err) = save_res {
        return Observed::Unknown {
            reason: format!("hl_reconcile_ledger_save_failed:{}", err.reason),
        };
    }
    Observed::Known(snapshot)
}

async fn fetch_target_order_status<C: Clock + ?Sized>(
    adapter: &HlAdapter,
    scope: &Scope,
    user_addr: &str,
    target: &HlReconcileTarget,
    record: &LedgerRecord,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<HlOrderStatusSnapshot>, ConnectorError> {
    match &record.state {
        LedgerState::Unknown { .. } | LedgerState::Sending => {
            let Ok(cloid) = hl_normalize_cloid(&record.client_order_id) else {
                return Ok(unknown("hl_reconcile_invalid_record_cloid"));
            };
            adapter
                .order_status_by_cloid(scope, Some(user_addr), &cloid, clock, deadline)
                .await
        }
        LedgerState::Accepted { vendor_id, .. } => {
            let Ok(known_oid) = vendor_id.parse::<u64>() else {
                return Ok(unknown("hl_reconcile_invalid_ledger_vendor_id"));
            };
            if target.oid.is_some_and(|t| t != known_oid) {
                return Ok(unknown("hl_reconcile_target_oid_mismatch"));
            }
            adapter
                .order_status_by_oid(scope, Some(user_addr), known_oid, clock, deadline)
                .await
        }
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            Ok(unknown("hl_reconcile_terminal_non_accepted_state"))
        }
    }
}

/// Paginates `userFillsByTime` using inclusive boundary overlap (`cursor_ms = max_ms`, NEVER `+1`)
/// with per-TID economic conflict detection, saturated-millisecond rejection, lack-of-progress
/// detection, and 10,000-fill Hyperliquid retention-cap fail-closed detection.
async fn fetch_fills_covering_order(
    adapter: &HlAdapter,
    scope: &Scope,
    user_addr: &str,
    order_start_ms: u64,
    deadline: Deadline,
) -> Result<Observed<(Vec<HlUserFill>, usize)>, ConnectorError> {
    let mut cursor_ms = order_start_ms;
    let mut dedup_by_tid: BTreeMap<u64, (String, HlUserFill)> = BTreeMap::new();
    let mut seen_tids: BTreeSet<u64> = BTreeSet::new();

    for page_idx in 0..HL_RECONCILE_MAX_FILL_PAGES {
        let rows = match adapter
            .user_fills_by_time(scope, Some(user_addr), cursor_ms, None, deadline)
            .await?
        {
            Observed::Known(r) => r,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        let page_len = rows.len();
        if page_len > HL_USER_FILLS_PAGE_LIMIT {
            return Ok(unknown("hl_reconcile_fills_page_oversized"));
        }
        let mut max_time_ms: Option<u64> = None;
        let mut new_unique = 0_usize;
        for fill in rows {
            if fill.time_ms < cursor_ms {
                return Ok(unknown("hl_reconcile_fills_out_of_range"));
            }
            max_time_ms = Some(max_time_ms.map_or(fill.time_ms, |m| m.max(fill.time_ms)));
            let Ok(norm_coin) = hl_normalize_coin(&fill.coin) else {
                return Ok(unknown("hl_reconcile_invalid_fill_coin"));
            };
            let exec_id = fill_economic_exec_id(&fill, &norm_coin);
            if let Some((prev_id, _)) = dedup_by_tid.get(&fill.tid) {
                if *prev_id != exec_id {
                    return Ok(unknown("hl_reconcile_conflicting_fill_tid"));
                }
            } else {
                seen_tids.insert(fill.tid);
                dedup_by_tid.insert(fill.tid, (exec_id, fill));
                new_unique = new_unique.saturating_add(1);
            }
        }
        if seen_tids.len() >= HL_USER_FILLS_RETENTION_LIMIT {
            return Ok(unknown("hl_reconcile_fills_retention_limit_reached"));
        }
        if page_len < HL_USER_FILLS_PAGE_LIMIT {
            let collected = dedup_by_tid.into_values().map(|(_, f)| f).collect();
            return Ok(Observed::Known((collected, page_idx.saturating_add(1))));
        }
        if page_idx > 0 && new_unique == 0 {
            return Ok(unknown("hl_reconcile_fills_pagination_stalled"));
        }
        let Some(page_max) = max_time_ms else {
            return Ok(unknown("hl_reconcile_fills_empty_full_page"));
        };
        if page_max <= cursor_ms {
            return Ok(unknown("hl_reconcile_fills_millisecond_saturated"));
        }
        // Overlap boundary millisecond `page_max` so no same-millisecond spillovers are skipped.
        cursor_ms = page_max;
    }
    Ok(unknown("hl_reconcile_fills_window_truncated"))
}
