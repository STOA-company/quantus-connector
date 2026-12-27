use quantus_connector::{
    hl_action_hash, hl_approve_agent_digest, hl_approve_builder_fee_digest, hl_build_cancel_action,
    hl_build_cancel_by_cloid_action, hl_build_order_action, hl_msgpack_encode,
    hl_phantom_agent_digest, hl_recover_signer_from_digest, HlEnv, HlErrorKind, HlGrouping,
    HlOrderClient, HlOrderClientConfig, HlOrderTypeSpec, HlOrderWire, HlSignerPort, HlTimeInForce,
    HlTypedL1Action,
};

use crate::{
    mock_server::MockHlServer,
    support::{dec, hl_account, test_builder, test_signer, TestResult, TEST_BUILDER_ADDR},
};

#[test]
fn l1_order_with_builder_and_cancel_msgpack_hashes_match_python_reference() -> TestResult {
    let builder = test_builder(HlEnv::Testnet, 10)?;
    let wire = HlOrderWire::build(
        0,
        true,
        dec("50000")?,
        dec("0.01")?,
        false,
        HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        Some("0x00000000000000000000000000000001"),
    )?;
    let (mp, js) =
        hl_build_order_action(std::slice::from_ref(&wire), HlGrouping::Na, Some(&builder))?;
    assert_eq!(
        js.pointer("/builder/b").and_then(|v| v.as_str()),
        Some(TEST_BUILDER_ADDR)
    );
    assert_eq!(js.pointer("/builder/f").and_then(|v| v.as_u64()), Some(10));

    let packed = hl_msgpack_encode(&mp)?;
    assert_eq!(
        hex::encode(packed),
        "84a474797065a56f72646572a66f72646572739187a16100a162c3a170a53530303030a173a4302e3031a172c2a17481a56c696d697481a3746966a3496f63a163d92230783030303030303030303030303030303030303030303030303030303030303031a867726f7570696e67a26e61a76275696c64657282a162d92a307832323232323232323232323232323232323232323232323232323232323232323232323232323232a1660a"
    );
    let nonce = 1_763_769_600_000_u64;
    let hash = hl_action_hash(&mp, None, nonce, None)?;
    assert_eq!(
        format!("0x{}", hex::encode(hash)),
        "0xf54698d42eb87302c65db2f9e140e9667729e65e38030371a02b1cac2b95eba3"
    );

    let (cancel_mp, _) = hl_build_cancel_action(&[(0, 123_456_789)])?;
    assert_eq!(
        format!(
            "0x{}",
            hex::encode(hl_action_hash(&cancel_mp, None, nonce, None)?)
        ),
        "0xffc0016b460f7731a62d9de891cf3e48212796468ebce76e9635ba9b321786e3"
    );

    let (cloid_mp, _) =
        hl_build_cancel_by_cloid_action(&[(0, "0x00000000000000000000000000000001".to_owned())])?;
    assert_eq!(
        format!(
            "0x{}",
            hex::encode(hl_action_hash(&cloid_mp, None, nonce, None)?)
        ),
        "0x5b5c439596bc230fba9c2d79c8f6e7b0776512b5a41164d3e4acb97ec10cb98d"
    );

    let typed_action = HlTypedL1Action::Order {
        orders: vec![wire],
        grouping: HlGrouping::Na,
        builder: Some(builder),
    };
    let signer = test_signer(false)?;
    let signed = signer.sign_l1_action(
        "agent-key-1",
        HlEnv::Testnet,
        &typed_action,
        None,
        nonce,
        None,
    )?;
    let digest = hl_phantom_agent_digest(hash, HlEnv::Testnet);
    assert_eq!(
        hl_recover_signer_from_digest(digest, &signed.signature)?,
        signed.signer_address
    );
    let mut tampered = digest;
    if let Some(first) = tampered.first_mut() {
        *first ^= 0xff;
    }
    assert_ne!(
        hl_recover_signer_from_digest(tampered, &signed.signature)?,
        signed.signer_address
    );
    Ok(())
}

