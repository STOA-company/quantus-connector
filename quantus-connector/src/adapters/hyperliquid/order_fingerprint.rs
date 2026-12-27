//! Deterministic 128-bit `cloid` derivation and canonical SHA-256 order/cancel payload fingerprints.
use sha2::{Digest, Sha256};

use crate::{
    adapters::hyperliquid::{
        account_binding::HlAccountBinding,
        env::{
            hl_normalize_address, hl_normalize_cloid, hl_normalize_coin, HlBuilderConfig, HlEnv,
        },
        errors::HlError,
        order::{HlCancelByCloidRequest, HlCancelRequest, HlNewOrderRequest},
        order_evidence::HlExposureEvidence,
        order_plan::HlMarginMode,
        order_wire::HlOrderTypeSpec,
        precision::hl_format_decimal_wire,
    },
    core::Scope,
    order::{IntentKey, PayloadFingerprint},
};

/// Derives a deterministic Hyperliquid 128-bit lowercase hex `cloid` (`0x` + 32 hex chars)
/// from the 6 economic fields of [`IntentKey`] for crash-safe idempotency.
pub fn hl_derive_cloid(intent_key: &IntentKey) -> Result<String, HlError> {
    derive_prefixed_cloid("hl_cloid_v1", intent_key)
}

/// Derives a domain-separated 128-bit lowercase hex identifier for cancel ledger claims.
pub(crate) fn hl_derive_cancel_cloid(intent_key: &IntentKey) -> Result<String, HlError> {
    derive_prefixed_cloid("hl_cancel_cloid_v1", intent_key)
}

/// Resolves the canonical effective 128-bit `cloid` for an order before fingerprint computation.
pub fn hl_resolve_order_cloid(
    intent_key: &IntentKey,
    cloid_override: Option<&str>,
) -> Result<String, HlError> {
    match cloid_override {
        Some(raw) => hl_normalize_cloid(raw),
        None => hl_derive_cloid(intent_key),
    }
}

/// Computes a deterministic 64-char SHA-256 [`PayloadFingerprint`] binding env, mode, account
/// destination (master, signer, vault), effective CLOID, instrument, order parameters, bound
/// market reference, bound exposure and margin-mode evidence, and builder fee approval.
pub fn hl_order_fingerprint(
    env: HlEnv,
    scope: &Scope,
    account: &HlAccountBinding,
    intent_key: &IntentKey,
    request: &HlNewOrderRequest,
    builder: Option<&HlBuilderConfig>,
) -> Result<PayloadFingerprint, HlError> {
    intent_key
        .validate()
        .map_err(|_| HlError::invalid_order("hl_invalid_intent_key"))?;
    let norm_acct = account.normalized()?;
    let effective_cloid = hl_resolve_order_cloid(intent_key, request.cloid_override.as_deref())?;
    let mut hasher = Sha256::new();
    hash_common_scope(
        &mut hasher,
        "hl_order_fp_v5",
        env,
        scope,
        &norm_acct,
        intent_key,
    );
    hash_field(&mut hasher, &effective_cloid);
    hash_order_spec_and_amounts(&mut hasher, request)?;
    hash_order_type_and_builder(&mut hasher, request, builder)?;
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(|_| HlError::signature("hl_fingerprint_hex_invalid"))
}

/// Computes a deterministic [`PayloadFingerprint`] for a parent-linked cancel-by-OID request.
pub fn hl_cancel_fingerprint(
    env: HlEnv,
    scope: &Scope,
    account: &HlAccountBinding,
    intent_key: &IntentKey,
    request: &HlCancelRequest,
) -> Result<PayloadFingerprint, HlError> {
    intent_key
        .validate()
        .map_err(|_| HlError::invalid_order("hl_invalid_intent_key"))?;
    request
        .parent_intent_key
        .validate()
        .map_err(|_| HlError::invalid_order("hl_invalid_parent_intent_key"))?;
    let norm_acct = account.normalized()?;
    let norm_coin = hl_normalize_coin(&request.coin)?;
    let mut hasher = Sha256::new();
    hash_common_scope(
        &mut hasher,
        "hl_cancel_fp_v4",
        env,
        scope,
        &norm_acct,
        intent_key,
    );
    hash_intent_key(&mut hasher, &request.parent_intent_key);
    hash_field(&mut hasher, "full_remaining");
    hash_field(&mut hasher, &request.full_remaining_qty.value());
    hash_field(&mut hasher, &norm_coin);
    hash_field(&mut hasher, &request.asset_index.to_string());
    hash_field(&mut hasher, &request.oid.to_string());
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(|_| HlError::signature("hl_fingerprint_hex_invalid"))
}

