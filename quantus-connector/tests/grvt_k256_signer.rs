use std::io::{BufRead, BufReader, Read, Write};
use std::{net::TcpListener, sync::Mutex, thread, time::Duration};

use qb_types::time::{Deadline, FixedClock, UtcInstant};
use qb_types::{Currency, Money, Secret};
use quantus_connector::{GrvtEip712PrimaryType as Pt, GrvtSignError as SErr, *};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use time::OffsetDateTime;
use tokio::runtime::Builder;

type Res<T = ()> = Result<T, Box<dyn std::error::Error>>;
type SRes<T> = Result<T, std::io::Error>;
type ServerJoin = thread::JoinHandle<SRes<Vec<(String, Vec<u8>)>>>;
type LRes<T = LedgerRecord> = Result<T, LedgerError>;
type GRes<T = GrvtLinkRecord> = Result<T, GrvtLinkStoreError>;
type GId = GrvtLinkIdentity;
struct E2e(Scope, PolicySnapshot, [(IntentKey, GrvtNewOrderRequest); 2]);

const ANVIL_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_ADDR: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
const STEP_R: &str = "0x205049c0db6e38fd88e4e46be81db7bc354520d52ec6268d210fa35b86c4f20a";
const BUILDER: &str = "0x2222222222222222222222222222222222222222";
const MAIN: &str = "0x3333333333333333333333333333333333333333";
const NOW_SECS: i64 = 1_763_769_600;
const NOW_NS: i128 = 1_763_769_600_000_000_000;

fn dec(s: &str) -> Res<Decimal> {
    Ok(Decimal::from_str_exact(s)?)
}
fn jstr<'a>(v: &'a Value, k: &str) -> Result<&'a str, &'static str> {
    v.get(k).and_then(Value::as_str).ok_or("s")
}
fn vrs(r: String, s: String, v: u8) -> GrvtSignatureVrs {
    GrvtSignatureVrs { r, s, v }
}
fn flip(h: &str) -> Res<String> {
    let mut b = hex::decode(h.strip_prefix("0x").ok_or("0x")?)?;
    if let Some(last) = b.last_mut() {
        *last ^= 1;
    }
    Ok(format!("0x{}", hex::encode(b)))
}

fn order_td_from_json(ord: &Value) -> Res<GrvtEip712TypedData> {
    let leg = ord.pointer("/legs/0").ok_or("l")?;
    let sig = ord.get("signature").ok_or("s")?;
    let jb = |v: &Value, k: &str| v.get(k).and_then(Value::as_bool).ok_or("b");
    let opt = |k| ord.get(k).and_then(Value::as_str).map(String::from);
    Ok(grvt_order_typed_data(&GrvtOrderSignInput {
        chain_id: jstr(sig, "chain_id")?.parse()?,
        sub_account_id: jstr(ord, "sub_account_id")?.into(),
        is_market: jb(ord, "is_market")?,
        time_in_force: jstr(ord, "time_in_force")?.into(),
        post_only: jb(ord, "post_only")?,
        reduce_only: jb(ord, "reduce_only")?,
        legs: vec![GrvtOrderLegSignInput {
            instrument_hash: "0x030501".into(),
            base_decimals: 9,
            size: dec(jstr(leg, "size")?)?,
            limit_price: dec(jstr(leg, "limit_price")?)?,
            is_buying_asset: jb(leg, "is_buying_asset")?,
        }],
        builder: opt("builder"),
        builder_fee: opt("builder_fee"),
        nonce: u32::try_from(sig.get("nonce").and_then(Value::as_u64).ok_or("n")?)?,
        expiration_ns: jstr(sig, "expiration")?.parse()?,
    })?)
}

