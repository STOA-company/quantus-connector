//! Side-effect-free wire preview. Share validation, decimal rendering and parameter order
//! with the guarded client. No token, network, policy grant or ledger is needed.
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use super::upbit_krw_tick_ladder;
use crate::{
    adapters::krw_common::order_gate::{validate_krw_new_order, ValidatedKrwOrder},
    is_valid_upbit_identifier, parse_wire_decimal, sha512_hex, url_encode_params, IntentKey,
    KrwNewOrderRequest, KrwVenue, OrderSide,
};

pub(super) struct LimitParams {
    market: String,
    side: &'static str,
    volume: String,
    price: String,
    identifier: String,
}

impl LimitParams {
    pub(super) fn new(side: OrderSide, order: &ValidatedKrwOrder) -> Self {
        Self {
            market: order.symbol.to_krw_v1_native(),
            side: match side {
                OrderSide::Buy => "bid",
                OrderSide::Sell => "ask",
            },
            volume: order.quantity.to_string(),
            price: order.price.to_string(),
            identifier: order.client_order_id.clone(),
        }
    }

    pub(super) fn pairs(&self) -> [(&str, &str); 6] {
        [
            ("market", &self.market),
            ("side", self.side),
            ("ord_type", "limit"),
            ("volume", &self.volume),
            ("price", &self.price),
            ("identifier", &self.identifier),
        ]
    }
}

#[derive(serde::Serialize)]
pub struct UpbitPreview {
    pub tick: String,
    pub query: String,
    pub query_hash: String,
    pub identifier: String,
}

/// Derive a stable Upbit order identifier from a client key.
pub fn upbit_client_order_id(key: &str) -> Option<String> {
    if is_valid_upbit_identifier(key) {
        return Some(key.to_owned());
    }
    let digest = hex::encode(Sha256::digest(key.as_bytes()));
    Some(format!("q{}", digest.get(..31)?))
}

/// KRW limit only. Round the price to the venue tick, reject off-step quantities.
pub fn preview_upbit_limit(
    symbol: &str,
    side: OrderSide,
    raw_price: &str,
    raw_qty: &str,
    client_key: &str,
) -> Option<UpbitPreview> {
    if !symbol.ends_with("/KRW") || client_key.is_empty() {
        return None;
    }
    let price = parse_wire_decimal(raw_price)?;
    let qty = parse_wire_decimal(raw_qty)?;
    let ladder = upbit_krw_tick_ladder().ok()?;
    let tick = ladder.tick_at(price)?;
    let units = price.checked_div(tick)?;
    let rounded = match side {
        OrderSide::Buy => units.floor(),
        OrderSide::Sell => units.ceil(),
    }
    .checked_mul(tick)?;
    let mut rounded = rounded.normalize();
    if rounded.scale() == 0 {
        rounded.rescale(1);
    }
    let identifier = upbit_client_order_id(client_key)?;
    let request =
        KrwNewOrderRequest::limit(symbol, side, qty, rounded).with_client_order_id(&identifier);
    // Explicit identifier always wins. This local key is never claimed or persisted.
    let key = IntentKey {
        round_id: "preview".into(),
        account_id: "preview".into(),
        strategy_run_id: "preview".into(),
        instrument_id: symbol.into(),
        side,
        leg_seq: 0,
    };
    let checked = validate_krw_new_order(
        KrwVenue::Upbit,
        &key,
        &request,
        Some(&ladder),
        Decimal::new(1, 8),
        Decimal::new(5000, 0),
    )
    .ok()?;
    let params = LimitParams::new(side, &checked);
    let query = url_encode_params(&params.pairs());
    Some(UpbitPreview {
        tick: tick.to_string(),
        query_hash: sha512_hex(&query),
        query,
        identifier,
    })
}
