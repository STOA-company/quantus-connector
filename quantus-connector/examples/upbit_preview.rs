//! JSONL in/out. Only accepts synthetic order inputs, never credentials.
use std::io::{self, BufRead, Write};

use quantus_connector::{preview_upbit_limit, OrderSide};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    symbol: String,
    side: String,
    price: String,
    qty: String,
    client_key: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    for line in io::stdin().lock().lines() {
        let case: Case = serde_json::from_str(&line?)?;
        let side = match case.side.as_str() {
            "buy" => OrderSide::Buy,
            "sell" => OrderSide::Sell,
            _ => return Err("bad side".into()),
        };
        let preview =
            preview_upbit_limit(&case.symbol, side, &case.price, &case.qty, &case.client_key);
        serde_json::to_writer(&mut out, &preview)?;
        writeln!(out)?;
    }
    Ok(())
}
