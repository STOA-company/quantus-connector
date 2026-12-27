//! Upbit, Bithumb, and Korbit reads: balances, quotes, order lookups, and trade history.
use quantus_connector::{
    BithumbConfig, BithumbReadClient, KorbitConfig, KorbitReadClient, KrwBalanceSnapshot,
    KrwObserved, KrwOrderLookup, KrwVenue, UpbitConfig, UpbitReadClient,
};
use serde_json::{json, Value};

use crate::{
    krw_reconcile_tests::{creds, scope, wrap, VENUES},
    support::{clock, deadline, run, with, Boxed, Mock, TestResult, Violations},
};

/// The three read clients on one loopback origin.
struct Clients {
    upbit: UpbitReadClient,
    bithumb: BithumbReadClient,
    korbit: KorbitReadClient,
}

impl Clients {
    fn new(origin: &str) -> Boxed<Self> {
        Ok(Self {
            upbit: UpbitReadClient::new(UpbitConfig::new(origin, creds()))?,
            bithumb: BithumbReadClient::new(BithumbConfig::new(origin, creds()))?,
            korbit: KorbitReadClient::new(KorbitConfig::new(origin, creds()))?,
        })
    }
}

/// Calls one method with the same arguments on whichever client serves `$venue`.
macro_rules! on_venue {
    ($clients:expr, $venue:expr, $method:ident ( $($arg:expr),* )) => {
        match $venue {
            KrwVenue::Upbit => $clients.upbit.$method($($arg),*).await?,
            KrwVenue::Bithumb => $clients.bithumb.$method($($arg),*).await?,
            KrwVenue::Korbit => $clients.korbit.$method($($arg),*).await?,
        }
    };
}

pub async fn read_balances(
    venue: KrwVenue,
    origin: &str,
) -> Boxed<KrwObserved<KrwBalanceSnapshot>> {
    let clients = Clients::new(origin)?;
    Ok(on_venue!(
        clients,
        venue,
        fetch_balances(&scope(venue), &clock()?, deadline()?)
    ))
}

#[test]
fn balances_refuse_duplicate_missing_malformed_and_negative_rows() -> TestResult {
    let v1 = json!({"currency":"BTC","balance":"1","locked":"0"});
    let korbit = json!({"currency":"btc","available":"1","tradeInUse":"0.5","withdrawalInUse":"0"});
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let (row, free, locked) = if venue == KrwVenue::Korbit {
                (&korbit, "available", "tradeInUse")
            } else {
                (&v1, "balance", "locked")
            };
            let zero = with(row, free, Some(json!("0")));
            let cases = [
                ("control", json!([row]), true),
                ("empty account", json!([]), true),
                ("null", Value::Null, false),
                ("duplicate", json!([row, row]), false),
                ("zero twin", json!([zero, row]), false),
                ("free missing", json!([with(row, free, None)]), false),
                (
                    "free malformed",
                    json!([with(row, free, Some(json!("1,000")))]),
                    false,
                ),
                (
                    "free negative",
                    json!([with(row, free, Some(json!("-1")))]),
                    false,
                ),
                (
                    "locked malformed",
                    json!([with(row, locked, Some(json!("n/a")))]),
                    false,
                ),
                (
                    "locked negative",
                    json!([with(row, locked, Some(json!("-1")))]),
                    false,
                ),
            ];
            for (label, rows, trusted) in cases {
                let srv = Mock::ok(vec![wrap(venue, rows)])?;
                let out = read_balances(venue, &srv.origin).await?;
                bad.check(
                    format!("{venue:?} {label}: {out:?}"),
                    matches!(out, KrwObserved::Known(_)) == trusted,
                );
            }
        }
        // One negative lock must not be hidden by a larger positive one.
        let hidden = with(&korbit, "withdrawalInUse", Some(json!("-0.2")));
        let srv = Mock::ok(vec![wrap(KrwVenue::Korbit, json!([hidden]))])?;
        let clients = Clients::new(&srv.origin)?;
        let sc = scope(KrwVenue::Korbit);
        let out = clients
            .korbit
            .fetch_balances(&sc, &clock()?, deadline()?)
            .await?;
        bad.krw_refused("Korbit offsetting locks", &out);
        bad.finish()
    })
}

/// Another coin's price must never be returned under the requested symbol.
#[test]
fn ticker_for_another_coin_is_refused() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            for (own, trusted) in [(true, true), (false, false)] {
                let row = match (venue == KrwVenue::Korbit, own) {
                    (true, true) => json!({"symbol":"btc_krw","close":"100"}),
                    (true, false) => json!({"symbol":"eth_krw","close":"100"}),
                    (false, true) => json!({"market":"KRW-BTC","trade_price":100}),
                    (false, false) => json!({"market":"KRW-ETH","trade_price":100}),
                };
                let srv = Mock::ok(vec![wrap(venue, json!([row]))])?;
                let clients = Clients::new(&srv.origin)?;
                let out = on_venue!(
                    clients,
                    venue,
                    fetch_ticker(&scope(venue), "BTC/KRW", &clock()?, deadline()?)
                );
                bad.check(
                    format!("{venue:?} own={own}"),
                    matches!(out, KrwObserved::Known(_)) == trusted,
                );
            }
        }
        bad.finish()
    })
}

