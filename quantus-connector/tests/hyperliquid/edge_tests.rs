//! Hyperliquid edge cases: `builder.s` bounds, nonce clock faults and threads, extreme decimals,
//! approval payload guards, and reconcile conservation.
use std::{collections::BTreeSet, sync::Arc, thread};

use qb_types::{time::Clock, Observed};
use quantus_connector::{
    hl_build_approve_builder_fee_json, hl_derive_cloid, hl_format_decimal_wire,
    hl_round_perp_price, hl_round_size_down, hl_validate_perp_price, hl_validate_size, Broker,
    BrokerConfig, HlBuilderConfig, HlConfig, HlEnv, HlError, HlFeatureGate, HlNoncePool,
    HlReconcileTarget, HlSubBuilderSlot, Mode, OrderSide, ReconcileStatus, HL_ZERO_ADDRESS,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use tokio::runtime::Builder;

use crate::{
    audit_reconcile_tests::{order_status_reply, seed_unknown_order},
    hl_terminal_mcp_tests::slot_addr,
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, hl_account, hl_intent, hl_scope, sample_meta_and_ctxs_fixture, test_clock,
        test_deadline, TestResult, TEST_BUILDER_ADDR, TEST_USER_ADDR,
    },
};

const NOW_MS: u64 = 1_763_769_600_000;
const YEAR_9999_MS: u64 = 253_402_300_799_999;

fn reason<T>(result: Result<T, HlError>) -> String {
    result.err().map_or_else(String::new, |err| err.reason)
}

#[test]
fn sub_builder_bounds_cover_counts_shares_and_address_case() -> TestResult {
    let attach = |rows: &[(String, u32)]| -> Result<HlBuilderConfig, HlError> {
        let slots: Result<Vec<_>, _> = rows
            .iter()
            .map(|(addr, share)| HlSubBuilderSlot::new(addr, *share, None))
            .collect();
        HlBuilderConfig::new(TEST_BUILDER_ADDR, 20)?.with_sub_builders(slots?)
    };
    let even = |count: u8, share: u32| -> Vec<(String, u32)> {
        (1..=count).map(|byte| (slot_addr(byte), share)).collect()
    };
    let hex_letters = format!("0x{}", "ab".repeat(20));
    let upper = format!("0X{}", "AB".repeat(20));
    let cases = [
        (even(0, 1), ""),
        (even(1, 100_000), ""),
        (even(5, 20_000), ""),
        (even(6, 1), "hl_sub_builder_too_many_slots"),
        (even(1, 0), "hl_sub_builder_zero_share"),
        (even(1, 100_001), "hl_sub_builder_share_exceeds_total"),
        (even(5, 20_001), "hl_sub_builder_share_sum_exceeds_total"),
        (even(1, u32::MAX), "hl_sub_builder_share_exceeds_total"),
        (
            vec![(hex_letters, 1), (upper, 1)],
            "hl_sub_builder_duplicate_address",
        ),
        (
            vec![(TEST_BUILDER_ADDR.to_uppercase(), 1)],
            "hl_sub_builder_is_primary_builder",
        ),
        (
            vec![(HL_ZERO_ADDRESS.to_owned(), 1)],
            "hl_builder_zero_address",
        ),
        (
            vec![(format!("0x{}", "zz".repeat(20)), 1)],
            "hl_address_invalid_hex_len",
        ),
        (vec![("ab".repeat(20), 1)], "hl_address_missing_0x"),
    ];
    for (rows, want) in cases {
        assert_eq!(reason(attach(&rows)), want, "{rows:?}");
    }
    assert!(attach(&[])?.sub_builders.is_empty());
    Ok(())
}

#[test]
fn implausible_clock_values_do_not_brick_the_signer() -> TestResult {
    let pool = HlNoncePool::new();
    let next = |now| pool.next_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR, now);
    assert_eq!(next(NOW_MS)?, NOW_MS);
    // Nanoseconds passed as milliseconds, a saturated clock, and the first value out of range.
    for bad in [NOW_MS * 1_000_000, u64::MAX, YEAR_9999_MS + 1] {
        assert_eq!(reason(next(bad)), "hl_nonce_implausible_timestamp");
        assert_eq!(
            reason(pool.seed_floor_for_env(HlEnv::Testnet, TEST_USER_ADDR, bad)),
            "hl_nonce_implausible_timestamp"
        );
    }
    assert_eq!(next(NOW_MS + 5)?, NOW_MS + 5);
    assert_eq!(next(NOW_MS - 60_000)?, NOW_MS + 6);
    Ok(())
}