/// Computes a deterministic [`PayloadFingerprint`] for a parent-linked cancel-by-CLOID request.
pub fn hl_cancel_by_cloid_fingerprint(
    env: HlEnv,
    scope: &Scope,
    account: &HlAccountBinding,
    intent_key: &IntentKey,
    request: &HlCancelByCloidRequest,
) -> Result<PayloadFingerprint, HlError> {
    intent_key
        .validate()
        .map_err(|_| HlError::invalid_order("hl_invalid_intent_key"))?;
    request
        .parent_intent_key
        .validate()
        .map_err(|_| HlError::invalid_order("hl_invalid_parent_intent_key"))?;
    let norm_acct = account.normalized()?;
    let norm_coin = hl_normalize_coin(&request.coin)?;
    let norm_cloid = hl_normalize_cloid(&request.cloid)?;
    let mut hasher = Sha256::new();
    hash_common_scope(
        &mut hasher,
        "hl_cancel_cloid_fp_v4",
        env,
        scope,
        &norm_acct,
        intent_key,
    );
    hash_intent_key(&mut hasher, &request.parent_intent_key);
    hash_field(&mut hasher, "full_remaining");
    hash_field(&mut hasher, &request.full_remaining_qty.value());
    hash_field(&mut hasher, &norm_coin);
    hash_field(&mut hasher, &request.asset_index.to_string());
    hash_field(&mut hasher, &norm_cloid);
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize()))
        .map_err(|_| HlError::signature("hl_fingerprint_hex_invalid"))
}

fn hash_common_scope(
    hasher: &mut Sha256,
    domain: &str,
    env: HlEnv,
    scope: &Scope,
    acct: &HlAccountBinding,
    intent_key: &IntentKey,
) {
    hash_field(hasher, domain);
    hash_field(hasher, env.as_str());
    hash_field(hasher, scope.venue.as_wire_str());
    hash_field(hasher, scope.market.as_wire_str());
    hash_field(hasher, scope.product.as_wire_str());
    hash_field(hasher, scope.mode.as_wire_str());
    hash_field(hasher, &acct.account_id);
    hash_field(hasher, acct.env.as_str());
    hash_field(hasher, &acct.master_address);
    hash_field(hasher, &acct.authorized_signer_address);
    hash_field(hasher, acct.vault_address.as_deref().unwrap_or(""));
    hash_intent_key(hasher, intent_key);
}

fn hash_intent_key(hasher: &mut Sha256, key: &IntentKey) {
    hash_field(hasher, &key.round_id);
    hash_field(hasher, &key.account_id);
    hash_field(hasher, &key.strategy_run_id);
    hash_field(hasher, &key.instrument_id);
    hash_field(hasher, key.side.as_wire_str());
    hash_field(hasher, &key.leg_seq.to_string());
}

fn hash_order_spec_and_amounts(
    hasher: &mut Sha256,
    request: &HlNewOrderRequest,
) -> Result<(), HlError> {
    let sz_wire = hl_format_decimal_wire(request.size)?;
    let px_wire = hl_format_decimal_wire(request.limit_px)?;
    let ref_wire = hl_format_decimal_wire(request.market_ref.reference_px)?;
    let ref_coin = hl_normalize_coin(&request.market_ref.coin)?;
    hash_field(hasher, &hl_normalize_coin(&request.spec.coin)?);
    hash_field(hasher, &request.spec.asset_index.to_string());
    hash_field(hasher, &request.spec.sz_decimals.to_string());
    hash_field(hasher, request.side.as_wire_str());
    hash_field(hasher, &sz_wire);
    hash_field(hasher, &px_wire);
    hash_field(hasher, request.market_ref.env.as_str());
    hash_field(hasher, &ref_coin);
    hash_field(hasher, &ref_wire);
    hash_field(
        hasher,
        &request
            .market_ref
            .observed_at
            .utc()
            .unix_timestamp()
            .to_string(),
    );
    hash_exposure(hasher, &request.exposure)?;
    hash_margin_mode(hasher, request)
}

