# quantus-connector

**Give your code, or your AI agent, a brokerage account it can read but cannot trade.**

`quantus-connector` is one Rust interface to Korean brokers and global crypto exchanges. The handle
you get by default is `Broker<ReadOnly>`. It has no order method, so an accidental order is a compile
error instead of a runtime check somebody forgot.

[한국어](README.ko.md) · [Security](SECURITY.md) · [Contributing](CONTRIBUTING.md)

This repository is an independent build extracted from a private Quantus codebase.

> **Status: 0.1, not on crates.io yet.** Use it for reading accounts and for testing order flows
> against loopback servers. Except for Hyperliquid, GRVT testnet and NH’s official mock server,
> order clients accept loopback or mock hosts only.

## The proof

This compiles:

```rust
use quantus_connector::{Broker, ConfirmedIntent, WriteCapable, WritePermit};

fn place(broker: &Broker<WriteCapable>, permit: WritePermit, intent: ConfirmedIntent) {
    let _ = broker.place_order(permit, intent);
}
```

Change one type parameter and it does not:

```rust,compile_fail,E0599
use quantus_connector::{Broker, ConfirmedIntent, ReadOnly, WritePermit};

fn place(broker: &Broker<ReadOnly>, permit: WritePermit, intent: ConfirmedIntent) {
    let _ = broker.place_order(permit, intent);
    //             ^^^^^^^^^^^ error[E0599]: no method named `place_order` found
}
```

Rustdoc checks both blocks in CI. If the second one ever compiles, the build fails.

## Quickstart

```sh
# From the workspace root
cargo run --locked -p quantus-connector --example readonly_compile_safety   # no keys, no network
cargo test --locked -p quantus-connector --doc
```

Read a Binance Spot Testnet balance:

```rust,no_run
use std::time::Duration;

use qb_types::{
    time::{Deadline, SystemClock},
    Observed, Secret,
};
use quantus_connector::{
    BinanceConfig, BinanceCredentials, Broker, BrokerConfig, Market, Mode, Product, Scope, Venue,
};

async fn show_balance(key: String, secret: String) -> Result<(), Box<dyn std::error::Error>> {
    let config = BinanceConfig::new(BinanceCredentials::new(Secret::new(key), Secret::new(secret)))
        .with_spot_base_url("https://testnet.binance.vision")
        .with_approved_external_read_hosts(true); // off by default
    let broker = Broker::read_only(BrokerConfig::new().with_binance(config))?;

    let scope = Scope {
        venue: Venue::Binance,
        account_ref: "my-testnet".to_owned(),
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "balance-1".to_owned(),
    };
    let deadline = Deadline::after(Duration::from_secs(5)).ok_or("deadline overflow")?;

    match broker.balances(&scope, &SystemClock, deadline).await? {
        Observed::Known(balance) => println!("{} assets", balance.entries.len()),
        // A broken or partial reply is never shown as a zero balance.
        Observed::Unknown { reason } => println!("unknown ({reason})"),
    }
    Ok(())
}
```

## Venues

| | Venues | Entry point |
|---|---|---|
| Korean brokers | KIS, DB, NH, KB, Meritz, Kiwoom, LS, Toss | `Broker` |
| Global crypto | Binance, Bitget, Bybit, OKX, Hyperliquid, GRVT | `Broker` |
| Korean crypto | Upbit, Bithumb, Korbit | `UpbitReadClient`, `BithumbReadClient`, `KorbitReadClient` |
| Preview | IBKR, Saxo, DigitalX | their own read clients |

Coverage differs by venue. For example, `Broker::quote` does not support OKX. Unsupported calls return
an explicit error. MCP lists eight venues by default. Pass a specific venue to
`get_capabilities` to check support for a market and product.

## How an order is stopped

```text
             your code / AI agent (MCP)
                        │
        ┌───────────────┴────────────────┐
        ▼                                ▼
 Broker<ReadOnly>                 venue order clients
 quotes, balances,                        │
 positions, orders         1. policy + approval must match the order
        │                  2. ledger claim: one intent, one request
        │                  3. ALLOW_REAL_ORDERS (false by default)*
        │                  4. exact host allowlist
        ▼                                ▼
   ReadRetry client                 NoRetry client
 (bounded, reads only)           (one request, never repeated)
        └───────────────┬────────────────┘
                        ▼
                 broker / exchange
```

\* The Hyperliquid adapter and the GRVT and Hyperliquid terminal servers use separate gates.
The flag applies only to those gates. Other order clients
do not need it, because their host allowlist has no live trading host.

- **Compile time.** `Broker<ReadOnly>` has no `place_order` or `cancel_order`. `WritePermit` and
  `ConfirmedIntent` cannot be built or cloned outside the crate. `Broker<WriteCapable>` cannot be
  obtained in 0.1, and its order methods return `WriteDisabled`.
- **`ALLOW_REAL_ORDERS=false` by default.** GRVT and Hyperliquid terminal servers accept only
  `1` after trimming whitespace. The Hyperliquid adapter's `HlFeatureGate::from_flag_values`
  accepts only `true` (case-insensitive) after trimming whitespace. Missing and other values
  keep the respective gate closed. Neither setting alone authorizes a live order.
- **One request per order.** Order requests are never retried. An unclear outcome is recorded as
  unknown and settled by reading the order back.
- **Unknown is not zero.** Contradictory or incomplete replies return `Observed::Unknown` with a
  reason, and money uses exact decimals.

### Hyperliquid can reach mainnet

Hyperliquid is the one venue whose order client can send live orders. That takes several explicit
opt-ins, including `allow_real_orders`, `allow_mainnet_live`, `allow_mainnet_signing`, an external
host opt-in, a builder configuration, and your own policy, approval and ledger. All are off or absent
by default. Keep these options off for read-only use.

## For AI agents

`McpServer::new` accepts only `Broker<ReadOnly>`. Passing a write-capable broker is a compile error.
Its tools cover quotes, balances, positions and order history, and none can place an order. The
separate GRVT and Hyperliquid terminal servers do have an order tool. It targets testnet, defaults to
a dry run, and should stay disconnected from read-only applications.

## Workspace

| Crate | Role |
|---|---|
| `quantus-connector` | Broker handle, venue adapters, order gate, MCP servers |
| `qb-http-client` | Read client with bounded retries, order client with none |
| `qb-types` | Money, time, deadlines, `Secret`, `Observed` |

```sh
cargo test --workspace --locked   # no network, no credentials
```

## Disclaimer

Quantus Connector is an independent software library. All product names, trademarks, and registered
trademarks are the property of their respective owners. This project is not affiliated with,
sponsored by, or endorsed by any broker, exchange, or trademark owner named here.

This library does not provide investment advice. You are responsible for your keys, your orders,
and each venue's API terms.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

See [third-party notices](THIRD_PARTY_NOTICES.md) for the SDK test vectors.
