//! Deterministic KIS maintenance calendar (KST). Pure integer arithmetic, no I/O.
//!
//! Windows are conservative defaults: every night `23:50:00..=00:15:00 KST`, and Saturday
//! `00:00:00` through Sunday `23:59:59 KST`. They have not been confirmed against a KIS
//! notice. The daily window can be widened by configuration but never narrowed or disabled.
use qb_types::time::UtcInstant;

/// Stable refusal reason for KIS writes attempted inside a maintenance window.
pub const KIS_MAINTENANCE_WINDOW: &str = "KIS_MAINTENANCE_WINDOW";

const DAY: i64 = 86_400;
const NOON: i64 = 43_200;
const KST_OFFSET: i64 = 32_400;
const DAILY_START: i64 = 23 * 3_600 + 50 * 60;
const DAILY_END: i64 = 15 * 60;
/// A valid policy joins at most a nightly head, a weekend and a nightly tail.
const MAX_JOINED_WINDOWS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KisMaintenanceKind {
    Daily,
    Weekend,
}

impl KisMaintenanceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekend => "weekend",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KisMaintenanceBlock {
    pub kind: KisMaintenanceKind,
    /// Seconds until no window applies. Adjoining windows are joined, so a caller that waits
    /// this long is never sent into the next window.
    pub retry_after_s: i64,
}

/// Nightly window in KST seconds of day; both ends are inclusive to the whole second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KisMaintenancePolicy {
    daily_start: i64,
    daily_end: i64,
}

impl Default for KisMaintenancePolicy {
    fn default() -> Self {
        Self {
            daily_start: DAILY_START,
            daily_end: DAILY_END,
        }
    }
}

impl KisMaintenancePolicy {
    /// Parses `HH:MM:SS-HH:MM:SS` KST. Anything that does not cover the default window fails,
    /// and so does a window that leaves no open second in the day.
    pub fn parse_daily_kst(raw: &str) -> Result<Self, &'static str> {
        const INVALID: &str = "invalid_kis_maintenance_window";
        let (start, end) = raw.split_once('-').ok_or(INVALID)?;
        let daily_start = second_of_day(start).ok_or(INVALID)?;
        let daily_end = second_of_day(end).ok_or(INVALID)?;
        if !(NOON..=DAILY_START).contains(&daily_start) || !(DAILY_END..NOON).contains(&daily_end) {
            return Err(INVALID);
        }
        // Both ends are inclusive, so the day reopens at `daily_end + 1`.
        if daily_end + 1 >= daily_start {
            return Err(INVALID);
        }
        Ok(Self {
            daily_start,
            daily_end,
        })
    }

    /// Returns the active window, or `None` when KIS writes may proceed. The join is bounded:
    /// a policy that never opens still blocks, with a finite `retry_after_s` of at least one.
    pub fn block_at(&self, now: UtcInstant) -> Option<KisMaintenanceBlock> {
        let start = now.utc().unix_timestamp() + KST_OFFSET;
        let (kind, mut open) = self.window(start)?;
        for _ in 0..MAX_JOINED_WINDOWS {
            let Some((_, next)) = self.window(open) else {
                break;
            };
            open = next;
        }
        Some(KisMaintenanceBlock {
            kind,
            retry_after_s: (open - start).max(1),
        })
    }

    /// Window containing `kst` and the first second after it.
    fn window(&self, kst: i64) -> Option<(KisMaintenanceKind, i64)> {
        let day = kst.div_euclid(DAY);
        let second = kst.rem_euclid(DAY);
        // 1970-01-01 was a Thursday (Monday = 0).
        let weekday = (day + 3).rem_euclid(7);
        if weekday >= 5 {
            return Some((KisMaintenanceKind::Weekend, (day + 7 - weekday) * DAY));
        }
        if second >= self.daily_start {
            return Some((KisMaintenanceKind::Daily, (day + 1) * DAY));
        }
        (second <= self.daily_end)
            .then_some((KisMaintenanceKind::Daily, day * DAY + self.daily_end + 1))
    }
}

