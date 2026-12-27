use std::{future::Future, sync::Mutex, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    grvt_cancel_fingerprint, grvt_order_fingerprint, ApprovalRecord, GrvtCancelOrderRequest,
    GrvtEip712PrimaryType, GrvtEip712SignerPort, GrvtEip712TypedData, GrvtEndpointOverrides,
    GrvtEnv, GrvtInstrumentSpec, GrvtLinkIdentity, GrvtLinkRecord, GrvtLinkStatus,
    GrvtLinkStoreError, GrvtLinkStorePort, GrvtMarginMode, GrvtNewOrderRequest, GrvtOrderClient,
    GrvtOrderClientConfig, GrvtOrderKind, GrvtSignError, GrvtSignatureVrs, GrvtSignedDigest,
    GrvtTimeInForce, IntentKey, Market, Mode, OrderSide, PolicySnapshot, Product, Scope, Venue,
};
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

pub use crate::ledger::OrderTestLedger;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const ACCOUNT_REF: &str = "grvt-acct-ord-01";
pub const SUB_ACCOUNT_ID: &str = "123456789001";
pub const SIGNER_ADDR: &str = "0x1111111111111111111111111111111111111111";
pub const BUILDER_ADDR: &str = "0x2222222222222222222222222222222222222222";
pub const MAIN_ADDR: &str = "0x3333333333333333333333333333333333333333";
pub const SYNTH_API_KEY: &str = "synth-grvt-order-api-key-secret";
pub const SYNTH_SIGNER_REF: &str = "synth-grvt-signer-key-ref-secret";

pub fn dec(raw: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    Ok(Decimal::from_str_exact(raw)?)
}

pub fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    Ok(FixedClock(instant(FIXED_UNIX_SECS)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn demo_scope() -> Scope {
    Scope {
        venue: Venue::Grvt,
        account_ref: ACCOUNT_REF.to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode: Mode::Demo,
        request_id: "req-ord-01".to_owned(),
    }
}

pub fn order_config(origin: &str) -> GrvtOrderClientConfig {
    GrvtOrderClientConfig::new(
        GrvtEnv::Testnet,
        Secret::new(SYNTH_API_KEY.to_owned()),
        SIGNER_ADDR,
        SYNTH_SIGNER_REF,
        BUILDER_ADDR,
    )
    .with_endpoint_overrides(GrvtEndpointOverrides::single(origin))
}

pub fn order_client(origin: &str) -> Result<GrvtOrderClient, Box<dyn std::error::Error>> {
    Ok(GrvtOrderClient::new(order_config(origin))?)
}

pub fn btc_spec() -> Result<GrvtInstrumentSpec, Box<dyn std::error::Error>> {
    Ok(GrvtInstrumentSpec {
        instrument: "BTC_USDT_Perp".to_owned(),
        instrument_hash: "0x030501".to_owned(),
        base_decimals: 9,
        tick_size: dec("0.5")?,
        min_size: dec("0.01")?,
        min_notional: Some(dec("10")?),
    })
}

pub fn base_limit_order() -> Result<GrvtNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(GrvtNewOrderRequest {
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        instrument: "BTC_USDT_Perp".to_owned(),
        instrument_spec: btc_spec()?,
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
    })
}

pub fn intent_for(seq: u32, side: OrderSide) -> IntentKey {
    IntentKey {
        round_id: "round-ord-01".to_owned(),
        account_id: ACCOUNT_REF.to_owned(),
        strategy_run_id: "strat-ord-01".to_owned(),
        instrument_id: "BTC_USDT_Perp".to_owned(),
        side,
        leg_seq: seq,
    }
}

pub fn policy_with_max(
    scope: &Scope,
    max_notional: &str,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: scope.account_ref.clone(),
        venue: scope.venue,
        market: scope.market,
        product: scope.product,
        mode: scope.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse(max_notional, Currency::new("USDT")?)?,
        expires_at: instant(FIXED_UNIX_SECS + 600)?,
    })
}