#[test]
fn approve_builder_fee_and_approve_agent_signatures_verify_redact_debug_and_guard_mainnet(
) -> TestResult {
    let signer = test_signer(false)?;
    let nonce = 1_763_769_600_000_u64;

    let abf = signer.sign_approve_builder_fee(
        "agent-key-1",
        HlEnv::Testnet,
        "0.01%",
        TEST_BUILDER_ADDR,
        nonce,
    )?;
    let abf_digest =
        hl_approve_builder_fee_digest(HlEnv::Testnet, "0.01%", TEST_BUILDER_ADDR, nonce)?;
    assert_eq!(abf.digest, abf_digest);
    assert_eq!(
        hl_recover_signer_from_digest(abf_digest, &abf.signature)?,
        abf.signer_address
    );
    // Debug formatting must NEVER expose signature hex.
    let abf_dbg = format!("{abf:?}");
    assert!(!abf_dbg.contains(&abf.signature.r));
    assert!(!abf_dbg.contains(&abf.signature.s));
    assert!(abf_dbg.contains("[REDACTED]"));

    let agent_addr = "0x1111111111111111111111111111111111111111";
    let aa = signer.sign_approve_agent(
        "agent-key-1",
        HlEnv::Testnet,
        agent_addr,
        "quantus-agent",
        nonce,
    )?;
    let aa_digest = hl_approve_agent_digest(HlEnv::Testnet, agent_addr, "quantus-agent", nonce)?;
    assert_eq!(aa.digest, aa_digest);
    assert_eq!(
        hl_recover_signer_from_digest(aa_digest, &aa.signature)?,
        aa.signer_address
    );
    let aa_dbg = format!("{aa:?}");
    assert!(!aa_dbg.contains(&aa.signature.r));

    // Unknown key reference and mainnet signing are denied by default.
    assert_eq!(
        signer
            .sign_approve_agent(
                "missing-key",
                HlEnv::Testnet,
                agent_addr,
                "quantus-agent",
                nonce
            )
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::SignatureError)
    );
    assert_eq!(
        signer
            .sign_approve_builder_fee(
                "agent-key-1",
                HlEnv::Mainnet,
                "0.01%",
                TEST_BUILDER_ADDR,
                nonce
            )
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );
    Ok(())
}

#[test]
fn approve_builder_fee_and_approve_agent_signed_envelopes_verify_and_redact_debug() -> TestResult {
    let server = MockHlServer::start(vec![])?;
    let signer = test_signer(false)?;
    let acct = hl_account(HlEnv::Testnet, None)?;
    let cfg = HlOrderClientConfig::new(HlEnv::Testnet, acct, "agent-key-1")
        .with_base_url_override(&server.origin);
    let client = HlOrderClient::new(cfg, signer)?;
    let builder = test_builder(HlEnv::Testnet, 10)?;
    let nonce = 1_763_769_600_000_u64;

    let abf = client.build_signed_approve_builder_fee("agent-key-1", &builder, nonce)?;
    assert_eq!(
        abf.body.pointer("/action/type").and_then(|v| v.as_str()),
        Some("approveBuilderFee")
    );
    assert_eq!(
        abf.body
            .pointer("/action/maxFeeRate")
            .and_then(|v| v.as_str()),
        Some("0.01%")
    );
    let abf_digest =
        hl_approve_builder_fee_digest(HlEnv::Testnet, "0.01%", TEST_BUILDER_ADDR, nonce)?;
    assert_eq!(
        hl_recover_signer_from_digest(abf_digest, &abf.signature)?,
        abf.signer_address
    );
    // Debug formatting must NEVER expose signature hex or nested body
    let abf_dbg = format!("{abf:?}");
    assert!(!abf_dbg.contains(&abf.signature.r));
    assert!(!abf_dbg.contains(&abf.signature.s));
    assert!(!abf_dbg.contains("approveBuilderFee"));
    assert!(abf_dbg.contains("[REDACTED]"));

    let agent_addr = "0x1111111111111111111111111111111111111111";
    let aa = client.build_signed_approve_agent(
        "agent-key-1",
        agent_addr,
        Some("quantus-agent"),
        nonce,
    )?;
    assert_eq!(
        aa.body.pointer("/action/type").and_then(|v| v.as_str()),
        Some("approveAgent")
    );
    let aa_digest = hl_approve_agent_digest(HlEnv::Testnet, agent_addr, "quantus-agent", nonce)?;
    assert_eq!(
        hl_recover_signer_from_digest(aa_digest, &aa.signature)?,
        aa.signer_address
    );
    let aa_dbg = format!("{aa:?}");
    assert!(!aa_dbg.contains(&aa.signature.r));
    assert!(!aa_dbg.contains("approveAgent"));

    let signer_default = test_signer(false)?;
    assert_eq!(
        signer_default
            .sign_approve_builder_fee(
                "agent-key-1",
                HlEnv::Mainnet,
                "0.01%",
                TEST_BUILDER_ADDR,
                nonce
            )
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );

    assert!(server.finish()?.is_empty());
    Ok(())
}
