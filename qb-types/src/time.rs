use ::time::{Date, Duration, OffsetDateTime, Time, UtcOffset};

pub type TimeError = ::time::error::ComponentRange;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcInstant(OffsetDateTime);
impl UtcInstant {
    pub fn from_offset(value: OffsetDateTime) -> Result<Self, ::time::error::ComponentRange> {
        OffsetDateTime::from_unix_timestamp_nanos(value.unix_timestamp_nanos())
            .map(|utc| Self(utc.to_offset(UtcOffset::UTC)))
    }
    pub fn from_unix_timestamp(secs: i64) -> Result<Self, TimeError> {
        OffsetDateTime::from_unix_timestamp(secs).map(Self)
    }
    pub fn utc(self) -> OffsetDateTime {
        self.0
    }
    pub fn checked_sub_secs(self, secs: i64) -> Option<Self> {
        self.0.checked_sub(Duration::seconds(secs)).map(Self)
    }
    pub fn rfc3339_utc(self) -> String {
        let dt = self.0;
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
            dt.year(),
            u8::from(dt.month()),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            dt.nanosecond()
        )
    }
    pub fn kst(self) -> Option<(KstDate, KstTime)> {
        let shifted = self.0.checked_add(Duration::hours(9))?;
        Some((KstDate(shifted.date()), KstTime(shifted.time())))
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KstDate(Date);
impl KstDate {
    pub fn date(self) -> Date {
        self.0
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KstTime(Time);
impl KstTime {
    pub fn time(self) -> Time {
        self.0
    }
}
/// A trading day is supplied by a verified calendar, never inferred from a date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TradingDay(Date);
pub trait TradingCalendar {
    type Error;
    fn is_trading_day(&self, date: Date) -> Result<bool, Self::Error>;
}
impl TradingDay {
    pub fn from_calendar<C: TradingCalendar>(
        date: Date,
        calendar: &C,
    ) -> Result<Option<Self>, C::Error> {
        calendar
            .is_trading_day(date)
            .map(|valid| valid.then_some(Self(date)))
    }
    pub fn date(self) -> Date {
        self.0
    }
}

pub trait Clock {
    fn now(&self) -> Result<UtcInstant, ::time::error::ComponentRange>;
}
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub UtcInstant);
impl Clock for FixedClock {
    fn now(&self) -> Result<UtcInstant, ::time::error::ComponentRange> {
        Ok(self.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> Result<UtcInstant, ::time::error::ComponentRange> {
        let nanos = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => {
                i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos())
            }
            Err(error) => {
                let duration = error.duration();
                -(i128::from(duration.as_secs()) * 1_000_000_000
                    + i128::from(duration.subsec_nanos()))
            }
        };
        OffsetDateTime::from_unix_timestamp_nanos(nanos).map(UtcInstant)
    }
}

/// A monotonic budget shared by all attempts and response body reads.
#[derive(Debug, Clone, Copy)]
pub struct Deadline(std::time::Instant);

impl Deadline {
    pub fn after(duration: std::time::Duration) -> Option<Self> {
        std::time::Instant::now().checked_add(duration).map(Self)
    }

    pub fn remaining(self) -> Option<std::time::Duration> {
        self.0
            .checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
    }
}