pub fn order_approval(
    scope: &Scope,
    intent: &IntentKey,
    req: &GrvtNewOrderRequest,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: intent.clone(),
        fingerprint: grvt_order_fingerprint(scope, req)?,
        generation: 1,
        approval_ref: "approval-ord-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn cancel_approval(
    scope: &Scope,
    intent: &IntentKey,
    req: &GrvtCancelOrderRequest,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: intent.clone(),
        fingerprint: grvt_cancel_fingerprint(scope, req)?,
        generation: 1,
        approval_ref: "approval-cancel-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn valid_link_record() -> Result<GrvtLinkRecord, Box<dyn std::error::Error>> {
    Ok(GrvtLinkRecord {
        account_ref: ACCOUNT_REF.to_owned(),
        uid: "user-ord".to_owned(),
        mode: Mode::Demo,
        env: GrvtEnv::Testnet,
        main_account_id: MAIN_ADDR.to_owned(),
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        signer_address: SIGNER_ADDR.to_owned(),
        builder_account_id: BUILDER_ADDR.to_owned(),
        permissions: "Trade".to_owned(),
        max_futures_fee_rate: 0,
        max_spot_fee_rate: 0,
        api_key_enc: Secret::new(b"enc-api".to_vec()),
        signer_key_enc: Secret::new(b"enc-signer".to_vec()),
        key_expires_at: instant(FIXED_UNIX_SECS + 86_400)?,
        status: GrvtLinkStatus::Connected,
    })
}

pub struct RecordingSigner {
    signed_types: Mutex<Vec<GrvtEip712PrimaryType>>,
}

impl RecordingSigner {
    pub fn new() -> Self {
        Self {
            signed_types: Mutex::new(Vec::new()),
        }
    }

    pub fn signed_types(&self) -> Vec<GrvtEip712PrimaryType> {
        self.signed_types
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

impl GrvtEip712SignerPort for RecordingSigner {
    fn sign_order_typed_data(
        &self,
        typed_data: &GrvtEip712TypedData,
        signer_key_ref: &str,
    ) -> Result<GrvtSignedDigest, GrvtSignError> {
        if let Ok(mut g) = self.signed_types.lock() {
            g.push(typed_data.primary_type);
        }
        let d = Sha256::digest(
            format!(
                "{signer_key_ref}:{}:{:?}",
                typed_data.primary_type.as_str(),
                typed_data.message.get("nonce")
            )
            .as_bytes(),
        );
        Ok(GrvtSignedDigest {
            signer: SIGNER_ADDR.to_owned(),
            r: format!("0x{}", hex::encode(d)),
            s: format!("0x{}", hex::encode(Sha256::digest(d))),
            v: 27,
        })
    }

    fn recover_wallet_signer(
        &self,
        _typed_data: &GrvtEip712TypedData,
        _sig: &GrvtSignatureVrs,
    ) -> Result<String, GrvtSignError> {
        Ok(SIGNER_ADDR.to_owned())
    }
}

pub struct ConfigurableLinkStore {
    record: Option<GrvtLinkRecord>,
}

impl ConfigurableLinkStore {
    pub fn with(record: Option<GrvtLinkRecord>) -> Self {
        Self { record }
    }

    fn cloned(&self) -> Option<GrvtLinkRecord> {
        self.record.as_ref().map(|r| GrvtLinkRecord {
            account_ref: r.account_ref.clone(),
            uid: r.uid.clone(),
            mode: r.mode,
            env: r.env,
            main_account_id: r.main_account_id.clone(),
            sub_account_id: r.sub_account_id.clone(),
            signer_address: r.signer_address.clone(),
            builder_account_id: r.builder_account_id.clone(),
            permissions: r.permissions.clone(),
            max_futures_fee_rate: r.max_futures_fee_rate,
            max_spot_fee_rate: r.max_spot_fee_rate,
            api_key_enc: Secret::new(r.api_key_enc.expose().clone()),
            signer_key_enc: Secret::new(r.signer_key_enc.expose().clone()),
            key_expires_at: r.key_expires_at,
            status: r.status,
        })
    }
}

impl GrvtLinkStorePort for ConfigurableLinkStore {
    fn load_link<'a>(
        &'a self,
        _account_ref: &'a str,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = Ok(self.cloned());
        async move { out }
    }

    fn load_link_by_identity<'a>(
        &'a self,
        _identity: &'a GrvtLinkIdentity,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = Ok(self.cloned());
        async move { out }
    }

    fn save_link<'a>(
        &'a self,
        _record: &'a GrvtLinkRecord,
    ) -> impl Future<Output = Result<GrvtLinkRecord, GrvtLinkStoreError>> + Send + 'a {
        let out = self
            .cloned()
            .ok_or_else(|| GrvtLinkStoreError::new("no_record"));
        async move { out }
    }

    async fn mark_authorization_unknown(
        &self,
        _identity: &GrvtLinkIdentity,
        _reason: &str,
        _observed_at: UtcInstant,
    ) -> Result<(), GrvtLinkStoreError> {
        Ok(())
    }

    fn list_links_for_user<'a>(
        &'a self,
        _uid: &'a str,
    ) -> impl Future<Output = Result<Vec<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = Ok(self.cloned().into_iter().collect());
        async move { out }
    }
}
