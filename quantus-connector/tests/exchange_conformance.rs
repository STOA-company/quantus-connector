//! Offline contracts for private reads and guarded submissions.
//! Only synthetic credentials and loopback origins are used. ALLOW_REAL_ORDERS=false
//! is an environment safeguard. These clients enforce their own policy snapshots.

#[path = "common/pg_faithful_ledger.rs"]
pub mod ledger;

use std::{future::Future, io, net::TcpListener, time::Duration};

use ledger::PgFaithfulTestLedger;
use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Observed, Secret,
};
use quantus_connector::{
    self as qc, ApprovalRecord, Broker, BrokerConfig, IntentKey, KrwErrorKind, KrwObserved,
    LedgerState, Market, Mode, OrderSide, PolicySnapshot, Product, ReadOnly, Scope, Venue,
};
use rust_decimal::Decimal;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type Reply = (u16, &'static str);
const WAIT: Duration = Duration::from_secs(5);
const ACCOUNT: &str = "fixture";
const PAIR: &str = "BTC/USDT";

fn run(test: impl Future<Output = Result>) -> Result {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(Box::pin(test))
}

fn instant(offset: i64) -> Result<UtcInstant> {
    Ok(UtcInstant::from_unix_timestamp(1_780_000_000 + offset)?)
}

fn deadline() -> Result<Deadline> {
    Deadline::after(WAIT).ok_or_else(|| "deadline overflow".into())
}

fn synthetic() -> Secret<String> {
    Secret::new("offline-fixture".to_owned())
}

// Keep the listening socket open between calls. With Connection: close, even
// an unexpected second connection that sent no complete request is observable.
struct Loopback {
    listener: TcpListener,
    origin: String,
    expected_id: Option<String>,
    replies: tokio::task::JoinSet<io::Result<()>>,
}

impl Loopback {
    fn bind() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            origin: format!("http://{}", listener.local_addr()?),
            listener,
            expected_id: None,
            replies: tokio::task::JoinSet::new(),
        })
    }

    fn serve(&mut self, route: &'static str, replies: Vec<Reply>) -> Result {
        let listener = tokio::net::TcpListener::from_std(self.listener.try_clone()?)?;
        let expected_id = self.expected_id.take();
        self.replies.spawn(async move {
            for (status, body) in replies {
                let (stream, _) = listener.accept().await?;
                respond(stream, route, expected_id.as_deref(), status, body).await?;
            }
            Ok(())
        });
        Ok(())
    }

    fn assert_idle(&self) {
        assert_eq!(
            self.listener.accept().err().map(|e| e.kind()),
            Some(io::ErrorKind::WouldBlock)
        );
    }

    async fn finish(&mut self) -> Result {
        let task = tokio::time::timeout(WAIT, self.replies.join_next()).await?;
        let response = task.ok_or("missing server")??;
        response?;
        self.assert_idle();
        Ok(())
    }
}

async fn respond(
    stream: tokio::net::TcpStream,
    route: &str,
    expected_id: Option<&str>,
    status: u16,
    body: &str,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request = String::new();
    reader.read_line(&mut request).await?;
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default();
    assert_eq!(format!("{method} {path}"), route);

    let mut length = 0;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().map_err(io::Error::other)?;
            }
        }
    }
    let mut payload = vec![0; length];
    reader.read_exact(&mut payload).await?;
    if let Some(id) = expected_id {
        // Signed orders may carry the identifier in the query or in the body.
        assert!(request.contains(id) || String::from_utf8_lossy(&payload).contains(id));
    }
    let response = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    reader.get_mut().write_all(response.as_bytes()).await
}

fn scope(venue: Venue, mode: Mode) -> Scope {
    Scope {
        venue,
        mode,
        product: Product::Spot,
        market: Market::Crypto,
        account_ref: ACCOUNT.into(),
        request_id: "offline".into(),
    }
}

fn check_balance(entries: &[qc::AssetBalance], currency: &str) -> Result {
    let [entry] = entries else {
        return Err("expected one asset".into());
    };
    assert_eq!(entry.asset, Currency::new(currency)?);
    assert_eq!(entry.free.amount(), "7");
    assert_eq!(entry.locked.amount(), "2");
    Ok(())
}

