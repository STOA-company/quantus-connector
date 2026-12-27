use std::future::Future;

use qb_types::{time::UtcInstant, Secret};
use time::OffsetDateTime;

use crate::{
    adapters::grvt::{
        connect_state::{ConnectStateClaims, GrvtAuthorizeRequest},
        connect_types::{
            GrvtConnectError, GrvtLinkIdentity, GrvtLinkRecord, GrvtLinkStatus, GrvtLinkStoreError,
            GrvtLinkStorePort, GrvtSecretCipherPort,
        },
        connect_wire::{persist_connected_link, PersistLinkCtx},
        env::GrvtEnv,
        http::GrvtHttpClient,
        order::{GrvtOrderClientConfig, GrvtOrderError},
        order_gate::{validate_grvt_write_scope, verify_active_grvt_link, GrvtLinkExpectation},
        read::validate_grvt_read_scope,
        signing::{GrvtEip712Domain, GrvtEip712PrimaryType, GrvtEip712TypedData},
        GrvtAdapter, GrvtConfig,
    },
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

const SIGNER: &str = "0x1111111111111111111111111111111111111111";
const BUILDER: &str = "0x2222222222222222222222222222222222222222";
const MAIN: &str = "0x3333333333333333333333333333333333333333";
const SUB: &str = "123456789001";

struct SingleLinkStore(Option<GrvtLinkRecord>);

impl SingleLinkStore {
    fn clone_rec(&self) -> Option<GrvtLinkRecord> {
        self.0.as_ref().map(|r| GrvtLinkRecord {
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

impl GrvtLinkStorePort for SingleLinkStore {
    fn load_link<'a>(
        &'a self,
        _account_ref: &'a str,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = Ok(self.clone_rec());
        async move { out }
    }

    fn load_link_by_identity<'a>(
        &'a self,
        _identity: &'a GrvtLinkIdentity,
    ) -> impl Future<Output = Result<Option<GrvtLinkRecord>, GrvtLinkStoreError>> + Send + 'a {
        let out = Ok(self.clone_rec());
        async move { out }
    }

    fn save_link<'a>(
        &'a self,
        _record: &'a GrvtLinkRecord,
    ) -> impl Future<Output = Result<GrvtLinkRecord, GrvtLinkStoreError>> + Send + 'a {
        let out = Err(GrvtLinkStoreError::new("unused"));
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
        let out = Ok(Vec::new());
        async move { out }
    }
}

struct DummyCipher;

impl GrvtSecretCipherPort for DummyCipher {
    fn encrypt(&self, plaintext: &str) -> Result<Vec<u8>, String> {
        Ok(plaintext.as_bytes().to_vec())
    }

    fn decrypt(&self, _ciphertext: &[u8]) -> Result<String, String> {
        Err("unused".to_owned())
    }

    fn generate_signer_keypair(&self) -> Result<(String, String), String> {
        Err("unused".to_owned())
    }

    fn derive_signer_address(&self, _plaintext_key: &str) -> Result<String, String> {
        Err("unused".to_owned())
    }
}

fn demo_scope() -> Scope {
    Scope {
        venue: Venue::Grvt,
        account_ref: "acct-unit-01".to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode: Mode::Demo,
        request_id: "req-unit-01".to_owned(),
    }
}

fn sample_link_record(
    account_ref: &str,
    uid: &str,
    env: GrvtEnv,
    exp: UtcInstant,
) -> GrvtLinkRecord {
    GrvtLinkRecord {
        account_ref: account_ref.to_owned(),
        uid: uid.to_owned(),
        mode: Mode::Demo,
        env,
        main_account_id: MAIN.to_owned(),
        sub_account_id: SUB.to_owned(),
        signer_address: SIGNER.to_owned(),
        builder_account_id: BUILDER.to_owned(),
        permissions: "Trade".to_owned(),
        max_futures_fee_rate: 0,
        max_spot_fee_rate: 0,
        api_key_enc: Secret::new(b"enc-a".to_vec()),
        signer_key_enc: Secret::new(b"enc-s".to_vec()),
        key_expires_at: exp,
        status: GrvtLinkStatus::Connected,
    }
}