fn pysdk_td(sz: &str, px: &str, with_b: bool) -> Res<GrvtEip712TypedData> {
    let tag = with_b.then(|| format!(r#","builder":"{BUILDER}","builder_fee":"0""#));
    let b = tag.as_deref().unwrap_or_default();
    let s = format!(
        r#"{{"sub_account_id":"8289849667772468","is_market":false,"time_in_force":"GOOD_TILL_TIME","post_only":false,"reduce_only":false,"legs":[{{"size":"{sz}","limit_price":"{px}","is_buying_asset":false}}],"signature":{{"chain_id":"326","nonce":828700936,"expiration":"1730800479321350000"}}{b}}}"#
    );
    order_td_from_json(&serde_json::from_str(&s)?)
}

fn anvil_signer(allow_main: bool) -> Res<GrvtK256Eip712Signer<InMemoryGrvtSignerKeyStore>> {
    let ks = InMemoryGrvtSignerKeyStore::new().with_hex_key("a", &Secret::new(ANVIL_KEY.into()))?;
    let cfg = GrvtK256SignerConfig::new().with_allow_mainnet_chain_id(allow_main);
    Ok(GrvtK256Eip712Signer::with_config(ks, cfg))
}

#[test]
fn official_pysdk_vectors_and_anvil_address_match_byte_for_byte() -> Res {
    let sk = InMemoryGrvtSignerKeyStore::parse_private_key_hex(&Secret::new(ANVIL_KEY.into()))?;
    assert_eq!(grvt_address_from_private_key(&sk)?, ANVIL_ADDR);
    // Both keys are public test vectors from gravity-technologies/grvt-pysdk, `tests/pysdk`.
    let pk = Secret::new("f7934647276a6e1fa0af3f4467b4b8ddaf45d25a7368fa1a295eef49a446819d".into());
    let s2 = Secret::new("c0663ca94684aead40c41a1cb3a94b68a24296e87245be3a186e882a29a15ee0".into());
    let ks = InMemoryGrvtSignerKeyStore::new()
        .with_hex_key("p", &pk)?
        .with_hex_key("s", &s2)?;
    let signer = GrvtK256Eip712Signer::new(ks);
    let td0 = pysdk_td("1.013", "68900.5", false)?;
    let dig = hex::encode(grvt_eip712_digest(&td0)?);
    assert_eq!(
        dig,
        "03cb7ca7b353969ab2c00ff92fd472f81f59a84d28fa1aa39128176f21062982"
    );
    let st = signer.sign_order_typed_data(&td0, "s")?;
    let g1 = signer.sign_order_typed_data(&td0, "p")?;
    let step_s = "0x5c523d0ff8e6f12542fdcf34a6e6e2c547986b7c8fa53f86a5e656d9ab44b2fd";
    let pysdk_r = "0xb00512d986a718b15136a8ba23de1c1ec84bbdb9958629cbbe4909bae620bb04";
    let pysdk_s = "0x79f706de61c68cc14d7734594b5d8689df2b2a7b25951f9a3f61d799f4327ffc";
    assert_eq!((st.r.as_str(), st.s.as_str(), st.v), (STEP_R, step_s, 28));
    assert_eq!((g1.r.as_str(), g1.s.as_str(), g1.v), (pysdk_r, pysdk_s, 28));
    Ok(())
}

#[test]
fn four_schemas_roundtrip_tamper_and_security_guards() -> Res {
    let signer = anvil_signer(false)?;
    let rec = |t: &GrvtEip712TypedData, s: &GrvtSignatureVrs| signer.recover_wallet_signer(t, s);
    let exp = i64::try_from(NOW_NS + 120_000_000_000)?;
    let s1 = pysdk_td("1.013", "68900.5", false)?;
    let s2 = pysdk_td("0.25", "70000.5", true)?;
    let s3 = grvt_wallet_login_typed_data(ANVIL_ADDR, 326, 77, exp, NOW_NS)?;
    let s4 = grvt_add_signer_typed_data(MAIN, ANVIL_ADDR, BUILDER, 326, 88, exp, NOW_NS)?;
    let schemas = [&s1, &s2, &s3, &s4];
    let got = schemas.map(|td| match td.primary_type {
        Pt::Order => "Order",
        Pt::OrderWithBuilderFee => "OrderWithBuilderFee",
        Pt::WalletLogin => "WalletLogin",
        Pt::AddAccountSignerWithBuilder => "AddAccountSignerWithBuilder",
    });
    assert_eq!(got, schemas.map(|td| td.primary_type.as_str()));
    let want_csv = "Order,OrderWithBuilderFee,WalletLogin,AddAccountSignerWithBuilder";
    assert_eq!(got.join(","), want_csv);
    for bad in ["Withdrawal", "Transfer", "Vault"] {
        assert!(serde_json::from_value::<Pt>(json!(bad)).is_err());
    }
    let (m, mut mt) = (anvil_signer(true)?, s1.clone());
    let e_main = Err(SErr::SignerFailure("mainnet_chain_id_forbidden".into()));
    let e_bad = Err(SErr::SignerFailure("unsupported_grvt_chain_id".into()));
    mt.domain.chain_id = GrvtEnv::Prod.chain_id();
    assert_eq!(signer.sign_order_typed_data(&mt, "a"), e_main);
    assert_eq!(m.sign_order_typed_data(&mt, "a")?.signer, ANVIL_ADDR);
    for id in [0_u64, 1, 11_155_111] {
        mt.domain.chain_id = id;
        assert_eq!(signer.sign_order_typed_data(&mt, "a"), e_bad);
        assert_eq!(m.sign_order_typed_data(&mt, "a"), e_bad);
    }
    for mut td in [s1.clone(), s2.clone(), s3, s4] {
        let s = signer.sign_order_typed_data(&td, "a")?;
        let sig = vrs(s.r.clone(), s.s.clone(), s.v);
        let recovered = rec(&td, &sig)?;
        assert_eq!(
            (s.signer.as_str(), recovered.as_str()),
            (ANVIL_ADDR, ANVIL_ADDR)
        );
        let alt = if s.v == 27 { 28 } else { 27 };
        let b1 = vrs(flip(&s.r)?, s.s.clone(), s.v);
        let b2 = vrs(s.r.clone(), flip(&s.s)?, s.v);
        for bad in [b1, b2, vrs(s.r, s.s, alt)] {
            assert_ne!(rec(&td, &bad).ok().as_deref(), Some(ANVIL_ADDR));
        }
        td.message.insert("nonce".into(), json!(999_999_u32));
        assert_ne!(rec(&td, &sig).ok().as_deref(), Some(ANVIL_ADDR));
    }
    let hs = "0xa3adc2f007190edabd0230cb59191d397316716a1fa360b519ec07b324f18e44";
    assert_eq!(
        rec(&s1, &vrs(STEP_R.into(), hs.into(), 27)),
        Err(SErr::InvalidSignatureFormat)
    );
    let mut bf = s2;
    bf.message.insert("builderFee".into(), json!(1_u32));
    assert_eq!(
        signer.sign_order_typed_data(&bf, "a"),
        Err(SErr::BuilderFeeNonZero)
    );
    let (dbg, raw) = (
        format!("{signer:?}"),
        ANVIL_KEY.strip_prefix("0x").ok_or("0x")?,
    );
    assert!(!dbg.contains(raw) && !dbg.contains(&raw.to_ascii_uppercase()));
    Ok(())
}

fn start_mock(reps: Vec<(&'static str, String)>) -> SRes<(String, ServerJoin)> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    let origin = format!("http://{}", l.local_addr()?);
    let h = thread::spawn(move || -> SRes<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::with_capacity(reps.len());
        for (ex, rb) in reps {
            let (mut s, _) = l.accept()?;
            let mut r = BufReader::new(s.try_clone()?);
            let (mut line, mut path, mut len) = (String::new(), String::new(), 0_usize);
            while r.read_line(&mut line)? > 2 {
                if path.is_empty() {
                    path = line.split_whitespace().nth(1).unwrap_or_default().into();
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
                line.clear();
            }
            let mut body = vec![0_u8; len];
            r.read_exact(&mut body)?;
            out.push((path, body));
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{ex}Content-Length: {}\r\nConnection: close\r\n\r\n{rb}", rb.len());
            drop(s.write_all(resp.as_bytes()));
        }
        Ok(out)
    });
    Ok((origin, h))
}

struct StubPorts(UtcInstant, Mutex<Option<LedgerRecord>>);

impl OrderLedgerPort for StubPorts {
    async fn claim_sending(&self, r: &ClaimRequest) -> LRes<ClaimDecision> {
        if let Ok(mut g) = self.1.lock() {
            *g = Some(LedgerRecord {
                intent_key: r.intent_key.clone(),
                fingerprint: r.fingerprint.clone(),
                client_order_id: r.client_order_id.clone(),
                requested_qty: r.requested_qty.clone(),
                order_currency: r.order_currency.clone(),
                generation: r.generation,
                attempt_id: 1,
                state: LedgerState::Sending,
                reconciled: None,
            });
        }
        Ok(ClaimDecision::Claimed { attempt_id: 1 })
    }
    async fn record_outcome(&self, _: &IntentKey, _: u64, _: &AttemptOutcome) -> LRes {
        self.1
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| LedgerError::new("m"))
    }
    async fn load_record(&self, _: &IntentKey) -> LRes<Option<LedgerRecord>> {
        Ok(None)
    }
    async fn save_reconcile(&self, _: &IntentKey, _: &ReconcileSnapshot) -> LRes {
        Err(LedgerError::new("u"))
    }
}

impl GrvtLinkStorePort for StubPorts {
    async fn load_link(&self, acct: &str) -> GRes<Option<GrvtLinkRecord>> {
        Ok(Some(GrvtLinkRecord {
            account_ref: acct.into(),
            uid: "u1".into(),
            mode: Mode::Demo,
            env: GrvtEnv::Testnet,
            main_account_id: MAIN.into(),
            sub_account_id: "123456789001".into(),
            signer_address: ANVIL_ADDR.into(),
            builder_account_id: BUILDER.into(),
            permissions: "Trade".into(),
            max_futures_fee_rate: 0,
            max_spot_fee_rate: 0,
            api_key_enc: Secret::new(vec![1]),
            signer_key_enc: Secret::new(vec![2]),
            key_expires_at: self.0,
            status: GrvtLinkStatus::Connected,
        }))
    }
    async fn load_link_by_identity(&self, _: &GId) -> GRes<Option<GrvtLinkRecord>> {
        Ok(None)
    }
    async fn save_link(&self, _: &GrvtLinkRecord) -> GRes {
        Err(GrvtLinkStoreError::new("u"))
    }
    async fn mark_authorization_unknown(&self, _: &GId, _: &str, _: UtcInstant) -> GRes<()> {
        Ok(())
    }
    async fn list_links_for_user(&self, _: &str) -> GRes<Vec<GrvtLinkRecord>> {
        Ok(Vec::new())
    }
}

fn build_e2e(exp: UtcInstant) -> Res<E2e> {
    let scope = Scope {
        venue: Venue::Grvt,
        account_ref: "acct-k256".into(),
        market: Market::Crypto,
        product: Product::Linear,
        mode: Mode::Demo,
        request_id: "req-1".into(),
    };
    let policy = PolicySnapshot {
        account_id: scope.account_ref.clone(),
        venue: scope.venue,
        market: scope.market,
        product: scope.product,
        mode: scope.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("50000", Currency::new("USDT")?)?,
        expires_at: exp,
    };
    let r1 = GrvtNewOrderRequest {
        sub_account_id: "123456789001".into(),
        instrument: "BTC_USDT_Perp".into(),
        instrument_spec: GrvtInstrumentSpec {
            instrument: "BTC_USDT_Perp".into(),
            instrument_hash: "0x030501".into(),
            base_decimals: 9,
            tick_size: dec("0.5")?,
            min_size: dec("0.01")?,
            min_notional: Some(dec("10")?),
        },
        margin_mode: GrvtMarginMode::Isolated,
        side: OrderSide::Buy,
        kind: GrvtOrderKind::Limit {
            limit_price: dec("70000")?,
            time_in_force: GrvtTimeInForce::GoodTillTime,
        },
        size: dec("0.1")?,
        reduce_only: false,
        market_reference_price: None,
        attached_tp_sl: None,
        include_builder_tag: true,
        builder_fee_override: None,
        client_key_override: None,
    };
    let mut r2 = r1.clone();
    r2.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: Some(dec("75000")?),
        sl_price: Some(dec("65000")?),
    });
    let i1 = IntentKey {
        round_id: "r1".into(),
        account_id: "acct-k256".into(),
        strategy_run_id: "s1".into(),
        instrument_id: "BTC_USDT_Perp".into(),
        side: OrderSide::Buy,
        leg_seq: 1,
    };
    let mut i2 = i1.clone();
    i2.leg_seq = 2;
    Ok(E2e(scope, policy, [(i1, r1), (i2, r2)]))
}

