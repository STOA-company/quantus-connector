//! Upbit error classification preserving `error.name` (e.g. `no_authorization_ip`).
use qb_http_client::{header::HeaderMap, StatusCode};

use crate::adapters::krw_common::{
    errors::{unwrap_krw_v1_response, KrwV1ErrorPolicy, KrwWireError},
    json::KrwJson,
    KrwVenue,
};

pub(crate) const UPBIT_AUTH_NAMES: &[&str] = &[
    "invalid_query_payload",
    "jwt_verification",
    "invalid_jwt",
    "expired_access_key",
    "no_authorization_ip",
];
pub(crate) const UPBIT_RATE_LIMIT_NAMES: &[&str] = &["too_many_requests"];
pub(crate) const UPBIT_DUPLICATE_ORDER_NAMES: &[&str] = &["duplicated_identifier"];

pub(crate) const UPBIT_ERROR_POLICY: KrwV1ErrorPolicy = KrwV1ErrorPolicy {
    venue: KrwVenue::Upbit,
    auth_names: UPBIT_AUTH_NAMES,
    rate_limit_names: UPBIT_RATE_LIMIT_NAMES,
    duplicate_order_names: UPBIT_DUPLICATE_ORDER_NAMES,
};

pub(crate) fn unwrap_upbit_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    accept_created: bool,
) -> Result<KrwJson, Box<KrwWireError>> {
    unwrap_krw_v1_response(
        UPBIT_ERROR_POLICY,
        status,
        headers,
        raw_body,
        accept_created,
    )
}
