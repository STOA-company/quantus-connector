//! Sealed, adapter-fetched Hyperliquid perp catalog and freshness helpers.
use std::collections::{BTreeMap, BTreeSet};

use qb_types::time::UtcInstant;

use crate::adapters::hyperliquid::{
    env::{hl_normalize_coin, HlEnv},
    errors::{HlError, HlErrorKind},
    precision::{hl_validate_sz_decimals, HlInstrumentSpec},
    read_types::HlUniverseSnapshot,
};

/// Upper exclusive bound for standard Hyperliquid native perpetual asset indices.
/// Spot indices start at `10_000` and builder-deployed HIP-3 indices start at `100_000`.
pub const HL_MAX_PERP_ASSET_INDEX: u32 = 10_000;

/// Maximum permitted staleness (seconds) for environment perp metadata catalog snapshots.
pub const HL_MAX_CATALOG_AGE_SECS: i64 = 300;

/// Sealed, immutable, origin- and environment-bound perpetual metadata catalog constructed ONLY by
/// [`crate::HlAdapter::fetch_perp_catalog`] from a live/mock `/info metaAndAssetCtxs` response.
///
/// Downstream callers cannot fabricate or remap asset indices on an `HlPerpCatalog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlPerpCatalog {
    env: HlEnv,
    source_origin: String,
    observed_at: UtcInstant,
    by_coin: BTreeMap<String, HlInstrumentSpec>,
    by_asset: BTreeMap<u32, String>,
    /// Coins whose metadata row carried `isDelisted: true` (index kept, never plannable).
    delisted: BTreeSet<String>,
}

impl HlPerpCatalog {
    /// Crate-private constructor called strictly by `HlAdapter::fetch_perp_catalog` after parsing
    /// the raw `/info metaAndAssetCtxs` array directly from the adapter's trusted origin.
    pub(crate) fn from_adapter_universe(
        source_origin: &str,
        snapshot: &HlUniverseSnapshot,
    ) -> Result<Self, HlError> {
        if snapshot.entries.is_empty() {
            return Err(HlError::parse("hl_catalog_empty_universe"));
        }
        let mut by_coin = BTreeMap::new();
        let mut by_asset = BTreeMap::new();
        let mut delisted = BTreeSet::new();
        for (idx, entry) in snapshot.entries.iter().enumerate() {
            let expected_ordinal =
                u32::try_from(idx).map_err(|_| HlError::parse("hl_catalog_ordinal_overflow"))?;
            let spec = &entry.spec;
            spec.validate()?;
            if spec.asset_index != expected_ordinal {
                return Err(HlError::parse("hl_catalog_ordinal_mismatch"));
            }
            if spec.asset_index >= HL_MAX_PERP_ASSET_INDEX {
                return Err(HlError::parse("hl_catalog_non_perp_asset_index"));
            }
            hl_validate_sz_decimals(spec.sz_decimals)?;
            if by_coin.insert(spec.coin.clone(), spec.clone()).is_some() {
                return Err(HlError::parse("hl_catalog_duplicate_coin"));
            }
            if by_asset
                .insert(spec.asset_index, spec.coin.clone())
                .is_some()
            {
                return Err(HlError::parse("hl_catalog_duplicate_asset_index"));
            }
            if entry.is_delisted {
                delisted.insert(spec.coin.clone());
            }
        }
        Ok(Self {
            env: snapshot.env,
            source_origin: source_origin.to_owned(),
            observed_at: snapshot.observed_at,
            by_coin,
            by_asset,
            delisted,
        })
    }

    pub const fn env(&self) -> HlEnv {
        self.env
    }

    pub fn source_origin(&self) -> &str {
        &self.source_origin
    }

    pub const fn observed_at(&self) -> UtcInstant {
        self.observed_at
    }

    pub fn expires_at(&self) -> Result<UtcInstant, HlError> {
        add_expiry_secs(
            self.observed_at,
            HL_MAX_CATALOG_AGE_SECS,
            "hl_catalog_expiry_overflow",
        )
    }

    pub fn verify_fresh_for_origin(
        &self,
        expected_env: HlEnv,
        expected_origin: &str,
        now: UtcInstant,
    ) -> Result<UtcInstant, HlError> {
        if self.env != expected_env {
            return Err(HlError::invalid_order("hl_catalog_env_mismatch"));
        }
        if self.source_origin != expected_origin {
            return Err(HlError::invalid_order("hl_catalog_origin_mismatch"));
        }
        verify_not_future_or_stale(
            self.observed_at,
            now,
            HL_MAX_CATALOG_AGE_SECS,
            "hl_catalog_timestamp_in_future",
            "hl_catalog_stale",
        )?;
        self.expires_at()
    }

