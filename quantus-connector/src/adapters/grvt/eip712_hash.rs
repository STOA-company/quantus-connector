//! Pure EIP-712 `keccak256` encoding and digest calculation for GRVT's 4 allowlisted schemas.
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde_json::{Map, Value};
use sha3::{Digest, Keccak256};

use crate::adapters::grvt::{
    eip712_encode::{
        encode_primitive, is_solidity_primitive, keccak256, parse_array_type, strip_array_suffixes,
    },
    signing::{
        grvt_require_zero_builder_fee, GrvtEip712Domain, GrvtEip712Field, GrvtEip712PrimaryType,
        GrvtEip712TypedData, GrvtSignError, GRVT_BUILDER_FEE_UINT32, GRVT_DOMAIN_NAME,
        GRVT_DOMAIN_VERSION, GRVT_PERMISSION_TRADE,
    },
};

const EIP712_DOMAIN_TYPE_STR: &str = "EIP712Domain(string name,string version,uint256 chainId)";
const MAX_ENCODE_DEPTH: usize = 16;
const FORBIDDEN_TYPE_WORDS: &[&str] = &["withdraw", "transfer", "vault", "deposit", "bridge"];

/// Computes `keccak256(0x19 || 0x01 || domainSeparator || hashStruct)` for GRVT's 4 schemas.
pub fn grvt_eip712_digest(typed_data: &GrvtEip712TypedData) -> Result<[u8; 32], GrvtSignError> {
    reject_forbidden_type_names(&typed_data.types)?;
    validate_domain_type_entry(&typed_data.types)?;
    enforce_primary_type_invariants(typed_data)?;
    let domain_sep = grvt_eip712_domain_separator(&typed_data.domain)?;
    let struct_hash = grvt_eip712_struct_hash(typed_data)?;
    let mut hasher = Keccak256::new();
    hasher.update([0x19_u8, 0x01_u8]);
    hasher.update(domain_sep);
    hasher.update(struct_hash);
    Ok(hasher.finalize().into())
}

/// Computes `domainSeparator` for `EIP712Domain(string name,string version,uint256 chainId)`.
pub(crate) fn grvt_eip712_domain_separator(
    domain: &GrvtEip712Domain,
) -> Result<[u8; 32], GrvtSignError> {
    if domain.name != GRVT_DOMAIN_NAME {
        return Err(GrvtSignError::InvalidTypedData("invalid_domain_name"));
    }
    if domain.version != GRVT_DOMAIN_VERSION {
        return Err(GrvtSignError::InvalidTypedData("invalid_domain_version"));
    }
    if domain.chain_id == 0 {
        return Err(GrvtSignError::InvalidTypedData("invalid_domain_chain_id"));
    }
    let mut chain_bytes = [0_u8; 32];
    if let Some(tail) = chain_bytes.get_mut(24..32) {
        tail.copy_from_slice(&domain.chain_id.to_be_bytes());
    }
    let mut hasher = Keccak256::new();
    hasher.update(keccak256(EIP712_DOMAIN_TYPE_STR.as_bytes()));
    hasher.update(keccak256(domain.name.as_bytes()));
    hasher.update(keccak256(domain.version.as_bytes()));
    hasher.update(chain_bytes);
    Ok(hasher.finalize().into())
}

/// Computes `hashStruct(primaryType, message)` for a validated GRVT typed-data payload.
pub(crate) fn grvt_eip712_struct_hash(
    typed_data: &GrvtEip712TypedData,
) -> Result<[u8; 32], GrvtSignError> {
    hash_struct(
        typed_data.primary_type.as_str(),
        &typed_data.message,
        &typed_data.types,
        0,
    )
}