async fn check_balances(
    server: &mut Loopback,
    broker: &Broker<ReadOnly>,
    sc: &Scope,
    route: &'static str,
    [valid, empty, missing]: [&'static str; 3],
) -> Result {
    server.serve(
        route,
        vec![(200, valid), (200, empty), (200, missing), (200, "{")],
    )?;
    let clock = FixedClock(instant(0)?);
    let Observed::Known(snapshot) = broker.balances(sc, &clock, deadline()?).await? else {
        return Err("expected balances".into());
    };
    check_balance(&snapshot.entries, "USDT")?;
    assert!(
        matches!(broker.balances(sc, &clock, deadline()?).await?, Observed::Known(b) if b.entries.is_empty())
    );
    for _ in 0..2 {
        assert!(matches!(
            broker.balances(sc, &clock, deadline()?).await?,
            Observed::Unknown { .. }
        ));
    }
    server.finish().await
}

async fn check_read_errors(
    server: &mut Loopback,
    broker: &Broker<ReadOnly>,
    sc: &Scope,
    route: &'static str,
    cases: [(Reply, &str); 3],
) -> Result {
    server.serve(route, cases.iter().map(|(reply, _)| *reply).collect())?;
    let clock = FixedClock(instant(0)?);
    for (_, expected) in cases {
        let Observed::Unknown { reason } = broker.balances(sc, &clock, deadline()?).await? else {
            return Err("error response became a known balance".into());
        };
        assert_eq!(reason, expected);
    }
    server.finish().await
}

fn intent(instrument: &str) -> IntentKey {
    IntentKey {
        round_id: "round".into(),
        account_id: ACCOUNT.into(),
        strategy_run_id: "run".into(),
        instrument_id: instrument.into(),
        side: OrderSide::Buy,
        leg_seq: 1,
    }
}

fn approval(key: &IntentKey, fingerprint: qc::PayloadFingerprint) -> Result<ApprovalRecord> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint,
        generation: 1,
        approval_ref: "fixture".into(),
        approved_at: instant(0)?,
    })
}

fn policy(sc: &Scope) -> Result<PolicySnapshot> {
    Ok(PolicySnapshot {
        account_id: ACCOUNT.into(),
        venue: sc.venue,
        market: sc.market,
        product: sc.product,
        mode: sc.mode,
        allow_orders: false,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("90000", Currency::new("USDT")?)?,
        expires_at: instant(60)?,
    })
}

fn ledger() -> Result<PgFaithfulTestLedger> {
    let db = PgFaithfulTestLedger::new();
    db.set_account_generation(ACCOUNT, 1)?;
    Ok(db)
}

// The clients have distinct guard and result types. Repeat each public call
// unchanged across policies, preclaimed intents and independent HTTP fixtures.
// Idempotency here is scoped to the same intent and payload fingerprint.
macro_rules! assert_submission {
    ($server:ident, $guard:ident, $db:ident, $submit:expr,
     $error:ident, $result:ident, $route:expr, $refusal:expr, $rejected:pat $(if $condition:expr)?) => {{
        let key = $guard.intent_key;
        let mut dry = $guard.policy.clone();
        dry.allow_orders = true;
        dry.dry_run = true;
        for (policy, reason) in [
            ($guard.policy, "policy_orders_disallowed"),
            (&dry, "policy_dry_run_active"),
        ] {
            $guard.policy = policy;
            assert_eq!($submit, Err(qc::$error::PolicyRejected { reason: reason.into() }));
            assert_eq!($db.claim_calls(), 0);
            $server.assert_idle();
        }

        let mut enabled = dry.clone();
        enabled.dry_run = false;
        $guard.policy = &enabled;
        let claim = qc::ClaimRequest {
            intent_key: key.clone(),
            fingerprint: $guard.approval.fingerprint.clone(),
            client_order_id: key.client_order_id(),
            requested_qty: qb_types::Qty::parse("1")?,
            order_currency: enabled.max_notional.currency().clone(),
            generation: enabled.generation,
            claimed_at: instant(0)?,
        };
        assert!(matches!(qc::OrderLedgerPort::claim_sending(&$db, &claim).await?,
            qc::ClaimDecision::Claimed { .. }));
        let qc::$result::AlreadyRecorded { record } = $submit? else {
            return Err("dispatched an in-flight intent".into());
        };
        assert_eq!(record.client_order_id, key.client_order_id());
        assert!(matches!(record.state, LedgerState::Sending));
        assert_eq!($db.claim_calls(), 2);
        $server.assert_idle();

        for reply in [$refusal, (503, "{}")] {
            let $db = ledger()?;
            $server.expected_id = Some(key.client_order_id());
            $server.serve($route, vec![reply])?;
            let qc::$result::Dispatched { outcome, record: Some(stored), .. } = $submit? else {
                return Err("missing first dispatch record".into());
            };
            $server.finish().await?;
            assert_eq!($db.claim_calls(), 1);
            assert_eq!(stored.client_order_id, key.client_order_id());
            if reply.0 == 503 {
                assert!(matches!(stored.state, LedgerState::Unknown { .. }));
                assert_eq!($db.unresolved_unknown_count(ACCOUNT), 1);
            } else {
                assert!(matches!(outcome, $rejected $(if $condition)?));
                assert!(matches!(stored.state, LedgerState::Rejected { .. }));
            }
            let qc::$result::AlreadyRecorded { record } = $submit? else {
                return Err("replayed order was dispatched".into());
            };
            assert_eq!($db.claim_calls(), 2);
            assert_eq!(record, stored);
            assert_eq!($db.record_for(key).as_ref(), Some(record.as_ref()));
            $server.assert_idle();
        }
        Ok(())
    }};
}

