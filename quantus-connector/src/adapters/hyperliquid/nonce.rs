//! Signer-scoped atomic monotonic millisecond nonce allocator backed by [`OrderLedgerPort`].
//!
//! Hyperliquid tracks nonce uniqueness per signer address across ALL vaults and subaccounts.
//! `HlNoncePool::shared_for_signer(env, signer)` ensures independently constructed master and vault
//! clients sharing a signer share ONE process-wide allocator, while `allocate_with_ledger` durably
//! reserves the high-water mark via `OrderLedgerPort::reserve_hl_signer_nonce` before signing so
//! restarts under a regressing clock never reuse a nonce.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock},
};

use qb_types::time::UtcInstant;

use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_address, HlEnv},
        errors::{HlError, HlErrorKind},
    },
    core::Mode,
    order::OrderLedgerPort,
};

/// Exclusive nonce bound, 9999-12-31T23:59:59.999Z. A "millisecond" value from here on is a broken
/// clock or a wrong unit, and keeping it would block every later nonce of the signer.
const NONCE_LIMIT_MS: u64 = 253_402_300_799_999;

/// Exclusive bound for a clock reading, one day below [`NONCE_LIMIT_MS`]: a reading that becomes the
/// stored nonce always leaves room for the increments that follow once the clock recovers.
const CLOCK_LIMIT_MS: u64 = NONCE_LIMIT_MS - 86_400_000;

type SharedPoolRegistry = Mutex<BTreeMap<(HlEnv, String), Arc<HlNoncePool>>>;

static SHARED_SIGNER_POOLS: OnceLock<SharedPoolRegistry> = OnceLock::new();

/// Canonical durable storage namespace key for a Hyperliquid signer's monotonic nonce high-water mark.
pub fn hl_nonce_scope_key(env: HlEnv, signer_address: &str) -> Result<String, HlError> {
    let signer = hl_normalize_address(signer_address)?;
    Ok(format!("hl-nonce:{}:{signer}", env.as_str()))
}

/// Signer-scoped monotonic millisecond nonce allocator keyed by `(HlEnv, normalized_signer_address)`.
#[derive(Debug, Default)]
pub struct HlNoncePool {
    last_by_signer: Mutex<BTreeMap<(HlEnv, String), u64>>,
}

impl HlNoncePool {
    /// Creates an isolated in-memory nonce pool.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the process-wide shared allocator for `(env, signer_address)` so independently
    /// constructed master and vault clients sharing a signer never emit duplicate nonces.
    pub fn shared_for_signer(env: HlEnv, signer_address: &str) -> Result<Arc<Self>, HlError> {
        let signer = hl_normalize_address(signer_address)?;
        let registry = SHARED_SIGNER_POOLS.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut guard = registry
            .lock()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_nonce_registry_poisoned"))?;
        Ok(guard
            .entry((env, signer))
            .or_insert_with(|| Arc::new(Self::new()))
            .clone())
    }

    /// Seeds an in-memory floor nonce for `(env, signer_address)` so subsequent allocations are
    /// strictly greater than `floor_nonce_ms`.
    pub fn seed_floor_for_env(
        &self,
        env: HlEnv,
        signer_address: &str,
        floor_nonce_ms: u64,
    ) -> Result<(), HlError> {
        require_below(floor_nonce_ms, NONCE_LIMIT_MS)?;
        let signer = hl_normalize_address(signer_address)?;
        let mut guard = self
            .last_by_signer
            .lock()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_nonce_pool_poisoned"))?;
        let entry = guard.entry((env, signer)).or_insert(0);
        if floor_nonce_ms > *entry {
            *entry = floor_nonce_ms;
        }
        Ok(())
    }

    /// Allocates the next strictly monotonic millisecond nonce in memory for `(env, signer_address)`.
    pub fn next_nonce_for_env(
        &self,
        env: HlEnv,
        signer_address: &str,
        now_ms: u64,
    ) -> Result<u64, HlError> {
        if now_ms == 0 {
            return Err(HlError::new(
                HlErrorKind::ClockFailure,
                "hl_nonce_zero_timestamp",
            ));
        }
        require_below(now_ms, CLOCK_LIMIT_MS)?;
        let signer = hl_normalize_address(signer_address)?;
        let mut guard = self
            .last_by_signer
            .lock()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_nonce_pool_poisoned"))?;
        let entry = guard.entry((env, signer)).or_insert(0);
        let next = if *entry == 0 {
            now_ms
        } else {
            let bumped = entry
                .checked_add(1)
                .ok_or_else(|| HlError::new(HlErrorKind::ClockFailure, "hl_nonce_overflow"))?;
            now_ms.max(bumped)
        };
        // Checked before the store: a rejected candidate must leave the signer's state untouched.
        require_below(next, NONCE_LIMIT_MS)?;
        *entry = next;
        Ok(next)
    }

    /// Reserves the next strictly monotonic millisecond nonce by coordinating with the durable
    /// `OrderLedgerPort::reserve_hl_signer_nonce` storage port first (mandatory in `Mode::Live`)
    /// and advancing this signer-scoped pool in lockstep.
    pub async fn allocate_with_ledger<L: OrderLedgerPort + ?Sized>(
        &self,
        env: HlEnv,
        signer_address: &str,
        now_ms: u64,
        observed_at: UtcInstant,
        mode: Mode,
        ledger: &L,
    ) -> Result<u64, HlError> {
        let mem_candidate = self.next_nonce_for_env(env, signer_address, now_ms)?;
        let scope_key = hl_nonce_scope_key(env, signer_address)?;
        match ledger
            .reserve_hl_signer_nonce(&scope_key, mem_candidate, observed_at)
            .await
        {
            Ok(reserved) => {
                if reserved < mem_candidate {
                    return Err(HlError::new(
                        HlErrorKind::ClockFailure,
                        "hl_durable_nonce_regressed",
                    ));
                }
                self.seed_floor_for_env(env, signer_address, reserved)?;
                Ok(reserved)
            }
            Err(err) if err.reason == "hl_durable_nonce_unsupported" => {
                if mode == Mode::Live {
                    return Err(HlError::live_mode_forbidden(
                        "hl_live_requires_durable_nonce_store",
                    ));
                }
                Ok(mem_candidate)
            }
            Err(err) => Err(HlError::new(HlErrorKind::LedgerError, err.reason)),
        }
    }

    /// Returns the last allocated or seeded nonce for `(env, signer_address)`, if any.
    pub fn last_nonce_for_env(
        &self,
        env: HlEnv,
        signer_address: &str,
    ) -> Result<Option<u64>, HlError> {
        let signer = hl_normalize_address(signer_address)?;
        let guard = self
            .last_by_signer
            .lock()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_nonce_pool_poisoned"))?;
        Ok(guard.get(&(env, signer)).copied())
    }
}

fn require_below(value_ms: u64, limit_ms: u64) -> Result<(), HlError> {
    if value_ms >= limit_ms {
        return Err(HlError::new(
            HlErrorKind::ClockFailure,
            "hl_nonce_implausible_timestamp",
        ));
    }
    Ok(())
}
