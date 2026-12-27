//! Catalog freshness and origin binding: stale, future, wrong-env, and wrong-origin catalogs fail.
use qb_types::time::FixedClock;
use quantus_connector::{HlEnv, HlErrorKind};
use tokio::runtime::Builder;

use crate::{
    mock_server::{MockHlReply, MockHlServer},
    support::{fetch_hl_catalog, instant_at, sample_meta_and_ctxs_fixture, TestResult, NOW_SECS},
};

#[test]
fn stale_future_and_foreign_catalog_fail_freshness_check() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let observed = FixedClock(instant_at(NOW_SECS)?);
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &observed)?;
    assert_eq!(catalog.resolve_coin("btc-perp")?.asset_index, 0);
    assert_eq!(
        catalog.resolve_verified("XRP")?.asset_index,
        5,
        "forward and reverse index maps agree"
    );
    assert_eq!(
        catalog.resolve_coin("PEPE").err().map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let origin = catalog.source_origin().to_owned();
    // Exactly at the 300s limit is fresh; one second later is stale.
    assert!(catalog
        .verify_fresh_for_origin(HlEnv::Testnet, &origin, instant_at(NOW_SECS + 300)?)
        .is_ok());
    let stale =
        catalog.verify_fresh_for_origin(HlEnv::Testnet, &origin, instant_at(NOW_SECS + 301)?);
    assert_eq!(
        stale.err().map(|e| e.reason),
        Some("hl_catalog_stale".to_owned())
    );
    let future =
        catalog.verify_fresh_for_origin(HlEnv::Testnet, &origin, instant_at(NOW_SECS - 1)?);
    assert_eq!(
        future.err().map(|e| e.reason),
        Some("hl_catalog_timestamp_in_future".to_owned())
    );
    let wrong_env = catalog.verify_fresh_for_origin(HlEnv::Mainnet, &origin, instant_at(NOW_SECS)?);
    assert_eq!(
        wrong_env.err().map(|e| e.reason),
        Some("hl_catalog_env_mismatch".to_owned())
    );
    let wrong_origin = catalog.verify_fresh_for_origin(
        HlEnv::Testnet,
        "https://api.hyperliquid-testnet.xyz",
        instant_at(NOW_SECS)?,
    );
    assert_eq!(
        wrong_origin.err().map(|e| e.reason),
        Some("hl_catalog_origin_mismatch".to_owned())
    );
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