// Both KRW clients expose the same methods with distinct config and client types.
macro_rules! krw_tests {
    ($venue:ident, $config:ident, $read:ident, $write:ident) => {
        fn config(server: &Loopback) -> qc::$config {
            qc::$config::new(&server.origin, qc::KrwCredentials::new(synthetic(), synthetic()))
        }

        fn spot() -> qc::KrwScope {
            qc::KrwScope::spot(qc::KrwVenue::$venue, ACCOUNT, Mode::Demo, "offline")
        }

        #[test]
        fn balances() -> Result {
            run(async {
                let mut server = Loopback::bind()?;
                server.serve("GET /v1/accounts", vec![
                    (200, r#"[{"currency":"KRW","balance":"7","locked":"2"}]"#),
                    (200, "[]"),
                    (200, r#"[{"currency":"KRW","balance":"7"}]"#),
                    (200, "["),
                ])?;
                let client = qc::$read::new(config(&server))?;
                let clock = FixedClock(instant(0)?);
                let sc = spot();
                let KrwObserved::Known(b) = client.fetch_balances(&sc, &clock, deadline()?).await? else {
                    return Err("expected KRW balance".into());
                };
                check_balance(&b.entries, "KRW")?;
                assert!(matches!(client.fetch_balances(&sc, &clock, deadline()?).await?,
                    KrwObserved::Known(b) if b.entries.is_empty()));
                for _ in 0..2 {
                    assert!(matches!(client.fetch_balances(&sc, &clock, deadline()?).await?,
                        KrwObserved::Unknown { .. }));
                }
                server.finish().await
            })
        }

        #[test]
        fn open_orders() -> Result {
            run(async {
                let mut server = Loopback::bind()?;
                server.serve(ORDERS, vec![(200, VALID), (200, EMPTY), (200, INCOMPLETE), (200, "{")])?;
                let client = qc::$read::new(config(&server))?;
                let clock = FixedClock(instant(0)?);
                let sc = spot();
                let symbol = Some("BTC/KRW");
                let KrwObserved::Known(rows) = client.fetch_open_orders(&sc, symbol, &clock, deadline()?).await? else {
                    return Err("expected open orders".into());
                };
                assert_eq!(rows.len(), 1);
                let order = rows.first().ok_or("missing order")?;
                assert_eq!(order.id, "sample");
                assert_eq!(order.remaining, Some(Decimal::ONE));
                assert!(matches!(client.fetch_open_orders(&sc, symbol, &clock, deadline()?).await?,
                    KrwObserved::Known(rows) if rows.is_empty()));
                for _ in 0..2 {
                    assert!(matches!(client.fetch_open_orders(&sc, symbol, &clock, deadline()?).await?,
                        KrwObserved::Unknown { .. }));
                }
                server.finish().await
            })
        }

        #[test]
        fn read_errors() -> Result {
            run(async {
                let mut server = Loopback::bind()?;
                server.serve("GET /v1/accounts", vec![
                    (401, r#"{"error":{"name":"invalid_jwt","message":"invalid"}}"#),
                    (429, r#"{"error":{"name":"too_many_requests","message":"slow down"}}"#),
                    (503, "{}"),
                ])?;
                let client = qc::$read::new(config(&server))?;
                let clock = FixedClock(instant(0)?);
                for (status, kind) in [(401, KrwErrorKind::Authentication), (429, KrwErrorKind::RateLimited), (503, KrwErrorKind::Unknown)] {
                    let KrwObserved::Unknown { error } = client.fetch_balances(&spot(), &clock, deadline()?).await? else {
                        return Err("expected a failed account read".into());
                    };
                    assert_eq!(error.status, Some(status));
                    assert_eq!(error.kind, kind);
                }
                server.finish().await
            })
        }

        #[test]
        fn order_gates_and_replay() -> Result {
            run(async {
                let mut server = Loopback::bind()?;
                let client = qc::$write::new(config(&server))?;
                let clock = FixedClock(instant(0)?);
                let db = ledger()?;
                let sc = spot();
                let key = intent("BTC/KRW");
                let request = qc::KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, Decimal::ONE, Decimal::from(50000));
                let app = approval(&key, qc::krw_order_fingerprint(&sc, &key, &request)?)?;
                let pol = qc::KrwPolicySnapshot {
                    account_id: ACCOUNT.into(), venue: sc.venue, market: sc.market, product: sc.product,
                    mode: sc.mode, allow_orders: false, dry_run: false, revoked: false, generation: 1,
                    max_notional: Money::parse("90000", Currency::new("KRW")?)?, expires_at: instant(60)?,
                };
                let mut guard = qc::KrwWriteGuard { scope: &sc, intent_key: &key, approval: &app, policy: &pol };
                assert_submission!(
                    server, guard, db,
                    client.submit_order(&guard, &request, &db, &clock, deadline()?).await,
                    KrwOrderError, KrwOrderSubmitOutcome,
                    SUBMIT,
                    (400, r#"{"error":{"name":"insufficient_funds_bid","message":"insufficient"}}"#),
                    qc::KrwOrderDispatchOutcome::Rejected { error_kind: KrwErrorKind::InsufficientBalance, .. }
                )
            })
        }
    };
}

mod upbit {
    use super::*;
    const ORDERS: &str = "GET /v1/orders";
    const SUBMIT: &str = "POST /v1/orders";
    const VALID: &str = r#"[{"uuid":"sample","market":"KRW-BTC","side":"bid","ord_type":"limit","price":"50000","volume":"1","executed_volume":"0","remaining_volume":"1","state":"wait"}]"#;
    const EMPTY: &str = "[]";
    const INCOMPLETE: &str = r#"[{"market":"KRW-BTC"}]"#;
    krw_tests!(Upbit, UpbitConfig, UpbitReadClient, UpbitOrderClient);
}

mod bithumb {
    use super::*;
    const ORDERS: &str = "GET /v2/orders/pending";
    const SUBMIT: &str = "POST /v2/orders";
    const VALID: &str = r#"{"data":[{"order_id":"sample","market":"KRW-BTC","side":"bid","order_type":"limit","price":"50000","volume":"1","executed_volume":"0","remaining_volume":"1","state":"wait"}]}"#;
    const EMPTY: &str = r#"{"data":[]}"#;
    const INCOMPLETE: &str = r#"{"data":[{"market":"KRW-BTC"}]}"#;
    krw_tests!(
        Bithumb,
        BithumbConfig,
        BithumbReadClient,
        BithumbOrderClient
    );
}

mod binance {
    use super::*;

    const BALANCES: &str = "GET /api/v3/account";

    fn config(server: &Loopback) -> qc::BinanceConfig {
        qc::BinanceConfig::new(qc::BinanceCredentials::new(synthetic(), synthetic()))
            .with_spot_base_url(&server.origin)
    }

    fn reads(server: &Loopback) -> Result<(Broker<ReadOnly>, Scope)> {
        let broker = Broker::read_only(BrokerConfig::new().with_binance(config(server)))?;
        Ok((broker, scope(Venue::Binance, Mode::Paper)))
    }

    #[test]
    fn balances() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            check_balances(
                &mut server,
                &broker,
                &sc,
                BALANCES,
                [
                    r#"{"balances":[{"asset":"USDT","free":"7","locked":"2"}]}"#,
                    r#"{"balances":[]}"#,
                    r#"{"balances":[{"asset":"USDT","free":"7"}]}"#,
                ],
            )
            .await
        })
    }

    #[test]
    fn read_errors() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            check_read_errors(
                &mut server,
                &broker,
                &sc,
                BALANCES,
                [
                    (
                        (401, r#"{"code":-2015,"msg":"invalid"}"#),
                        "binance_http_401_code_-2015_auth_rejected",
                    ),
                    ((429, r#"{"code":-1003}"#), "binance_http_status_429"),
                    ((503, "{}"), "binance_http_status_503"),
                ],
            )
            .await
        })
    }

    #[test]
    fn open_orders() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            let clock = FixedClock(instant(0)?);
            server.serve("GET /api/v3/openOrders", vec![
                (200, r#"[{"symbol":"BTCUSDT","orderId":42,"side":"BUY","type":"LIMIT","status":"NEW","price":"50000","origQty":"1","executedQty":"0"}]"#),
                (200, r#"[]"#),
                (200, r#"[{"symbol":"BTCUSDT","orderId":42}]"#),
                (200, "{"),
            ])?;
            let Observed::Known(rows) = broker
                .binance_open_orders(&sc, Some(PAIR), &clock, deadline()?)
                .await?
            else {
                return Err("expected open orders".into());
            };
            assert_eq!(rows.len(), 1);
            let order = rows.first().ok_or("missing order")?;
            assert_eq!(order.order_id, "42");
            assert_eq!(order.orig_qty.value(), "1");
            assert!(
                matches!(broker.binance_open_orders(&sc, Some(PAIR), &clock, deadline()?).await?, Observed::Known(rows) if rows.is_empty())
            );
            for _ in 0..2 {
                assert!(matches!(
                    broker
                        .binance_open_orders(&sc, Some(PAIR), &clock, deadline()?)
                        .await?,
                    Observed::Unknown { .. }
                ));
            }
            server.finish().await
        })
    }

    #[test]
    fn order_gates_and_replay() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let clock = FixedClock(instant(0)?);
            let db = ledger()?;
            let sc = scope(Venue::Binance, Mode::Paper);
            let key = intent(PAIR);
            let request = qc::BinanceNewOrderRequest::spot_limit(
                PAIR,
                OrderSide::Buy,
                Decimal::ONE,
                Decimal::from(50000),
            );
            let app = approval(&key, qc::binance_order_fingerprint(&sc, &request)?)?;
            let pol = policy(&sc)?;
            let mut guard = qc::BinanceWriteGuard {
                scope: &sc,
                intent_key: &key,
                approval: &app,
                policy: &pol,
            };
            let client = qc::BinanceOrderClient::new(config(&server))?;
            assert!(client.is_dry_run());
            assert_eq!(
                client
                    .submit_order(&guard, &request, &db, &clock, deadline()?)
                    .await,
                Err(qc::BinanceOrderError::PolicyRejected {
                    reason: "binance_dry_run_active".into()
                })
            );
            assert_eq!(db.claim_calls(), 0);
            server.assert_idle();
            let client = qc::BinanceOrderClient::new(config(&server).with_dry_run(false))?;
            assert_submission!(
                server,
                guard,
                db,
                client
                    .submit_order(&guard, &request, &db, &clock, deadline()?)
                    .await,
                BinanceOrderError,
                BinanceOrderSubmitOutcome,
                "POST /api/v3/order",
                (400, r#"{"code":-2010,"msg":"Insufficient balance"}"#),
                qc::BinanceOrderDispatchOutcome::Rejected {
                    code: -2010,
                    error_kind: qc::BinanceErrorKind::InsufficientBalance,
                    ..
                }
            )
        })
    }
}

