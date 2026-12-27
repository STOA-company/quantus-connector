//! JSON request-envelope and response extraction helpers for GRVT Builder Connect.
use serde_json::{json, Value};

use crate::adapters::grvt::{
    connect_wire::AuthorizeDispatchCtx,
    env::grvt_is_valid_sub_account_id,
    signing::{GRVT_BUILDER_FEE_STR, GRVT_PERMISSION_TRADE},
};

pub(crate) fn build_authorize_payload(ctx: &AuthorizeDispatchCtx<'_>) -> Value {
    json!({
        "main_account_id": ctx.claims.main,
        "builder_account_id": ctx.claims.builder,
        "max_futures_fee_rate": GRVT_BUILDER_FEE_STR,
        "max_spot_fee_rate": GRVT_BUILDER_FEE_STR,
        "signature": {
            "signer": ctx.wallet,
            "r": ctx.sig.r,
            "s": ctx.sig.s,
            "v": ctx.sig.v,
            "expiration": ctx.claims.exp_ns.to_string(),
            "nonce": ctx.claims.nonce,
            "chain_id": ctx.env.chain_id().to_string(),
        },
        "builder_api_key_label": sanitize_label(&ctx.req.label),
        "builder_api_key_signer": ctx.claims.signer,
        "builder_api_key_permissions": GRVT_PERMISSION_TRADE,
    })
}

pub(crate) fn extract_sub_account_ids(reply: &Value) -> Vec<String> {
    let raw = reply.get("sub_account_ids").or_else(|| {
        reply
            .get("result")
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("sub_account_ids"))
    });
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(s) if grvt_is_valid_sub_account_id(s) => Some(s.clone()),
            Value::Number(n) => n
                .as_u64()
                .map(|v| v.to_string())
                .filter(|s| grvt_is_valid_sub_account_id(s)),
            Value::Null
            | Value::Bool(_)
            | Value::Array(_)
            | Value::Object(_)
            | Value::String(_) => None,
        })
        .collect()
}

pub(crate) fn extract_api_key(reply: &Value) -> Option<String> {
    let direct = reply.get("api_key").and_then(Value::as_str);
    let nested = reply
        .get("result")
        .and_then(Value::as_object)
        .and_then(|obj| obj.get("api_key"))
        .and_then(Value::as_str);
    direct
        .or(nested)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn sanitize_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let source = if trimmed.is_empty() {
        "quantus"
    } else {
        trimmed
    };
    let clean: String = source
        .chars()
        .filter(|c| !c.is_control())
        .take(32)
        .collect();
    if clean.is_empty() {
        "quantus".to_owned()
    } else {
        clean
    }
}
