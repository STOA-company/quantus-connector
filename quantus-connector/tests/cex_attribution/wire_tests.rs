//! Loopback order requests with attribution unset, set and invalid.
use std::collections::BTreeSet;

use quantus_connector::{
    binance_order_fingerprint, bitget_order_fingerprint, bybit_order_fingerprint,
    load_binance_broker_id, load_bitget_channel_api_code, load_bybit_referer_code, BinanceConfig,
    BinanceCredentials, BinanceNewOrderRequest, BinanceOrderClient, BinanceOrderError,
    BinanceOrderSubmitOutcome, BinanceWriteGuard, BitgetConfig, BitgetCredentials,
    BitgetNewOrderRequest, BitgetOrderClient, BitgetWriteGuard, BybitConfig, BybitCredentials,
    BybitNewOrderRequest, BybitOrderClient, BybitWriteGuard, Mode, OrderSide, Product, Venue,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    ledger::MemoryLedger,
    server::{MockServer, RawRequest},
    support::{block_on, deadline, symbol, synthetic, Order, TestError, TestResult},
};

const CODE: &str = "Test-Code_1";
const PRODUCTS: [Product; 2] = [Product::Spot, Product::Linear];

fn qty() -> Decimal {
    Decimal::new(1, 2)
}

fn price() -> Decimal {
    Decimal::from(50_000)
}

fn env(value: Option<&str>) -> impl FnMut(&str) -> Option<String> + '_ {
    move |_| value.map(str::to_owned)
}

/// `None` never touches the attribution API; `Some(value)` loads `value` from the environment.
type Attribution<'a> = Option<Option<&'a str>>;

fn submit_binance(
    origin: &str,
    product: Product,
    attribution: Attribution<'_>,
    client_id: Option<&str>,
    ledger: &MemoryLedger,
) -> Result<Result<BinanceOrderSubmitOutcome, BinanceOrderError>, TestError> {
    let order = Order::new(Venue::Binance, product, Mode::Paper)?;
    let creds = BinanceCredentials::new(synthetic("synth-key"), synthetic("synth-signing"));
    let mut client = BinanceOrderClient::new(
        BinanceConfig::new(creds)
            .with_dry_run(false)
            .with_spot_base_url(origin)
            .with_linear_base_url(origin),
    )?;
    if let Some(value) = attribution {
        client = client.with_attribution(load_binance_broker_id(env(value))?);
    }
    let mut request = match product {
        Product::Spot => {
            BinanceNewOrderRequest::spot_limit(symbol(product), OrderSide::Buy, qty(), price())
        }
        Product::Linear | Product::Future | Product::Option => {
            BinanceNewOrderRequest::linear_limit(symbol(product), OrderSide::Buy, qty(), price())
        }
    };
    if let Some(id) = client_id {
        request = request.with_client_order_id(id);
    }
    let approval = order.approval(binance_order_fingerprint(&order.scope, &request)?)?;
    let guard = BinanceWriteGuard {
        policy: &order.policy,
        approval: &approval,
        intent_key: &order.key,
        scope: &order.scope,
    };
    Ok(block_on(client.submit_order(
        &guard,
        &request,
        ledger,
        &order.clock,
        deadline()?,
    ))?)
}

fn send_binance(origin: &str, product: Product, attribution: Attribution<'_>) -> TestResult {
    let ledger = MemoryLedger::default();
    submit_binance(origin, product, attribution, None, &ledger)??;
    Ok(())
}

fn send_bybit(
    origin: &str,
    product: Product,
    attribution: Attribution<'_>,
    legacy: Option<&str>,
) -> TestResult {
    let order = Order::new(Venue::Bybit, product, Mode::Demo)?;
    let creds = BybitCredentials::new(synthetic("synth-key"), synthetic("synth-signing"));
    let mut config = BybitConfig::new(origin, creds);
    if let Some(value) = legacy {
        config = config.with_referer(value);
    }
    if let Some(value) = attribution {
        config = config.with_attribution(load_bybit_referer_code(env(value))?);
    }
    let client = BybitOrderClient::new(config)?;
    let request = BybitNewOrderRequest::limit(symbol(product), OrderSide::Buy, qty(), price());
    let approval = order.approval(bybit_order_fingerprint(&order.scope, &request)?)?;
    let guard = BybitWriteGuard {
        policy: &order.policy,
        approval: &approval,
        intent_key: &order.key,
        scope: &order.scope,
    };
    let ledger = MemoryLedger::default();
    block_on(client.submit_order(&guard, &request, &ledger, &order.clock, deadline()?))??;
    Ok(())
}

