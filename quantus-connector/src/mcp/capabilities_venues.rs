//! Venue capability slice dispatcher assembling all 8 venues from equity and crypto builders.
use crate::{
    core::Venue,
    mcp::{
        capabilities::{
            BrokerAdapterFlags, MarketProductCapability, UnsupportedOperation, VenueCapabilities,
        },
        capabilities_crypto::{
            binance_slices, bybit_slices, grvt_slices, hyperliquid_slices, okx_slices,
        },
        capabilities_equity::{
            dbfi_slices, kb_slices, kis_slices, kiwoom_slices, nh_slices, toss_slices,
        },
        capabilities_ls::ls_slices,
        capabilities_meritz::meritz_slices,
    },
};

pub(crate) type VenueParts = (
    &'static [&'static str],
    &'static [&'static str],
    Vec<MarketProductCapability>,
);

pub(crate) fn build_venue_capabilities(
    venue: Venue,
    flags: BrokerAdapterFlags,
) -> VenueCapabilities {
    let configured = flags.is_configured(venue);
    let (markets, products, capabilities) = match venue {
        Venue::Dbfi => dbfi_slices(configured),
        Venue::Binance => binance_slices(flags),
        Venue::Okx => okx_slices(configured),
        Venue::Kis => kis_slices(flags),
        Venue::Grvt => grvt_slices(configured),
        Venue::Hyperliquid => hyperliquid_slices(configured),
        Venue::Bitget => bitget_slices(),
        Venue::Bybit => bybit_slices(configured),
        Venue::Kiwoom => kiwoom_slices(configured),
        Venue::Toss => toss_slices(flags),
        Venue::Nh => nh_slices(flags),
        Venue::Ls => ls_slices(flags),
        Venue::Kb => kb_slices(flags),
        Venue::Meritz => meritz_slices(flags),
    };
    VenueCapabilities {
        venue: venue.as_wire_str().to_owned(),
        configured,
        read_only: true,
        write_tools_registered: 0,
        markets: strings(markets),
        products: strings(products),
        capabilities,
        not_configured_reason: (!configured).then(|| "not_configured".to_owned()),
    }
}

pub(crate) fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

pub(crate) fn slice(
    market: &str,
    product: &str,
    supported: &[&str],
    unsupported: &[(&str, &str)],
) -> MarketProductCapability {
    MarketProductCapability {
        market: market.to_owned(),
        product: product.to_owned(),
        supported_operations: strings(supported),
        unsupported_operations: unsupported
            .iter()
            .map(|(op, reason)| UnsupportedOperation {
                operation: (*op).to_owned(),
                reason: (*reason).to_owned(),
            })
            .collect(),
    }
}

fn bitget_slices() -> VenueParts {
    (
        &["crypto"],
        &["spot", "linear"],
        vec![
            slice("crypto", "spot", &["quote", "balances"], &[]),
            slice("crypto", "linear", &["quote", "balances"], &[]),
        ],
    )
}