    pub fn resolve_coin(&self, raw_coin: &str) -> Result<&HlInstrumentSpec, HlError> {
        let coin = hl_normalize_coin(raw_coin)?;
        self.by_coin
            .get(&coin)
            .ok_or_else(|| HlError::invalid_order(format!("hl_unknown_perp_coin:{coin}")))
    }

    /// `true` when `raw_coin` resolves to a row flagged `isDelisted` in the metadata.
    pub fn is_delisted(&self, raw_coin: &str) -> Result<bool, HlError> {
        let canonical = self.resolve_coin(raw_coin)?;
        Ok(self.delisted.contains(&canonical.coin))
    }

    /// Resolves `coin`, rejects delisted assets, and cross-checks the forward and reverse
    /// asset-index maps.
    pub fn resolve_verified(&self, raw_coin: &str) -> Result<&HlInstrumentSpec, HlError> {
        let canonical = self.resolve_coin(raw_coin)?;
        if self.delisted.contains(&canonical.coin) {
            return Err(HlError::invalid_order("hl_catalog_delisted_coin"));
        }
        if self
            .by_asset
            .get(&canonical.asset_index)
            .map(String::as_str)
            != Some(canonical.coin.as_str())
        {
            return Err(HlError::invalid_order("hl_catalog_asset_reverse_mismatch"));
        }
        Ok(canonical)
    }

    /// Verifies an order's caller-supplied spec against this catalog.
    pub fn verify_order_spec(
        &self,
        intent_instrument: &str,
        req_spec: &HlInstrumentSpec,
    ) -> Result<&HlInstrumentSpec, HlError> {
        req_spec.validate()?;
        let intent_coin = hl_normalize_coin(intent_instrument)?;
        if intent_coin != req_spec.coin {
            return Err(HlError::invalid_order("hl_intent_instrument_coin_mismatch"));
        }
        // Rejects delisted coins and cross-checks the reverse asset-index map.
        let canonical = self.resolve_verified(&req_spec.coin)?;
        if canonical.asset_index != req_spec.asset_index {
            return Err(HlError::invalid_order("hl_catalog_asset_index_mismatch"));
        }
        if canonical.sz_decimals != req_spec.sz_decimals {
            return Err(HlError::precision("hl_catalog_sz_decimals_mismatch"));
        }
        Ok(canonical)
    }

    /// Verifies a cancel target. Delisted coins stay cancellable: cancelling only removes risk.
    pub fn verify_cancel_target(
        &self,
        intent_instrument: &str,
        raw_coin: &str,
        asset_index: u32,
    ) -> Result<&HlInstrumentSpec, HlError> {
        if asset_index >= HL_MAX_PERP_ASSET_INDEX {
            return Err(HlError::invalid_order("hl_cancel_non_perp_asset_index"));
        }
        let intent_coin = hl_normalize_coin(intent_instrument)?;
        let req_coin = hl_normalize_coin(raw_coin)?;
        if intent_coin != req_coin {
            return Err(HlError::invalid_order("hl_cancel_intent_coin_mismatch"));
        }
        let canonical = self.resolve_coin(&req_coin)?;
        if canonical.asset_index != asset_index {
            return Err(HlError::invalid_order("hl_cancel_asset_index_mismatch"));
        }
        if self.by_asset.get(&asset_index).map(String::as_str) != Some(canonical.coin.as_str()) {
            return Err(HlError::invalid_order("hl_cancel_asset_reverse_mismatch"));
        }
        Ok(canonical)
    }
}

pub(crate) fn add_expiry_secs(
    observed_at: UtcInstant,
    max_age_secs: i64,
    reason: &'static str,
) -> Result<UtcInstant, HlError> {
    observed_at
        .checked_sub_secs(-max_age_secs)
        .ok_or_else(|| HlError::new(HlErrorKind::ClockFailure, reason))
}

pub(crate) fn verify_not_future_or_stale(
    observed_at: UtcInstant,
    now: UtcInstant,
    max_age_secs: i64,
    future_reason: &'static str,
    stale_reason: &'static str,
) -> Result<(), HlError> {
    if observed_at.utc() > now.utc() {
        return Err(HlError::invalid_order(future_reason));
    }
    // Compare against the exact expiry instant (no whole-second truncation); an expiry that cannot
    // be represented counts as expired.
    let expired = match observed_at.checked_sub_secs(max_age_secs.saturating_neg()) {
        Some(expires_at) => now.utc() > expires_at.utc(),
        None => true,
    };
    if expired {
        return Err(HlError::invalid_order(stale_reason));
    }
    Ok(())
}
