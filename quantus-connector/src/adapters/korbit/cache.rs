//! 60-second TTL cache for Korbit `currencyPairs` catalogue and per-symbol `tickSizePolicy`.
//!
//! Uses injected `UtcInstant` (from `qb_types::time::Clock`, NEVER `SystemTime::now()` / `Instant::now()`).
//! Never holds `std::sync::Mutex` across `.await`. Never caches empty catalogues or failed policy calls.
use std::{collections::BTreeMap, sync::Mutex};

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::adapters::krw_common::tick::{KrwMarket, KrwTickLadder};

#[derive(Clone)]
pub(crate) struct CatalogueRow {
    pub(crate) market: KrwMarket,
    pub(crate) max_notional: Option<Decimal>,
}

struct CachedCatalogue {
    fetched_at: UtcInstant,
    rows: Vec<CatalogueRow>,
}

struct CachedPolicy {
    fetched_at: UtcInstant,
    ladder: KrwTickLadder,
}

#[derive(Default)]
struct CacheState {
    catalogue: Option<CachedCatalogue>,
    policies: BTreeMap<String, CachedPolicy>,
}

pub(crate) struct KorbitMarketsCache {
    ttl_secs: i64,
    inner: Mutex<CacheState>,
}

impl KorbitMarketsCache {
    pub(crate) fn new(ttl_secs: i64) -> Self {
        Self {
            ttl_secs,
            inner: Mutex::new(CacheState::default()),
        }
    }

    pub(crate) fn get_catalogue(&self, now: UtcInstant) -> Option<Vec<CatalogueRow>> {
        let guard = self.inner.lock().ok()?;
        let cat = guard.catalogue.as_ref()?;
        if is_fresh(cat.fetched_at, now, self.ttl_secs) {
            Some(cat.rows.clone())
        } else {
            None
        }
    }

    /// Stores a non-empty catalogue; empty catalogues are deliberately never cached.
    pub(crate) fn put_catalogue(&self, now: UtcInstant, rows: &[CatalogueRow]) {
        if rows.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.inner.lock() {
            guard.catalogue = Some(CachedCatalogue {
                fetched_at: now,
                rows: rows.to_vec(),
            });
        }
    }

    pub(crate) fn get_policy(&self, native: &str, now: UtcInstant) -> Option<KrwTickLadder> {
        let guard = self.inner.lock().ok()?;
        let entry = guard.policies.get(native)?;
        if is_fresh(entry.fetched_at, now, self.ttl_secs) {
            Some(entry.ladder.clone())
        } else {
            None
        }
    }

    /// Caches only validated tick ladders; `request_failed` / `malformed` are NOT cached so
    /// transient 5xx responses cannot poison the cache for 60 seconds.
    pub(crate) fn put_policy(&self, native: String, now: UtcInstant, ladder: KrwTickLadder) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.policies.insert(
                native,
                CachedPolicy {
                    fetched_at: now,
                    ladder,
                },
            );
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.catalogue = None;
            guard.policies.clear();
        }
    }
}

fn is_fresh(fetched_at: UtcInstant, now: UtcInstant, ttl_secs: i64) -> bool {
    let Some(elapsed) = now
        .utc()
        .unix_timestamp()
        .checked_sub(fetched_at.utc().unix_timestamp())
    else {
        return false;
    };
    elapsed >= 0 && elapsed < ttl_secs
}
