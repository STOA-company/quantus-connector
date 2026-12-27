//! Hyperliquid builder fee sharing (`builder.s`): one primary builder, one total fee, and up to
//! five sub-builders that each take a share of that fee.
//!
//! Hyperliquid also requires every sub-builder address to be an existing user. That cannot be
//! checked offline; the exchange rejects the order otherwise.
use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::hyperliquid::{
        builder_terminal::{
            hl_format_builder_fee_rate, hl_validate_builder_address, hl_validate_builder_fee,
            HlBuilderMarketKind,
        },
        env::{hl_normalize_address, HlBuilderApprovalEvidence, HlBuilderConfig, HlEnv},
        errors::HlError,
        order_wire::{hl_build_order_action, HlGrouping, HlOrderWire},
        signing_msgpack::HlMsgpackValue,
    },
    core::is_clean_text,
};

/// Maximum number of sub-builders Hyperliquid accepts per order.
pub const HL_MAX_SUB_BUILDER_SLOTS: usize = 5;

/// Share denominator: shares are in units of 0.001% of the builder fee, so `100_000` is all of it.
pub const HL_SUB_BUILDER_SHARE_SCALE: u32 = 100_000;

const MAX_SUB_BUILDER_LABEL_LEN: usize = 64;

/// One sub-builder and its share of the total builder fee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlSubBuilderSlot {
    pub address: String,
    /// Share of the total builder fee in units of 0.001% (`50_000` = half).
    pub share: u32,
    /// Local display label; never sent to the exchange.
    pub label: Option<String>,
}

impl HlSubBuilderSlot {
    /// Constructs a validated slot with a normalized non-zero address, share in `1..=100_000`, and
    /// clean label.
    pub fn new(address: &str, share: u32, label: Option<&str>) -> Result<Self, HlError> {
        let slot = Self {
            address: hl_validate_builder_address(address)?,
            share,
            label: normalize_label(label)?,
        };
        slot.validate()?;
        Ok(slot)
    }

    fn validate(&self) -> Result<(), HlError> {
        if self.address != hl_validate_builder_address(&self.address)? {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_address_not_normalized",
            ));
        }
        if self.share == 0 {
            return Err(HlError::builder_not_configured("hl_sub_builder_zero_share"));
        }
        if self.share > HL_SUB_BUILDER_SHARE_SCALE {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_share_exceeds_total",
            ));
        }
        if normalize_label(self.label.as_deref())? != self.label {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_invalid_label",
            ));
        }
        Ok(())
    }
}

/// Validates the sub-builder list of an order and returns the share total (`0..=100_000`).
pub(crate) fn hl_validate_sub_builders(
    primary_address: &str,
    fee_tenths_bp: u32,
    slots: &[HlSubBuilderSlot],
) -> Result<u32, HlError> {
    if slots.is_empty() {
        return Ok(0);
    }
    if fee_tenths_bp == 0 {
        return Err(HlError::builder_not_configured(
            "hl_builder_fee_must_be_positive",
        ));
    }
    if slots.len() > HL_MAX_SUB_BUILDER_SLOTS {
        return Err(HlError::builder_not_configured(
            "hl_sub_builder_too_many_slots",
        ));
    }
    let mut seen = BTreeSet::new();
    let mut total: u32 = 0;
    for slot in slots {
        slot.validate()?;
        if slot.address == primary_address {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_is_primary_builder",
            ));
        }
        if !seen.insert(slot.address.as_str()) {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_duplicate_address",
            ));
        }
        total = total
            .checked_add(slot.share)
            .filter(|sum| *sum <= HL_SUB_BUILDER_SHARE_SCALE)
            .ok_or_else(|| {
                HlError::builder_not_configured("hl_sub_builder_share_sum_exceeds_total")
            })?;
    }
    Ok(total)
}

impl HlBuilderConfig {
    /// Attaches validated sub-builders, which are then signed and sent as `builder.s`.
    pub fn with_sub_builders(mut self, slots: Vec<HlSubBuilderSlot>) -> Result<Self, HlError> {
        self.sub_builders = slots;
        self.validate()?;
        Ok(self)
    }
}

/// Validated fee-sharing route: the user pays `fee_tenths_bp` in total, sub-builders receive their
/// shares of it, and the primary builder keeps the remainder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlSubBuilderRouteConfig {
    pub market_kind: HlBuilderMarketKind,
    pub primary_builder_address: String,
    /// Total builder fee charged to the user (wire `f`), in tenths of a basis point.
    pub fee_tenths_bp: u32,
    /// Configured ceiling for `fee_tenths_bp`.
    pub max_fee_tenths_bp: u32,
    pub slots: Vec<HlSubBuilderSlot>,
}

