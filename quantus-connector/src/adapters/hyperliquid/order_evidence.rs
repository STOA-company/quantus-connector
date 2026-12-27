//! Wallet-, coin-, and time-bound evidence an order must carry: market reference price, portfolio
//! exposure snapshot, and the trading wallet's margin mode for the coin.
use std::collections::BTreeMap;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        account::{add_expiry_secs, verify_not_future_or_stale},
        account_binding::{normalize_nonzero_address, HlAccountBinding},
        env::{hl_normalize_coin, HlEnv},
        errors::HlError,
        order_dispatch::instant_to_ms,
        order_plan::HlMarginMode,
        read_types::{HlClearinghouseState, HlOpenOrder},
    },
    order::OrderSide,
};

/// Maximum permitted staleness (seconds) for market, exposure, and margin-mode evidence.
pub const HL_MAX_REF_PRICE_AGE_SECS: i64 = 60;

/// Largest accepted lag (ms) of the exchange's own state time behind our observation time.
pub(crate) const HL_MAX_EXCHANGE_LAG_MS: u64 = 60_000;

/// Largest accepted lead (ms) of the exchange's own state time over our observation time.
pub(crate) const HL_MAX_EXCHANGE_LEAD_MS: u64 = 5_000;

/// Latest exchange time that can correspond to our clock reading `at`. An event learned at `at` is
/// only certain to be part of a snapshot whose exchange time is later than this.
pub(crate) fn exchange_watermark_ms(at: UtcInstant) -> Result<u64, HlError> {
    Ok(instant_to_ms(at)?.saturating_add(HL_MAX_EXCHANGE_LEAD_MS))
}

/// Environment- and coin-bound fresh market reference price required by the pre-trade gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlMarketPriceRef {
    pub env: HlEnv,
    pub coin: String,
    pub reference_px: Decimal,
    pub observed_at: UtcInstant,
}

impl HlMarketPriceRef {
    pub fn new(
        env: HlEnv,
        coin: impl Into<String>,
        reference_px: Decimal,
        observed_at: UtcInstant,
    ) -> Result<Self, HlError> {
        let norm_coin = hl_normalize_coin(&coin.into())?;
        if reference_px <= Decimal::ZERO {
            return Err(HlError::invalid_order("hl_reference_px_non_positive"));
        }
        Ok(Self {
            env,
            coin: norm_coin,
            reference_px: reference_px.normalize(),
            observed_at,
        })
    }

    pub fn expires_at(&self) -> Result<UtcInstant, HlError> {
        add_expiry_secs(
            self.observed_at,
            HL_MAX_REF_PRICE_AGE_SECS,
            "hl_reference_px_expiry_overflow",
        )
    }

    pub fn validate_for_market(
        &self,
        expected_env: HlEnv,
        expected_coin: &str,
        now: UtcInstant,
    ) -> Result<(Decimal, UtcInstant), HlError> {
        if self.env != expected_env {
            return Err(HlError::invalid_order("hl_reference_px_env_mismatch"));
        }
        let norm_coin = hl_normalize_coin(&self.coin)?;
        if norm_coin != expected_coin {
            return Err(HlError::invalid_order("hl_reference_px_coin_mismatch"));
        }
        if self.reference_px <= Decimal::ZERO {
            return Err(HlError::invalid_order("hl_reference_px_non_positive"));
        }
        verify_not_future_or_stale(
            self.observed_at,
            now,
            HL_MAX_REF_PRICE_AGE_SECS,
            "hl_reference_px_in_future",
            "hl_reference_px_stale",
        )?;
        Ok((self.reference_px.normalize(), self.expires_at()?))
    }
}

/// Base quantity of the resting reduce-only orders of one coin, per order side (`>= 0`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HlReduceOnlyOpenSz {
    pub buy: Decimal,
    pub sell: Decimal,
}