fn second_of_day(raw: &str) -> Option<i64> {
    let mut parts = raw.split(':').map(|part| {
        (part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse::<i64>().ok())
            .flatten()
    });
    let (hour, minute, second) = (parts.next()??, parts.next()??, parts.next()??);
    (parts.next().is_none() && hour < 24 && minute < 60 && second < 60)
        .then_some(hour * 3_600 + minute * 60 + second)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    // 2026-12-21 is a Monday; this is its 00:00:00 KST.
    const MONDAY: i64 = 1_797_778_800;

    fn at(day: i64, hms: &str) -> Result<UtcInstant, Box<dyn std::error::Error>> {
        let second = second_of_day(hms).ok_or("bad time")?;
        Ok(UtcInstant::from_unix_timestamp(
            MONDAY + day * DAY + second,
        )?)
    }

    fn check(day: i64, hms: &str, want: Option<(KisMaintenanceKind, i64)>) -> TestResult {
        let got = KisMaintenancePolicy::default()
            .block_at(at(day, hms)?)
            .map(|b| (b.kind, b.retry_after_s));
        assert_eq!(got, want, "day {day} {hms}");
        Ok(())
    }

    #[test]
    fn anchor_is_monday_midnight_kst() -> TestResult {
        let (date, time) = at(0, "00:00:00")?.kst().ok_or("kst")?;
        assert_eq!(date.date().to_string(), "2026-12-21");
        assert_eq!(date.date().weekday().number_days_from_monday(), 0);
        assert_eq!(time.time().hour(), 0);
        Ok(())
    }

    #[test]
    fn exact_boundaries_and_joined_retry() -> TestResult {
        use KisMaintenanceKind::{Daily, Weekend};
        let monday_open = 15 * 60 + 1;
        check(0, "23:49:59", None)?;
        check(0, "23:50:00", Some((Daily, 600 + monday_open)))?;
        check(1, "00:00:00", Some((Daily, monday_open)))?;
        check(1, "00:15:00", Some((Daily, 1)))?;
        check(1, "00:15:01", None)?;
        check(2, "10:00:00", None)?;
        check(4, "23:49:59", None)?;
        // Friday night runs into the weekend and Monday's nightly tail.
        check(4, "23:50:00", Some((Daily, 600 + 2 * DAY + monday_open)))?;
        check(5, "00:00:00", Some((Weekend, 2 * DAY + monday_open)))?;
        check(5, "12:00:00", Some((Weekend, DAY + NOON + monday_open)))?;
        check(6, "23:59:59", Some((Weekend, 1 + monday_open)))?;
        check(7, "00:00:00", Some((Daily, monday_open)))?;
        check(7, "00:15:01", None)
    }

    #[test]
    fn daily_window_can_only_be_widened() -> TestResult {
        let wide = KisMaintenancePolicy::parse_daily_kst("23:30:00-00:30:00")?;
        assert!(wide.block_at(at(1, "23:29:59")?).is_none());
        assert!(wide.block_at(at(1, "23:30:00")?).is_some());
        assert!(wide.block_at(at(1, "00:30:00")?).is_some());
        assert!(wide.block_at(at(1, "00:30:01")?).is_none());
        for bad in [
            "",
            "off",
            "23:50:01-00:15:00",
            "23:50:00-00:14:59",
            "00:15:00-23:50:00",
            "23:50-00:15",
            "23:50:00-00:15:60",
            "23:50:00-00:15:00:00",
            "+3:50:00-00:15:00",
            "12:00:00-11:59:59",
            "00:00:00-23:59:59",
        ] {
            assert!(KisMaintenancePolicy::parse_daily_kst(bad).is_err(), "{bad}");
        }
        assert_eq!(
            KisMaintenancePolicy::parse_daily_kst("23:50:00-00:15:00")?,
            KisMaintenancePolicy::default()
        );
        Ok(())
    }

    #[test]
    fn join_is_bounded_when_a_policy_never_opens() -> TestResult {
        // The parser refuses this window; build it directly to reach the loop bound.
        let never_open = KisMaintenancePolicy {
            daily_start: NOON,
            daily_end: NOON - 1,
        };
        for now in [
            UtcInstant::from_unix_timestamp(1_768_229_400)?, // 2026-01-12 23:50:00 KST
            at(0, "11:59:59")?,
            at(0, "12:00:00")?,
            at(5, "00:00:00")?,
        ] {
            let block = never_open.block_at(now).ok_or("must stay blocked")?;
            assert!(block.retry_after_s >= 1);
        }
        // The widest accepted window has one open second and still ends exactly there.
        let widest = KisMaintenancePolicy::parse_daily_kst("12:00:01-11:59:59")?;
        assert!(widest.block_at(at(1, "12:00:00")?).is_none());
        let block = widest.block_at(at(0, "23:50:00")?).ok_or("blocked")?;
        assert_eq!(block.retry_after_s, 600 + NOON);
        // Friday noon joins the weekend and Monday morning.
        let block = widest.block_at(at(4, "12:00:01")?).ok_or("blocked")?;
        assert_eq!(block.retry_after_s, 3 * DAY - 1);
        Ok(())
    }
}
