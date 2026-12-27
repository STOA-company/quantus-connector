//! NH production `acct_type` is limited to the official `01` / `02` allowlist at construction.
use quantus_connector::{Broker, BrokerConfig, ConnectorError, NhEnv, NH_API_BASE_URL};

use crate::server::{nh_config, TestResult};

const APPROVAL: &str = "TEST-1";

fn prod_broker(acct_type: &str) -> Result<Result<(), ConnectorError>, Box<dyn std::error::Error>> {
    let cfg = nh_config(NH_API_BASE_URL)?
        .with_env(NhEnv::Prod)
        .with_acct_type(acct_type);
    Ok(
        Broker::read_only_with_operator_approval(
            BrokerConfig::new().with_nh(cfg),
            APPROVAL,
            "true",
        )
        .map(|_| ()),
    )
}

#[test]
fn nh_prod_rejects_acct_types_outside_official_allowlist_at_construction() -> TestResult {
    for bad in ["03", "99", "00", "1", "001", "ab", ""] {
        assert_eq!(
            prod_broker(bad)?,
            Err(ConnectorError::InvalidConfig {
                reason: "nh_invalid_acct_type".to_owned(),
            }),
            "acct_type {bad:?}"
        );
    }
    Ok(())
}

#[test]
fn nh_prod_accepts_official_acct_types_at_construction() -> TestResult {
    for good in ["01", "02"] {
        assert_eq!(prod_broker(good)?, Ok(()), "acct_type {good:?}");
    }
    Ok(())
}