/// Builds canonical EIP-712 `encodeType(primaryType)` (primary first, deps sorted & deduped).
pub(crate) fn grvt_eip712_encode_type(
    primary_type: &str,
    types: &BTreeMap<String, Vec<GrvtEip712Field>>,
) -> Result<String, GrvtSignError> {
    validate_identifier(primary_type)?;
    if !types.contains_key(primary_type) {
        return Err(GrvtSignError::InvalidTypedData("missing_primary_type"));
    }
    let mut visited = BTreeSet::new();
    let mut deps = BTreeSet::new();
    let mut queue = VecDeque::from([primary_type.to_owned()]);
    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr.clone()) {
            continue;
        }
        let fields = types
            .get(&curr)
            .ok_or(GrvtSignError::InvalidTypedData("unknown_referenced_type"))?;
        validate_struct_fields(fields)?;
        for field in fields {
            let base = strip_array_suffixes(&field.field_type)?;
            if is_solidity_primitive(base) {
                continue;
            }
            if base == "EIP712Domain" {
                return Err(GrvtSignError::InvalidTypedData("invalid_nested_domain"));
            }
            if !types.contains_key(base) {
                return Err(GrvtSignError::InvalidTypedData("unsupported_field_type"));
            }
            validate_identifier(base)?;
            if base != primary_type {
                deps.insert(base.to_owned());
            }
            if !visited.contains(base) {
                queue.push_back(base.to_owned());
            }
        }
    }
    let mut out = String::new();
    append_type_definition(&mut out, primary_type, types)?;
    for dep in deps {
        append_type_definition(&mut out, &dep, types)?;
    }
    Ok(out)
}

fn hash_struct(
    type_name: &str,
    obj: &Map<String, Value>,
    types: &BTreeMap<String, Vec<GrvtEip712Field>>,
    depth: usize,
) -> Result<[u8; 32], GrvtSignError> {
    if depth > MAX_ENCODE_DEPTH {
        return Err(GrvtSignError::InvalidTypedData("max_depth_exceeded"));
    }
    let type_hash = keccak256(grvt_eip712_encode_type(type_name, types)?.as_bytes());
    let fields = types
        .get(type_name)
        .ok_or(GrvtSignError::InvalidTypedData("missing_struct_type"))?;
    for field in fields {
        if !obj.contains_key(&field.name) {
            return Err(GrvtSignError::InvalidTypedData("missing_field"));
        }
    }
    if obj.len() != fields.len() {
        return Err(GrvtSignError::InvalidTypedData("unexpected_field"));
    }
    let mut hasher = Keccak256::new();
    hasher.update(type_hash);
    for field in fields {
        let val = obj
            .get(&field.name)
            .ok_or(GrvtSignError::InvalidTypedData("missing_field"))?;
        hasher.update(encode_value(&field.field_type, val, types, depth + 1)?);
    }
    Ok(hasher.finalize().into())
}

fn encode_value(
    type_name: &str,
    value: &Value,
    types: &BTreeMap<String, Vec<GrvtEip712Field>>,
    depth: usize,
) -> Result<[u8; 32], GrvtSignError> {
    if depth > MAX_ENCODE_DEPTH {
        return Err(GrvtSignError::InvalidTypedData("max_depth_exceeded"));
    }
    if let Some((inner_type, fixed_len)) = parse_array_type(type_name)? {
        let items = value
            .as_array()
            .ok_or(GrvtSignError::InvalidTypedData("expected_array"))?;
        if fixed_len.is_some_and(|exp| items.len() != exp) {
            return Err(GrvtSignError::InvalidTypedData("array_length_mismatch"));
        }
        let mut hasher = Keccak256::new();
        for item in items {
            hasher.update(encode_value(inner_type, item, types, depth + 1)?);
        }
        return Ok(hasher.finalize().into());
    }
    if is_solidity_primitive(type_name) {
        return encode_primitive(type_name, value);
    }
    if type_name != "EIP712Domain" && types.contains_key(type_name) {
        let obj = value
            .as_object()
            .ok_or(GrvtSignError::InvalidTypedData("expected_struct_object"))?;
        return hash_struct(type_name, obj, types, depth + 1);
    }
    Err(GrvtSignError::InvalidTypedData("unsupported_type"))
}

fn append_type_definition(
    out: &mut String,
    type_name: &str,
    types: &BTreeMap<String, Vec<GrvtEip712Field>>,
) -> Result<(), GrvtSignError> {
    let fields = types
        .get(type_name)
        .ok_or(GrvtSignError::InvalidTypedData("missing_struct_type"))?;
    out.push_str(type_name);
    out.push('(');
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(&field.field_type);
        out.push(' ');
        out.push_str(&field.name);
    }
    out.push(')');
    Ok(())
}

fn validate_struct_fields(fields: &[GrvtEip712Field]) -> Result<(), GrvtSignError> {
    if fields.is_empty() {
        return Err(GrvtSignError::InvalidTypedData("empty_struct_fields"));
    }
    let mut names = BTreeSet::new();
    for field in fields {
        validate_identifier(&field.name)?;
        if !names.insert(field.name.as_str()) {
            return Err(GrvtSignError::InvalidTypedData("duplicate_field_name"));
        }
    }
    Ok(())
}