#[test]
fn a_clock_at_the_upper_bound_leaves_the_signer_usable() -> TestResult {
    const DAY_MS: u64 = 86_400_000;
    let implausible = "hl_nonce_implausible_timestamp";
    let pool = HlNoncePool::new();
    let next = |now| pool.next_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR, now);
    let seed = |floor| pool.seed_floor_for_env(HlEnv::Testnet, TEST_USER_ADDR, floor);
    // On a fresh signer and on a used one, no reading near the bound is stored.
    for want in [NOW_MS + 7, NOW_MS + 8] {
        for bad in [YEAR_9999_MS, YEAR_9999_MS - 1, YEAR_9999_MS - DAY_MS] {
            assert_eq!(reason(next(bad)), implausible, "{bad}");
        }
        assert_eq!(reason(seed(YEAR_9999_MS)), implausible);
        let restored = next(NOW_MS + 7)?;
        assert_eq!(restored, want);
        seed(restored)?;
    }
    // The highest accepted reading still leaves room for later increments.
    let highest = YEAR_9999_MS - DAY_MS - 1;
    assert_eq!(next(highest)?, highest);
    assert_eq!(next(NOW_MS + 9)?, highest + 1);
    // An exhausted signer fails closed without storing the rejected candidate.
    seed(YEAR_9999_MS - 1)?;
    assert_eq!(reason(next(NOW_MS + 10)), implausible);
    assert_eq!(
        pool.last_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR)?,
        Some(YEAR_9999_MS - 1)
    );
    Ok(())
}

#[test]
fn a_clock_at_the_upper_bound_never_reaches_the_durable_nonce() -> TestResult {
    let (pool, ledger, at) = (
        HlNoncePool::new(),
        HlTestLedger::new(),
        test_clock()?.now()?,
    );
    let rt = Builder::new_current_thread().build()?;
    let allocate = |now| {
        rt.block_on(pool.allocate_with_ledger(
            HlEnv::Testnet,
            TEST_USER_ADDR,
            now,
            at,
            Mode::Live,
            &ledger,
        ))
    };
    assert_eq!(
        reason(allocate(YEAR_9999_MS)),
        "hl_nonce_implausible_timestamp"
    );
    assert_eq!(allocate(NOW_MS + 7)?, NOW_MS + 7);
    assert_eq!(allocate(NOW_MS + 7)?, NOW_MS + 8);
    Ok(())
}

#[test]
fn nonces_are_unique_and_increasing_across_threads_with_skewed_clocks() -> TestResult {
    let pool = Arc::new(HlNoncePool::new());
    let workers: Vec<_> = (0..8_u64)
        .map(|worker| {
            let pool = Arc::clone(&pool);
            thread::spawn(move || -> Result<Vec<u64>, String> {
                (0..200_u64)
                    .map(|step| {
                        // Every worker sees a different, partly backwards, clock.
                        let now = NOW_MS + (step * 7) % 50 - worker * 3;
                        pool.next_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR, now)
                            .map_err(|err| err.reason)
                    })
                    .collect()
            })
        })
        .collect();
    let mut all = BTreeSet::new();
    for worker in workers {
        let seen = worker.join().map_err(|_| "worker panicked")??;
        assert!(seen.windows(2).all(|pair| pair.first() < pair.last()));
        all.extend(seen);
    }
    assert_eq!(all.len(), 1_600);
    assert_eq!(
        pool.last_nonce_for_env(HlEnv::Testnet, TEST_USER_ADDR)?,
        all.last().copied()
    );
    Ok(())
}

#[test]
fn extreme_ticks_and_lots_stay_plain_decimal_and_never_round_to_zero() -> TestResult {
    let tiny = Decimal::new(1, 28);
    assert_eq!(hl_format_decimal_wire(dec("0.00000001")?)?, "0.00000001");
    assert_eq!(
        hl_format_decimal_wire(Decimal::MAX)?,
        "79228162514264337593543950335"
    );
    assert!(hl_format_decimal_wire(tiny).is_err());
    for places in [0, 6] {
        assert!(hl_round_size_down(tiny, places).is_err());
        assert!(hl_round_perp_price(tiny, places, false).is_err());
        assert!(hl_round_size_down(Decimal::MAX, places)? <= Decimal::MAX);
        assert_eq!(hl_validate_perp_price(Decimal::MAX, places)?, Decimal::MAX);
    }
    assert_eq!(hl_round_size_down(dec("1.9999999")?, 6)?, dec("1.999999")?);
    assert!(hl_validate_size(dec("0.1")?, 0).is_err());
    assert_eq!(hl_validate_size(dec("1.000")?, 0)?, Decimal::ONE);
    // Rounding up across a power of ten keeps the price valid.
    assert_eq!(
        hl_round_perp_price(dec("99999.5")?, 5, true)?,
        dec("100000")?
    );
    assert_eq!(hl_round_perp_price(dec("9.99999")?, 0, true)?, dec("10")?);
    // Scientific notation is not a wire decimal.
    let fill = |size: &str| {
        json!([{
            "coin": "BTC", "px": "47625", "sz": size, "side": "B", "time": NOW_MS,
            "oid": 1, "tid": 1, "fee": "0"
        }])
    };
    assert!(quantus_connector::hl_parse_user_fills(&fill("0.001")).is_ok());
    for bad in [
        "1e-3",
        "0",
        "-1",
        "",
        "NaN",
        ".5",
        "79228162514264337593543950336",
    ] {
        assert!(
            quantus_connector::hl_parse_user_fills(&fill(bad)).is_err(),
            "{bad:?}"
        );
    }
    Ok(())
}

