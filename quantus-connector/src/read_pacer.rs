//! Minimum gap between requests to an official broker host.
//!
//! The brokers refuse bursts, and a refused read looks like a broken account. Loopback replays
//! are not paced.
use std::time::Duration;

use tokio::{
    sync::Mutex,
    time::{sleep_until, Instant},
};

use crate::core::Venue;

pub(crate) struct ReadPacer {
    gap: Option<Duration>,
    next: Mutex<Option<Instant>>,
}

impl ReadPacer {
    pub(crate) fn new(venue: Venue, official_host: bool) -> Self {
        Self::with_gap(official_host.then(|| official_gap(venue)).flatten())
    }

    fn with_gap(gap: Option<Duration>) -> Self {
        Self {
            gap,
            next: Mutex::new(None),
        }
    }

    /// Waits for this request's turn. The caller's deadline still bounds the request itself.
    pub(crate) async fn turn(&self) {
        let Some(gap) = self.gap else { return };
        let mut next = self.next.lock().await;
        if let Some(at) = *next {
            sleep_until(at).await;
        }
        *next = Some(Instant::now() + gap);
    }
}

/// - LS publishes one `CSPAQ12200` per second.
/// - Kiwoom allows three `kt00018` per second.
/// - NH publishes five requests per second.
/// - KB publishes no number, so it gets two per second.
fn official_gap(venue: Venue) -> Option<Duration> {
    let millis = match venue {
        Venue::Ls => 1_100,
        Venue::Kiwoom => 400,
        Venue::Nh => 250,
        Venue::Kb => 500,
        Venue::Dbfi
        | Venue::Binance
        | Venue::Bitget
        | Venue::Bybit
        | Venue::Okx
        | Venue::Grvt
        | Venue::Hyperliquid
        | Venue::Kis
        | Venue::Toss
        | Venue::Meritz => return None,
    };
    Some(Duration::from_millis(millis))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_official_hosts_are_paced_and_turns_keep_the_gap() -> Result<(), std::io::Error> {
        for venue in [Venue::Ls, Venue::Kiwoom, Venue::Nh, Venue::Kb] {
            assert!(ReadPacer::new(venue, true).gap.is_some());
            assert!(ReadPacer::new(venue, false).gap.is_none());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        runtime.block_on(async {
            let pacer = ReadPacer::with_gap(Some(Duration::from_millis(40)));
            let start = Instant::now();
            for _ in 0..3 {
                pacer.turn().await;
            }
            assert!(start.elapsed() >= Duration::from_millis(80));
        });
        Ok(())
    }
}
