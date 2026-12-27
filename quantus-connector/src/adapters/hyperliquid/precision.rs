//! Pure-Decimal Hyperliquid perpetual tick/lot precision, 5-significant-figure price rules, and wire formatting.
use rust_decimal::Decimal;

use crate::adapters::hyperliquid::{
    account::HL_MAX_PERP_ASSET_INDEX, env::hl_normalize_coin, errors::HlError,
};

/// Hyperliquid perpetual `MAX_DECIMALS = 6` (max price decimal places = `6 - szDecimals`).
pub const HL_PERP_MAX_DECIMALS: u32 = 6;

/// Hyperliquid maximum significant figures for non-integer prices (`5`).
pub const HL_MAX_PRICE_SIG_FIGS: usize = 5;

/// Hyperliquid minimum order notional (`$10 USDC`).
pub const HL_MIN_NOTIONAL_USD_INT: u32 = 10;

/// Maximum wire decimal scale matching `hyperliquid-python-sdk`'s `float_to_wire` (8 decimal places).
const HL_WIRE_MAX_DECIMALS: u32 = 8;

/// Perpetual instrument specification derived from `metaAndAssetCtxs` (`universe[asset_index]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlInstrumentSpec {
    pub coin: String,
    pub asset_index: u32,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    pub only_isolated: bool,
}

impl HlInstrumentSpec {
    /// Validates normalized coin, native perp asset index (`< 10_000`), `sz_decimals <= 6`, and
    /// positive `max_leverage`.
    pub fn validate(&self) -> Result<(), HlError> {
        let coin = hl_normalize_coin(&self.coin)?;
        if coin != self.coin {
            return Err(HlError::invalid_order("hl_spec_coin_not_normalized"));
        }
        if self.asset_index >= HL_MAX_PERP_ASSET_INDEX {
            return Err(HlError::invalid_order("hl_spec_non_perp_asset_index"));
        }
        hl_validate_sz_decimals(self.sz_decimals)?;
        if self.max_leverage == 0 {
            return Err(HlError::invalid_order("hl_spec_zero_max_leverage"));
        }
        Ok(())
    }
}

/// Validates that `sz_decimals` is within Hyperliquid's native perpetual range (`0..=6`).
pub fn hl_validate_sz_decimals(sz_decimals: u32) -> Result<(), HlError> {
    if sz_decimals > HL_PERP_MAX_DECIMALS {
        return Err(HlError::precision(format!(
            "hl_sz_decimals_{sz_decimals}_exceeds_max_{HL_PERP_MAX_DECIMALS}"
        )));
    }
    Ok(())
}

/// Minimum Hyperliquid perp order notional (`10 USDC`).
pub fn hl_min_notional_usd() -> Decimal {
    Decimal::from(HL_MIN_NOTIONAL_USD_INT)
}

/// Static offline reference specs (`BTC/ETH/SOL/BNB/DOGE/XRP`) for unit/planning fixtures ONLY.
///
/// Live order and cancel dispatch MUST resolve instruments from an environment-scoped
/// [`crate::HlPerpCatalog`] built from `/info metaAndAssetCtxs`, never from this static fixture.
pub fn hl_reference_specs() -> [HlInstrumentSpec; 6] {
    [
        HlInstrumentSpec {
            coin: "BTC".to_owned(),
            asset_index: 0,
            sz_decimals: 5,
            max_leverage: 40,
            only_isolated: false,
        },
        HlInstrumentSpec {
            coin: "ETH".to_owned(),
            asset_index: 1,
            sz_decimals: 4,
            max_leverage: 25,
            only_isolated: false,
        },
        HlInstrumentSpec {
            coin: "SOL".to_owned(),
            asset_index: 2,
            sz_decimals: 2,
            max_leverage: 20,
            only_isolated: false,
        },
        HlInstrumentSpec {
            coin: "BNB".to_owned(),
            asset_index: 3,
            sz_decimals: 3,
            max_leverage: 10,
            only_isolated: false,
        },
        HlInstrumentSpec {
            coin: "DOGE".to_owned(),
            asset_index: 4,
            sz_decimals: 0,
            max_leverage: 10,
            only_isolated: false,
        },
        HlInstrumentSpec {
            coin: "XRP".to_owned(),
            asset_index: 5,
            sz_decimals: 0,
            max_leverage: 20,
            only_isolated: false,
        },
    ]
}

