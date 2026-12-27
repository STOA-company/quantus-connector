//! Unified [`crate::Broker::quote`] and [`crate::Broker::balances`] methods for [`HlAdapter`].
use qb_types::{
    time::{Clock, Deadline},
    Currency, Money, Observed, Price,
};
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::env::hl_normalize_coin,
    adapters::hyperliquid::errors::HlError,
    adapters::hyperliquid::read::HlAdapter,
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, ConnectorError, Instrument,
        Market, Product, Quote, Scope, Venue,
    },
};

impl HlAdapter {
    /// Unified [`crate::Broker::quote`] implementation backed by `metaAndAssetCtxs`.
    pub async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        let coin = hl_normalize_coin(&instrument.symbol).map_err(HlError::into_connector_error)?;
        let snap = match self.meta_and_asset_ctxs(scope, clock, deadline).await? {
            Observed::Known(s) => s,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        let mut matches = snap
            .entries
            .iter()
            .filter(|e| e.spec.coin.eq_ignore_ascii_case(&coin));
        let Some(entry) = matches.next() else {
            return Ok(Observed::Unknown {
                reason: format!("hl_coin_not_found:{coin}"),
            });
        };
        if matches.next().is_some() || entry.is_delisted {
            return Ok(Observed::Unknown {
                reason: format!("hl_coin_ambiguous_or_delisted:{coin}"),
            });
        }
        let raw_px = entry.ctx.mid_px.unwrap_or(entry.ctx.mark_px);
        if raw_px <= Decimal::ZERO {
            return Ok(Observed::Unknown {
                reason: "hl_non_positive_price".to_owned(),
            });
        }
        let usdc = Currency::new("USDC")
            .map_err(|_| ConnectorError::invalid_config("hl_usdc_currency"))?;
        let Ok(price) = Price::parse(&raw_px.normalize().to_string(), usdc) else {
            return Ok(Observed::Unknown {
                reason: "hl_invalid_price".to_owned(),
            });
        };
        Ok(Observed::Known(Quote {
            provider: Venue::Hyperliquid,
            market: Market::Crypto,
            product: Product::Linear,
            symbol: coin,
            price,
            observed_at: snap.observed_at,
        }))
    }

    /// Unified [`crate::Broker::balances`] implementation backed by `clearinghouseState`.
    pub async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        let state = match self
            .clearinghouse_state(scope, None, clock, deadline)
            .await?
        {
            Observed::Known(s) => s,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        let usdc = Currency::new("USDC")
            .map_err(|_| ConnectorError::invalid_config("hl_usdc_currency"))?;
        let free_dec = state.margin_summary.withdrawable.max(Decimal::ZERO);
        let locked_dec = state.margin_summary.total_margin_used.max(Decimal::ZERO);
        let Ok(free) = Money::parse(&free_dec.normalize().to_string(), usdc.clone()) else {
            return Ok(Observed::Unknown {
                reason: "hl_invalid_free_balance".to_owned(),
            });
        };
        let Ok(locked) = Money::parse(&locked_dec.normalize().to_string(), usdc.clone()) else {
            return Ok(Observed::Unknown {
                reason: "hl_invalid_locked_balance".to_owned(),
            });
        };
        Ok(Observed::Known(BalanceSnapshot {
            provider: Venue::Hyperliquid,
            market: Market::Crypto,
            product: Product::Linear,
            entries: vec![AssetBalance {
                asset: usdc,
                free,
                locked,
            }],
            available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
            observed_at: state.observed_at,
        }))
    }
}