#[test]
fn v1_order_book_and_korbit_book_refuse_wrong_market_or_missing_side() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        let level = json!({"bid_price":1,"bid_size":1,"ask_price":2,"ask_size":1});
        let negative = with(&level, "ask_price", Some(json!(-2)));
        for (market, unit, trusted) in [
            ("KRW-BTC", &level, true),
            ("KRW-ETH", &level, false),
            ("KRW-BTC", &negative, false),
        ] {
            let srv = Mock::ok(vec![json!([{"market":market,"orderbook_units":[unit]}])])?;
            let out = Clients::new(&srv.origin)?
                .upbit
                .fetch_order_book(
                    &scope(KrwVenue::Upbit),
                    "BTC/KRW",
                    5,
                    &clock()?,
                    deadline()?,
                )
                .await?;
            bad.check(
                format!("{market} {unit}"),
                matches!(out, KrwObserved::Known(_)) == trusted,
            );
        }
        let side = json!([{"price":"1","qty":"1"}]);
        for (label, data, trusted) in [
            ("both sides", json!({"bids":side,"asks":side}), true),
            ("empty side", json!({"bids":side,"asks":[]}), true),
            ("missing side", json!({"bids":side}), false),
            ("null side", json!({"bids":side,"asks":null}), false),
        ] {
            let srv = Mock::ok(vec![wrap(KrwVenue::Korbit, data)])?;
            let out = Clients::new(&srv.origin)?
                .korbit
                .fetch_order_book(&scope(KrwVenue::Korbit), "BTC/KRW", &clock()?, deadline()?)
                .await?;
            bad.check(
                format!("korbit {label}"),
                matches!(out, KrwObserved::Known(_)) == trusted,
            );
        }
        bad.finish()
    })
}

#[test]
fn order_lookup_refuses_an_order_it_did_not_ask_for() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let (id_key, cid_key, order) = if venue == KrwVenue::Korbit {
                let order = json!({"orderId":"ord-1","clientOrderId":"cid-1","symbol":"btc_krw",
                    "side":"buy","orderType":"limit","qty":"1","filledQty":"0","status":"open"});
                ("orderId", "clientOrderId", order)
            } else {
                let cid_key = if venue == KrwVenue::Upbit {
                    "identifier"
                } else {
                    "client_order_id"
                };
                let order = json!({"uuid":"ord-1","market":"KRW-BTC","side":"bid",
                    "ord_type":"limit","price":"1","volume":"1","executed_volume":"0",
                    "remaining_volume":"1","state":"wait"});
                ("uuid", cid_key, with(&order, cid_key, Some(json!("cid-1"))))
            };
            let by_id = KrwOrderLookup::by_order_id("BTC/KRW", "ord-1");
            let by_cid = KrwOrderLookup::by_client_order_id("BTC/KRW", "cid-1");
            for (label, lookup, reply, trusted) in [
                ("id", &by_id, order.clone(), true),
                ("cid", &by_cid, order.clone(), true),
                (
                    "other id",
                    &by_id,
                    with(&order, id_key, Some(json!("ord-2"))),
                    false,
                ),
                ("no id", &by_id, with(&order, id_key, None), false),
                (
                    "other cid",
                    &by_cid,
                    with(&order, cid_key, Some(json!("cid-2"))),
                    false,
                ),
            ] {
                let srv = Mock::ok(vec![wrap(venue, reply)])?;
                let clients = Clients::new(&srv.origin)?;
                let out = on_venue!(
                    clients,
                    venue,
                    fetch_order(&scope(venue), lookup, &clock()?, deadline()?)
                );
                bad.check(
                    format!("{venue:?} {label}"),
                    matches!(out, KrwObserved::Known(_)) == trusted,
                );
            }
        }
        bad.finish()
    })
}

/// An unreadable fill used to be dropped or zeroed, so a partial history looked complete.
#[test]
fn trade_history_is_complete_or_unknown() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            for (volume, trusted) in [("0.4", true), ("oops", false), ("-0.4", false)] {
                let order = json!({"uuid":"ord-1","market":"KRW-BTC","side":"bid",
                    "ord_type":"limit","price":"1","volume":"1","executed_volume":"1",
                    "remaining_volume":"0","state":"done",
                    "trades":[{"uuid":"t1","price":"1","volume":volume}]});
                let replies = match venue {
                    KrwVenue::Upbit => vec![json!([order])],
                    KrwVenue::Bithumb => vec![
                        json!({"data":[{"order_id":"ord-1","market":"KRW-BTC"}]}),
                        order,
                    ],
                    KrwVenue::Korbit => vec![wrap(
                        venue,
                        json!([{"tradeId":1,"orderId":2,"symbol":"btc_krw","side":"buy",
                            "price":"1","qty":volume}]),
                    )],
                };
                let srv = Mock::ok(replies)?;
                let clients = Clients::new(&srv.origin)?;
                let out = on_venue!(
                    clients,
                    venue,
                    fetch_my_trades(
                        &scope(venue),
                        Some("BTC/KRW"),
                        None,
                        None,
                        &clock()?,
                        deadline()?
                    )
                );
                bad.check(
                    format!("{venue:?} volume={volume}: {out:?}"),
                    matches!(out, KrwObserved::Known(_)) == trusted,
                );
            }
        }
        bad.finish()
    })
}

#[test]
fn bithumb_history_refuses_missing_ids_and_other_markets() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for row in [
            json!({"market":"KRW-BTC"}),
            json!({"order_id":"ord-1","market":"KRW-ETH"}),
        ] {
            let srv = Mock::ok(vec![json!({"data":[row]})])?;
            let sc = scope(KrwVenue::Bithumb);
            let out = Clients::new(&srv.origin)?
                .bithumb
                .fetch_my_trades(&sc, Some("BTC/KRW"), None, None, &clock()?, deadline()?)
                .await?;
            bad.krw_refused(format!("{row}"), &out);
        }
        bad.finish()
    })
}