mod bybit {
    use super::*;

    const BALANCES: &str = "GET /v5/account/wallet-balance";

    fn config(server: &Loopback) -> qc::BybitConfig {
        qc::BybitConfig::new(
            &server.origin,
            qc::BybitCredentials::new(synthetic(), synthetic()),
        )
        .with_referer("FIXTURE")
    }

    fn reads(server: &Loopback) -> Result<(Broker<ReadOnly>, Scope)> {
        let broker = Broker::read_only(BrokerConfig::new().with_bybit(config(server)))?;
        Ok((broker, scope(Venue::Bybit, Mode::Demo)))
    }

    #[test]
    fn balances() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            check_balances(&mut server, &broker, &sc, BALANCES, [
                r#"{"retCode":0,"result":{"list":[{"coin":[{"coin":"USDT","walletBalance":"9","locked":"2"}]}]}}"#,
                r#"{"retCode":0,"result":{"list":[]}}"#,
                r#"{"retCode":0,"result":{"list":[{"coin":[{"coin":"USDT","locked":"2"}]}]}}"#,
            ]).await
        })
    }

    #[test]
    fn read_errors() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            check_read_errors(
                &mut server,
                &broker,
                &sc,
                BALANCES,
                [
                    (
                        (401, r#"{"retCode":10004,"retMsg":"invalid"}"#),
                        "bybit_http_401_ret_10004_auth_rejected",
                    ),
                    (
                        (429, r#"{"retCode":10006}"#),
                        "bybit_http_429_ret_10006_rate_limited",
                    ),
                    ((503, "{}"), "bybit_http_status_503"),
                ],
            )
            .await
        })
    }

    #[test]
    fn open_orders() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            let clock = FixedClock(instant(0)?);
            server.serve("GET /v5/order/realtime", vec![
                (200, r#"{"retCode":0,"result":{"list":[{"orderId":"42","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"New","qty":"1","cumExecQty":"0","price":"50000"}]}}"#),
                (200, r#"{"retCode":0,"result":{"list":[]}}"#),
                (200, r#"{"retCode":0,"result":{"list":[{"orderId":"42","symbol":"BTCUSDT"}]}}"#),
                (200, "{"),
            ])?;
            let Observed::Known(rows) = broker
                .bybit_open_orders(&sc, Some(PAIR), &clock, deadline()?)
                .await?
            else {
                return Err("expected open orders".into());
            };
            assert_eq!(rows.len(), 1);
            let order = rows.first().ok_or("missing order")?;
            assert_eq!(order.order_id, "42");
            assert_eq!(order.qty.value(), "1");
            assert!(
                matches!(broker.bybit_open_orders(&sc, Some(PAIR), &clock, deadline()?).await?, Observed::Known(rows) if rows.is_empty())
            );
            for _ in 0..2 {
                assert!(matches!(
                    broker
                        .bybit_open_orders(&sc, Some(PAIR), &clock, deadline()?)
                        .await?,
                    Observed::Unknown { .. }
                ));
            }
            server.finish().await
        })
    }

    #[test]
    fn order_gates_and_replay() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let clock = FixedClock(instant(0)?);
            let db = ledger()?;
            let sc = scope(Venue::Bybit, Mode::Demo);
            let key = intent(PAIR);
            let request = qc::BybitNewOrderRequest::limit(
                PAIR,
                OrderSide::Buy,
                Decimal::ONE,
                Decimal::from(50000),
            );
            let app = approval(&key, qc::bybit_order_fingerprint(&sc, &request)?)?;
            let pol = policy(&sc)?;
            let mut guard = qc::BybitWriteGuard {
                scope: &sc,
                intent_key: &key,
                approval: &app,
                policy: &pol,
            };

            let client = qc::BybitOrderClient::new(config(&server))?;
            assert_submission!(
                server,
                guard,
                db,
                client
                    .submit_order(&guard, &request, &db, &clock, deadline()?)
                    .await,
                BybitOrderError,
                BybitOrderSubmitOutcome,
                "POST /v5/order/create",
                (
                    200,
                    r#"{"retCode":110007,"retMsg":"Insufficient balance","result":{}}"#
                ),
                qc::BybitOrderDispatchOutcome::Rejected {
                    ret_code: 110007,
                    error_kind: qc::BybitErrorKind::InsufficientBalance,
                    ..
                }
            )
        })
    }
}

