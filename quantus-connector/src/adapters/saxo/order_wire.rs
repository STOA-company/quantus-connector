//! Float-free JSON encoders, SHA-256 fingerprints, and policy gate for Saxo order writes.
use std::collections::BTreeMap;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::saxo::{
        order::{
            bad_req, SaxoAmendOrderRequest, SaxoCancelOrderRequest, SaxoNewOrderRequest,
            SaxoOrderError, SaxoWriteGuard,
        },
        parse::push_json_str,
        types::{
            saxo_external_reference, SaxoAssetType, SaxoDurationType, SaxoInstrument, SaxoMarket,
            SaxoOrderType,
        },
    },
    core::{is_clean_text, is_safe_identifier, Mode},
    order::{IntentKey, OrderSide, PayloadFingerprint},
};

pub(crate) fn format_utc_iso_secs(instant: UtcInstant) -> String {
    let dt = instant.utc();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

pub(crate) fn validate_order_prices(
    order_type: SaxoOrderType,
    quantity: u64,
    price: Option<Decimal>,
    stop_price: Option<Decimal>,
    reference_price: Option<Decimal>,
) -> Result<Decimal, SaxoOrderError> {
    if quantity == 0 {
        return Err(bad_req("saxo_zero_quantity"));
    }
    let px = match order_type {
        SaxoOrderType::Market => {
            if price.is_some() || stop_price.is_some() {
                return Err(bad_req("saxo_market_forbids_prices"));
            }
            reference_price
                .filter(|p| *p > Decimal::ZERO)
                .ok_or_else(|| bad_req("saxo_market_requires_reference_price"))?
        }
        SaxoOrderType::Limit => {
            if stop_price.is_some() {
                return Err(bad_req("saxo_limit_forbids_stop_price"));
            }
            price
                .filter(|p| *p > Decimal::ZERO)
                .ok_or_else(|| bad_req("saxo_limit_requires_price"))?
        }
        SaxoOrderType::Stop => {
            if price.is_some() {
                return Err(bad_req("saxo_stop_forbids_limit_price"));
            }
            stop_price
                .filter(|p| *p > Decimal::ZERO)
                .ok_or_else(|| bad_req("saxo_stop_requires_stop_price"))?
        }
        SaxoOrderType::StopLimit => {
            let lim = price
                .filter(|p| *p > Decimal::ZERO)
                .ok_or_else(|| bad_req("saxo_stop_limit_requires_price"))?;
            let stp = stop_price
                .filter(|p| *p > Decimal::ZERO)
                .ok_or_else(|| bad_req("saxo_stop_limit_requires_stop_price"))?;
            lim.max(stp)
        }
    };
    Decimal::from(quantity)
        .checked_mul(px)
        .ok_or_else(|| bad_req("saxo_notional_overflow"))
}

pub(crate) fn check_duration(
    duration: SaxoDurationType,
    expire_at: Option<UtcInstant>,
) -> Result<(), SaxoOrderError> {
    if duration == SaxoDurationType::Gtd && expire_at.is_none() {
        return Err(bad_req("saxo_gtd_requires_expire_at"));
    }
    Ok(())
}

/// Serializes exact `POST /trade/v2/orders` JSON without any float conversions.
pub(crate) fn encode_place_body(
    account_key: &str,
    inst: &SaxoInstrument,
    req: &SaxoNewOrderRequest,
    ext_ref: &str,
) -> Result<Vec<u8>, SaxoOrderError> {
    let mut s = String::from("{\"AccountKey\":");
    push_json_str(&mut s, account_key).map_err(err_req)?;
    s.push_str(",\"Uic\":");
    s.push_str(&inst.uic.to_string());
    s.push_str(",\"AssetType\":");
    push_json_str(&mut s, inst.asset_type.as_wire_str()).map_err(err_req)?;
    s.push_str(",\"BuySell\":");
    push_json_str(
        &mut s,
        match req.side {
            OrderSide::Buy => "Buy",
            OrderSide::Sell => "Sell",
        },
    )
    .map_err(err_req)?;
    s.push_str(",\"Amount\":");
    s.push_str(&req.quantity.to_string());
    s.push_str(",\"OrderType\":");
    push_json_str(&mut s, req.order_type.as_wire_str()).map_err(err_req)?;
    s.push_str(",\"OrderDuration\":");
    push_duration_json(&mut s, req.duration, req.expire_at)?;
    s.push_str(",\"ManualOrder\":false,\"ExternalReference\":");
    push_json_str(&mut s, ext_ref).map_err(err_req)?;
    push_price_fields(&mut s, req.order_type, req.price, req.stop_price);
    s.push('}');
    Ok(s.into_bytes())
}

/// Serializes exact `PATCH /trade/v2/orders` JSON without any float conversions.
pub(crate) fn encode_amend_body(
    account_key: &str,
    order_id: &str,
    total_qty: Decimal,
    asset_type: &str,
    req: &SaxoAmendOrderRequest,
    existing_duration: Option<&serde_json::Value>,
) -> Result<Vec<u8>, SaxoOrderError> {
    let mut s = String::from("{\"AccountKey\":");
    push_json_str(&mut s, account_key).map_err(err_req)?;
    s.push_str(",\"OrderId\":");
    push_json_str(&mut s, order_id).map_err(err_req)?;
    s.push_str(",\"Amount\":");
    s.push_str(&total_qty.normalize().to_string());
    s.push_str(",\"AssetType\":");
    push_json_str(&mut s, asset_type).map_err(err_req)?;
    s.push_str(",\"OrderType\":");
    push_json_str(&mut s, req.order_type.as_wire_str()).map_err(err_req)?;
    if let Some(dur) = req.duration {
        s.push_str(",\"OrderDuration\":");
        push_duration_json(&mut s, dur, req.expire_at)?;
    } else if let Some(raw_dur) = existing_duration {
        s.push_str(",\"OrderDuration\":");
        let dur_json =
            serde_json::to_string(raw_dur).map_err(|_| bad_req("saxo_duration_encode_failed"))?;
        s.push_str(&dur_json);
    }
    push_price_fields(&mut s, req.order_type, req.price, req.stop_price);
    s.push('}');
    Ok(s.into_bytes())
}

fn push_duration_json(
    out: &mut String,
    duration: SaxoDurationType,
    expire_at: Option<UtcInstant>,
) -> Result<(), SaxoOrderError> {
    out.push_str("{\"DurationType\":");
    push_json_str(out, duration.as_wire_str()).map_err(err_req)?;
    if duration == SaxoDurationType::Gtd {
        let exp = expire_at.ok_or_else(|| bad_req("saxo_gtd_requires_expire_at"))?;
        out.push_str(",\"ExpirationDateTime\":");
        push_json_str(out, &format_utc_iso_secs(exp)).map_err(err_req)?;
    }
    out.push('}');
    Ok(())
}

fn push_price_fields(
    out: &mut String,
    order_type: SaxoOrderType,
    price: Option<Decimal>,
    stop_price: Option<Decimal>,
) {
    match order_type {
        SaxoOrderType::Market => {}
        SaxoOrderType::Stop => {
            if let Some(sp) = stop_price {
                out.push_str(",\"OrderPrice\":");
                out.push_str(&sp.normalize().to_string());
            }
        }
        SaxoOrderType::Limit => {
            if let Some(px) = price {
                out.push_str(",\"OrderPrice\":");
                out.push_str(&px.normalize().to_string());
            }
        }
        SaxoOrderType::StopLimit => {
            if let Some(px) = price {
                out.push_str(",\"OrderPrice\":");
                out.push_str(&px.normalize().to_string());
            }
            if let Some(sp) = stop_price {
                out.push_str(",\"StopLimitPrice\":");
                out.push_str(&sp.normalize().to_string());
            }
        }
    }
}

pub fn saxo_order_fingerprint(
    intent_key: &IntentKey,
    req: &SaxoNewOrderRequest,
) -> Result<PayloadFingerprint, SaxoOrderError> {
    intent_key
        .validate()
        .map_err(|_| bad_req("invalid_intent_key"))?;
    check_duration(req.duration, req.expire_at)?;
    let _notional = validate_order_prices(
        req.order_type,
        req.quantity,
        req.price,
        req.stop_price,
        req.reference_price,
    )?;
    let raw_key = req
        .client_key
        .clone()
        .unwrap_or_else(|| intent_key.client_order_id());
    let ext_ref = saxo_external_reference(&raw_key);
    let mut h = Sha256::new();
    hpart(&mut h, "saxo_order_v1");
    hpart(&mut h, &intent_key.account_id);
    hpart(&mut h, &req.symbol);
    hpart(&mut h, req.market.as_code());
    hpart(&mut h, req.side.as_wire_str());
    hpart(&mut h, req.order_type.as_wire_str());
    hpart(&mut h, &req.quantity.to_string());
    hpart(&mut h, &opt_dec_str(req.price));
    hpart(&mut h, &opt_dec_str(req.stop_price));
    hpart(&mut h, req.duration.as_wire_str());
    hpart(
        &mut h,
        &req.expire_at.map_or_else(String::new, format_utc_iso_secs),
    );
    hpart(&mut h, &ext_ref);
    PayloadFingerprint::parse_hex(hex::encode(h.finalize()))
        .map_err(|_| bad_req("saxo_fingerprint_failed"))
}

pub fn saxo_amend_fingerprint(
    intent_key: &IntentKey,
    req: &SaxoAmendOrderRequest,
) -> Result<PayloadFingerprint, SaxoOrderError> {
    intent_key
        .validate()
        .map_err(|_| bad_req("invalid_intent_key"))?;
    if !is_safe_identifier(&req.order_id) {
        return Err(bad_req("saxo_invalid_order_id"));
    }
    if let Some(d) = req.duration {
        check_duration(d, req.expire_at)?;
    }
    let _notional = validate_order_prices(
        req.order_type,
        req.new_remaining_qty,
        req.price,
        req.stop_price,
        req.reference_price,
    )?;
    let mut h = Sha256::new();
    hpart(&mut h, "saxo_amend_v1");
    hpart(&mut h, &intent_key.account_id);
    hpart(&mut h, &req.order_id);
    hpart(&mut h, &req.symbol);
    hpart(&mut h, req.market.as_code());
    hpart(&mut h, req.order_type.as_wire_str());
    hpart(&mut h, &req.new_remaining_qty.to_string());
    hpart(&mut h, &opt_dec_str(req.price));
    hpart(&mut h, &opt_dec_str(req.stop_price));
    hpart(
        &mut h,
        req.duration.map_or("", SaxoDurationType::as_wire_str),
    );
    hpart(
        &mut h,
        &req.expire_at.map_or_else(String::new, format_utc_iso_secs),
    );
    PayloadFingerprint::parse_hex(hex::encode(h.finalize()))
        .map_err(|_| bad_req("saxo_fingerprint_failed"))
}

pub fn saxo_cancel_fingerprint(
    intent_key: &IntentKey,
    req: &SaxoCancelOrderRequest,
) -> Result<PayloadFingerprint, SaxoOrderError> {
    intent_key
        .validate()
        .map_err(|_| bad_req("invalid_intent_key"))?;
    req.original_intent_key
        .validate()
        .map_err(|_| bad_req("invalid_original_intent_key"))?;
    if !is_safe_identifier(&req.order_id) {
        return Err(bad_req("saxo_invalid_order_id"));
    }
    let mut h = Sha256::new();
    hpart(&mut h, "saxo_cancel_v1");
    hpart(&mut h, &intent_key.account_id);
    hpart(&mut h, &req.order_id);
    hpart(&mut h, &req.symbol);
    hpart(&mut h, req.market.as_code());
    hpart(&mut h, &req.original_intent_key.client_order_id());
    PayloadFingerprint::parse_hex(hex::encode(h.finalize()))
        .map_err(|_| bad_req("saxo_fingerprint_failed"))
}

pub(crate) fn authorize_saxo_write(
    guard: &SaxoWriteGuard<'_>,
    symbol: &str,
    expected_side: Option<OrderSide>,
    notional: Decimal,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
    client_mode: Mode,
) -> Result<(), SaxoOrderError> {
    guard
        .intent_key
        .validate()
        .map_err(|_| bad_req("invalid_intent_key"))?;
    if !is_clean_text(guard.request_id) {
        return Err(bad_req("invalid_request_id"));
    }
    if guard.intent_key.instrument_id != symbol {
        return Err(bad_req("saxo_intent_symbol_mismatch"));
    }
    if expected_side.is_some_and(|s| guard.intent_key.side != s) {
        return Err(bad_req("saxo_intent_side_mismatch"));
    }
    let p = guard.policy;
    if p.mode == Mode::Live || client_mode == Mode::Live {
        return Err(SaxoOrderError::PolicyRejected {
            reason: "saxo_live_mode_forbidden".to_owned(),
        });
    }
    if p.mode != client_mode
        || p.account_id != guard.intent_key.account_id
        || p.revoked
        || !p.allow_orders
        || p.dry_run
        || now.utc() > p.expires_at.utc()
        || notional > p.max_notional
    {
        return Err(SaxoOrderError::PolicyRejected {
            reason: "saxo_policy_rejected".to_owned(),
        });
    }
    let a = guard.approval;
    if a.intent_key != *guard.intent_key
        || a.fingerprint != *fingerprint
        || a.generation != p.generation
        || !is_clean_text(&a.approval_ref)
    {
        return Err(SaxoOrderError::ApprovalRejected {
            reason: "approval_verification_failed".to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn check_instrument_allowed<'a>(
    symbol_map: &'a BTreeMap<String, SaxoInstrument>,
    markets: &[SaxoMarket],
    asset_types: &[SaxoAssetType],
    symbol: &str,
    market: SaxoMarket,
) -> Result<&'a SaxoInstrument, SaxoOrderError> {
    if !markets.contains(&market) {
        return Err(SaxoOrderError::Unsupported {
            reason: "saxo_market_not_declared".to_owned(),
        });
    }
    let inst = symbol_map
        .get(symbol)
        .ok_or_else(|| SaxoOrderError::Unsupported {
            reason: "saxo_symbol_not_mapped".to_owned(),
        })?;
    if inst.market != market {
        return Err(SaxoOrderError::Unsupported {
            reason: "saxo_request_market_mismatch".to_owned(),
        });
    }
    if !asset_types.contains(&inst.asset_type) {
        return Err(SaxoOrderError::Unsupported {
            reason: "saxo_asset_type_closed".to_owned(),
        });
    }
    Ok(inst)
}

fn opt_dec_str(v: Option<Decimal>) -> String {
    v.map_or_else(String::new, |d| d.normalize().to_string())
}

fn hpart(h: &mut Sha256, val: &str) {
    h.update(val.len().to_string().as_bytes());
    h.update(b":");
    h.update(val.as_bytes());
    h.update(b"|");
}

fn err_req(reason: String) -> SaxoOrderError {
    SaxoOrderError::InvalidRequest { reason }
}
