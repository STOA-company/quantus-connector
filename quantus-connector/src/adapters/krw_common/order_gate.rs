//! Double-evidence write gate, pre-flight KRW order validator (`krw_coin_limit_only`, tick ladder,
//! quantity step, min notional, idempotency key), and canonical payload fingerprinting.
mod fingerprint;

pub use fingerprint::{krw_cancel_fingerprint, krw_order_fingerprint};

use std::fmt;

use qb_types::{time::UtcInstant, Currency, Money};
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::{
        idempotency::{parse_canonical_spot_symbol, validate_client_order_id, ParsedSpotSymbol},
        order::{KrwNewOrderRequest, KrwOrderError, KRW_COIN_LIMIT_ONLY_REASON},
        tick::{is_step_aligned, KrwTickLadder},
        KrwScope, KrwVenue,
    },
    core::{
        is_clean_text, is_safe_identifier, parse_strict_decimal, ConfirmedIntent, Market, Mode,
        Product,
    },
    order::{ApprovalRecord, IntentKey, OrderType, PayloadFingerprint},
};

/// Operating policy snapshot checked immediately before KRW write authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwPolicySnapshot {
    pub account_id: String,
    pub venue: KrwVenue,
    pub market: Market,
    pub product: Product,
    pub mode: Mode,
    pub allow_orders: bool,
    pub dry_run: bool,
    pub revoked: bool,
    pub generation: u64,
    pub max_notional: Money,
    pub expires_at: UtcInstant,
}

/// Single-use, non-cloneable write authorization token for KRW venues (sealed inside crate).
pub struct KrwWritePermit {
    pub(crate) account_id: String,
    pub(crate) venue: KrwVenue,
    pub(crate) mode: Mode,
    pub(crate) product: Product,
    pub(crate) generation: u64,
}

impl fmt::Debug for KrwWritePermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KrwWritePermit([SEALED])")
    }
}

/// Borrowed double-evidence guard required on every KRW write (`submit_order` / `cancel_order`).
pub struct KrwWriteGuard<'a> {
    pub scope: &'a KrwScope,
    pub intent_key: &'a IntentKey,
    pub policy: &'a KrwPolicySnapshot,
    pub approval: &'a ApprovalRecord,
}

pub(crate) struct KrwDispatchGrant {
    pub(crate) permit: KrwWritePermit,
    pub(crate) confirmed: ConfirmedIntent,
}

impl KrwDispatchGrant {
    pub(crate) fn assert_bound(&self, scope: &KrwScope) -> Result<(), KrwOrderError> {
        if self.permit.mode == Mode::Live
            || self.permit.mode != scope.mode
            || self.permit.account_id != self.confirmed.intent_key.account_id
            || self.permit.generation != self.confirmed.generation
        {
            return Err(KrwOrderError::policy_rejected("token_binding_mismatch"));
        }
        Ok(())
    }
}

pub(crate) struct ValidatedKrwOrder {
    pub(crate) symbol: ParsedSpotSymbol,
    pub(crate) quantity: Decimal,
    pub(crate) price: Decimal,
    pub(crate) notional: Decimal,
    pub(crate) currency: Currency,
    pub(crate) client_order_id: String,
}

/// Validates a new KRW spot order strictly BEFORE policy check, ledger claim, or HTTP send.
///
/// Enforces:
/// 1. Canonical symbol format (`BASE/QUOTE`).
/// 2. **`krw_coin_limit_only`**: rejects EVERY `OrderType::Market` on `KRW` quote markets.
/// 3. Pre-flight venue-specific `client_order_id` regex (`identifier` / `client_order_id` / `clientOrderId`).
/// 4. Positive limit `quantity` and `price`, exact decimal tick-ladder alignment (`tick_unavailable`
///    fail-closed if ladder missing on KRW market), quantity-step alignment (`1e-8`), and min notional.
pub(crate) fn validate_krw_new_order(
    venue: KrwVenue,
    intent_key: &IntentKey,
    request: &KrwNewOrderRequest,
    default_krw_ladder: Option<&KrwTickLadder>,
    default_krw_qty_step: Decimal,
    default_krw_min_notional: Decimal,
) -> Result<ValidatedKrwOrder, KrwOrderError> {
    let symbol =
        parse_canonical_spot_symbol(&request.symbol).map_err(KrwOrderError::pre_send_rejected)?;
    if request.order_type == OrderType::Market {
        if symbol.is_krw_quote() {
            return Err(KrwOrderError::pre_send_rejected(KRW_COIN_LIMIT_ONLY_REASON));
        }
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{}_market_order_not_supported",
            venue.as_wire_str()
        )));
    }
    let client_order_id =
        resolve_client_order_id(venue, intent_key, request.client_order_id.as_deref())?;
    let price = request.price.ok_or_else(|| {
        KrwOrderError::pre_send_rejected(format!(
            "{}_limit_order_requires_price",
            venue.as_wire_str()
        ))
    })?;
    if request.quantity <= Decimal::ZERO {
        return Err(KrwOrderError::pre_send_rejected("invalid_order_quantity"));
    }
    if price <= Decimal::ZERO {
        return Err(KrwOrderError::pre_send_rejected("invalid_order_price"));
    }
    if venue == KrwVenue::Upbit && (request.tick_ladder.is_some() || request.min_notional.is_some())
    {
        return Err(KrwOrderError::pre_send_rejected("upbit_fixed_rules"));
    }
    let qty_norm = request.quantity.normalize();
    let price_norm = price.normalize();
    let notional = qty_norm
        .checked_mul(price_norm)
        .ok_or_else(|| KrwOrderError::pre_send_rejected("order_notional_overflow"))?;
    if symbol.is_krw_quote() {
        let ladder = request
            .tick_ladder
            .as_ref()
            .or(default_krw_ladder)
            .ok_or_else(|| KrwOrderError::pre_send_rejected("tick_unavailable"))?;
        if ladder.tick_at(price_norm).is_none() {
            return Err(KrwOrderError::pre_send_rejected("tick_unavailable"));
        }
        if !ladder.is_aligned(price_norm) {
            return Err(KrwOrderError::pre_send_rejected("price_tick_misaligned"));
        }
        if !is_step_aligned(qty_norm, default_krw_qty_step) {
            return Err(KrwOrderError::pre_send_rejected("quantity_step_misaligned"));
        }
        let min_notional = request.min_notional.unwrap_or(default_krw_min_notional);
        if min_notional <= Decimal::ZERO {
            return Err(KrwOrderError::pre_send_rejected("invalid_min_notional"));
        }
        if notional < min_notional {
            return Err(KrwOrderError::pre_send_rejected("below_min_notional"));
        }
    }
    let currency = Currency::new(symbol.quote.clone())
        .map_err(|_| KrwOrderError::pre_send_rejected("invalid_quote_currency"))?;
    Ok(ValidatedKrwOrder {
        symbol,
        // Upbit signs the decimal strings, including trailing zeroes.
        quantity: if venue == KrwVenue::Upbit {
            request.quantity
        } else {
            qty_norm
        },
        price: if venue == KrwVenue::Upbit {
            price
        } else {
            price_norm
        },
        notional,
        currency,
        client_order_id,
    })
}