fn hash_exposure(hasher: &mut Sha256, exposure: &HlExposureEvidence) -> Result<(), HlError> {
    hash_field(hasher, exposure.env.as_str());
    hash_field(hasher, &exposure.account_id);
    hash_field(
        hasher,
        &hl_normalize_address(&exposure.trading_user_address)?,
    );
    hash_field(hasher, &hl_normalize_coin(&exposure.coin)?);
    for amount in [
        exposure.equity_usd,
        exposure.current_gross_notional_usd,
        exposure.current_coin_position_sz,
        exposure.open_orders_notional_usd,
    ] {
        hash_field(hasher, &amount.normalize().to_string());
    }
    hash_field(hasher, &exposure.reduce_only_open_sz.len().to_string());
    for (coin, resting) in &exposure.reduce_only_open_sz {
        hash_field(hasher, coin);
        hash_field(hasher, &resting.buy.normalize().to_string());
        hash_field(hasher, &resting.sell.normalize().to_string());
    }
    hash_field(
        hasher,
        &exposure.observed_at.utc().unix_timestamp().to_string(),
    );
    hash_field(hasher, &exposure.exchange_time_ms.to_string());
    Ok(())
}

fn hash_margin_mode(hasher: &mut Sha256, request: &HlNewOrderRequest) -> Result<(), HlError> {
    let Some(ev) = &request.margin_mode else {
        hash_field(hasher, "margin_mode_absent");
        return Ok(());
    };
    hash_field(hasher, ev.env.as_str());
    hash_field(hasher, &hl_normalize_address(&ev.trading_user_address)?);
    hash_field(hasher, &hl_normalize_coin(&ev.coin)?);
    hash_field(
        hasher,
        match ev.mode {
            HlMarginMode::Isolated => "isolated",
            HlMarginMode::Cross => "cross",
        },
    );
    hash_field(hasher, &ev.leverage.to_string());
    hash_field(hasher, &ev.observed_at.utc().unix_timestamp().to_string());
    Ok(())
}

fn hash_order_type_and_builder(
    hasher: &mut Sha256,
    request: &HlNewOrderRequest,
    builder: Option<&HlBuilderConfig>,
) -> Result<(), HlError> {
    hash_field(hasher, if request.reduce_only { "1" } else { "0" });
    hash_field(hasher, request.grouping.as_wire_str());
    match request.order_type {
        HlOrderTypeSpec::Limit { tif } => {
            hash_field(hasher, "limit");
            hash_field(hasher, tif.as_wire_str());
        }
        HlOrderTypeSpec::Trigger {
            is_market,
            trigger_px,
            tpsl,
        } => {
            hash_field(hasher, "trigger");
            hash_field(hasher, if is_market { "1" } else { "0" });
            hash_field(hasher, &hl_format_decimal_wire(trigger_px)?);
            hash_field(hasher, tpsl.as_wire_str());
        }
    }
    if request.attach_builder {
        if let Some(b) = builder {
            hash_field(hasher, &b.builder_address);
            hash_field(hasher, &b.fee_tenths_bp.to_string());
            if !b.sub_builders.is_empty() {
                hash_field(hasher, "sub_builders");
                hash_field(hasher, &b.sub_builders.len().to_string());
                for sub in &b.sub_builders {
                    hash_field(hasher, &sub.address);
                    hash_field(hasher, &sub.share.to_string());
                }
            }
            if let Some(ev) = &b.approval_evidence {
                hash_field(hasher, ev.env.as_str());
                hash_field(hasher, &ev.user_address);
                hash_field(hasher, &ev.max_fee_tenths_bp.to_string());
                hash_field(hasher, &ev.observed_at.utc().unix_timestamp().to_string());
            }
        }
    }
    Ok(())
}

fn derive_prefixed_cloid(domain: &str, intent_key: &IntentKey) -> Result<String, HlError> {
    intent_key
        .validate()
        .map_err(|_| HlError::invalid_order("hl_invalid_intent_key"))?;
    let mut hasher = Sha256::new();
    hash_field(&mut hasher, domain);
    hash_intent_key(&mut hasher, intent_key);
    let digest = hasher.finalize();
    let first_16 = digest
        .get(0..16)
        .ok_or_else(|| HlError::signature("hl_cloid_digest_slice_failed"))?;
    Ok(format!("0x{}", hex::encode(first_16)))
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    let bytes = value.as_bytes();
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_be_bytes());
    hasher.update(bytes);
}
