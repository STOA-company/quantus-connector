//! Unified 8-venue read-only capability matrix (`Broker<ReadOnly>::capabilities` & `get_capabilities`).
use serde::Serialize;

use crate::{
    core::{ReadOnly, Venue},
    mcp::{capabilities_venues::build_venue_capabilities, protocol::McpRpcError},
    Broker, BrokerConfig,
};

/// Canonical order of all 8 default venues in the unified capability matrix.
pub(crate) const ALL_VENUES: [Venue; 8] = [
    Venue::Dbfi,
    Venue::Binance,
    Venue::Okx,
    Venue::Kis,
    Venue::Grvt,
    Venue::Bybit,
    Venue::Kiwoom,
    Venue::Toss,
];

/// Adapter configuration flags captured at [`Broker::read_only`] construction without exposing
/// private adapter internals to `src/mcp/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct BrokerAdapterFlags {
    pub(crate) dbfi: bool,
    pub(crate) binance: bool,
    pub(crate) binance_spot: bool,
    pub(crate) binance_linear: bool,
    pub(crate) bitget: bool,
    pub(crate) bybit: bool,
    pub(crate) okx: bool,
    pub(crate) kis: bool,
    pub(crate) kis_integrated_margin: bool,
    pub(crate) kiwoom: bool,
    pub(crate) grvt: bool,
    pub(crate) hyperliquid: bool,
    pub(crate) toss: bool,
    pub(crate) toss_us_pilot: bool,
    pub(crate) nh: bool,
    pub(crate) nh_allow_overseas: bool,
    pub(crate) ls: bool,
    pub(crate) ls_overseas: bool,
    pub(crate) kb: bool,
    pub(crate) kb_allow_overseas: bool,
    pub(crate) meritz: bool,
    pub(crate) meritz_overseas: bool,
}

impl BrokerAdapterFlags {
    pub(crate) fn from_broker_config(config: &BrokerConfig) -> Self {
        Self {
            dbfi: config.dbfi.is_some(),
            binance: config.binance.is_some(),
            binance_spot: config
                .binance
                .as_ref()
                .is_some_and(|c| c.spot_base_url.is_some()),
            binance_linear: config
                .binance
                .as_ref()
                .is_some_and(|c| c.linear_base_url.is_some()),
            bitget: config.bitget.is_some(),
            bybit: config.bybit.is_some(),
            okx: config.okx.is_some(),
            kis: config.kis.is_some(),
            kis_integrated_margin: config.kis.as_ref().is_some_and(|c| c.is_integrated),
            kiwoom: config.kiwoom.is_some(),
            grvt: config.grvt.is_some(),
            hyperliquid: config
                .hyperliquid
                .as_ref()
                .is_some_and(|c| c.feature_gate.hl_adapter_enabled),
            toss: config.toss.is_some(),
            toss_us_pilot: config.toss.as_ref().is_some_and(|c| c.allow_us_pilot),
            nh: config.nh.is_some(),
            nh_allow_overseas: config.nh.as_ref().is_some_and(|c| c.allow_overseas),
            ls: config.ls.is_some(),
            ls_overseas: config.ls.as_ref().is_some_and(|c| c.allow_overseas),
            kb: config.kb.is_some(),
            kb_allow_overseas: config.kb.as_ref().is_some_and(|c| c.allow_overseas),
            meritz: config.meritz.is_some(),
            meritz_overseas: config.meritz.as_ref().is_some_and(|c| c.allow_overseas),
        }
    }

    pub(crate) fn is_configured(self, venue: Venue) -> bool {
        match venue {
            Venue::Dbfi => self.dbfi,
            Venue::Binance => self.binance,
            Venue::Okx => self.okx,
            Venue::Kis => self.kis,
            Venue::Grvt => self.grvt,
            Venue::Hyperliquid => self.hyperliquid,
            Venue::Bitget => self.bitget,
            Venue::Bybit => self.bybit,
            Venue::Kiwoom => self.kiwoom,
            Venue::Toss => self.toss,
            Venue::Nh => self.nh,
            Venue::Ls => self.ls,
            Venue::Kb => self.kb,
            Venue::Meritz => self.meritz,
        }
    }

