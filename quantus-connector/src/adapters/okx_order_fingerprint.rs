//! Deterministic OKX order/batch/cancel SHA-256 fingerprinting and exact Decimal notional calculation.
use qb_types::{Currency, Qty};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::{
        okx_auth::is_valid_inst_id,
        okx_order::{
            OkxCancelOrderRequest, OkxNewOrderRequest, OkxOrderError, OkxOrderMarketSpec,
            OkxOrderType, OkxPosSide, OkxSpotTgtCcy,
        },
        okx_order_wire::{resolve_spot_market_tgt_ccy, OKX_MAX_BATCH_SIZE},
    },
    core::Scope,
    order::{IntentKey, PayloadFingerprint, PolicySnapshot},
    order_gate::OrderGateError,
};

/// Derives a deterministic 32-character ASCII alphanumeric OKX `clOrdId` (`qb` + 30 hex chars)
/// for a batch row bound to `intent_key` and `row_idx`.
pub fn okx_batch_row_cl_ord_id(intent_key: &IntentKey, row_idx: usize) -> String {
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, "okx_batch_row_v1");
    hash_field(&mut hasher, &intent_key.round_id);
    hash_field(&mut hasher, &intent_key.account_id);
    hash_field(&mut hasher, &intent_key.strategy_run_id);
    hash_field(&mut hasher, &intent_key.instrument_id);
    hash_field(&mut hasher, intent_key.side.as_wire_str());
    hash_field(&mut hasher, &intent_key.leg_seq.to_string());
    hash_field(&mut hasher, &row_idx.to_string());
    let digest = hasher.finalize();
    let prefix: Vec<u8> = digest.iter().take(15).copied().collect();
    format!("qb{}", hex::encode(prefix))
}

pub(crate) struct NotionalSummary {
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) requested_qty: Qty,
    pub(crate) check_currency: bool,
}

/// Computes the deterministic SHA-256 hex fingerprint of a single OKX new-order request.
pub fn okx_order_fingerprint(
    scope: &Scope,
    request: &OkxNewOrderRequest,
) -> Result<PayloadFingerprint, OkxOrderError> {
    validate_fingerprint_row(request)?;
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "okx_order_v1", scope);
    hash_okx_order_row(&mut hasher, request);
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 hex fingerprint of an OKX batch order request (`1..=20` rows).
pub fn okx_batch_fingerprint(
    scope: &Scope,
    requests: &[OkxNewOrderRequest],
) -> Result<PayloadFingerprint, OkxOrderError> {
    if requests.is_empty() {
        return Err(OkxOrderError::pre_send_rejected("okx_batch_empty"));
    }
    if requests.len() > OKX_MAX_BATCH_SIZE {
        return Err(OkxOrderError::pre_send_rejected("okx_batch_too_large"));
    }
    for req in requests {
        validate_fingerprint_row(req)?;
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "okx_batch_v1", scope);
    hash_field(&mut hasher, &requests.len().to_string());
    for req in requests {
        hash_okx_order_row(&mut hasher, req);
    }
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 hex fingerprint of an OKX cancel-order request.
pub fn okx_cancel_fingerprint(
    scope: &Scope,
    request: &OkxCancelOrderRequest,
) -> Result<PayloadFingerprint, OkxOrderError> {
    if !is_valid_inst_id(&request.inst_id) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_inst_id"));
    }
    if request.ord_id.is_none() && request.cl_ord_id.is_none() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_cancel_requires_ord_id_or_cl_ord_id",
        ));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "okx_cancel_v1", scope);
    hash_field(&mut hasher, &request.inst_id);
    hash_opt_str(&mut hasher, request.ord_id.as_deref());
    hash_opt_str(&mut hasher, request.cl_ord_id.as_deref());
    finalize_fingerprint(hasher)
}

pub(crate) fn compute_order_notional(
    requests: &[OkxNewOrderRequest],
) -> Result<NotionalSummary, OkxOrderError> {
    let first = requests
        .first()
        .ok_or_else(|| OkxOrderError::pre_send_rejected("okx_batch_empty"))?;
    let currency = extract_quote_currency(&first.inst_id, &first.market_spec)?;
    let (notional, total_qty) = accumulate_order_rows(requests, &currency)?;
    let requested_qty = Qty::parse(&total_qty.normalize().to_string())
        .map_err(|_| OkxOrderError::pre_send_rejected("non_positive_okx_sz"))?;
    Ok(NotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
    })
}

