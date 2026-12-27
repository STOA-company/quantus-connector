use qb_types::{
    time::{FixedClock, UtcInstant},
    Currency, Money,
};
use quantus_connector::{
    AssetClass, Product, RwaInstrumentKey, RwaInstrumentSnapshot, RwaOrderValidationRequest,
    RwaRegistry, RwaRejection, RwaTradingState, Venue,
};
use rust_decimal::Decimal;
use serde_json::json;
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BASE_TS: i64 = 1_763_769_600;
const MAX_AGE_SECS: i64 = 60;

fn instant_at(unix_secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(unix_secs)?,
    )?)
}

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    Ok(Decimal::from_str_exact(s)?)
}

fn swap_req(
    inst_id: &str,
    price: &str,
    contracts: &str,
    tick: &str,
    lot: &str,
) -> Result<RwaOrderValidationRequest, Box<dyn std::error::Error>> {
    Ok(RwaOrderValidationRequest {
        venue: Venue::Okx,
        inst_id: inst_id.to_owned(),
        product: Product::Linear,
        settle_ccy: Currency::new("USDT")?,
        price: dec(price)?,
        contracts: dec(contracts)?,
        expected_revision: 1,
        expected_tick_sz: dec(tick)?,
        expected_lot_sz: dec(lot)?,
        expected_ct_val: dec("1")?,
    })
}

fn samsung_req(
    price: &str,
    contracts: &str,
) -> Result<RwaOrderValidationRequest, Box<dyn std::error::Error>> {
    swap_req("SAMSUNG-USDT-SWAP", price, contracts, "0.01", "0.01")
}

fn skhynix_req(
    price: &str,
    contracts: &str,
) -> Result<RwaOrderValidationRequest, Box<dyn std::error::Error>> {
    swap_req("SKHYNIX-USDT-SWAP", price, contracts, "0.1", "0.001")
}

fn hyundai_req(
    price: &str,
    contracts: &str,
) -> Result<RwaOrderValidationRequest, Box<dyn std::error::Error>> {
    swap_req("HYUNDAI-USDT-SWAP", price, contracts, "0.01", "0.01")
}

fn rej(reason: &str) -> RwaRejection {
    RwaRejection {
        reason: reason.to_owned(),
    }
}

#[test]
fn rwa_seeds_three_okx_kr_equities_and_parses_all_three_okx_wire_rows() -> TestResult {
    let obs = instant_at(BASE_TS)?;
    let registry = RwaRegistry::okx_observed_kr_equities(obs, 1)?;
    let expected = [
        ("SAMSUNG-USDT-SWAP", "SAMSUNG", "005930", "0.01", "0.01"),
        ("SKHYNIX-USDT-SWAP", "SKHYNIX", "000660", "0.1", "0.001"),
        ("HYUNDAI-USDT-SWAP", "HYUNDAI", "005380", "0.01", "0.01"),
    ];
    for (inst_id, underlying, krx_code, tick, lot) in expected {
        let snap = registry
            .get(&RwaInstrumentKey::new(Venue::Okx, inst_id, Product::Linear))
            .ok_or("missing seeded instrument")?;
        assert_eq!(snap.ct_val, dec("1")?);
        assert_eq!(snap.ct_val_ccy.as_str(), underlying);
        assert_eq!(snap.settle_ccy.as_str(), "USDT");
        assert_eq!(snap.tick_sz, dec(tick)?);
        assert_eq!(snap.lot_sz, dec(lot)?);
        assert_eq!(snap.min_sz, dec(lot)?);
        assert_eq!(snap.underlying_asset_class, AssetClass::Equity);
        assert_eq!(snap.state, RwaTradingState::Live);
        let wire = json!({
            "instType": "SWAP",
            "instId": inst_id,
            "ctVal": "1",
            "ctValCcy": underlying,
            "settleCcy": "USDT",
            "tickSz": tick,
            "lotSz": lot,
            "minSz": lot,
            "state": "live"
        });
        let parsed =
            RwaRegistry::parse_okx_swap_instrument_row(&wire, underlying, Some(krx_code), obs, 1)?;
        assert_eq!(&parsed, snap);
    }
    Ok(())
}

