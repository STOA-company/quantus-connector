//! Deterministic Hyperliquid EIP-712 hashing for L1 Phantom Agent and User-Signed actions.
use sha3::{Digest, Keccak256};

use crate::adapters::hyperliquid::{
    env::{hl_normalize_address, HlEnv, HL_L1_DOMAIN_CHAIN_ID, HL_USER_SIGNED_CHAIN_ID},
    errors::HlError,
    signing_msgpack::{hl_msgpack_encode, HlMsgpackValue},
};

const EIP712_DOMAIN_TYPE: &str =
    "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)";
const AGENT_TYPE: &str = "Agent(string source,bytes32 connectionId)";
const APPROVE_BUILDER_FEE_TYPE: &str = "HyperliquidTransaction:ApproveBuilderFee(string hyperliquidChain,string maxFeeRate,address builder,uint64 nonce)";
const APPROVE_AGENT_TYPE: &str =
    "HyperliquidTransaction:ApproveAgent(string hyperliquidChain,address agentAddress,string agentName,uint64 nonce)";
const ZERO_ADDRESS: [u8; 20] = [0_u8; 20];

/// Computes Hyperliquid L1 `action_hash`:
/// `keccak256(msgpack(action) || nonce_be64 || (0x00 | 0x01 || vault_addr20) || optional(0x00 || expires_be64))`.
pub fn hl_action_hash(
    action: &HlMsgpackValue,
    vault_address: Option<&str>,
    nonce: u64,
    expires_after: Option<u64>,
) -> Result<[u8; 32], HlError> {
    let mut preimage = hl_msgpack_encode(action)?;
    preimage.extend_from_slice(&nonce.to_be_bytes());
    match vault_address {
        None => preimage.push(0x00),
        Some(addr) => {
            let bytes = decode_address_20(addr)?;
            preimage.push(0x01);
            preimage.extend_from_slice(&bytes);
        }
    }
    if let Some(exp) = expires_after {
        preimage.push(0x00);
        preimage.extend_from_slice(&exp.to_be_bytes());
    }
    Ok(keccak256(&preimage))
}

/// Computes the EIP-712 digest (`\x19\x01 || domainSeparator || structHash`) for an L1 Phantom Agent.
pub fn hl_phantom_agent_digest(action_hash: [u8; 32], env: HlEnv) -> [u8; 32] {
    let domain_sep = eip712_domain_separator("Exchange", "1", HL_L1_DOMAIN_CHAIN_ID, ZERO_ADDRESS);
    let mut struct_buf = Vec::with_capacity(96);
    struct_buf.extend_from_slice(&keccak256(AGENT_TYPE.as_bytes()));
    struct_buf.extend_from_slice(&keccak256(env.phantom_source().as_bytes()));
    struct_buf.extend_from_slice(&action_hash);
    let struct_hash = keccak256(&struct_buf);
    eip712_final_digest(domain_sep, struct_hash)
}

/// Computes the EIP-712 digest for user-signed `ApproveBuilderFee` (`HyperliquidSignTransaction`).
pub fn hl_approve_builder_fee_digest(
    env: HlEnv,
    max_fee_rate: &str,
    builder_address: &str,
    nonce: u64,
) -> Result<[u8; 32], HlError> {
    let builder_bytes = decode_address_20(builder_address)?;
    let domain_sep = eip712_domain_separator(
        "HyperliquidSignTransaction",
        "1",
        HL_USER_SIGNED_CHAIN_ID,
        ZERO_ADDRESS,
    );
    let mut struct_buf = Vec::with_capacity(160);
    struct_buf.extend_from_slice(&keccak256(APPROVE_BUILDER_FEE_TYPE.as_bytes()));
    struct_buf.extend_from_slice(&keccak256(env.chain_name().as_bytes()));
    struct_buf.extend_from_slice(&keccak256(max_fee_rate.as_bytes()));
    struct_buf.extend_from_slice(&encode_address_word(builder_bytes));
    struct_buf.extend_from_slice(&encode_u64_word(nonce));
    let struct_hash = keccak256(&struct_buf);
    Ok(eip712_final_digest(domain_sep, struct_hash))
}

/// Computes the EIP-712 digest for user-signed `ApproveAgent` (`HyperliquidSignTransaction`).
pub fn hl_approve_agent_digest(
    env: HlEnv,
    agent_address: &str,
    agent_name: &str,
    nonce: u64,
) -> Result<[u8; 32], HlError> {
    let agent_bytes = decode_address_20(agent_address)?;
    let domain_sep = eip712_domain_separator(
        "HyperliquidSignTransaction",
        "1",
        HL_USER_SIGNED_CHAIN_ID,
        ZERO_ADDRESS,
    );
    let mut struct_buf = Vec::with_capacity(160);
    struct_buf.extend_from_slice(&keccak256(APPROVE_AGENT_TYPE.as_bytes()));
    struct_buf.extend_from_slice(&keccak256(env.chain_name().as_bytes()));
    struct_buf.extend_from_slice(&encode_address_word(agent_bytes));
    struct_buf.extend_from_slice(&keccak256(agent_name.as_bytes()));
    struct_buf.extend_from_slice(&encode_u64_word(nonce));
    let struct_hash = keccak256(&struct_buf);
    Ok(eip712_final_digest(domain_sep, struct_hash))
}

fn eip712_domain_separator(
    name: &str,
    version: &str,
    chain_id: u64,
    verifying_contract: [u8; 20],
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(160);
    buf.extend_from_slice(&keccak256(EIP712_DOMAIN_TYPE.as_bytes()));
    buf.extend_from_slice(&keccak256(name.as_bytes()));
    buf.extend_from_slice(&keccak256(version.as_bytes()));
    buf.extend_from_slice(&encode_u64_word(chain_id));
    buf.extend_from_slice(&encode_address_word(verifying_contract));
    keccak256(&buf)
}

fn eip712_final_digest(domain_separator: [u8; 32], struct_hash: [u8; 32]) -> [u8; 32] {
    let mut buf = [0_u8; 66];
    let mut vec = Vec::with_capacity(66);
    vec.push(0x19);
    vec.push(0x01);
    vec.extend_from_slice(&domain_separator);
    vec.extend_from_slice(&struct_hash);
    buf.copy_from_slice(&vec);
    keccak256(&buf)
}

fn encode_u64_word(value: u64) -> [u8; 32] {
    let mut word = [0_u8; 32];
    if let Some(tail) = word.get_mut(24..32) {
        tail.copy_from_slice(&value.to_be_bytes());
    }
    word
}

fn encode_address_word(addr: [u8; 20]) -> [u8; 32] {
    let mut word = [0_u8; 32];
    if let Some(tail) = word.get_mut(12..32) {
        tail.copy_from_slice(&addr);
    }
    word
}

fn decode_address_20(raw: &str) -> Result<[u8; 20], HlError> {
    let normalized = hl_normalize_address(raw)?;
    let hex_body = normalized
        .strip_prefix("0x")
        .ok_or_else(|| HlError::signature("hl_address_missing_0x"))?;
    let mut out = [0_u8; 20];
    hex::decode_to_slice(hex_body, &mut out)
        .map_err(|_| HlError::signature("hl_address_hex_decode_failed"))?;
    Ok(out)
}

pub(crate) fn keccak256(data: &[u8]) -> [u8; 32] {
    let digest = Keccak256::digest(data);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}