pub(crate) fn zero_cancel_notional(
    policy: &PolicySnapshot,
) -> Result<NotionalSummary, OkxOrderError> {
    let requested_qty = Qty::parse("0")
        .map_err(|_| OkxOrderError::pre_send_rejected("okx_cancel_qty_init_failed"))?;
    Ok(NotionalSummary {
        notional: Decimal::ZERO,
        currency: policy.max_notional.currency().clone(),
        requested_qty,
        check_currency: false,
    })
}

fn accumulate_order_rows(
    requests: &[OkxNewOrderRequest],
    currency: &Currency,
) -> Result<(Decimal, Decimal), OkxOrderError> {
    let mut total_notional = Decimal::ZERO;
    let mut total_qty = Decimal::ZERO;
    for req in requests {
        let row_ccy = extract_quote_currency(&req.inst_id, &req.market_spec)?;
        if &row_ccy != currency {
            return Err(OkxOrderError::policy_rejected(
                "policy_notional_currency_mismatch",
            ));
        }
        if req.sz <= Decimal::ZERO {
            return Err(OkxOrderError::pre_send_rejected("non_positive_okx_sz"));
        }
        total_qty = total_qty
            .checked_add(req.sz)
            .ok_or_else(|| OkxOrderError::pre_send_rejected("okx_order_qty_overflow"))?;
        let row_notional = compute_row_notional(req)?;
        total_notional = total_notional
            .checked_add(row_notional)
            .ok_or_else(|| OkxOrderError::pre_send_rejected("okx_order_notional_overflow"))?;
    }
    Ok((total_notional, total_qty))
}

fn compute_row_notional(req: &OkxNewOrderRequest) -> Result<Decimal, OkxOrderError> {
    match req.order_type {
        OkxOrderType::Limit | OkxOrderType::Ioc => compute_priced_row_notional(req),
        OkxOrderType::Market => compute_market_row_notional(req),
    }
}

fn compute_priced_row_notional(req: &OkxNewOrderRequest) -> Result<Decimal, OkxOrderError> {
    if req.market_reference_px.is_some() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_priced_order_forbids_reference_px",
        ));
    }
    let px = req
        .px
        .ok_or_else(|| OkxOrderError::pre_send_rejected("okx_limit_or_ioc_requires_px"))?;
    if px <= Decimal::ZERO {
        return Err(OkxOrderError::pre_send_rejected("non_positive_okx_px"));
    }
    req.sz
        .checked_mul(px)
        .ok_or_else(|| OkxOrderError::pre_send_rejected("okx_order_notional_overflow"))
}

fn compute_market_row_notional(req: &OkxNewOrderRequest) -> Result<Decimal, OkxOrderError> {
    if req.px.is_some() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_market_order_forbids_px",
        ));
    }
    if is_spot_market_quote_ccy(req) {
        if req.market_reference_px.is_some() {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_quote_ccy_market_forbids_reference_px",
            ));
        }
        return Ok(req.sz);
    }
    let ref_px = req
        .market_reference_px
        .ok_or_else(|| OkxOrderError::policy_rejected("policy_market_reference_px_required"))?;
    if ref_px <= Decimal::ZERO {
        return Err(OkxOrderError::policy_rejected(
            "policy_non_positive_market_reference_px",
        ));
    }
    req.sz
        .checked_mul(ref_px)
        .ok_or_else(|| OkxOrderError::pre_send_rejected("okx_order_notional_overflow"))
}

pub(crate) fn extract_quote_currency(
    inst_id: &str,
    market_spec: &OkxOrderMarketSpec,
) -> Result<Currency, OkxOrderError> {
    let mut parts = inst_id.split('-');
    let first = parts.next().unwrap_or_default();
    let second = parts.next().unwrap_or_default();
    let third = parts.next();
    let extra = parts.next();
    if first.is_empty() || second.is_empty() || extra.is_some() {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_inst_id"));
    }
    match market_spec {
        OkxOrderMarketSpec::Spot { .. } => {
            if third.is_some() {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_spot_order_cannot_use_swap_inst_id",
                ));
            }
        }
        OkxOrderMarketSpec::Swap { .. } => {
            if third != Some("SWAP") {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_swap_order_requires_swap_inst_id",
                ));
            }
        }
    }
    Currency::new(second.to_ascii_uppercase())
        .map_err(|_| OkxOrderError::pre_send_rejected("invalid_okx_inst_id"))
}

fn is_spot_market_quote_ccy(req: &OkxNewOrderRequest) -> bool {
    match req.market_spec {
        OkxOrderMarketSpec::Spot { tgt_ccy } => {
            resolve_spot_market_tgt_ccy(req.side, tgt_ccy) == OkxSpotTgtCcy::QuoteCcy
        }
        OkxOrderMarketSpec::Swap { .. } => false,
    }
}