#[test]
fn rwa_computes_exact_one_contract_and_order_notional_for_all_three() -> TestResult {
    let obs = instant_at(BASE_TS)?;
    let clock = FixedClock(instant_at(BASE_TS + 30)?);
    let registry = RwaRegistry::okx_observed_kr_equities(obs, 1)?;
    let usdt = Currency::new("USDT")?;

    let sam = registry.validate_order(&samsung_req("42.35", "0.25")?, MAX_AGE_SECS, &clock)?;
    assert_eq!(sam.underlying_quantity, dec("0.25")?);
    assert_eq!(
        sam.one_contract_notional,
        Money::parse("42.35", usdt.clone())?
    );
    assert_eq!(sam.order_notional, Money::parse("10.5875", usdt.clone())?);

    let sk = registry.validate_order(&skhynix_req("135.4", "0.003")?, MAX_AGE_SECS, &clock)?;
    assert_eq!(sk.underlying_quantity, dec("0.003")?);
    assert_eq!(
        sk.one_contract_notional,
        Money::parse("135.4", usdt.clone())?
    );
    assert_eq!(sk.order_notional, Money::parse("0.4062", usdt.clone())?);

    let hy = registry.validate_order(&hyundai_req("180.05", "1")?, MAX_AGE_SECS, &clock)?;
    assert_eq!(
        hy.one_contract_notional,
        Money::parse("180.05", usdt.clone())?
    );
    assert_eq!(hy.order_notional, Money::parse("180.05", usdt)?);
    Ok(())
}