impl HlSubBuilderRouteConfig {
    /// Constructs and validates a route enforcing all invariants.
    pub fn new(
        market_kind: HlBuilderMarketKind,
        primary_builder_address: &str,
        fee_tenths_bp: u32,
        max_fee_tenths_bp: u32,
        slots: Vec<HlSubBuilderSlot>,
    ) -> Result<Self, HlError> {
        let cfg = Self {
            market_kind,
            primary_builder_address: hl_validate_builder_address(primary_builder_address)?,
            fee_tenths_bp,
            max_fee_tenths_bp,
            slots,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Re-validates all invariants (fields are public).
    pub fn validate(&self) -> Result<(), HlError> {
        if self.primary_builder_address
            != hl_validate_builder_address(&self.primary_builder_address)?
        {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_primary_not_normalized",
            ));
        }
        hl_validate_builder_fee(self.market_kind, self.fee_tenths_bp)?;
        hl_validate_builder_fee(self.market_kind, self.max_fee_tenths_bp)?;
        if self.fee_tenths_bp > self.max_fee_tenths_bp {
            return Err(HlError::builder_not_configured(
                "hl_builder_fee_exceeds_configured_max",
            ));
        }
        hl_validate_sub_builders(
            &self.primary_builder_address,
            self.fee_tenths_bp,
            &self.slots,
        )?;
        Ok(())
    }

    /// Sum of all sub-builder shares, in units of 0.001% of the builder fee.
    pub fn sub_builder_share_total(&self) -> u32 {
        self.slots
            .iter()
            .fold(0, |sum, slot| sum.saturating_add(slot.share))
    }

    /// Validates this route (and optional on-chain approval evidence) and builds the perp order
    /// hook whose `builder` block is `{ b, f, s? }`.
    pub fn build_order_hook(
        &self,
        env: HlEnv,
        approval_evidence: Option<HlBuilderApprovalEvidence>,
    ) -> Result<HlSubBuilderOrderHook, HlError> {
        self.validate()?;
        if self.market_kind != HlBuilderMarketKind::Perp {
            return Err(HlError::builder_not_configured(
                "hl_sub_builder_perp_only_order_hook",
            ));
        }
        let mut effective_max = self.max_fee_tenths_bp;
        if let Some(ev) = &approval_evidence {
            if ev.env != env {
                return Err(HlError::builder_not_configured(
                    "hl_builder_approval_env_mismatch",
                ));
            }
            if hl_normalize_address(&ev.builder_address)? != self.primary_builder_address {
                return Err(HlError::builder_not_configured(
                    "hl_builder_approval_builder_mismatch",
                ));
            }
            effective_max = effective_max.min(ev.max_fee_tenths_bp);
        }
        let remaining = effective_max
            .checked_sub(self.fee_tenths_bp)
            .ok_or_else(|| {
                HlError::builder_not_configured("hl_builder_fee_exceeds_user_approval")
            })?;
        let mut builder_config =
            HlBuilderConfig::new(&self.primary_builder_address, self.fee_tenths_bp)?
                .with_sub_builders(self.slots.clone())?;
        if let Some(ev) = approval_evidence {
            builder_config = builder_config.with_approval_evidence(ev)?;
        }
        let allocations = self
            .slots
            .iter()
            .enumerate()
            .map(|(slot_index, slot)| HlSubBuilderAllocation {
                slot_index,
                address: slot.address.clone(),
                label: slot.label.clone(),
                share: slot.share,
                derived_fee_tenths_bp: derived_fee(self.fee_tenths_bp, slot.share),
            })
            .collect();
        Ok(HlSubBuilderOrderHook {
            env,
            market_kind: self.market_kind,
            fee_tenths_bp: self.fee_tenths_bp,
            max_fee_tenths_bp: effective_max,
            remaining_headroom_tenths_bp: remaining,
            max_fee_rate: hl_format_builder_fee_rate(effective_max),
            builder_config,
            allocations,
        })
    }
}

/// Per-slot breakdown emitted by [`HlSubBuilderRouteConfig::build_order_hook`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlSubBuilderAllocation {
    pub slot_index: usize,
    pub address: String,
    pub label: Option<String>,
    pub share: u32,
    /// Display only: exact `fee * share / 100_000` in tenths of a basis point. Never sent.
    pub derived_fee_tenths_bp: Decimal,
}

/// Verified order hook carrying the wire [`HlBuilderConfig`] (`builder: { b, f, s? }`), the
/// display breakdown, and remaining headroom against the effective `maxFeeRate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlSubBuilderOrderHook {
    pub env: HlEnv,
    pub market_kind: HlBuilderMarketKind,
    pub fee_tenths_bp: u32,
    pub max_fee_tenths_bp: u32,
    pub remaining_headroom_tenths_bp: u32,
    pub max_fee_rate: String,
    pub builder_config: HlBuilderConfig,
    pub allocations: Vec<HlSubBuilderAllocation>,
}

impl HlSubBuilderOrderHook {
    /// Produces canonical MessagePack + JSON L1 `order` action reusing [`hl_build_order_action`].
    pub fn build_order_action(
        &self,
        orders: &[HlOrderWire],
        grouping: HlGrouping,
    ) -> Result<(HlMsgpackValue, Value), HlError> {
        hl_build_order_action(orders, grouping, Some(&self.builder_config))
    }
}

fn derived_fee(fee_tenths_bp: u32, share: u32) -> Decimal {
    // Both factors are u32, so the product fits in 64 bits and scale 5 keeps it exact.
    Decimal::from_i128_with_scale(i128::from(fee_tenths_bp) * i128::from(share), 5).normalize()
}

fn normalize_label(raw: Option<&str>) -> Result<Option<String>, HlError> {
    let Some(label) = raw else {
        return Ok(None);
    };
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SUB_BUILDER_LABEL_LEN || !is_clean_text(trimmed) {
        return Err(HlError::builder_not_configured(
            "hl_sub_builder_invalid_label",
        ));
    }
    Ok(Some(trimmed.to_owned()))
}
