//! Bithumb error classification (`jwt_verification`, `invalid_jwt`, `expired_jwt`, `NotAllowIP`).
//!
//! Catches HTTP 200 error envelopes (`{"error":{"name":404,"message":"Code not found"}}`)
//! and preserves HTTP 429 body & `Retry-After`.
use qb_http_client::{header::HeaderMap, StatusCode};

use crate::adapters::krw_common::{
    errors::{unwrap_krw_v1_response, KrwV1ErrorPolicy, KrwWireError},
    json::KrwJson,
    KrwVenue,
};

pub(crate) const BITHUMB_AUTH_NAMES: &[&str] = &[
    "jwt_verification",
    "invalid_jwt",
    "expired_jwt",
    "NotAllowIP",
];

pub(crate) const BITHUMB_ERROR_POLICY: KrwV1ErrorPolicy = KrwV1ErrorPolicy {
    venue: KrwVenue::Bithumb,
    auth_names: BITHUMB_AUTH_NAMES,
    rate_limit_names: &[],
    duplicate_order_names: &[],
};

pub(crate) fn unwrap_bithumb_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    accept_created: bool,
) -> Result<KrwJson, Box<KrwWireError>> {
    unwrap_krw_v1_response(
        BITHUMB_ERROR_POLICY,
        status,
        headers,
        raw_body,
        accept_created,
    )
}
