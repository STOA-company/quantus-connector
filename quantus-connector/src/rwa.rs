//! RWA stock perpetual canonical instrument registry and exact-decimal pre-order validator.
use std::{collections::BTreeMap, fmt};

use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Money,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    core::{AssetClass, Product, Venue},
    rwa_parse::{
        compute_validated_economics, is_krx_spot_symbol, parse_okx_swap_row,
        validate_price_and_size_grid, validate_revision_and_units, validate_snapshot,
        validate_snapshot_tradable,
    },
};

/// Canonical instrument key uniquely separating venue, native instrument ID, and product type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RwaInstrumentKey {
    pub venue: Venue,
    pub inst_id: String,
    pub product: Product,
}

impl RwaInstrumentKey {
    pub fn new(venue: Venue, inst_id: impl Into<String>, product: Product) -> Self {
        Self {
            venue,
            inst_id: inst_id.into(),
            product,
        }
    }
}

/// Public market trading state of an RWA perpetual instrument snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RwaTradingState {
    Live,
    Suspended,
    Delisted,
}

/// Canonical `(venue, inst_id, product)` RWA instrument specification snapshot (exact `Decimal` only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RwaInstrumentSnapshot {
    pub key: RwaInstrumentKey,
    pub underlying_asset_class: AssetClass,
    pub underlying_name: String,
    /// Optional KRX spot ticker (e.g. `"005930"`) stored strictly to detect KRX/RWA symbol confusion.
    pub krx_reference_symbol: Option<String>,
    pub ct_val: Decimal,
    pub ct_val_ccy: Currency,
    pub settle_ccy: Currency,
    pub tick_sz: Decimal,
    pub lot_sz: Decimal,
    pub min_sz: Decimal,
    pub state: RwaTradingState,
    pub observed_at: UtcInstant,
    pub revision: u64,
}

/// Pre-order validation input checked against the canonical [`RwaRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RwaOrderValidationRequest {
    pub venue: Venue,
    pub inst_id: String,
    pub product: Product,
    pub settle_ccy: Currency,
    pub price: Decimal,
    pub contracts: Decimal,
    pub expected_revision: u64,
    pub expected_tick_sz: Decimal,
    pub expected_lot_sz: Decimal,
    pub expected_ct_val: Decimal,
}

/// Verified RWA order economics calculated in exact `Decimal` and `Money`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RwaValidatedOrder {
    pub key: RwaInstrumentKey,
    pub contracts: Decimal,
    pub underlying_quantity: Decimal,
    pub one_contract_notional: Money,
    pub order_notional: Money,
    pub revision: u64,
    pub verified_at: UtcInstant,
}

/// Explicit pre-order rejection returned by [`RwaRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RwaRejection {
    pub reason: String,
}

impl RwaRejection {
    pub(crate) fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for RwaRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rwa validation rejected: {}", self.reason)
    }
}

impl std::error::Error for RwaRejection {}

/// Canonical registry of `(venue, inst_id, product)` RWA perpetual instrument snapshots.
#[derive(Debug, Clone, Default)]
pub struct RwaRegistry {
    snapshots: BTreeMap<RwaInstrumentKey, RwaInstrumentSnapshot>,
}