pub(crate) fn resolve_client_order_id(
    venue: KrwVenue,
    intent_key: &IntentKey,
    explicit: Option<&str>,
) -> Result<String, KrwOrderError> {
    let id = match explicit {
        Some(custom) => custom.to_owned(),
        None => intent_key.client_order_id(),
    };
    validate_client_order_id(venue, &id).map_err(KrwOrderError::pre_send_rejected)?;
    Ok(id)
}

pub(crate) fn validate_guard_identity_parts(
    scope: &KrwScope,
    intent_key: &IntentKey,
) -> Result<(), KrwOrderError> {
    intent_key
        .validate()
        .map_err(|_| KrwOrderError::pre_send_rejected("invalid_intent_key"))?;
    if !is_safe_identifier(&scope.account_ref) {
        return Err(KrwOrderError::pre_send_rejected("invalid_account_ref"));
    }
    if !is_safe_identifier(&scope.request_id) {
        return Err(KrwOrderError::pre_send_rejected("invalid_request_id"));
    }
    if scope.account_ref != intent_key.account_id {
        return Err(KrwOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn authorize_krw_write(
    expected_venue: KrwVenue,
    guard: &KrwWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
    check_currency: bool,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<KrwDispatchGrant, KrwOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(KrwOrderError::policy_rejected(format!(
            "{}_live_mode_forbidden",
            expected_venue.as_wire_str()
        )));
    }
    if guard.scope.venue != expected_venue || policy.venue != expected_venue {
        return Err(KrwOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if guard.scope.market != Market::Crypto || policy.market != Market::Crypto {
        return Err(KrwOrderError::policy_rejected("policy_market_mismatch"));
    }
    if guard.scope.product != Product::Spot || policy.product != Product::Spot {
        return Err(KrwOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.revoked {
        return Err(KrwOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(KrwOrderError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(KrwOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(KrwOrderError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(KrwOrderError::policy_rejected("policy_expired"));
    }
    if policy.account_id != guard.intent_key.account_id {
        return Err(KrwOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(KrwOrderError::policy_rejected("policy_mode_mismatch"));
    }
    check_notional_limit(policy, notional, currency, check_currency)?;
    let confirmed = verify_approval(guard, fingerprint, now)?;
    let permit = KrwWritePermit {
        account_id: policy.account_id.clone(),
        venue: policy.venue,
        mode: policy.mode,
        product: policy.product,
        generation: policy.generation,
    };
    verify_token_binding(expected_venue, guard.scope, &permit, &confirmed)?;
    Ok(KrwDispatchGrant { permit, confirmed })
}

fn check_notional_limit(
    policy: &KrwPolicySnapshot,
    notional: Decimal,
    currency: &Currency,
    check_currency: bool,
) -> Result<(), KrwOrderError> {
    if check_currency && policy.max_notional.currency() != currency {
        return Err(KrwOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let max_notional = parse_strict_decimal(&max_text)
        .ok_or_else(|| KrwOrderError::policy_rejected("policy_invalid_max_notional"))?;
    if max_notional <= Decimal::ZERO {
        return Err(KrwOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional > max_notional {
        return Err(KrwOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_approval(
    guard: &KrwWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, KrwOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(KrwOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(KrwOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(KrwOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(KrwOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(KrwOrderError::approval_rejected(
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

fn verify_token_binding(
    expected_venue: KrwVenue,
    scope: &KrwScope,
    permit: &KrwWritePermit,
    confirmed: &ConfirmedIntent,
) -> Result<(), KrwOrderError> {
    if permit.venue != expected_venue || permit.mode == Mode::Live || permit.mode != scope.mode {
        return Err(KrwOrderError::policy_rejected("token_scope_mismatch"));
    }
    if permit.product != scope.product {
        return Err(KrwOrderError::policy_rejected("token_product_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id
        || permit.generation != confirmed.generation
    {
        return Err(KrwOrderError::approval_rejected("token_binding_mismatch"));
    }
    Ok(())
}