#[test]
fn prod_env_rejected_at_http_adapter_config_scope_and_link_layers(
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        GrvtHttpClient::new(GrvtEnv::Prod, None).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "grvt_prod_env_forbidden".to_owned(),
        })
    );
    assert_eq!(
        GrvtAdapter::new(GrvtConfig::new(
            GrvtEnv::Prod,
            Secret::new("synth-k".to_owned()),
            SUB,
        ))
        .err(),
        Some(ConnectorError::InvalidConfig {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );
    let prod_ord_cfg = GrvtOrderClientConfig::new(
        GrvtEnv::Prod,
        Secret::new("synth-k".to_owned()),
        SIGNER,
        "synth-ref",
        BUILDER,
    );
    assert_eq!(
        prod_ord_cfg.validate_and_normalize(),
        Err(GrvtOrderError::InvalidConfig {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );
    let scope = demo_scope();
    assert_eq!(
        validate_grvt_write_scope(&scope, GrvtEnv::Prod),
        Err(GrvtOrderError::PreSendRejected {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );
    assert_eq!(
        validate_grvt_read_scope(&scope, GrvtEnv::Prod),
        Err(ConnectorError::Unsupported {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );

    let now = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_763_769_600)?)?;
    let exp = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_763_856_000)?)?;
    let store = SingleLinkStore(Some(sample_link_record(
        "acct-unit-01",
        "u1",
        GrvtEnv::Prod,
        exp,
    )));
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    for expect_env in [GrvtEnv::Prod, GrvtEnv::Testnet] {
        let expect = GrvtLinkExpectation {
            env: expect_env,
            sub_account_id: SUB,
            builder_account_id: BUILDER,
            signer_address: SIGNER,
        };
        assert_eq!(
            rt.block_on(verify_active_grvt_link(&store, &scope, &expect, now))
                .err(),
            Some(GrvtOrderError::PreSendRejected {
                reason: "grvt_live_mode_forbidden".to_owned(),
            })
        );
    }
    Ok(())
}

#[test]
fn persist_connected_link_rejects_cross_uid_overwrite_directly(
) -> Result<(), Box<dyn std::error::Error>> {
    let now = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_763_769_600)?)?;
    let exp = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_763_856_000)?)?;
    let store = SingleLinkStore(Some(sample_link_record(
        "acct-owner-01",
        "user-owner",
        GrvtEnv::Testnet,
        exp,
    )));
    let identity = GrvtLinkIdentity {
        uid: "user-attacker".to_owned(),
        env: GrvtEnv::Testnet,
        main_account_id: MAIN.to_owned(),
        sub_account_id: SUB.to_owned(),
    };
    let claims = ConnectStateClaims {
        uid: "user-attacker".to_owned(),
        wallet: MAIN.to_owned(),
        network: "testnet".to_owned(),
        main: MAIN.to_owned(),
        signer: SIGNER.to_owned(),
        builder: BUILDER.to_owned(),
        exp_ns: i64::try_from(exp.utc().unix_timestamp_nanos())?,
        nonce: 1,
        iat: now.utc().unix_timestamp(),
    };
    let req = GrvtAuthorizeRequest {
        uid: "user-attacker".to_owned(),
        wallet: MAIN.to_owned(),
        network: "testnet".to_owned(),
        typed_data: GrvtEip712TypedData {
            domain: GrvtEip712Domain::for_chain(326),
            primary_type: GrvtEip712PrimaryType::AddAccountSignerWithBuilder,
            types: std::collections::BTreeMap::new(),
            message: serde_json::Map::new(),
        },
        signature_hex: String::new(),
        state_token: String::new(),
        signer_key_enc_b64: String::new(),
        sub_account_id: SUB.to_owned(),
        label: "quantus".to_owned(),
        account_ref: Some("acct-owner-01".to_owned()),
    };
    let ctx = PersistLinkCtx {
        identity: &identity,
        claims: &claims,
        existing_ref: None,
        req: &req,
        now,
    };
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    let res = rt.block_on(persist_connected_link(
        &DummyCipher,
        &store,
        &ctx,
        &Secret::new("synth-api".to_owned()),
        &Secret::new("synth-signer".to_owned()),
    ));
    assert_eq!(res, Err(GrvtConnectError::StateMismatch));
    Ok(())
}