fn validate_identifier(name: &str) -> Result<(), GrvtSignError> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(GrvtSignError::InvalidTypedData("invalid_identifier"));
    }
    Ok(())
}

fn reject_forbidden_type_names(
    types: &BTreeMap<String, Vec<GrvtEip712Field>>,
) -> Result<(), GrvtSignError> {
    for type_name in types.keys() {
        let lower = type_name.to_ascii_lowercase();
        if FORBIDDEN_TYPE_WORDS.iter().any(|word| lower.contains(word)) {
            return Err(GrvtSignError::InvalidTypedData(
                "forbidden_money_movement_type",
            ));
        }
    }
    Ok(())
}

fn validate_domain_type_entry(
    types: &BTreeMap<String, Vec<GrvtEip712Field>>,
) -> Result<(), GrvtSignError> {
    let Some(domain_fields) = types.get("EIP712Domain") else {
        return Ok(());
    };
    let expected = [
        ("name", "string"),
        ("version", "string"),
        ("chainId", "uint256"),
    ];
    let exact = domain_fields.len() == expected.len()
        && domain_fields
            .iter()
            .zip(expected.iter())
            .all(|(f, (n, t))| f.name == *n && f.field_type == *t);
    if !exact {
        return Err(GrvtSignError::InvalidTypedData("invalid_domain_type"));
    }
    Ok(())
}

fn enforce_primary_type_invariants(typed_data: &GrvtEip712TypedData) -> Result<(), GrvtSignError> {
    match typed_data.primary_type {
        GrvtEip712PrimaryType::Order => {
            if typed_data.message.contains_key("builderFee") {
                return Err(GrvtSignError::InvalidTypedData("unexpected_field"));
            }
            Ok(())
        }
        GrvtEip712PrimaryType::OrderWithBuilderFee => {
            require_schema_field(typed_data, "OrderWithBuilderFee", "builder", "address")?;
            require_schema_field(typed_data, "OrderWithBuilderFee", "builderFee", "uint32")?;
            require_zero_uint32_field(typed_data.message.get("builderFee"))
        }
        GrvtEip712PrimaryType::WalletLogin => Ok(()),
        GrvtEip712PrimaryType::AddAccountSignerWithBuilder => {
            for (name, ty) in [
                ("permissions", "string"),
                ("maxFutureFeeRate", "uint32"),
                ("maxSpotFeeRate", "uint32"),
            ] {
                require_schema_field(typed_data, "AddAccountSignerWithBuilder", name, ty)?;
            }
            if typed_data.message_str("permissions") != Some(GRVT_PERMISSION_TRADE) {
                return Err(GrvtSignError::InvalidTypedData(
                    "add_signer_permissions_must_be_trade",
                ));
            }
            require_zero_uint32_field(typed_data.message.get("maxFutureFeeRate"))?;
            require_zero_uint32_field(typed_data.message.get("maxSpotFeeRate"))
        }
    }
}

fn require_schema_field(
    td: &GrvtEip712TypedData,
    struct_name: &str,
    name: &str,
    ty: &str,
) -> Result<(), GrvtSignError> {
    let fields = td
        .types
        .get(struct_name)
        .ok_or(GrvtSignError::InvalidTypedData("missing_primary_type"))?;
    if !fields.iter().any(|f| f.name == name && f.field_type == ty) {
        return Err(GrvtSignError::InvalidTypedData(
            "missing_required_schema_field",
        ));
    }
    Ok(())
}

fn require_zero_uint32_field(val: Option<&Value>) -> Result<(), GrvtSignError> {
    match val {
        Some(Value::Number(num)) if num.as_u64() == Some(u64::from(GRVT_BUILDER_FEE_UINT32)) => {
            Ok(())
        }
        Some(Value::String(text)) => {
            grvt_require_zero_builder_fee(text)?;
            if text.parse::<u32>().ok() == Some(GRVT_BUILDER_FEE_UINT32) {
                Ok(())
            } else {
                Err(GrvtSignError::BuilderFeeNonZero)
            }
        }
        Some(
            Value::Number(_) | Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_),
        )
        | None => Err(GrvtSignError::BuilderFeeNonZero),
    }
}