/// Mandatory portfolio exposure snapshot bound to one account, trading wallet, and coin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlExposureEvidence {
    pub env: HlEnv,
    pub account_id: String,
    /// Trading wallet (vault when configured, otherwise master) the snapshot was read from.
    pub trading_user_address: String,
    /// Coin that `current_coin_position_sz` belongs to.
    pub coin: String,
    /// Current account equity in USDC (`> 0`).
    pub equity_usd: Decimal,
    /// Current gross notional across ALL open positions BEFORE this order (`>= 0`).
    pub current_gross_notional_usd: Decimal,
    /// Current signed position base size for THIS coin (`> 0` long, `< 0` short, `0` flat).
    pub current_coin_position_sz: Decimal,
    /// Full notional of every resting order that is not reduce-only (`>= 0`). Never net it against
    /// positions or against other orders, and read it BEFORE the positions.
    pub open_orders_notional_usd: Decimal,
    /// Resting reduce-only orders (exits, TP/SL) of every coin, keyed by normalized coin. They add no
    /// notional themselves, but they can close the position a reversal would otherwise net against.
    pub reduce_only_open_sz: BTreeMap<String, HlReduceOnlyOpenSz>,
    /// When this process received the snapshot.
    pub observed_at: UtcInstant,
    /// The exchange's own state time of the position snapshot (`clearinghouseState.time`, ms). A
    /// fill only counts as reflected in the snapshot when this is later than the fill.
    pub exchange_time_ms: u64,
}

impl HlExposureEvidence {
    /// Builds evidence from `openOrders` followed by `clearinghouseState` of the same wallet.
    ///
    /// The orders must have been read first: an order that fills between the two reads is then
    /// counted twice, never zero times.
    pub fn from_wallet_reads(
        account: &HlAccountBinding,
        raw_coin: &str,
        open_orders: &[HlOpenOrder],
        state: &HlClearinghouseState,
    ) -> Result<Self, HlError> {
        let account = account.normalized()?;
        let coin = hl_normalize_coin(raw_coin)?;
        let wallet = normalize_nonzero_address(&state.user_address, "hl_exposure_wallet_zero")?;
        if wallet != account.trading_user_address() {
            return Err(HlError::leverage_limit("hl_exposure_wallet_mismatch"));
        }
        let exchange_time_ms = state
            .exchange_time_ms
            .ok_or_else(|| HlError::parse("hl_exposure_missing_exchange_time"))?;
        let mut gross = Decimal::ZERO;
        let mut position: Option<Decimal> = None;
        for pos in &state.positions {
            gross = gross
                .checked_add(pos.position_value.abs())
                .ok_or_else(|| HlError::leverage_limit("hl_gross_notional_overflow"))?;
            if hl_normalize_coin(&pos.coin)? == coin && position.replace(pos.szi).is_some() {
                return Err(HlError::parse("hl_exposure_duplicate_position"));
            }
        }
        let mut open = Decimal::ZERO;
        let mut reduce_only_open_sz: BTreeMap<String, HlReduceOnlyOpenSz> = BTreeMap::new();
        for order in open_orders {
            if order.sz <= Decimal::ZERO {
                return Err(HlError::parse("hl_exposure_non_positive_open_order_size"));
            }
            if order.reduce_only {
                let sides = reduce_only_open_sz
                    .entry(hl_normalize_coin(&order.coin)?)
                    .or_default();
                let side = match order.side {
                    OrderSide::Buy => &mut sides.buy,
                    OrderSide::Sell => &mut sides.sell,
                };
                *side = side
                    .checked_add(order.sz)
                    .ok_or_else(|| HlError::leverage_limit("hl_reduce_only_open_overflow"))?;
                continue;
            }
            open = order
                .sz
                .checked_mul(order.limit_px)
                .and_then(|ntl| open.checked_add(ntl))
                .ok_or_else(|| HlError::leverage_limit("hl_gross_notional_overflow"))?;
        }
        Ok(Self {
            env: account.env,
            account_id: account.account_id.clone(),
            trading_user_address: wallet,
            coin,
            equity_usd: state.margin_summary.account_value,
            current_gross_notional_usd: gross.max(state.margin_summary.total_ntl_pos.abs()),
            current_coin_position_sz: position.unwrap_or(Decimal::ZERO),
            open_orders_notional_usd: open,
            reduce_only_open_sz,
            observed_at: state.observed_at,
            exchange_time_ms,
        })
    }

    pub fn expires_at(&self) -> Result<UtcInstant, HlError> {
        add_expiry_secs(
            self.observed_at,
            HL_MAX_REF_PRICE_AGE_SECS,
            "hl_exposure_expiry_overflow",
        )
    }

