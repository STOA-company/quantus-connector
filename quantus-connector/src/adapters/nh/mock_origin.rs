//! Opt-in (`allow_official_mock_server`) NH official mock server origin guards.
//!
//! `NhEnv::Prod`, `Mode::Live`, and the official production order/account origin stay blocked.
use crate::{
    adapters::nh::{
        env::{
            is_allowed_nh_read_post_path, nh_validate_mock_origin, require_mock_env,
            require_mock_env_and_host_for_write, validate_read_origin, validate_read_origins,
            NhBrand, NhEnv,
        },
        errors::NhOrderError,
    },
    core::ConnectorError,
};

/// Read paths allowed toward the official auth/quote origin (`api.*plug.com`); 1:1 with
/// Origin used by the authentication client.
pub(crate) const NH_AUTH_ORIGIN_READ_PATHS: &[&str] = &[
    "/n2/acctinfo",
    "/krstock/quote/v1/currentPrice",
    "/gbstock/quote/v1/current",
];

const LIVE_FORBIDDEN: &str = "nh_live_mode_forbidden";
const PROD_HOST_FORBIDDEN: &str = "nh_prod_host_forbidden";
const HOST_NOT_ALLOWLISTED: &str = "nh_mock_host_not_allowlisted";
const ORIGINS_MUST_MATCH: &str = "nh_read_origins_must_match";
const INVALID_ORIGIN: &str = "invalid_base_url_origin";

#[derive(Clone, Copy, PartialEq, Eq)]
enum OriginClass {
    Loopback,
    Vendor,
    Invalid,
    External,
}

fn classify(origin: &str) -> OriginClass {
    match nh_validate_mock_origin(origin) {
        Ok(()) => OriginClass::Loopback,
        Err(err) => {
            if matches!(err, ConnectorError::Unsupported { .. }) {
                OriginClass::Vendor
            } else if matches!(&err, ConnectorError::InvalidConfig { reason } if reason == INVALID_ORIGIN)
            {
                OriginClass::Invalid
            } else {
                OriginClass::External
            }
        }
    }
}

/// Official mock pair (`origin` = brand `moapi`; auth = brand `moapi` or brand `api`) or loopback pair.
fn is_permitted_pair(brand: NhBrand, origin: &str, auth_origin: &str) -> bool {
    let both_loopback =
        classify(origin) == OriginClass::Loopback && classify(auth_origin) == OriginClass::Loopback;
    let official = origin == brand.mock_order_base_url()
        && (auth_origin == brand.mock_order_base_url() || auth_origin == brand.prod_api_base_url());
    both_loopback || official
}

/// Stable rejection reason for an origin pair that failed [`is_permitted_pair`].
///
/// A vendor base `origin` other than the brand's own official mock origin is a production host
/// and is refused as such even when `auth_origin` is loopback.
fn rejection_reason(brand: NhBrand, origin: &str, auth_origin: &str) -> &'static str {
    let (first, second) = (classify(origin), classify(auth_origin));
    if first == OriginClass::Vendor && origin != brand.mock_order_base_url() {
        return PROD_HOST_FORBIDDEN;
    }
    let mixed = matches!(
        (first, second),
        (
            OriginClass::Loopback | OriginClass::Vendor,
            OriginClass::Loopback
        ) | (OriginClass::Loopback, OriginClass::Vendor)
    );
    if mixed {
        ORIGINS_MUST_MATCH
    } else if first == OriginClass::Vendor || second == OriginClass::Vendor {
        PROD_HOST_FORBIDDEN
    } else if first == OriginClass::Invalid || second == OriginClass::Invalid {
        INVALID_ORIGIN
    } else {
        HOST_NOT_ALLOWLISTED
    }
}

fn reject_connector(brand: NhBrand, origin: &str, auth_origin: &str) -> ConnectorError {
    let reason = rejection_reason(brand, origin, auth_origin);
    if reason == PROD_HOST_FORBIDDEN {
        ConnectorError::unsupported(reason)
    } else {
        ConnectorError::invalid_config(reason)
    }
}

/// Layer 1 read origin guard with the explicit official-mock opt-in.
pub(crate) fn validate_nh_read_origins_with_mock_opt_in(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    auth_origin: &str,
    approved_external_read: bool,
    allow_official_mock: bool,
) -> Result<(), ConnectorError> {
    if approved_external_read {
        let official_mock = env == NhEnv::Mock
            && allow_official_mock
            && origin == brand.mock_order_base_url()
            && auth_origin == brand.prod_api_base_url();
        if official_mock {
            return Ok(());
        }
        return validate_read_origins(env, brand, origin, auth_origin, true);
    }
    if !allow_official_mock {
        return validate_read_origins(env, brand, origin, auth_origin, false);
    }
    require_mock_env(env)?;
    if is_permitted_pair(brand, origin, auth_origin) {
        return Ok(());
    }
    Err(reject_connector(brand, origin, auth_origin))
}

/// Layer 4 write origin guard (`NhOrderClient::new` and every write entrypoint).
pub(crate) fn validate_nh_write_origins(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    auth_origin: &str,
    allow_official_mock: bool,
) -> Result<(), NhOrderError> {
    if env.is_prod() {
        return Err(NhOrderError::pre_send_rejected(LIVE_FORBIDDEN));
    }
    if !allow_official_mock {
        require_mock_env_and_host_for_write(env, origin)?;
        return require_mock_env_and_host_for_write(env, auth_origin);
    }
    if is_permitted_pair(brand, origin, auth_origin) {
        return Ok(());
    }
    let reason = rejection_reason(brand, origin, auth_origin);
    if reason == PROD_HOST_FORBIDDEN {
        Err(NhOrderError::pre_send_rejected(reason))
    } else {
        Err(NhOrderError::invalid_config(reason))
    }
}

/// Reconcile origin guard: never accepts an external-read approval, `Prod` is always refused.
pub(crate) fn validate_nh_reconcile_origins(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    auth_origin: &str,
    allow_official_mock: bool,
) -> Result<(), ConnectorError> {
    require_mock_env(env)?;
    if allow_official_mock {
        validate_nh_read_origins_with_mock_opt_in(env, brand, origin, auth_origin, false, true)
    } else {
        validate_read_origins(env, brand, origin, auth_origin, false)
    }
}

/// Token issuance origin guard: loopback, or the brand's own official `api` origin when opted in.
pub(crate) fn validate_nh_token_issue_origin(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    allow_official_mock: bool,
) -> Result<(), ConnectorError> {
    require_mock_env(env)?;
    if allow_official_mock && origin == brand.prod_api_base_url() {
        return Ok(());
    }
    nh_validate_mock_origin(origin)
}

/// Layer 2 (`post_raw`) path-and-origin pin for every outgoing NH POST.
pub(crate) fn is_permitted_post_target(
    env: NhEnv,
    brand: NhBrand,
    target_origin: &str,
    path: &str,
    approved_external_read: bool,
    allow_official_mock: bool,
) -> bool {
    let loopback = !env.is_prod() && nh_validate_mock_origin(target_origin).is_ok();
    let official_mock = !env.is_prod() && allow_official_mock;
    if !is_allowed_nh_read_post_path(path) {
        return loopback || (official_mock && target_origin == brand.mock_order_base_url());
    }
    if approved_external_read && validate_read_origin(env, brand, target_origin, true).is_ok() {
        return true;
    }
    loopback
        || (official_mock
            && (target_origin == brand.mock_order_base_url()
                || (target_origin == brand.prod_api_base_url()
                    && NH_AUTH_ORIGIN_READ_PATHS.contains(&path))))
}