mod okx {
    use super::*;

    const BALANCES: &str = "GET /api/v5/account/balance";

    fn config(server: &Loopback) -> qc::OkxConfig {
        qc::OkxConfig::new(
            &server.origin,
            qc::OkxAuthProfile::ApiKey(qc::OkxApiKeyCredentials::new(
                synthetic(),
                synthetic(),
                synthetic(),
            )),
        )
    }

    fn reads(server: &Loopback) -> Result<(Broker<ReadOnly>, Scope)> {
        let broker = Broker::read_only(BrokerConfig::new().with_okx(config(server)))?;
        Ok((broker, scope(Venue::Okx, Mode::Paper)))
    }

    #[test]
    fn balances() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            check_balances(&mut server, &broker, &sc, BALANCES, [
                r#"{"code":"0","data":[{"details":[{"ccy":"USDT","availBal":"7","frozenBal":"2"}]}]}"#,
                r#"{"code":"0","data":[{"details":[]}]}"#,
                r#"{"code":"0","data":[{"details":[{"ccy":"USDT","frozenBal":"2"}]}]}"#,
            ]).await?;
            // No account row is different from an account with empty details.
            server.serve(BALANCES, vec![(200, r#"{"code":"0","data":[]}"#)])?;
            let clock = FixedClock(instant(0)?);
            assert!(matches!(broker.balances(&sc, &clock, deadline()?).await?,
                Observed::Unknown {reason} if reason == "okx_balance_empty_data"));
            server.finish().await
        })
    }

