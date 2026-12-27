//! Fail-closed Hyperliquid pre-trade safety gate, account/catalog/notional/exposure verification,
//! evidence expiry propagation, and sealed dispatch authorization.
//!
//! ## `$10 USDC` Minimum Notional Policy Exception
//! Hyperliquid requires `>= 10 USDC` notional on opening and partial orders, evaluated against BOTH
//! reference notional and limit notional. Exact full reduce-only closes (`reduce_only == true` AND
//! `size == |current_coin_position_sz|`) are explicitly exempt so dust positions below `$10` can
//! always be closed cleanly without getting stranded.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use serde_json::Value;

pub(crate) use crate::adapters::hyperliquid::order_fingerprint::hl_derive_cancel_cloid;
pub use crate::adapters::hyperliquid::order_fingerprint::{
    hl_cancel_by_cloid_fingerprint, hl_cancel_fingerprint, hl_derive_cloid, hl_order_fingerprint,
    hl_resolve_order_cloid,
};
use crate::{
    adapters::hyperliquid::{
        account::HlPerpCatalog,
        account_binding::HlAccountBinding,
        env::{HlBuilderConfig, HlEnv, HlFeatureGate},
        errors::HlError,
        exposure_book::{PendingLeg, PendingView},
        http::AuthorizedHlExchangeDispatch,
        order::HlNewOrderRequest,
        order_gate_rules::{
            validate_write_scope, verify_exposure_ownership, verify_policy_and_approval,
            verify_reduce_only_and_exposure,
        },
        order_wire::HlOrderTypeSpec,
        precision::{hl_min_notional_usd, hl_validate_perp_price, hl_validate_size},
    },
    core::{is_clean_text, Market, Mode, Product, Scope, Venue},
    order::{ApprovalRecord, IntentKey, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence write guard passed to every [`crate::HlOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct HlWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
    pub account: &'a HlAccountBinding,
    pub catalog: &'a HlPerpCatalog,
}

pub(crate) struct HlGateCtx<'a> {
    pub(crate) env: HlEnv,
    pub(crate) expected_origin: &'a str,
    pub(crate) client_account: &'a HlAccountBinding,
    pub(crate) gate: HlFeatureGate,
    pub(crate) max_gross_leverage: Decimal,
    pub(crate) configured_builder: Option<&'a HlBuilderConfig>,
    pub(crate) exposure_owner_since: Option<UtcInstant>,
}

/// Validated order submission bundle produced by [`hl_gate_new_order`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHlOrder {
    pub cloid: String,
    pub fingerprint: PayloadFingerprint,
    pub asset_index: u32,
    pub size: Decimal,
    pub limit_px: Decimal,
    pub reference_px: Decimal,
    pub limit_notional_usd: Decimal,
    pub ref_notional_usd: Decimal,
    pub added_exposure_usd: Decimal,
    pub earliest_evidence_expiry: UtcInstant,
    pub builder: Option<HlBuilderConfig>,
}

/// Executes ALL fail-closed pre-trade gates for a Hyperliquid perpetual order before signing or claim.
pub(crate) fn hl_gate_new_order(
    ctx: &HlGateCtx<'_>,
    guard: &HlWriteGuard<'_>,
    request: &HlNewOrderRequest,
    pending: &PendingView<'_>,
    now: UtcInstant,
) -> Result<(ValidatedHlOrder, PendingLeg), HlError> {
    let (builder, builder_exp) = resolve_builder_for_order(
        request.attach_builder,
        ctx.configured_builder,
        ctx.env,
        guard.scope.mode,
        &ctx.client_account.master_address,
        now,
    )?;
    ctx.gate
        .check_write_allowed(ctx.env, guard.scope.mode, builder.as_ref())?;
    let catalog_exp = verify_account_and_catalog(ctx, guard, now)?;
    validate_write_scope(guard.scope, guard.intent_key, request.side)?;
    let canonical = guard
        .catalog
        .verify_order_spec(&guard.intent_key.instrument_id, &request.spec)?;

    verify_exposure_ownership(request, ctx.exposure_owner_since, guard.scope.mode)?;
    let margin_exp = verify_margin_mode(ctx, request, &canonical.coin, now)?;
    let econ = validate_order_economics(
        ctx,
        request,
        &canonical.coin,
        canonical.sz_decimals,
        pending,
        now,
    )?;
    let cloid = hl_resolve_order_cloid(guard.intent_key, request.cloid_override.as_deref())?;
    let fingerprint = hl_order_fingerprint(
        ctx.env,
        guard.scope,
        ctx.client_account,
        guard.intent_key,
        request,
        builder.as_ref(),
    )?;
    verify_policy_and_approval(
        guard,
        &fingerprint,
        econ.ref_notional_usd,
        econ.limit_notional_usd,
        now,
    )?;

    let earliest = earliest_instant(
        guard.policy.expires_at,
        &[
            Some(catalog_exp),
            Some(econ.ref_exp),
            Some(econ.exposure_exp),
            margin_exp,
            builder_exp,
        ],
    );
    let validated = ValidatedHlOrder {
        cloid,
        fingerprint,
        asset_index: canonical.asset_index,
        size: econ.size,
        limit_px: econ.limit_px,
        reference_px: econ.reference_px,
        limit_notional_usd: econ.limit_notional_usd,
        ref_notional_usd: econ.ref_notional_usd,
        added_exposure_usd: econ.added_exposure_usd,
        earliest_evidence_expiry: earliest,
        builder,
    };
    Ok((validated, econ.leg))
}

/// Validates feature/env/account/catalog/scope/policy/approval guards for cancel operations and
/// returns `(canonical_asset_index, sz_decimals, earliest_evidence_expiry)`.
pub(crate) fn hl_gate_cancel(
    ctx: &HlGateCtx<'_>,
    guard: &HlWriteGuard<'_>,
    raw_coin: &str,
    asset_index: u32,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<(u32, u32, UtcInstant), HlError> {
    if let Some(cfg) = ctx.configured_builder {
        let _ = cfg.validate_for_context(
            ctx.env,
            guard.scope.mode,
            &ctx.client_account.master_address,
            now,
        )?;
    }
    ctx.gate
        .check_write_allowed(ctx.env, guard.scope.mode, ctx.configured_builder)?;
    let catalog_exp = verify_account_and_catalog(ctx, guard, now)?;
    if guard.scope.venue != Venue::Hyperliquid {
        return Err(HlError::invalid_order("hl_scope_venue_mismatch"));
    }
    if guard.scope.market != Market::Crypto || guard.scope.product != Product::Linear {
        return Err(HlError::invalid_order("hl_scope_requires_crypto_linear"));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(HlError::invalid_order("hl_invalid_request_id"));
    }
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(HlError::invalid_order("hl_scope_account_mismatch"));
    }
    let canonical = guard.catalog.verify_cancel_target(
        &guard.intent_key.instrument_id,
        raw_coin,
        asset_index,
    )?;
    verify_policy_and_approval(guard, fingerprint, Decimal::ZERO, Decimal::ZERO, now)?;
    let earliest = earliest_instant(guard.policy.expires_at, &[Some(catalog_exp)]);
    Ok((canonical.asset_index, canonical.sz_decimals, earliest))
}

/// Seals a verified signed `/exchange` JSON envelope into an [`AuthorizedHlExchangeDispatch`].
pub(crate) fn seal_authorized_exchange(
    body: Value,
) -> Result<AuthorizedHlExchangeDispatch, HlError> {
    AuthorizedHlExchangeDispatch::new_sealed(body)
}

struct OrderEconomics {
    size: Decimal,
    limit_px: Decimal,
    reference_px: Decimal,
    limit_notional_usd: Decimal,
    ref_notional_usd: Decimal,
    added_exposure_usd: Decimal,
    leg: PendingLeg,
    ref_exp: UtcInstant,
    exposure_exp: UtcInstant,
}

fn validate_order_economics(
    ctx: &HlGateCtx<'_>,
    request: &HlNewOrderRequest,
    canonical_coin: &str,
    sz_decimals: u32,
    pending: &PendingView<'_>,
    now: UtcInstant,
) -> Result<OrderEconomics, HlError> {
    let size = hl_validate_size(request.size, sz_decimals)?;
    let limit_px = hl_validate_perp_price(request.limit_px, sz_decimals)?;
    if let HlOrderTypeSpec::Trigger { trigger_px, .. } = request.order_type {
        let _ = hl_validate_perp_price(trigger_px, sz_decimals)?;
    }
    let (reference_px, ref_exp) =
        request
            .market_ref
            .validate_for_market(ctx.env, canonical_coin, now)?;
    let exposure_exp =
        request
            .exposure
            .validate_for_account(ctx.client_account, canonical_coin, now)?;
    let (leg, added_exposure_usd) =
        verify_reduce_only_and_exposure(request, pending, ctx.max_gross_leverage)?;
    let limit_notional_usd = size
        .checked_mul(limit_px)
        .ok_or_else(|| HlError::precision("hl_notional_overflow"))?;
    let ref_notional_usd = size
        .checked_mul(reference_px)
        .ok_or_else(|| HlError::precision("hl_ref_notional_overflow"))?;
    let is_full_close =
        request.reduce_only && size == request.exposure.current_coin_position_sz.abs();
    if !is_full_close
        && (limit_notional_usd < hl_min_notional_usd() || ref_notional_usd < hl_min_notional_usd())
    {
        return Err(HlError::min_notional(format!(
            "hl_notional_below_10_usd:limit={},ref={}",
            limit_notional_usd.normalize(),
            ref_notional_usd.normalize()
        )));
    }
    Ok(OrderEconomics {
        size,
        limit_px,
        reference_px,
        limit_notional_usd,
        ref_notional_usd,
        added_exposure_usd,
        leg,
        ref_exp,
        exposure_exp,
    })
}

/// Every order that can add exposure needs affirmative, fresh isolated-margin evidence for the
/// trading wallet and coin. Reduce-only orders may omit it.
fn verify_margin_mode(
    ctx: &HlGateCtx<'_>,
    request: &HlNewOrderRequest,
    canonical_coin: &str,
    now: UtcInstant,
) -> Result<Option<UtcInstant>, HlError> {
    if request.reduce_only {
        return Ok(None);
    }
    let Some(evidence) = &request.margin_mode else {
        return Err(HlError::leverage_limit("hl_margin_mode_evidence_missing"));
    };
    evidence
        .validate_isolated_for(ctx.client_account, canonical_coin, now)
        .map(Some)
}

fn verify_account_and_catalog(
    ctx: &HlGateCtx<'_>,
    guard: &HlWriteGuard<'_>,
    now: UtcInstant,
) -> Result<UtcInstant, HlError> {
    let guard_acct = guard.account.normalized()?;
    if guard_acct != *ctx.client_account {
        return Err(HlError::invalid_order("hl_account_binding_mismatch"));
    }
    if ctx.client_account.env != ctx.env {
        return Err(HlError::invalid_order("hl_account_env_mismatch"));
    }
    if guard.scope.account_ref != ctx.client_account.account_id
        || guard.intent_key.account_id != ctx.client_account.account_id
    {
        return Err(HlError::invalid_order("hl_account_id_binding_mismatch"));
    }
    guard
        .catalog
        .verify_fresh_for_origin(ctx.env, ctx.expected_origin, now)
}

fn resolve_builder_for_order(
    attach_builder: bool,
    configured: Option<&HlBuilderConfig>,
    env: HlEnv,
    mode: Mode,
    master_address: &str,
    now: UtcInstant,
) -> Result<(Option<HlBuilderConfig>, Option<UtcInstant>), HlError> {
    if !attach_builder {
        return Ok((None, None));
    }
    let Some(cfg) = configured else {
        return Err(HlError::builder_not_configured("hl_builder_not_configured"));
    };
    let expiry = cfg.validate_for_context(env, mode, master_address, now)?;
    Ok((Some(cfg.clone()), expiry))
}

fn earliest_instant(base: UtcInstant, others: &[Option<UtcInstant>]) -> UtcInstant {
    let mut best = base;
    for candidate in others.iter().flatten() {
        if candidate.utc() < best.utc() {
            best = *candidate;
        }
    }
    best
}
