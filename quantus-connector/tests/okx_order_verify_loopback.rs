//! Integration tests verifying `OkxOrderClient` blocks pre-send/policy violations with 0 TCP
//! connections on a real `http://127.0.0.1` loopback server and transmits verified wires.
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::{thread, time::Duration};

use qb_types::time::{Deadline, FixedClock, UtcInstant};
use qb_types::{Currency, Money, Secret};
use quantus_connector::*;
use rust_decimal::Decimal;
use serde_json::Value;
use time::OffsetDateTime;

type Res<T = ()> = Result<T, Box<dyn std::error::Error>>;
type CapReq = (String, Vec<(String, String)>, Vec<u8>);

const BROKER: &str = "W4APITEST";
const NOW_SECS: i64 = 1_763_769_600;

struct LoopbackServer {
    origin: String,
    stop: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<CapReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl LoopbackServer {
    fn start(replies: Vec<String>) -> Result<Self, std::io::Error> {
        let l = TcpListener::bind("127.0.0.1:0")?;
        let origin = format!("http://{}", l.local_addr()?);
        l.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let (sf, cf) = (Arc::clone(&stop), Arc::clone(&captured));
        let mut q = VecDeque::from(replies);
        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !sf.load(Ordering::Acquire) {
                match l.accept() {
                    Ok((mut s, _)) => {
                        s.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let req = read_req(&mut s)?;
                        cf.lock()
                            .map_err(|_| std::io::Error::other("lock"))?
                            .push(req);
                        if let Some(body) = q.pop_front() {
                            let raw = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                            drop(s.write_all(raw.as_bytes()));
                            drop(s.flush());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let (_tx, rx) = mpsc::channel::<()>();
                        let _ = rx.recv_timeout(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        });
        Ok(Self {
            origin,
            stop,
            captured,
            handle,
        })
    }

    fn finish(self) -> Res<Vec<CapReq>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "loopback panicked")??;
        let g = self.captured.lock().map_err(|_| "lock")?;
        Ok(g.clone())
    }
}

fn read_req(s: &mut TcpStream) -> Result<CapReq, std::io::Error> {
    let mut r = BufReader::new(s.try_clone()?);
    let (mut line, mut path, mut len, mut hdrs) =
        (String::new(), String::new(), 0_usize, Vec::new());
    while r.read_line(&mut line)? > 2 {
        if path.is_empty() {
            path = line.split_whitespace().nth(1).unwrap_or_default().into();
        } else if let Some((k, v)) = line.split_once(':') {
            let val = v.trim().to_owned();
            if k.eq_ignore_ascii_case("content-length") {
                len = val.parse().unwrap_or(0);
            }
            hdrs.push((k.trim().to_ascii_lowercase(), val));
        }
        line.clear();
    }
    let mut body = vec![0_u8; len];
    if len > 0 {
        r.read_exact(&mut body)?;
    }
    Ok((path, hdrs, body))
}

#[derive(Default)]
struct CountingLedger {
    claims: AtomicUsize,
    last: Mutex<Option<LedgerRecord>>,
}

impl OrderLedgerPort for CountingLedger {
    async fn claim_sending(&self, r: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        let id = u64::try_from(self.claims.fetch_add(1, Ordering::AcqRel) + 1)
            .map_err(|_| LedgerError::new("overflow"))?;
        if let Ok(mut g) = self.last.lock() {
            *g = Some(LedgerRecord {
                intent_key: r.intent_key.clone(),
                fingerprint: r.fingerprint.clone(),
                client_order_id: r.client_order_id.clone(),
                requested_qty: r.requested_qty.clone(),
                order_currency: r.order_currency.clone(),
                generation: r.generation,
                attempt_id: id,
                state: LedgerState::Sending,
                reconciled: None,
            });
        }
        Ok(ClaimDecision::Claimed { attempt_id: id })
    }
    async fn record_outcome(
        &self,
        _: &IntentKey,
        _: u64,
        _: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        let g = self.last.lock().map_err(|_| LedgerError::new("lock"))?;
        g.clone().ok_or_else(|| LedgerError::new("missing"))
    }
    async fn load_record(&self, _: &IntentKey) -> Result<Option<LedgerRecord>, LedgerError> {
        Ok(None)
    }
    async fn save_reconcile(
        &self,
        _: &IntentKey,
        _: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        Err(LedgerError::new("unused"))
    }
}

fn ts(secs: i64) -> Res<UtcInstant> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}
fn okx_client(origin: &str, code: Option<&str>) -> Res<OkxOrderClient> {
    let auth = OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
        Secret::new("synth-key".into()),
        Secret::new("synth-secret".into()),
        Secret::new("synth-pass".into()),
    ));
    let mut cfg = OkxConfig::new(origin, auth);
    if let Some(c) = code {
        cfg = cfg.with_broker_code(OkxBrokerCode::parse(c)?);
    }
    Ok(OkxOrderClient::new(cfg)?)
}
fn mk_scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Okx,
        account_ref: "acct-okx-01".into(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-loopback-verify".into(),
    }
}
fn mk_pol(sc: &Scope, venue: Venue) -> Res<PolicySnapshot> {
    Ok(PolicySnapshot {
        account_id: sc.account_ref.clone(),
        venue,
        market: sc.market,
        product: sc.product,
        mode: sc.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("200000", Currency::new("USDT")?)?,
        expires_at: ts(NOW_SECS + 600)?,
    })
}
fn mk_key(leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-01".into(),
        account_id: "acct-okx-01".into(),
        strategy_run_id: "strat-01".into(),
        instrument_id: "BTC-USDT-SWAP".into(),
        side: OrderSide::Buy,
        leg_seq,
    }
}
fn swap_req(cl_ord_id: &str) -> Res<OkxNewOrderRequest> {
    Ok(OkxNewOrderRequest {
        inst_id: "BTC-USDT-SWAP".into(),
        market_spec: OkxOrderMarketSpec::Swap {
            margin_mode: OkxSwapMarginMode::Isolated,
            reduce_only: false,
            pos_side: Some(OkxPosSide::Net),
        },
        side: OrderSide::Buy,
        order_type: OkxOrderType::Limit,
        sz: Decimal::from_str_exact("1")?,
        px: Some(Decimal::from_str_exact("40000")?),
        market_reference_px: None,
        cl_ord_id: Some(cl_ord_id.into()),
        attach_algo_ords: vec![OkxAttachAlgoOrder {
            tp_trigger_px: Some(Decimal::from_str_exact("41000")?),
            sl_trigger_px: None,
        }],
        caller_tag_override: None,
        rwa_spec: None,
    })
}
fn mk_app(key: &IntentKey, fp: PayloadFingerprint) -> Res<ApprovalRecord> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: fp,
        generation: 1,
        approval_ref: "approval-01".into(),
        approved_at: ts(NOW_SECS)?,
    })
}