/// Formats a `Decimal` into Hyperliquid's canonical wire string (matching `float_to_wire`):
/// max 8 decimal places, no scientific notation, trailing zeros stripped, `-0` normalized to `"0"`.
pub fn hl_format_decimal_wire(value: Decimal) -> Result<String, HlError> {
    let norm = value.normalize();
    if norm.scale() > HL_WIRE_MAX_DECIMALS {
        return Err(HlError::precision("hl_decimal_exceeds_wire_8dp"));
    }
    if norm.is_zero() {
        return Ok("0".to_owned());
    }
    Ok(norm.to_string())
}

/// Validates that `size > 0`, `sz_decimals <= 6`, and `size` fits within `sz_decimals` places.
pub fn hl_validate_size(size: Decimal, sz_decimals: u32) -> Result<Decimal, HlError> {
    hl_validate_sz_decimals(sz_decimals)?;
    if size <= Decimal::ZERO {
        return Err(HlError::precision("hl_size_must_be_positive"));
    }
    let norm = size.normalize();
    if norm.scale() > sz_decimals {
        return Err(HlError::precision(format!(
            "hl_size_scale_{}_exceeds_sz_decimals_{sz_decimals}",
            norm.scale()
        )));
    }
    Ok(norm)
}

/// Floors a positive size down to `sz_decimals` decimal places (`0..=6`, never increases size).
pub fn hl_round_size_down(size: Decimal, sz_decimals: u32) -> Result<Decimal, HlError> {
    hl_validate_sz_decimals(sz_decimals)?;
    if size <= Decimal::ZERO {
        return Err(HlError::precision("hl_size_must_be_positive"));
    }
    let floored = size
        .round_dp_with_strategy(sz_decimals, rust_decimal::RoundingStrategy::ToZero)
        .normalize();
    if floored <= Decimal::ZERO {
        return Err(HlError::precision("hl_size_rounded_to_zero"));
    }
    Ok(floored)
}

/// Validates a Hyperliquid perpetual price against BOTH:
/// 1. `sz_decimals <= 6` and decimal places `<= 6 - sz_decimals`
/// 2. At most 5 significant figures (integers are permitted regardless of digit count per HL rules)
pub fn hl_validate_perp_price(price: Decimal, sz_decimals: u32) -> Result<Decimal, HlError> {
    hl_validate_sz_decimals(sz_decimals)?;
    if price <= Decimal::ZERO {
        return Err(HlError::precision("hl_price_must_be_positive"));
    }
    let norm = price.normalize();
    let max_decimals = HL_PERP_MAX_DECIMALS.saturating_sub(sz_decimals);
    if norm.scale() > max_decimals {
        return Err(HlError::precision(format!(
            "hl_price_scale_{}_exceeds_max_decimals_{max_decimals}",
            norm.scale()
        )));
    }
    if norm.scale() > 0 && count_significant_figures(norm) > HL_MAX_PRICE_SIG_FIGS {
        return Err(HlError::precision("hl_price_exceeds_5_sig_figs"));
    }
    Ok(norm)
}