#[test]
fn approval_payload_refuses_zero_address_zero_nonce_and_bad_rates() -> TestResult {
    let build = |rate: &str, addr: &str, nonce| {
        reason(hl_build_approve_builder_fee_json(
            HlEnv::Testnet,
            rate,
            addr,
            nonce,
        ))
    };
    for good in ["0%", "0.02%", "1%"] {
        assert_eq!(build(good, TEST_BUILDER_ADDR, 1), "");
    }
    for bad in [
        "0.02", "", "%", "-0.01%", "1.001%", "1e-2%", "0.02%%", " 1%",
    ] {
        assert_eq!(
            build(bad, TEST_BUILDER_ADDR, 1),
            "hl_builder_invalid_max_fee_rate",
            "{bad:?}"
        );
    }
    assert_eq!(build("1%", HL_ZERO_ADDRESS, 1), "hl_builder_zero_address");
    assert_eq!(
        build("1%", TEST_BUILDER_ADDR, 0),
        "hl_builder_approve_zero_nonce"
    );
    Ok(())
}

fn fill(size: &str, time_ms: u64, tid: u64) -> Value {
    json!({
        "coin": "BTC", "px": "47625", "sz": size, "side": "B", "time": time_ms, "oid": 8001,
        "tid": tid, "fee": "0.03", "feeToken": "USDC", "crossed": true, "closedPnl": "0",
        "hash": "0xf"
    })
}

/// Remaining size, order status, fills, then `Ok((filled, cancelled))` or the refusal reason.
type Step = (
    &'static str,
    &'static str,
    Value,
    Result<(&'static str, &'static str), &'static str>,
);

fn run_steps(steps: &[Step]) -> TestResult {
    let cloid = hl_derive_cloid(&hl_intent("BTC", OrderSide::Buy, 1))?;
    let mut replies = vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::status(503, "unavailable"),
    ];
    for (remaining, status, fills, _) in steps {
        replies.push(order_status_reply("B", remaining, 8001, &cloid, status));
        replies.push(MockHlReply::ok(fills.clone()));
    }
    let server = MockHlServer::start(replies)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (intent, order, builder) = seed_unknown_order(&rt, &server.origin, &ledger)?;
    let config = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_user_address(TEST_USER_ADDR)
        .with_base_url_override(&server.origin);
    let broker = Broker::read_only(BrokerConfig::new().with_hyperliquid(config))?;
    let target = HlReconcileTarget {
        intent_key: intent.clone(),
        account: hl_account(HlEnv::Testnet, None)?,
        original_request: order,
        builder: Some(builder),
        oid: None,
    };
    let scope = hl_scope(Mode::Demo);
    for (remaining, status, _, want) in steps {
        let seen = rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?;
        match (seen, want) {
            (Observed::Known(snap), Ok((filled, cancelled))) => {
                assert_eq!(snap.status, ReconcileStatus::Closed);
                assert_eq!(snap.cumulative_filled.value(), *filled);
                assert_eq!(snap.confirmed_cancelled.value(), *cancelled);
                assert_eq!(snap.fills.len(), 2);
            }
            (Observed::Unknown { reason }, Err(why)) => {
                assert!(reason.contains(why), "{status} {remaining}: {reason}");
                assert!(!ledger.is_unknown_resolved(&intent));
            }
            (seen, want) => return Err(format!("{status}: {seen:?} != {want:?}").into()),
        }
    }
    drop(server.finish()?);
    Ok(())
}

#[test]
fn reconcile_conserves_cancel_after_partial_and_refuses_overfill_and_zero_size() -> TestResult {
    let (a, b) = (
        fill("0.003", NOW_MS + 1, 501),
        fill("0.001", NOW_MS + 2, 502),
    );
    let over = fill("0.012", NOW_MS, 500);
    let zero = fill("0", NOW_MS, 500);
    let missing = "hl_reconcile_missing_fills_for_canceled_order";
    let contradictory = "hl_reconcile_open_status_zero_remaining";
    run_steps(&[
        (
            "0.006",
            "canceled",
            json!([over]),
            Err("hl_reconcile_overfilled"),
        ),
        (
            "0.006",
            "canceled",
            json!([zero]),
            Err("hl_non_positive_sz"),
        ),
        ("0.006", "canceled", json!([a]), Err(missing)),
        ("0", "open", json!([a, b]), Err(contradictory)),
        (
            "0",
            "filled",
            json!([a, b]),
            Err("hl_reconcile_filled_sum_mismatch"),
        ),
        // Newest first with a repeated row, as overlapping pages return them.
        (
            "0.006",
            "canceled",
            json!([b, a, b]),
            Ok(("0.004", "0.006")),
        ),
    ])
}