fn assert_wire_signer<E: GrvtEip712SignerPort>(ord: &Value, signer: &E) -> Res {
    let sig = ord.get("signature").ok_or("sig")?;
    let v = u8::try_from(sig.get("v").and_then(Value::as_u64).ok_or("v")?)?;
    let s = vrs(jstr(sig, "r")?.into(), jstr(sig, "s")?.into(), v);
    assert_eq!(jstr(sig, "signer")?, ANVIL_ADDR);
    assert_eq!(
        signer.recover_wallet_signer(&order_td_from_json(ord)?, &s)?,
        ANVIL_ADDR
    );
    Ok(())
}

#[test]
fn order_client_single_and_bulk_e2e_recovers_real_k256_signer() -> Res {
    let now = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(NOW_SECS)?)?;
    let exp = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(NOW_SECS + 86_400)?)?;
    let e = build_e2e(exp)?;
    let [(i1, _), (i2, _)] = &e.2;
    let (cid, k2) = (grvt_client_order_id, i2.client_order_id());
    let (c1, p2) = (cid(&i1.client_order_id()), cid(&k2));
    let (tp, sl) = (cid(&format!("{k2}:tp")), cid(&format!("{k2}:sl")));
    let hdr = "Set-Cookie: gravity=synth-k256; Path=/\r\nX-Grvt-Account-Id: 0x3333333333333333333333333333333333333333\r\n";
    let b1 = format!(
        r#"{{"result":{{"order_id":"o1","metadata":{{"client_order_id":"{c1}"}},"legs":[{{"instrument":"BTC_USDT_Perp","size":"0.1","is_buying_asset":true}}],"state":{{"status":"OPEN","traded_size":["0"]}}}}}}"#
    );
    let b2 = format!(
        r#"{{"result":{{"orders":[{{"order_id":"op","metadata":{{"client_order_id":"{p2}"}},"legs":[{{"instrument":"BTC_USDT_Perp","size":"0.1","is_buying_asset":true}}],"state":{{"status":"OPEN","traded_size":["0"]}}}},{{"order_id":"ot","metadata":{{"client_order_id":"{tp}"}},"state":{{"status":"PENDING"}}}},{{"order_id":"os","metadata":{{"client_order_id":"{sl}"}},"state":{{"status":"PENDING"}}}}]}}}}"#
    );
    let ok = "{\"status\":\"ok\"}".into();
    let (origin, handle) = start_mock(vec![(hdr, ok), ("", b1), ("", b2)])?;
    let api = Secret::new("synth-api".into());
    let ov = GrvtEndpointOverrides::single(&origin);
    let cfg = GrvtOrderClientConfig::new(GrvtEnv::Testnet, api, ANVIL_ADDR, "a", BUILDER)
        .with_endpoint_overrides(ov);
    let (client, clk) = (GrvtOrderClient::new(cfg)?, FixedClock(now));
    let dl = Deadline::after(Duration::from_secs(3)).ok_or("dl")?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (signer, stub) = (anvil_signer(false)?, StubPorts(exp, Mutex::new(None)));
    let ports = GrvtOrderPorts {
        ledger: &stub,
        links: &stub,
        signer: &signer,
    };
    for (intent, req) in &e.2 {
        let app = ApprovalRecord {
            intent_key: intent.clone(),
            fingerprint: grvt_order_fingerprint(&e.0, req)?,
            generation: 1,
            approval_ref: "a".into(),
            approved_at: now,
        };
        let g = GrvtWriteGuard {
            policy: &e.1,
            approval: &app,
            intent_key: intent,
            scope: &e.0,
        };
        let out = rt.block_on(client.submit_order(&g, req, &ports, &clk, dl))?;
        assert!(
            matches!(out, GrvtOrderSubmitOutcome::Dispatched { record: Some(_), outcome, .. } if !matches!(outcome, GrvtOrderDispatchOutcome::Unknown { .. }))
        );
    }
    let seen = handle.join().map_err(|_| "server panicked")??;
    let ((p1, raw1), (p2, raw2)) = (seen.get(1).ok_or("r1")?, seen.get(2).ok_or("r2")?);
    assert_eq!(p1, "/full/v1/create_order");
    assert_eq!(p2, "/full/v2/bulk_orders");
    let (j1, j2): (Value, Value) = (serde_json::from_slice(raw1)?, serde_json::from_slice(raw2)?);
    assert_wire_signer(j1.get("order").ok_or("o")?, &signer)?;
    let rows = j2.get("orders").and_then(Value::as_array).ok_or("orders")?;
    assert_eq!(rows.len(), 3);
    rows.iter().try_for_each(|r| assert_wire_signer(r, &signer))
}
