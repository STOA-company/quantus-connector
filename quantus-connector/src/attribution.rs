//! Optional per-connector attribution and offline builder approval helpers.
use std::fmt;

use serde_json::Value;

use crate::{
    adapters::{
        binance::types::validate_binance_broker_id, bitget::auth::validate_broker_id,
        bybit::auth::validate_referer,
    },
    hl_build_approve_builder_fee_json, BitgetConfig, BybitConfig, ConnectorError,
    HlBuilderApprovalEvidence, HlBuilderConfig, HlEnv, OkxBrokerCode,
};

pub use crate::adapters::{
    binance::types::binance_attributed_client_order_id,
    grvt::builder_auth::{
        grvt_build_builder_authorize_payload, GrvtBuilderAuthorization, GrvtBuilderOptIn,
    },
};

#[derive(Clone, Default, PartialEq, Eq)]
pub struct BrokerAttribution {
    okx_tag: Option<OkxBrokerCode>,
    bitget_channel: Option<String>,
    bybit_referer: Option<String>,
    binance_broker_id: Option<String>,
}

impl fmt::Debug for BrokerAttribution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrokerAttribution").finish_non_exhaustive()
    }
}

impl BrokerAttribution {
    pub fn from_env_map(
        mut lookup: impl FnMut(&str) -> Option<String>,
    ) -> Result<Self, ConnectorError> {
        let mut config = Self::default();
        if let Some(value) = lookup("CONNECTOR_OKX_BROKER_TAG") {
            config = config.with_okx_tag(&value)?;
        }
        if let Some(value) = lookup("CONNECTOR_BITGET_CHANNEL_CODE") {
            config = config.with_bitget_channel(&value)?;
        }
        if let Some(value) = lookup("CONNECTOR_BYBIT_REFERER") {
            config = config.with_bybit_referer(&value)?;
        }
        if let Some(value) = lookup("CONNECTOR_BINANCE_BROKER_ID") {
            config = config.with_binance_broker_id(&value)?;
        }
        Ok(config)
    }

    pub fn with_okx_tag(mut self, tag: &str) -> Result<Self, ConnectorError> {
        self.okx_tag = Some(OkxBrokerCode::parse(tag)?);
        Ok(self)
    }

    pub fn with_bitget_channel(mut self, channel: &str) -> Result<Self, ConnectorError> {
        validate_broker_id(channel)?;
        self.bitget_channel = Some(channel.to_owned());
        Ok(self)
    }

    pub fn with_bybit_referer(mut self, referer: &str) -> Result<Self, ConnectorError> {
        validate_referer(referer)?;
        self.bybit_referer = Some(referer.to_owned());
        Ok(self)
    }

    pub fn with_binance_broker_id(mut self, id: &str) -> Result<Self, ConnectorError> {
        validate_binance_broker_id(id)?;
        self.binance_broker_id = Some(id.to_owned());
        Ok(self)
    }

    #[must_use]
    pub fn without_attribution(self) -> Self {
        Self::default()
    }

    pub fn apply_to_bitget(&self, config: BitgetConfig) -> Result<BitgetConfig, ConnectorError> {
        if let Some(id) = config.broker_id.as_deref() {
            validate_broker_id(id)?;
        } else if let Some(channel) = &self.bitget_channel {
            return Ok(config.with_broker_id(channel));
        }
        Ok(config)
    }

    pub fn apply_to_bybit(&self, config: BybitConfig) -> Result<BybitConfig, ConnectorError> {
        if let Some(id) = config.referer.as_deref() {
            validate_referer(id)?;
        } else if let Some(referer) = &self.bybit_referer {
            return Ok(config.with_referer(referer));
        }
        Ok(config)
    }

    pub fn resolve_okx_broker_code(
        &self,
        override_code: Option<OkxBrokerCode>,
    ) -> Option<OkxBrokerCode> {
        override_code.or_else(|| self.okx_tag.clone())
    }

    pub fn binance_broker_id(&self) -> Option<&str> {
        self.binance_broker_id.as_deref()
    }

    pub fn binance_client_order_id(&self, base_client_id: &str) -> Result<String, ConnectorError> {
        binance_attributed_client_order_id(self.binance_broker_id(), base_client_id)
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct DexBuilderFeeConfig {
    pub hyperliquid: Option<HlBuilderConfig>,
    pub grvt: Option<GrvtBuilderOptIn>,
}

pub fn hl_builder_config(
    address: &str,
    fee_tenths_bp: u32,
    approval_evidence: Option<HlBuilderApprovalEvidence>,
) -> Result<HlBuilderConfig, ConnectorError> {
    let config = HlBuilderConfig::new(address, fee_tenths_bp).map_err(|_| invalid_hl_builder())?;
    if fee_tenths_bp == 0 {
        return Err(invalid_hl_builder());
    }
    match approval_evidence {
        Some(evidence) => config
            .with_approval_evidence(evidence)
            .map_err(|_| invalid_hl_builder()),
        None => Ok(config),
    }
}

fn invalid_hl_builder() -> ConnectorError {
    ConnectorError::invalid_config("invalid_hl_builder_opt_in")
}

pub fn hl_builder_approval_json(
    env: HlEnv,
    config: &HlBuilderConfig,
    nonce: u64,
) -> Result<Value, ConnectorError> {
    config.validate().map_err(|_| invalid_hl_builder())?;
    if config.fee_tenths_bp == 0
        || config
            .approval_evidence
            .as_ref()
            .is_some_and(|ev| ev.env != env)
    {
        return Err(invalid_hl_builder());
    }
    hl_build_approve_builder_fee_json(
        env,
        &config.max_fee_rate_percent_str(),
        &config.builder_address,
        nonce,
    )
    .map_err(|_| invalid_hl_builder())
}

#[cfg(test)]
#[path = "attribution_tests.rs"]
mod tests;
