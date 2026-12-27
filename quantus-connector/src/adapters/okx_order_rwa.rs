//! Pre-send RWA instrument registry gate for OKX orders.
use qb_types::time::Clock;
use rust_decimal::Decimal;

use crate::{
    adapters::{
        okx_order::{OkxNewOrderRequest, OkxOrderError},
        okx_order_fingerprint::extract_quote_currency,
    },
    core::{parse_strict_decimal, Scope},
    order::PolicySnapshot,
    rwa::{RwaInstrumentKey, RwaOrderValidationRequest, RwaRegistry},
};

/// Caller-expected canonical RWA instrument metadata checked before any OKX order dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxRwaOrderSpec {
    pub expected_revision: u64,
    pub expected_tick_sz: Decimal,
    pub expected_lot_sz: Decimal,
    pub expected_ct_val: Decimal,
}

#[derive(Debug, Clone)]
pub(crate) struct OkxRwaGuard {
    registry: RwaRegistry,
    max_age_secs: i64,
}

impl OkxRwaGuard {
    pub(crate) fn new(registry: RwaRegistry, max_age_secs: i64) -> Result<Self, OkxOrderError> {
        if max_age_secs <= 0 {
            return Err(OkxOrderError::InvalidConfig {
                reason: "rwa_invalid_max_snapshot_age".to_owned(),
            });
        }
        Ok(Self {
            registry,
            max_age_secs,
        })
    }
}

/// Rejects KRX spot symbol confusion and RWA venue/product mismatches before notional parsing.
pub(crate) fn check_rwa_symbol_confusion(
    guard: Option<&OkxRwaGuard>,
    scope: &Scope,
    requests: &[OkxNewOrderRequest],
) -> Result<(), OkxOrderError> {
    let Some(rwa) = guard else {
        return Ok(());
    };
    for req in requests {
        if rwa.registry.is_krx_reference_or_spot_symbol(&req.inst_id) {
            return Err(OkxOrderError::pre_send_rejected(
                "rwa_symbol_confusion_krx_spot_symbol",
            ));
        }
        let key = RwaInstrumentKey::new(scope.venue, req.inst_id.clone(), scope.product);
        if rwa.registry.get(&key).is_none() && rwa.registry.has_inst_id(&req.inst_id) {
            return Err(OkxOrderError::pre_send_rejected(
                "rwa_symbol_confusion_venue_or_product_mismatch",
            ));
        }
    }
    Ok(())
}

/// Validates every registered RWA row through `RwaRegistry::validate_order` and double-checks
/// exact `contracts * ct_val * price` order notional against `policy.max_notional`.
pub(crate) fn validate_rwa_orders<C: Clock + ?Sized>(
    guard: Option<&OkxRwaGuard>,
    scope: &Scope,
    policy: &PolicySnapshot,
    requests: &[OkxNewOrderRequest],
    clock: &C,
) -> Result<(), OkxOrderError> {
    let Some(rwa) = guard else {
        return Ok(());
    };
    let mut total_rwa_notional = Decimal::ZERO;
    let mut validated_any = false;
    for req in requests {
        let key = RwaInstrumentKey::new(scope.venue, req.inst_id.clone(), scope.product);
        let registered = rwa.registry.get(&key).is_some();
        if !registered && req.rwa_spec.is_none() {
            continue;
        }
        let Some(spec) = &req.rwa_spec else {
            return Err(OkxOrderError::pre_send_rejected("rwa_missing_order_spec"));
        };
        let settle_ccy = extract_quote_currency(&req.inst_id, &req.market_spec)?;
        let price = req
            .px
            .or(req.market_reference_px)
            .ok_or_else(|| OkxOrderError::pre_send_rejected("rwa_missing_order_price"))?;
        let validation_req = RwaOrderValidationRequest {
            venue: scope.venue,
            inst_id: req.inst_id.clone(),
            product: scope.product,
            settle_ccy,
            price,
            contracts: req.sz,
            expected_revision: spec.expected_revision,
            expected_tick_sz: spec.expected_tick_sz,
            expected_lot_sz: spec.expected_lot_sz,
            expected_ct_val: spec.expected_ct_val,
        };
        let validated = rwa
            .registry
            .validate_order(&validation_req, rwa.max_age_secs, clock)
            .map_err(|rej| OkxOrderError::pre_send_rejected(rej.reason))?;
        if validated.order_notional.currency() != policy.max_notional.currency() {
            return Err(OkxOrderError::pre_send_rejected(
                "rwa_notional_currency_mismatch",
            ));
        }
        let row_notional = parse_strict_decimal(&validated.order_notional.amount())
            .ok_or_else(|| OkxOrderError::pre_send_rejected("rwa_invalid_order_notional"))?;
        total_rwa_notional = total_rwa_notional
            .checked_add(row_notional)
            .ok_or_else(|| OkxOrderError::pre_send_rejected("rwa_notional_overflow"))?;
        validated_any = true;
    }
    if validated_any {
        let max_notional = parse_strict_decimal(&policy.max_notional.amount())
            .filter(|val| *val > Decimal::ZERO)
            .ok_or_else(|| OkxOrderError::pre_send_rejected("rwa_invalid_policy_max_notional"))?;
        if total_rwa_notional > max_notional {
            return Err(OkxOrderError::pre_send_rejected(
                "rwa_notional_limit_exceeded",
            ));
        }
    }
    Ok(())
}