fn validate_fingerprint_row(request: &OkxNewOrderRequest) -> Result<(), OkxOrderError> {
    if !is_valid_inst_id(&request.inst_id) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_inst_id"));
    }
    if request.sz <= Decimal::ZERO {
        return Err(OkxOrderError::pre_send_rejected("non_positive_okx_sz"));
    }
    if let Some(px) = request.px {
        if px <= Decimal::ZERO {
            return Err(OkxOrderError::pre_send_rejected("non_positive_okx_px"));
        }
    }
    Ok(())
}

fn hash_scope_prefix(hasher: &mut Sha256, tag: &str, scope: &Scope) {
    hash_field(hasher, tag);
    hash_field(hasher, scope.venue.as_wire_str());
    hash_field(hasher, scope.market.as_wire_str());
    hash_field(hasher, scope.product.as_wire_str());
    hash_field(hasher, scope.mode.as_wire_str());
    hash_field(hasher, &scope.account_ref);
}

fn hash_okx_order_row(hasher: &mut Sha256, request: &OkxNewOrderRequest) {
    hash_field(hasher, &request.inst_id);
    match &request.market_spec {
        OkxOrderMarketSpec::Spot { tgt_ccy } => {
            hash_field(hasher, "spot");
            hash_opt_str(hasher, tgt_ccy.map(OkxSpotTgtCcy::as_wire_str));
        }
        OkxOrderMarketSpec::Swap {
            margin_mode,
            reduce_only,
            pos_side,
        } => {
            hash_field(hasher, "swap");
            hash_field(hasher, margin_mode.as_wire_str());
            hash_field(hasher, if *reduce_only { "1" } else { "0" });
            hash_opt_str(hasher, pos_side.map(OkxPosSide::as_wire_str));
        }
    }
    hash_field(hasher, request.side.as_wire_str());
    hash_field(hasher, request.order_type.as_wire_str());
    hash_field(hasher, &request.sz.normalize().to_string());
    match request.px {
        Some(px) => hash_field(hasher, &format!("some:{}", px.normalize())),
        None => hash_field(hasher, "none"),
    }
    match request.market_reference_px {
        Some(ref_px) => hash_field(hasher, &format!("some:{}", ref_px.normalize())),
        None => hash_field(hasher, "none"),
    }
    hash_opt_str(hasher, request.cl_ord_id.as_deref());
    hash_opt_str(hasher, request.caller_tag_override.as_deref());
    match &request.rwa_spec {
        Some(spec) => {
            hash_field(hasher, "some");
            hash_field(hasher, &spec.expected_revision.to_string());
            hash_field(hasher, &spec.expected_tick_sz.normalize().to_string());
            hash_field(hasher, &spec.expected_lot_sz.normalize().to_string());
            hash_field(hasher, &spec.expected_ct_val.normalize().to_string());
        }
        None => hash_field(hasher, "none"),
    }
    hash_field(hasher, &request.attach_algo_ords.len().to_string());
    for algo in &request.attach_algo_ords {
        match algo.tp_trigger_px {
            Some(tp) => hash_field(hasher, &format!("some:{}", tp.normalize())),
            None => hash_field(hasher, "none"),
        }
        match algo.sl_trigger_px {
            Some(sl) => hash_field(hasher, &format!("some:{}", sl.normalize())),
            None => hash_field(hasher, "none"),
        }
    }
}

fn finalize_fingerprint(hasher: Sha256) -> Result<PayloadFingerprint, OkxOrderError> {
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize())).map_err(map_gate_error)
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(text) => {
            hash_field(hasher, "some");
            hash_field(hasher, text);
        }
        None => hash_field(hasher, "none"),
    }
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}

pub(crate) fn map_gate_error(err: OrderGateError) -> OkxOrderError {
    match err {
        OrderGateError::InvalidRequest { reason } | OrderGateError::InvalidConfig { reason } => {
            OkxOrderError::pre_send_rejected(reason)
        }
        OrderGateError::PolicyRejected { reason } => OkxOrderError::policy_rejected(reason),
        OrderGateError::ApprovalRejected { reason } => OkxOrderError::approval_rejected(reason),
        OrderGateError::Conflict(conflict) => OkxOrderError::Conflict(conflict),
        OrderGateError::LedgerUnavailable { reason } => OkxOrderError::LedgerUnavailable { reason },
        OrderGateError::ClockFailure => OkxOrderError::ClockFailure,
    }
}