    #[test]
    fn read_errors() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            check_read_errors(
                &mut server,
                &broker,
                &sc,
                BALANCES,
                [
                    ((401, r#"{"code":"50113"}"#), "okx_http_401_code_50113"),
                    ((429, r#"{"code":"50011"}"#), "okx_http_429_code_50011"),
                    ((503, "{}"), "okx_http_status_503"),
                ],
            )
            .await
        })
    }

    #[test]
    fn open_orders() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let (broker, sc) = reads(&server)?;
            let clock = FixedClock(instant(0)?);
            server.serve("GET /api/v5/trade/orders-pending", vec![
                (200, r#"{"code":"0","data":[{"ordId":"42","instId":"BTC-USDT","state":"live","sz":"1","accFillSz":"0"}]}"#),
                (200, r#"{"code":"0","data":[]}"#), // End the first cursor walk.
                (200, r#"{"code":"0","data":[]}"#),
                (200, r#"{"code":"0","data":[{"ordId":"42","instId":"BTC-USDT"}]}"#),
                (200, "{"),
            ])?;
            let Observed::Known(rows) = broker
                .okx_open_orders(&sc, Some("BTC-USDT"), &clock, deadline()?)
                .await?
            else {
                return Err("expected open orders".into());
            };
            assert_eq!(rows.len(), 1);
            let order = rows.first().ok_or("missing order")?;
            assert_eq!(order.ord_id, "42");
            assert_eq!(order.sz.value(), "1");
            assert!(
                matches!(broker.okx_open_orders(&sc, Some("BTC-USDT"), &clock, deadline()?).await?, Observed::Known(rows) if rows.is_empty())
            );
            for _ in 0..2 {
                assert!(matches!(
                    broker
                        .okx_open_orders(&sc, Some("BTC-USDT"), &clock, deadline()?)
                        .await?,
                    Observed::Unknown { .. }
                ));
            }
            server.finish().await
        })
    }

    #[test]
    fn order_gates_and_replay() -> Result {
        run(async {
            let mut server = Loopback::bind()?;
            let clock = FixedClock(instant(0)?);
            let db = ledger()?;
            let mut sc = scope(Venue::Okx, Mode::Paper);
            // A paper swap needs no spot account configuration lookup.
            sc.product = Product::Linear;
            let key = intent("BTC-USDT-SWAP");
            let request = qc::OkxNewOrderRequest {
                inst_id: key.instrument_id.clone(),
                market_spec: qc::OkxOrderMarketSpec::Swap {
                    margin_mode: qc::OkxSwapMarginMode::Isolated,
                    reduce_only: false,
                    pos_side: Some(qc::OkxPosSide::Net),
                },
                side: OrderSide::Buy,
                order_type: qc::OkxOrderType::Limit,
                sz: Decimal::ONE,
                px: Some(Decimal::from(50000)),
                market_reference_px: None,
                cl_ord_id: None,
                attach_algo_ords: Vec::new(),
                caller_tag_override: None,
                rwa_spec: None,
            };
            let app = approval(&key, qc::okx_order_fingerprint(&sc, &request)?)?;
            let pol = policy(&sc)?;
            let mut guard = qc::OkxWriteGuard {
                scope: &sc,
                intent_key: &key,
                approval: &app,
                policy: &pol,
            };

            let client = qc::OkxOrderClient::new(
                config(&server).with_broker_code(qc::OkxBrokerCode::parse("FIXTURE")?),
            )?;
            assert_submission!(
                server, guard, db,
                client.submit_order(&guard, &request, None, &db, &clock, deadline()?).await,
                OkxOrderError, OkxOrderSubmitOutcome,
                "POST /api/v5/trade/order",
                (200, r#"{"code":"1","data":[{"sCode":"51008","sMsg":"Insufficient balance"}]}"#),
                qc::OkxOrderDispatchOutcome::Single(qc::OkxOrderRowOutcome::Rejected {ref s_code, ..}) if s_code == "51008"
            )
        })
    }
}