    pub fn validate_for_account(
        &self,
        account: &HlAccountBinding,
        expected_coin: &str,
        now: UtcInstant,
    ) -> Result<UtcInstant, HlError> {
        if self.env != account.env {
            return Err(HlError::leverage_limit("hl_exposure_env_mismatch"));
        }
        if self.account_id != account.account_id {
            return Err(HlError::leverage_limit("hl_exposure_account_mismatch"));
        }
        let wallet =
            normalize_nonzero_address(&self.trading_user_address, "hl_exposure_wallet_zero")?;
        if wallet != account.trading_user_address() {
            return Err(HlError::leverage_limit("hl_exposure_wallet_mismatch"));
        }
        if hl_normalize_coin(&self.coin)? != expected_coin {
            return Err(HlError::leverage_limit("hl_exposure_coin_mismatch"));
        }
        if self.equity_usd <= Decimal::ZERO {
            return Err(HlError::leverage_limit("hl_exposure_non_positive_equity"));
        }
        if self.current_gross_notional_usd < Decimal::ZERO {
            return Err(HlError::leverage_limit("hl_exposure_negative_gross"));
        }
        if self.open_orders_notional_usd < Decimal::ZERO {
            return Err(HlError::leverage_limit("hl_exposure_negative_open_orders"));
        }
        for (coin, resting) in &self.reduce_only_open_sz {
            // The projection would silently miss orders under any other spelling.
            if hl_normalize_coin(coin)? != *coin {
                return Err(HlError::leverage_limit(
                    "hl_exposure_reduce_only_coin_not_normalized",
                ));
            }
            if resting.buy < Decimal::ZERO || resting.sell < Decimal::ZERO {
                return Err(HlError::leverage_limit("hl_exposure_negative_reduce_only"));
            }
        }
        verify_not_future_or_stale(
            self.observed_at,
            now,
            HL_MAX_REF_PRICE_AGE_SECS,
            "hl_exposure_timestamp_in_future",
            "hl_exposure_stale",
        )?;
        let observed_ms = instant_to_ms(self.observed_at)?;
        if self.exchange_time_ms > observed_ms.saturating_add(HL_MAX_EXCHANGE_LEAD_MS)
            || self.exchange_time_ms.saturating_add(HL_MAX_EXCHANGE_LAG_MS) < observed_ms
        {
            return Err(HlError::leverage_limit("hl_exposure_exchange_time_skew"));
        }
        self.expires_at()
    }
}

/// Affirmative margin-mode evidence of one trading wallet for one coin (`/info activeAssetData`).
/// Available for flat wallets too, where `clearinghouseState` has no position row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlMarginModeEvidence {
    pub env: HlEnv,
    pub trading_user_address: String,
    pub coin: String,
    pub mode: HlMarginMode,
    pub leverage: u32,
    pub observed_at: UtcInstant,
}

impl HlMarginModeEvidence {
    pub fn new(
        env: HlEnv,
        trading_user_address: &str,
        coin: &str,
        mode: HlMarginMode,
        leverage: u32,
        observed_at: UtcInstant,
    ) -> Result<Self, HlError> {
        if leverage == 0 {
            return Err(HlError::leverage_limit("hl_margin_mode_zero_leverage"));
        }
        Ok(Self {
            env,
            trading_user_address: normalize_nonzero_address(
                trading_user_address,
                "hl_margin_mode_wallet_zero",
            )?,
            coin: hl_normalize_coin(coin)?,
            mode,
            leverage,
            observed_at,
        })
    }

    /// Requires fresh `Isolated` evidence for exactly this wallet and coin; returns its expiry.
    pub fn validate_isolated_for(
        &self,
        account: &HlAccountBinding,
        expected_coin: &str,
        now: UtcInstant,
    ) -> Result<UtcInstant, HlError> {
        if self.env != account.env {
            return Err(HlError::leverage_limit("hl_margin_mode_env_mismatch"));
        }
        let wallet =
            normalize_nonzero_address(&self.trading_user_address, "hl_margin_mode_wallet_zero")?;
        if wallet != account.trading_user_address() {
            return Err(HlError::leverage_limit("hl_margin_mode_wallet_mismatch"));
        }
        if hl_normalize_coin(&self.coin)? != expected_coin {
            return Err(HlError::leverage_limit("hl_margin_mode_coin_mismatch"));
        }
        if self.leverage == 0 {
            return Err(HlError::leverage_limit("hl_margin_mode_zero_leverage"));
        }
        if self.mode != HlMarginMode::Isolated {
            return Err(HlError::leverage_limit("hl_margin_mode_not_isolated"));
        }
        verify_not_future_or_stale(
            self.observed_at,
            now,
            HL_MAX_REF_PRICE_AGE_SECS,
            "hl_margin_mode_timestamp_in_future",
            "hl_margin_mode_stale",
        )?;
        add_expiry_secs(
            self.observed_at,
            HL_MAX_REF_PRICE_AGE_SECS,
            "hl_margin_mode_expiry_overflow",
        )
    }
}