fn send_bitget(origin: &str, product: Product, attribution: Attribution<'_>) -> TestResult {
    let order = Order::new(Venue::Bitget, product, Mode::Demo)?;
    let creds = BitgetCredentials::new(
        synthetic("synth-key"),
        synthetic("synth-signing"),
        synthetic("synth-phrase"),
    );
    let mut config = BitgetConfig::new(origin, creds);
    if let Some(value) = attribution {
        config = config.with_attribution(load_bitget_channel_api_code(env(value))?);
    }
    let client = BitgetOrderClient::new(config)?;
    let request = BitgetNewOrderRequest::limit(symbol(product), OrderSide::Buy, qty(), price());
    let approval = order.approval(bitget_order_fingerprint(&order.scope, &request)?)?;
    let guard = BitgetWriteGuard {
        policy: &order.policy,
        approval: &approval,
        intent_key: &order.key,
        scope: &order.scope,
    };
    let ledger = MemoryLedger::default();
    block_on(client.submit_order(&guard, &request, &ledger, &order.clock, deadline()?))??;
    Ok(())
}

struct Captured {
    untouched: RawRequest,
    unset: RawRequest,
    empty: RawRequest,
    attributed: RawRequest,
}

/// Sends the same order four ways to one server, so only attribution can change the bytes.
fn capture(
    reply: &'static str,
    code: &str,
    send: impl Fn(&str, Attribution<'_>) -> TestResult,
) -> Result<Captured, TestError> {
    let server = MockServer::start(reply)?;
    for attribution in [None, Some(None), Some(Some("")), Some(Some(code))] {
        send(&server.origin, attribution)?;
    }
    for invalid in ["\u{00a0}Code", "코드", "a\r\nX-Other: 1", "a b"] {
        assert!(
            send(&server.origin, Some(Some(invalid))).is_err(),
            "{invalid:?}"
        );
    }
    let [untouched, unset, empty, attributed] = <[RawRequest; 4]>::try_from(server.finish()?)
        .map_err(|seen| format!("expected 4 requests, saw {}", seen.len()))?;
    Ok(Captured {
        untouched,
        unset,
        empty,
        attributed,
    })
}

fn assert_no_fee_field<'a>(keys: impl IntoIterator<Item = &'a str>) {
    for key in keys {
        let lower = key.to_ascii_lowercase();
        for word in ["fee", "commission", "surcharge", "markup", "rebate"] {
            assert!(!lower.contains(word), "{key}");
        }
    }
}

fn json_keys(request: &RawRequest) -> Result<BTreeSet<String>, TestError> {
    let body: Value = serde_json::from_str(&request.body)?;
    Ok(body
        .as_object()
        .ok_or("body is not an object")?
        .keys()
        .cloned()
        .collect())
}

fn assert_header_only_attribution(got: &Captured, names: &[&str]) -> TestResult {
    assert_eq!(got.unset, got.untouched);
    assert_eq!(got.empty, got.untouched);
    for name in names {
        assert_eq!(got.untouched.header(name), None);
        assert_eq!(got.attributed.header(name), Some(CODE));
    }
    // Removing the attribution headers leaves the unattributed bytes: no fee was added anywhere.
    assert_eq!(got.attributed.without_headers(names), got.untouched);
    assert_no_fee_field(json_keys(&got.attributed)?.iter().map(String::as_str));
    Ok(())
}

#[test]
fn bybit_order_gains_only_the_attribution_header() -> TestResult {
    for product in PRODUCTS {
        let got = capture(
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"1"}}"#,
            CODE,
            |origin, attribution| send_bybit(origin, product, attribution, None),
        )?;
        assert_eq!(got.untouched.target(), Some("/v5/order/create"));
        assert_header_only_attribution(&got, &["x-bapi-referer"])?;
    }
    Ok(())
}

#[test]
fn bybit_legacy_referer_is_independent_of_attribution() -> TestResult {
    for product in PRODUCTS {
        let got = capture(
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"1"}}"#,
            CODE,
            |origin, attribution| send_bybit(origin, product, attribution, Some("Legacy1")),
        )?;
        assert_eq!(got.unset.header("referer"), Some("Legacy1"));
        assert_eq!(got.unset.header("x-bapi-referer"), None);
        assert_eq!(got.attributed.header("referer"), Some("Legacy1"));
        assert_header_only_attribution(&got, &["x-bapi-referer"])?;
    }
    Ok(())
}