struct Runner {
    rt: tokio::runtime::Runtime,
    ledger: CountingLedger,
    clk: FixedClock,
    dl: Deadline,
}

impl Runner {
    fn new() -> Res<Self> {
        Ok(Self {
            rt: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            ledger: CountingLedger::default(),
            clk: FixedClock(ts(NOW_SECS)?),
            dl: Deadline::after(Duration::from_secs(3)).ok_or("deadline")?,
        })
    }
    fn single(
        &self,
        cli: &OkxOrderClient,
        pol: &PolicySnapshot,
        app: &ApprovalRecord,
        key: &IntentKey,
        sc: &Scope,
        req: &OkxNewOrderRequest,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError> {
        let g = OkxWriteGuard {
            policy: pol,
            approval: app,
            intent_key: key,
            scope: sc,
        };
        self.rt
            .block_on(cli.submit_order(&g, req, None, &self.ledger, &self.clk, self.dl))
    }
    fn batch(
        &self,
        cli: &OkxOrderClient,
        pol: &PolicySnapshot,
        app: &ApprovalRecord,
        key: &IntentKey,
        sc: &Scope,
        reqs: &[OkxNewOrderRequest],
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError> {
        let g = OkxWriteGuard {
            policy: pol,
            approval: app,
            intent_key: key,
            scope: sc,
        };
        self.rt
            .block_on(cli.submit_batch_orders(&g, reqs, None, &self.ledger, &self.clk, self.dl))
    }
}

fn pre_err(r: &str) -> Result<OkxOrderSubmitOutcome, OkxOrderError> {
    Err(OkxOrderError::PreSendRejected { reason: r.into() })
}

fn broker_hdr(h: &[(String, String)]) -> Option<&str> {
    h.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("broker-id"))
        .map(|(_, v)| v.as_str())
}

#[test]
fn public_okx_order_client_blocks_single_and_policy_violations_with_zero_tcp() -> Res {
    let server = LoopbackServer::start(Vec::new())?;
    let cli = okx_client(&server.origin, Some(BROKER))?;
    let no_code = okx_client(&server.origin, None)?;
    let (run, key) = (Runner::new()?, mk_key(1));
    let (sc, valid) = (mk_scope(Product::Linear, Mode::Paper), swap_req("valid2")?);
    let pol = mk_pol(&sc, Venue::Okx)?;
    let app = mk_app(&key, okx_order_fingerprint(&sc, &valid)?)?;
    let bad_pre = |c, p, a, s, r, why| assert_eq!(run.single(c, p, a, &key, s, r), pre_err(why));

    bad_pre(&no_code, &pol, &app, &sc, &valid, "missing_okx_broker_code");
    let mut ov = valid.clone();
    ov.caller_tag_override = Some("EVILTAG".into());
    let ov_app = mk_app(&key, okx_order_fingerprint(&sc, &ov)?)?;
    bad_pre(
        &cli,
        &pol,
        &ov_app,
        &sc,
        &ov,
        "okx_caller_tag_override_forbidden",
    );
    let (mut z_sz, mut n_sz, mut no_inst) = (valid.clone(), valid.clone(), valid.clone());
    (z_sz.sz, n_sz.sz) = (Decimal::ZERO, Decimal::from_str_exact("-5")?);
    no_inst.inst_id.clear();
    bad_pre(&cli, &pol, &app, &sc, &z_sz, "non_positive_okx_sz");
    bad_pre(&cli, &pol, &app, &sc, &n_sz, "non_positive_okx_sz");
    bad_pre(&cli, &pol, &app, &sc, &no_inst, "invalid_okx_inst_id");
    let bad_v = Err(OkxOrderError::PolicyRejected {
        reason: "policy_venue_mismatch".into(),
    });
    let bin_pol = mk_pol(&sc, Venue::Binance)?;
    assert_eq!(run.single(&cli, &bin_pol, &app, &key, &sc, &valid), bad_v);
    let live_sc = mk_scope(Product::Linear, Mode::Live);
    let live_pol = mk_pol(&live_sc, Venue::Okx)?;
    bad_pre(
        &cli,
        &live_pol,
        &app,
        &live_sc,
        &valid,
        "live_mode_forbidden",
    );
    let spot_sc = mk_scope(Product::Spot, Mode::Paper);
    let spot_pol = mk_pol(&spot_sc, Venue::Okx)?;
    bad_pre(
        &cli,
        &spot_pol,
        &app,
        &spot_sc,
        &valid,
        "okx_scope_product_mismatch",
    );
    assert_eq!(run.ledger.claims.load(Ordering::Acquire), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn public_okx_order_client_blocks_batch_violations_with_zero_tcp() -> Res {
    let server = LoopbackServer::start(Vec::new())?;
    let cli = okx_client(&server.origin, Some(BROKER))?;
    let (run, key) = (Runner::new()?, mk_key(2));
    let (sc, valid) = (mk_scope(Product::Linear, Mode::Paper), swap_req("valid2")?);
    let pol = mk_pol(&sc, Venue::Okx)?;
    let mut bad_row = swap_req("valid3")?;
    bad_row.caller_tag_override = Some("FORGED".into());
    let bad_batch = [valid.clone(), bad_row];
    let b_app = mk_app(&key, okx_batch_fingerprint(&sc, &bad_batch)?)?;
    let r1 = run.batch(&cli, &pol, &b_app, &key, &sc, &bad_batch);
    assert_eq!(r1, pre_err("okx_caller_tag_override_forbidden"));
    let r2 = run.batch(&cli, &pol, &b_app, &key, &sc, &[valid.clone(), valid]);
    assert_eq!(r2, pre_err("okx_batch_duplicate_cl_ord_id"));
    assert_eq!(run.ledger.claims.load(Ordering::Acquire), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn public_okx_order_client_dispatches_verified_single_and_batch_over_loopback() -> Res {
    let r1 = r#"{"code":"0","msg":"","data":[{"ordId":"ord-1","clOrdId":"valid2","sCode":"0","sMsg":""}]}"#.into();
    let r2 = r#"{"code":"0","msg":"","data":[{"ordId":"ord-b1","clOrdId":"b1","sCode":"0","sMsg":""},{"ordId":"ord-b2","clOrdId":"b2","sCode":"0","sMsg":""}]}"#.into();
    let server = LoopbackServer::start(vec![r1, r2])?;
    let (cli, run) = (okx_client(&server.origin, Some(BROKER))?, Runner::new()?);
    let sc = mk_scope(Product::Linear, Mode::Paper);
    let pol = mk_pol(&sc, Venue::Okx)?;

    let (k1, req1) = (mk_key(10), swap_req("valid2")?);
    let a1 = mk_app(&k1, okx_order_fingerprint(&sc, &req1)?)?;
    let o1 = run.single(&cli, &pol, &a1, &k1, &sc, &req1)?;
    assert!(
        matches!(o1, OkxOrderSubmitOutcome::Dispatched { outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted { ref ord_id, .. }), .. } if ord_id == "ord-1")
    );

    let (k2, batch) = (mk_key(11), [swap_req("b1")?, swap_req("b2")?]);
    let a2 = mk_app(&k2, okx_batch_fingerprint(&sc, &batch)?)?;
    let o2 = run.batch(&cli, &pol, &a2, &k2, &sc, &batch)?;
    assert!(
        matches!(o2, OkxOrderSubmitOutcome::Dispatched { outcome: OkxOrderDispatchOutcome::Batch(ref rows), .. } if rows.len() == 2)
    );

    let cap = server.finish()?;
    assert_eq!(cap.len(), 2);
    let (p1, h1, b1) = cap.first().ok_or("single")?;
    assert_eq!(
        (p1.as_str(), broker_hdr(h1)),
        ("/api/v5/trade/order", Some(BROKER))
    );
    let v1 = serde_json::from_slice::<Value>(b1)?;
    assert_eq!(v1.get("tag").and_then(Value::as_str), Some(BROKER));
    assert!(v1.pointer("/attachAlgoOrds/0/tag").is_none());

    let (p2, h2, b2) = cap.get(1).ok_or("batch")?;
    assert_eq!(
        (p2.as_str(), broker_hdr(h2)),
        ("/api/v5/trade/batch-orders", Some(BROKER))
    );
    let v2 = serde_json::from_slice::<Value>(b2)?;
    for row in v2.as_array().ok_or("batch array")? {
        assert_eq!(row.get("tag").and_then(Value::as_str), Some(BROKER));
        assert!(row.pointer("/attachAlgoOrds/0/tag").is_none());
    }
    Ok(())
}