impl RwaRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seeds the 3 OKX observed Korean equity linear perpetuals.
    pub fn okx_observed_kr_equities(
        observed_at: UtcInstant,
        revision: u64,
    ) -> Result<Self, RwaRejection> {
        let mut registry = Self::new();
        let usdt =
            Currency::new("USDT").map_err(|_| RwaRejection::new("rwa_invalid_settle_ccy"))?;
        let specs = [
            (
                "SAMSUNG-USDT-SWAP",
                "SAMSUNG",
                "005930",
                Decimal::new(1, 2),
                Decimal::new(1, 2),
                Decimal::new(1, 2),
            ),
            (
                "SKHYNIX-USDT-SWAP",
                "SKHYNIX",
                "000660",
                Decimal::new(1, 1),
                Decimal::new(1, 3),
                Decimal::new(1, 3),
            ),
            (
                "HYUNDAI-USDT-SWAP",
                "HYUNDAI",
                "005380",
                Decimal::new(1, 2),
                Decimal::new(1, 2),
                Decimal::new(1, 2),
            ),
        ];
        for (inst_id, underlying, krx_code, tick_sz, lot_sz, min_sz) in specs {
            let ct_val_ccy = Currency::new(underlying)
                .map_err(|_| RwaRejection::new("rwa_invalid_ct_val_ccy"))?;
            registry.upsert(RwaInstrumentSnapshot {
                key: RwaInstrumentKey::new(Venue::Okx, inst_id, Product::Linear),
                underlying_asset_class: AssetClass::Equity,
                underlying_name: underlying.to_owned(),
                krx_reference_symbol: Some(krx_code.to_owned()),
                ct_val: Decimal::ONE,
                ct_val_ccy,
                settle_ccy: usdt.clone(),
                tick_sz,
                lot_sz,
                min_sz,
                state: RwaTradingState::Live,
                observed_at,
                revision,
            })?;
        }
        Ok(registry)
    }

    /// Parses an OKX `GET /api/v5/public/instruments?instType=SWAP` JSON row into a snapshot.
    pub fn parse_okx_swap_instrument_row(
        row: &Value,
        underlying_name: &str,
        krx_reference_symbol: Option<&str>,
        observed_at: UtcInstant,
        revision: u64,
    ) -> Result<RwaInstrumentSnapshot, RwaRejection> {
        parse_okx_swap_row(
            row,
            underlying_name,
            krx_reference_symbol,
            observed_at,
            revision,
        )
    }

    /// Inserts or replaces a validated instrument snapshot.
    pub fn upsert(&mut self, snapshot: RwaInstrumentSnapshot) -> Result<(), RwaRejection> {
        validate_snapshot(&snapshot)?;
        self.snapshots.insert(snapshot.key.clone(), snapshot);
        Ok(())
    }

    /// Looks up a snapshot by exact `(venue, inst_id, product)` key.
    pub fn get(&self, key: &RwaInstrumentKey) -> Option<&RwaInstrumentSnapshot> {
        self.snapshots.get(key)
    }

    pub(crate) fn is_krx_reference_or_spot_symbol(&self, inst_id: &str) -> bool {
        is_krx_spot_symbol(inst_id)
            || self.snapshots.values().any(|snap| {
                snap.krx_reference_symbol
                    .as_deref()
                    .is_some_and(|code| code == inst_id)
            })
    }

    pub(crate) fn has_inst_id(&self, inst_id: &str) -> bool {
        self.snapshots
            .keys()
            .any(|existing| existing.inst_id == inst_id)
            || self.snapshots.values().any(|snap| {
                snap.underlying_name.eq_ignore_ascii_case(inst_id)
                    || inst_id
                        .strip_suffix("-USDT")
                        .is_some_and(|base| snap.underlying_name.eq_ignore_ascii_case(base))
            })
    }

    /// Validates a pre-order request against canonical rules, staleness, state, and symbol identity.
    pub fn validate_order<C: Clock + ?Sized>(
        &self,
        request: &RwaOrderValidationRequest,
        max_snapshot_age_secs: i64,
        clock: &C,
    ) -> Result<RwaValidatedOrder, RwaRejection> {
        if max_snapshot_age_secs <= 0 {
            return Err(RwaRejection::new("rwa_invalid_max_snapshot_age"));
        }
        let now = clock
            .now()
            .map_err(|_| RwaRejection::new("rwa_clock_failure"))?;
        let snapshot = self.resolve_snapshot_or_reject_confusion(request)?;
        validate_snapshot_tradable(snapshot, now, max_snapshot_age_secs)?;
        validate_revision_and_units(snapshot, request)?;
        validate_price_and_size_grid(snapshot, request)?;
        compute_validated_economics(snapshot, request, now)
    }

    fn resolve_snapshot_or_reject_confusion(
        &self,
        request: &RwaOrderValidationRequest,
    ) -> Result<&RwaInstrumentSnapshot, RwaRejection> {
        let key = RwaInstrumentKey::new(request.venue, request.inst_id.clone(), request.product);
        if let Some(found) = self.snapshots.get(&key) {
            return Ok(found);
        }
        if request.venue == Venue::Grvt {
            return Err(RwaRejection::new(
                "rwa_symbol_confusion_unregistered_grvt_product",
            ));
        }
        if self.is_krx_reference_or_spot_symbol(&request.inst_id) {
            return Err(RwaRejection::new("rwa_symbol_confusion_krx_spot_symbol"));
        }
        if self.has_inst_id(&request.inst_id) {
            return Err(RwaRejection::new(
                "rwa_symbol_confusion_venue_or_product_mismatch",
            ));
        }
        Err(RwaRejection::new("rwa_unregistered_instrument"))
    }
}