#[test]
fn rwa_rejects_min_sz_tick_lot_grid_and_isolates_stale_snapshot_per_instrument() -> TestResult {
    let obs = instant_at(BASE_TS)?;
    let clock = FixedClock(instant_at(BASE_TS + 10)?);
    let mut registry = RwaRegistry::okx_observed_kr_equities(obs, 1)?;

    assert_eq!(
        registry.validate_order(&samsung_req("42.35", "0.005")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_below_min_sz"))
    );
    assert_eq!(
        registry.validate_order(&samsung_req("42.355", "0.02")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_price_tick_grid_mismatch"))
    );
    assert_eq!(
        registry.validate_order(&samsung_req("42.35", "0.015")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_qty_lot_grid_mismatch"))
    );

    let boundary = FixedClock(instant_at(BASE_TS + MAX_AGE_SECS)?);
    assert!(registry
        .validate_order(&samsung_req("42.35", "0.01")?, MAX_AGE_SECS, &boundary)
        .is_ok());

    // Advance only SKHYNIX and HYUNDAI timestamps; SAMSUNG becomes stale and is held alone.
    for id in ["SKHYNIX-USDT-SWAP", "HYUNDAI-USDT-SWAP"] {
        let key = RwaInstrumentKey::new(Venue::Okx, id, Product::Linear);
        let mut fresh = registry.get(&key).ok_or("missing inst")?.clone();
        fresh.observed_at = instant_at(BASE_TS + 50)?;
        registry.upsert(fresh)?;
    }
    let stale_clock = FixedClock(instant_at(BASE_TS + MAX_AGE_SECS + 1)?);
    assert_eq!(
        registry.validate_order(&samsung_req("42.35", "0.01")?, MAX_AGE_SECS, &stale_clock),
        Err(rej("rwa_snapshot_stale"))
    );
    assert!(registry
        .validate_order(&skhynix_req("135.4", "0.001")?, MAX_AGE_SECS, &stale_clock)
        .is_ok());
    assert!(registry
        .validate_order(&hyundai_req("180.05", "0.01")?, MAX_AGE_SECS, &stale_clock)
        .is_ok());
    Ok(())
}

#[test]
fn rwa_isolates_suspended_delisted_relisted_and_tick_lot_changes_to_affected_symbol() -> TestResult
{
    let obs = instant_at(BASE_TS)?;
    let clock = FixedClock(instant_at(BASE_TS + 5)?);
    let mut registry = RwaRegistry::okx_observed_kr_equities(obs, 1)?;

    // 1) Suspended SAMSUNG holds SAMSUNG only; SKHYNIX and HYUNDAI stay tradable.
    let sam_key = RwaInstrumentKey::new(Venue::Okx, "SAMSUNG-USDT-SWAP", Product::Linear);
    let mut sam_snap = registry.get(&sam_key).ok_or("missing samsung")?.clone();
    sam_snap.state = RwaTradingState::Suspended;
    registry.upsert(sam_snap.clone())?;
    assert_eq!(
        registry.validate_order(&samsung_req("42.35", "0.01")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_instrument_suspended"))
    );
    assert!(registry
        .validate_order(&skhynix_req("135.4", "0.001")?, MAX_AGE_SECS, &clock)
        .is_ok());
    assert!(registry
        .validate_order(&hyundai_req("180.05", "0.01")?, MAX_AGE_SECS, &clock)
        .is_ok());

    // 2) Delisted SAMSUNG holds SAMSUNG only; HYUNDAI stays tradable.
    sam_snap.state = RwaTradingState::Delisted;
    registry.upsert(sam_snap.clone())?;
    assert_eq!(
        registry.validate_order(&samsung_req("42.35", "0.01")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_instrument_delisted"))
    );
    assert!(registry
        .validate_order(&hyundai_req("180.05", "0.01")?, MAX_AGE_SECS, &clock)
        .is_ok());

    // 3) Relisted SAMSUNG with new revision + tick_sz holds stale callers; SKHYNIX lot_sz change holds SKHYNIX only.
    registry.upsert(RwaInstrumentSnapshot {
        state: RwaTradingState::Live,
        revision: 2,
        tick_sz: dec("0.05")?,
        ..sam_snap
    })?;
    let sk_key = RwaInstrumentKey::new(Venue::Okx, "SKHYNIX-USDT-SWAP", Product::Linear);
    let mut sk_snap = registry.get(&sk_key).ok_or("missing skhynix")?.clone();
    sk_snap.lot_sz = dec("0.01")?;
    sk_snap.min_sz = dec("0.01")?;
    registry.upsert(sk_snap)?;

    assert_eq!(
        registry.validate_order(&samsung_req("42.35", "0.01")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_revision_changed"))
    );
    let mut sam_v2 = samsung_req("42.35", "0.01")?;
    sam_v2.expected_revision = 2;
    assert_eq!(
        registry.validate_order(&sam_v2, MAX_AGE_SECS, &clock),
        Err(rej("rwa_tick_sz_changed"))
    );
    assert_eq!(
        registry.validate_order(&skhynix_req("135.4", "0.01")?, MAX_AGE_SECS, &clock),
        Err(rej("rwa_lot_sz_changed"))
    );
    assert!(registry
        .validate_order(&hyundai_req("180.05", "0.01")?, MAX_AGE_SECS, &clock)
        .is_ok());
    sam_v2.expected_tick_sz = dec("0.05")?;
    assert!(registry
        .validate_order(&sam_v2, MAX_AGE_SECS, &clock)
        .is_ok());
    Ok(())
}

#[test]
fn rwa_blocks_symbol_confusion_across_krx_spot_okx_swap_and_unregistered_grvt() -> TestResult {
    let obs = instant_at(BASE_TS)?;
    let clock = FixedClock(instant_at(BASE_TS + 5)?);
    let registry = RwaRegistry::okx_observed_kr_equities(obs, 1)?;

    for krx_sym in ["005930", "000660", "005380", "A005930", "005930.KS"] {
        let mut req = samsung_req("42.35", "0.01")?;
        req.inst_id = krx_sym.to_owned();
        assert_eq!(
            registry.validate_order(&req, MAX_AGE_SECS, &clock),
            Err(rej("rwa_symbol_confusion_krx_spot_symbol"))
        );
    }

    let mut krx_on_dbfi = samsung_req("70000", "1")?;
    krx_on_dbfi.venue = Venue::Dbfi;
    krx_on_dbfi.product = Product::Spot;
    krx_on_dbfi.inst_id = "005930".to_owned();
    assert_eq!(
        registry.validate_order(&krx_on_dbfi, MAX_AGE_SECS, &clock),
        Err(rej("rwa_symbol_confusion_krx_spot_symbol"))
    );

    let mut okx_swap_as_spot = samsung_req("42.35", "0.01")?;
    okx_swap_as_spot.product = Product::Spot;
    assert_eq!(
        registry.validate_order(&okx_swap_as_spot, MAX_AGE_SECS, &clock),
        Err(rej("rwa_symbol_confusion_venue_or_product_mismatch"))
    );

    let mut okx_spot_pair = samsung_req("42.35", "0.01")?;
    okx_spot_pair.inst_id = "SAMSUNG-USDT".to_owned();
    assert_eq!(
        registry.validate_order(&okx_spot_pair, MAX_AGE_SECS, &clock),
        Err(rej("rwa_symbol_confusion_venue_or_product_mismatch"))
    );

    let mut grvt_unregistered = samsung_req("42.35", "0.01")?;
    grvt_unregistered.venue = Venue::Grvt;
    grvt_unregistered.inst_id = "SAMSUNG_USDT_Perp".to_owned();
    assert_eq!(
        registry.validate_order(&grvt_unregistered, MAX_AGE_SECS, &clock),
        Err(rej("rwa_symbol_confusion_unregistered_grvt_product"))
    );
    // Canonical SWAP orders remain completely unaffected.
    assert!(registry
        .validate_order(&samsung_req("42.35", "0.01")?, MAX_AGE_SECS, &clock)
        .is_ok());
    Ok(())
}