    pub(crate) fn supports_quote(self, venue: Venue) -> bool {
        match venue {
            Venue::Dbfi => self.dbfi,
            Venue::Binance => self.binance && (self.binance_spot || self.binance_linear),
            Venue::Kis => self.kis,
            Venue::Kiwoom => self.kiwoom,
            Venue::Toss => self.toss,
            Venue::Bitget => self.bitget,
            Venue::Bybit => self.bybit,
            Venue::Grvt => self.grvt,
            Venue::Hyperliquid => self.hyperliquid,
            Venue::Okx => false,
            Venue::Nh => self.nh,
            Venue::Ls => self.ls,
            Venue::Kb => self.kb,
            Venue::Meritz => self.meritz,
        }
    }
}

/// Explicit refusal reason for an unsupported operation or market/product combination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnsupportedOperation {
    pub operation: String,
    pub reason: String,
}

/// Supported and explicitly rejected read operations for one `(market, product)` slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarketProductCapability {
    pub market: String,
    pub product: String,
    pub supported_operations: Vec<String>,
    pub unsupported_operations: Vec<UnsupportedOperation>,
}

/// Capability entry for one of the 8 unified venues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VenueCapabilities {
    pub venue: String,
    pub configured: bool,
    pub read_only: bool,
    pub write_tools_registered: usize,
    pub markets: Vec<String>,
    pub products: Vec<String>,
    pub capabilities: Vec<MarketProductCapability>,
    pub not_configured_reason: Option<String>,
}

/// Top-level 8-venue read-only capability matrix returned by [`Broker::capabilities`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CapabilitiesSnapshot {
    pub read_only: bool,
    pub write_tools_registered: usize,
    pub venues: Vec<VenueCapabilities>,
}

impl Broker<ReadOnly> {
    /// Returns the unified 8-venue read-only capability matrix for this broker instance.
    pub fn capabilities(&self) -> CapabilitiesSnapshot {
        build_capabilities(self.adapter_flags())
    }
}

/// Parses a venue string (`dbfi`, `binance`, `okx`, `kis`, `grvt`, `bybit`, `kiwoom`, `toss`,
/// `nh`, `ls`, `kb`, `meritz`).
pub(crate) fn parse_venue_str(raw: &str) -> Result<Venue, McpRpcError> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "dbfi" => Ok(Venue::Dbfi),
        "binance" => Ok(Venue::Binance),
        "okx" => Ok(Venue::Okx),
        "kis" => Ok(Venue::Kis),
        "grvt" => Ok(Venue::Grvt),
        "hyperliquid" => Ok(Venue::Hyperliquid),
        "bitget" => Ok(Venue::Bitget),
        "bybit" => Ok(Venue::Bybit),
        "kiwoom" => Ok(Venue::Kiwoom),
        "toss" => Ok(Venue::Toss),
        "nh" => Ok(Venue::Nh),
        "ls" => Ok(Venue::Ls),
        "kb" => Ok(Venue::Kb),
        "meritz" => Ok(Venue::Meritz),
        _ => Err(McpRpcError::invalid_params("mcp_invalid_venue")),
    }
}

pub(crate) fn filtered_venue_capabilities(
    venues: Vec<VenueCapabilities>,
    flags: BrokerAdapterFlags,
    filter_venue: Option<Venue>,
) -> Vec<VenueCapabilities> {
    match filter_venue {
        None => venues,
        Some(wanted) => {
            let wire = wanted.as_wire_str();
            let matched: Vec<_> = venues.into_iter().filter(|e| e.venue == wire).collect();
            if matched.is_empty() {
                vec![build_venue_capabilities(wanted, flags)]
            } else {
                matched
            }
        }
    }
}

pub(crate) fn build_capabilities(flags: BrokerAdapterFlags) -> CapabilitiesSnapshot {
    let venues = ALL_VENUES
        .into_iter()
        .map(|venue| build_venue_capabilities(venue, flags))
        .collect();
    CapabilitiesSnapshot {
        read_only: true,
        write_tools_registered: 0,
        venues,
    }
}