#[test]
fn bitget_order_gains_only_the_channel_header() -> TestResult {
    for product in PRODUCTS {
        let got = capture(
            r#"{"code":"00000","msg":"success","data":{"orderId":"1"}}"#,
            CODE,
            |origin, attribution| send_bitget(origin, product, attribution),
        )?;
        assert_header_only_attribution(&got, &["x-channel-api-code"])?;
    }
    Ok(())
}

fn query_pairs(request: &RawRequest) -> Result<Vec<(&str, &str)>, TestError> {
    let target = request.target().ok_or("missing target")?;
    let (_, query) = target.split_once('?').ok_or("missing query")?;
    Ok(query.split('&').filter_map(|p| p.split_once('=')).collect())
}

#[test]
fn binance_order_changes_only_the_client_order_id() -> TestResult {
    for product in PRODUCTS {
        let got = capture(r#"{"orderId":1}"#, "A", |origin, attribution| {
            send_binance(origin, product, attribution)
        })?;
        assert_eq!(got.unset, got.untouched);
        assert_eq!(got.empty, got.untouched);

        let derived = Order::new(Venue::Binance, product, Mode::Paper)?
            .key
            .client_order_id();
        assert_eq!(got.untouched.query("newClientOrderId"), Some(&*derived));
        let id = got
            .attributed
            .query("newClientOrderId")
            .ok_or("missing id")?;
        assert_eq!(id, format!("x-A-{derived}"));
        assert_eq!(id.len(), 36);

        // Same parameters in the same order; only the ID and the signature over it differ.
        let before = query_pairs(&got.untouched)?;
        let after = query_pairs(&got.attributed)?;
        assert_eq!(before.len(), after.len());
        for ((key, old), (new_key, new)) in before.iter().zip(&after) {
            assert_eq!(key, new_key);
            let changes = matches!(*key, "newClientOrderId" | "signature");
            assert_eq!(old != new, changes, "{key}");
        }
        assert_no_fee_field(after.iter().map(|(key, _)| *key));
        assert_eq!(
            got.attributed.head.split_once("\r\n").map(|(_, rest)| rest),
            got.untouched.head.split_once("\r\n").map(|(_, rest)| rest)
        );
        assert_eq!(got.attributed.body, got.untouched.body);
    }
    Ok(())
}

#[test]
fn binance_oversized_derived_id_is_rejected_before_claim_and_send() -> TestResult {
    for product in PRODUCTS {
        let server = MockServer::start(r#"{"orderId":1}"#)?;
        let ledger = MemoryLedger::default();
        let derived = Order::new(Venue::Binance, product, Mode::Paper)?
            .key
            .client_order_id();
        assert_eq!(format!("x-{CODE}-{derived}").len(), 46);
        let result = submit_binance(&server.origin, product, Some(Some(CODE)), None, &ledger)?;
        assert!(
            matches!(result, Err(BinanceOrderError::InvalidConfig { reason })
            if reason == "invalid_binance_attributed_client_order_id")
        );
        assert!(ledger.client_order_ids()?.is_empty());
        assert!(server.finish()?.is_empty());
    }
    Ok(())
}

#[test]
fn binance_caller_id_is_prefixed_or_rejected_before_claim_and_send() -> TestResult {
    let server = MockServer::start(r#"{"orderId":1}"#)?;
    let submit = |id: &str, ledger: &MemoryLedger| {
        let code = Some(Some(CODE));
        submit_binance(&server.origin, Product::Spot, code, Some(id), ledger)
    };

    let rejected = MemoryLedger::default();
    let result = submit(&"a".repeat(23), &rejected)?;
    assert!(
        matches!(&result, Err(BinanceOrderError::InvalidConfig { reason })
            if reason == "invalid_binance_attributed_client_order_id"),
        "{result:?}"
    );
    assert!(rejected.client_order_ids()?.is_empty());

    let accepted = MemoryLedger::default();
    submit("my-id", &accepted)??;
    let want = "x-Test-Code_1-my-id";
    assert_eq!(accepted.client_order_ids()?, [want]);

    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen.first().and_then(|r| r.query("newClientOrderId")),
        Some(want)
    );
    Ok(())
}

#[test]
fn binance_code_change_does_not_resend_a_claimed_order() -> TestResult {
    let server = MockServer::start(r#"{"orderId":1}"#)?;
    let ledger = MemoryLedger::default();
    let submit = |code| submit_binance(&server.origin, Product::Spot, Some(code), None, &ledger);

    submit(None)??;
    let first_ids = ledger.client_order_ids()?;
    let retried = submit(Some("A"))??;
    assert!(matches!(
        retried,
        BinanceOrderSubmitOutcome::AlreadyRecorded { .. }
    ));
    assert_eq!(ledger.client_order_ids()?, first_ids);
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
