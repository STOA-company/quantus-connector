//! KIS write policy, approval, token-binding, reference-price notional, and shared validators.
use qb_types::{time::UtcInstant, Currency, Price, Qty};
use rust_decimal::Decimal;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    adapters::kis::{
        order_gate::{KisAuthorizedWrite, KisWriteError, KisWriteGuard},
        orders::KisOrderRequest,
        KisOrderType, KisUsVenue,
    },
    core::{
        is_clean_text, parse_strict_decimal, ConfirmedIntent, ConnectorError, Market, Mode,
        Product, Scope, Venue, WritePermit,
    },
    order::{ApprovalRecord, IntentKey, PayloadFingerprint, PolicySnapshot},
};

pub(crate) fn validate_kis_write_guard_basics(
    guard: &KisWriteGuard<'_>,
) -> Result<(), KisWriteError> {
    if guard.scope.venue != Venue::Kis {
        return Err(KisWriteError::unsupported("venue_mismatch"));
    }
    if !matches!(guard.scope.mode, Mode::Paper | Mode::Demo) {
        return Err(KisWriteError::unsupported("kis_live_mode_forbidden"));
    }
    if !matches!(guard.scope.market, Market::Kr | Market::Us) {
        return Err(KisWriteError::unsupported("unsupported_market"));
    }
    if guard.scope.product != Product::Spot {
        return Err(KisWriteError::unsupported("unsupported_product"));
    }
    guard
        .intent_key
        .validate()
        .map_err(KisWriteError::from_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(KisWriteError::invalid_config(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(KisWriteError::invalid_config("invalid_request_id"));
    }
    Ok(())
}

pub(crate) fn market_currency(market: Market) -> Result<Currency, KisWriteError> {
    match market {
        Market::Kr => {
            Currency::new("KRW").map_err(|_| KisWriteError::invalid_config("invalid_krw"))
        }
        Market::Us => {
            Currency::new("USD").map_err(|_| KisWriteError::invalid_config("invalid_usd"))
        }
        Market::Crypto => Err(KisWriteError::unsupported("unsupported_market")),
    }
}

pub(crate) fn parse_market_reference_price(ref_price: &Price) -> Result<Decimal, KisWriteError> {
    let Some(dec) = parse_strict_decimal(&ref_price.amount()) else {
        return Err(KisWriteError::policy_rejected(
            "kis_invalid_market_reference_price",
        ));
    };
    if dec <= Decimal::ZERO {
        return Err(KisWriteError::policy_rejected(
            "kis_non_positive_market_reference_price",
        ));
    }
    Ok(dec)
}

pub(crate) fn compute_order_notional(
    scope: &Scope,
    request: &KisOrderRequest,
    market_reference_price: Option<&Price>,
) -> Result<(Decimal, Currency), KisWriteError> {
    let qty_dec = parse_positive_decimal(&request.quantity.value(), "kis_invalid_order_qty")?;
    match request.order_type {
        KisOrderType::Limit => {
            if market_reference_price.is_some() {
                return Err(KisWriteError::invalid_config(
                    "kis_limit_order_forbids_reference_price",
                ));
            }
            let Some(price) = &request.price else {
                return Err(KisWriteError::invalid_config("kis_limit_price_required"));
            };
            let price_dec = parse_positive_decimal(&price.amount(), "kis_invalid_order_price")?;
            let notional = qty_dec
                .checked_mul(price_dec)
                .ok_or_else(|| KisWriteError::invalid_config("kis_order_notional_overflow"))?;
            Ok((notional, price.currency().clone()))
        }
        KisOrderType::Market | KisOrderType::AfterHoursClose => {
            if request.price.is_some() {
                return Err(KisWriteError::invalid_config(
                    "kis_market_order_must_not_specify_price",
                ));
            }
            let Some(ref_price) = market_reference_price else {
                return Err(KisWriteError::policy_rejected(
                    "kis_market_reference_price_required",
                ));
            };
            let expected_ccy = market_currency(scope.market)?;
            if ref_price.currency() != &expected_ccy {
                return Err(KisWriteError::policy_rejected(
                    "policy_notional_currency_mismatch",
                ));
            }
            let ref_price_dec = parse_market_reference_price(ref_price)?;
            let notional = qty_dec
                .checked_mul(ref_price_dec)
                .ok_or_else(|| KisWriteError::invalid_config("kis_order_notional_overflow"))?;
            Ok((notional, ref_price.currency().clone()))
        }
    }
}

pub(crate) fn authorize_kis_write(
    guard: &KisWriteGuard<'_>,
    fingerprint: PayloadFingerprint,
    notional: Decimal,
    order_currency: Currency,
    now: UtcInstant,
) -> Result<KisAuthorizedWrite, KisWriteError> {
    let permit = verify_kis_policy(
        guard.policy,
        guard.scope,
        guard.intent_key,
        notional,
        &order_currency,
        now,
    )?;
    let confirmed = verify_kis_approval(
        guard.approval,
        guard.intent_key,
        &fingerprint,
        guard.policy.generation,
        now,
    )?;
    verify_kis_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(KisAuthorizedWrite {
        permit,
        confirmed,
        fingerprint,
        order_currency,
        now,
    })
}

fn verify_kis_policy(
    policy: &PolicySnapshot,
    scope: &Scope,
    intent_key: &IntentKey,
    notional: Decimal,
    order_currency: &Currency,
    now: UtcInstant,
) -> Result<WritePermit, KisWriteError> {
    if scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(KisWriteError::policy_rejected("live_mode_forbidden"));
    }
    if policy.revoked {
        return Err(KisWriteError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(KisWriteError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(KisWriteError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(KisWriteError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(KisWriteError::policy_rejected("policy_expired"));
    }
    if policy.account_id != intent_key.account_id {
        return Err(KisWriteError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Kis || policy.venue != scope.venue {
        return Err(KisWriteError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != scope.market {
        return Err(KisWriteError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != scope.product {
        return Err(KisWriteError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != scope.mode {
        return Err(KisWriteError::policy_rejected("policy_mode_mismatch"));
    }
    verify_policy_notional(policy, notional, order_currency)?;
    Ok(WritePermit::new_sealed(
        policy.account_id.clone(),
        policy.venue,
        policy.market,
        policy.product,
        policy.mode,
        policy.generation,
    ))
}

fn verify_policy_notional(
    policy: &PolicySnapshot,
    notional: Decimal,
    order_currency: &Currency,
) -> Result<(), KisWriteError> {
    if policy.max_notional.currency() != order_currency {
        return Err(KisWriteError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(max_notional) = parse_strict_decimal(&policy.max_notional.amount()) else {
        return Err(KisWriteError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(KisWriteError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional > max_notional {
        return Err(KisWriteError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_kis_approval(
    approval: &ApprovalRecord,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
    policy_generation: u64,
    now: UtcInstant,
) -> Result<ConfirmedIntent, KisWriteError> {
    if !is_clean_text(&approval.approval_ref) {
        return Err(KisWriteError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != intent_key {
        return Err(KisWriteError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(KisWriteError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != policy_generation {
        return Err(KisWriteError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(KisWriteError::approval_rejected(
            "approval_timestamp_in_future",
        ));
    }
    Ok(ConfirmedIntent::new_sealed(
        approval.intent_key.clone(),
        approval.fingerprint.clone(),
        approval.generation,
        approval.approval_ref.clone(),
    ))
}

fn verify_kis_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), KisWriteError> {
    if permit.venue != Venue::Kis {
        return Err(KisWriteError::approval_rejected(
            "token_venue_binding_mismatch",
        ));
    }
    if permit.mode != scope.mode {
        return Err(KisWriteError::approval_rejected(
            "token_mode_binding_mismatch",
        ));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(KisWriteError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(KisWriteError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn parse_positive_decimal(
    text: &str,
    err_reason: &str,
) -> Result<Decimal, KisWriteError> {
    let Some(dec) = parse_strict_decimal(text) else {
        return Err(KisWriteError::invalid_config(err_reason));
    };
    if dec <= Decimal::ZERO {
        return Err(KisWriteError::invalid_config(err_reason));
    }
    Ok(dec)
}

pub(crate) fn kis_order_type_wire(order_type: KisOrderType) -> &'static str {
    match order_type {
        KisOrderType::Limit => "LIMIT",
        KisOrderType::Market => "MARKET",
        KisOrderType::AfterHoursClose => "AFTER_HOURS_CLOSE",
    }
}

pub(crate) fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}

pub(crate) fn resolve_us_venue(
    configured: Option<KisUsVenue>,
    requested: Option<KisUsVenue>,
) -> Result<KisUsVenue, ConnectorError> {
    let Some(venue) = requested else {
        return Err(ConnectorError::unsupported("kis_us_venue_required"));
    };
    if let Some(cfg_venue) = configured {
        if cfg_venue != venue {
            return Err(ConnectorError::unsupported("kis_us_venue_mismatch"));
        }
    }
    Ok(venue)
}

pub(crate) fn parse_whole_order_qty(qty: &Qty) -> Result<u64, ConnectorError> {
    let text = qty.value();
    let Some(dec) = parse_strict_decimal(&text) else {
        return Err(ConnectorError::invalid_config("kis_invalid_order_qty"));
    };
    if dec <= Decimal::ZERO {
        return Err(ConnectorError::invalid_config("kis_non_positive_order_qty"));
    }
    if !dec.fract().is_zero() {
        return Err(ConnectorError::unsupported(
            "kis_fractional_order_unsupported",
        ));
    }
    u64::try_from(dec).map_err(|_| ConnectorError::invalid_config("kis_order_qty_overflow"))
}

pub(crate) fn parse_whole_qty(qty: &Qty) -> Result<u64, ()> {
    let dec = parse_strict_decimal(&qty.value()).ok_or(())?;
    if dec < Decimal::ZERO || !dec.fract().is_zero() {
        return Err(());
    }
    u64::try_from(dec).map_err(|_| ())
}

pub(crate) fn extract_ack_odno(envelope: &serde_json::Map<String, Value>) -> Option<String> {
    let target = envelope
        .get("output")
        .and_then(Value::as_object)
        .unwrap_or(envelope);
    target
        .get("ODNO")
        .or_else(|| target.get("odno"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
