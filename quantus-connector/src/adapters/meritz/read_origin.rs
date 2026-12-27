//! Meritz read-only origin gate: loopback by default, exact official host only when approved.
use crate::{
    adapters::meritz::env::{
        require_loopback_origin, require_mock_env, MeritzEnv, MERITZ_PROD_BASE_URL,
    },
    core::ConnectorError,
};

/// Allows the pinned official read host only for an approved `MeritzEnv::Prod` read-only handle.
/// Everything else must be a mock environment on a loopback origin.
pub(crate) fn validate_meritz_read_origin(
    env: MeritzEnv,
    origin: &str,
    approved: bool,
) -> Result<(), ConnectorError> {
    if approved && env == MeritzEnv::Prod && origin == MERITZ_PROD_BASE_URL {
        return Ok(());
    }
    require_mock_env(env)?;
    require_loopback_origin(origin)
}