/// Rounds a positive price directionally (`round_up == true` -> away from zero, `false` -> toward
/// zero) while obeying BOTH `sz_decimals <= 6`, `max_decimals = 6 - sz_decimals`, and 5 sig figs.
pub fn hl_round_perp_price(
    price: Decimal,
    sz_decimals: u32,
    round_up: bool,
) -> Result<Decimal, HlError> {
    hl_validate_sz_decimals(sz_decimals)?;
    if price <= Decimal::ZERO {
        return Err(HlError::precision("hl_price_must_be_positive"));
    }
    let max_decimals = HL_PERP_MAX_DECIMALS.saturating_sub(sz_decimals);
    let int_digits = integer_digit_count(price);
    let effective_scale = if int_digits >= HL_MAX_PRICE_SIG_FIGS {
        0
    } else if price >= Decimal::ONE {
        let sig_scale =
            u32::try_from(HL_MAX_PRICE_SIG_FIGS.saturating_sub(int_digits)).unwrap_or(0);
        max_decimals.min(sig_scale)
    } else {
        let leading_frac_zeros = leading_fractional_zeros(price);
        let sig_scale =
            leading_frac_zeros.saturating_add(u32::try_from(HL_MAX_PRICE_SIG_FIGS).unwrap_or(5));
        max_decimals.min(sig_scale)
    };
    let strategy = if round_up {
        rust_decimal::RoundingStrategy::AwayFromZero
    } else {
        rust_decimal::RoundingStrategy::ToZero
    };
    let rounded = price
        .round_dp_with_strategy(effective_scale, strategy)
        .normalize();
    if rounded <= Decimal::ZERO {
        return Err(HlError::precision("hl_price_rounded_to_zero"));
    }
    hl_validate_perp_price(rounded, sz_decimals)
}

fn count_significant_figures(value: Decimal) -> usize {
    let text = value.abs().normalize().to_string();
    let digits: Vec<char> = text.chars().filter(char::is_ascii_digit).collect();
    let first_nonzero = digits.iter().position(|ch| *ch != '0');
    match first_nonzero {
        Some(idx) => digits.len().saturating_sub(idx),
        None => 0,
    }
}

fn integer_digit_count(value: Decimal) -> usize {
    let whole = value.abs().trunc();
    if whole.is_zero() {
        return 0;
    }
    whole.to_string().len()
}

fn leading_fractional_zeros(value: Decimal) -> u32 {
    let text = value.abs().normalize().to_string();
    let Some((_, frac)) = text.split_once('.') else {
        return 0;
    };
    let zeros = frac.chars().take_while(|ch| *ch == '0').count();
    u32::try_from(zeros).unwrap_or(HL_PERP_MAX_DECIMALS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Result<Decimal, rust_decimal::Error> {
        Decimal::from_str_exact(s)
    }

    #[test]
    fn format_decimal_wire_strips_trailing_zeros_and_rejects_excess_scale(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(hl_format_decimal_wire(dec("1670.1000")?)?, "1670.1");
        assert_eq!(hl_format_decimal_wire(dec("100.00")?)?, "100");
        assert_eq!(hl_format_decimal_wire(dec("-0.000")?)?, "0");
        assert_eq!(hl_format_decimal_wire(dec("0.01470000")?)?, "0.0147");
        assert!(hl_format_decimal_wire(dec("0.000000001")?).is_err());
        Ok(())
    }

    #[test]
    fn perp_price_and_size_enforce_sz_decimals_bound_and_five_sig_figs(
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert!(hl_validate_size(dec("0.0000001")?, 7).is_err());
        assert!(hl_round_size_down(dec("0.5")?, 7).is_err());
        assert!(hl_validate_perp_price(dec("100")?, 7).is_err());
        assert!(hl_round_perp_price(dec("100")?, 7, false).is_err());
        assert_eq!(hl_validate_perp_price(dec("97500")?, 5)?, dec("97500")?);
        assert_eq!(hl_validate_perp_price(dec("9750.5")?, 5)?, dec("9750.5")?);
        assert!(hl_validate_perp_price(dec("97500.5")?, 5).is_err());
        assert!(hl_validate_perp_price(dec("975.12")?, 5).is_err());
        assert_eq!(hl_validate_perp_price(dec("123456")?, 5)?, dec("123456")?);
        assert_eq!(hl_validate_perp_price(dec("0.12345")?, 0)?, dec("0.12345")?);
        assert!(hl_validate_perp_price(dec("0.123456")?, 0).is_err());
        assert_eq!(
            hl_round_perp_price(dec("47625.38")?, 5, true)?,
            dec("47626")?
        );
        assert_eq!(
            hl_round_perp_price(dec("47625.38")?, 5, false)?,
            dec("47625")?
        );
        assert_eq!(
            hl_round_perp_price(dec("0.1234567")?, 0, false)?,
            dec("0.12345")?
        );
        Ok(())
    }
}
