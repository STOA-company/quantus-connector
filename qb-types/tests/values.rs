use qb_types::time::{Clock, FixedClock, UtcInstant};
use qb_types::{Currency, Masked, Money, MoneyError, Observed, Secret};
use std::error::Error;
use time::{Date, Month, OffsetDateTime, Time};

#[test]
fn money_currency_and_overflow() -> Result<(), Box<dyn Error>> {
    let krw = Currency::new("KRW").map_err(|e| format!("{e:?}"))?;
    let usd = Currency::new("USD").map_err(|e| format!("{e:?}"))?;
    let a = Money::parse("1.20", krw.clone()).map_err(|e| format!("{e:?}"))?;
    let b = Money::parse("2.30", krw.clone()).map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        a.checked_add(&b).map_err(|e| format!("{e:?}"))?.amount(),
        "3.50"
    );
    let foreign = Money::parse("1", usd).map_err(|e| format!("{e:?}"))?;
    assert_eq!(a.checked_add(&foreign), Err(MoneyError::CurrencyMismatch));
    let max =
        Money::parse("79228162514264337593543950335", krw.clone()).map_err(|e| format!("{e:?}"))?;
    let one = Money::parse("1", krw).map_err(|e| format!("{e:?}"))?;
    assert_eq!(max.checked_add(&one), Err(MoneyError::Overflow));
    Ok(())
}
#[test]
fn unknown_is_not_zero_and_values_are_masked() {
    assert_ne!(
        Observed::Known(0),
        Observed::Unknown {
            reason: "unavailable".into()
        }
    );
    let secret = Secret::new("test-secret");
    let masked = Masked::new("test-secret");
    assert_eq!(
        format!("{secret:?} {secret} {masked:?} {masked}"),
        "[REDACTED] [REDACTED] [REDACTED] [REDACTED]"
    );
}
#[test]
fn fixed_clock_crosses_kst_midnight() -> Result<(), Box<dyn Error>> {
    let date = Date::from_calendar_date(2026, Month::November, 20)?;
    let time = Time::from_hms(15, 0, 0)?;
    let clock = FixedClock(UtcInstant::from_offset(OffsetDateTime::new_utc(
        date, time,
    ))?);
    let (kst, hour) = clock.now()?.kst().ok_or("outside representable range")?;
    assert_eq!(
        kst.date(),
        Date::from_calendar_date(2026, Month::November, 21)?
    );
    assert_eq!(hour.time(), Time::MIDNIGHT);
    Ok(())
}

#[test]
fn exact_money_boundaries() -> Result<(), Box<dyn Error>> {
    let currency = Currency::new("KRW")?;
    let cases = [
        ("1000", "0.25", Some("1000.25"), Some("999.75")),
        (
            "1",
            "0.0000000000000000000000000001",
            Some("1.0000000000000000000000000001"),
            Some("0.9999999999999999999999999999"),
        ),
        ("-1.2", "1.2", Some("0"), Some("-2.4")),
        (
            "79228162514264337593543950334",
            "1",
            Some("79228162514264337593543950335"),
            Some("79228162514264337593543950333"),
        ),
        ("79228162514264337593543950335", "0.1", None, None),
    ];
    for (left, right, add, sub) in cases {
        let a = Money::parse(left, currency.clone())?;
        let b = Money::parse(right, currency.clone())?;
        for (actual, expected) in [(a.checked_add(&b), add), (a.checked_sub(&b), sub)] {
            match expected {
                Some(value) => assert_eq!(
                    Money::parse(&actual?.amount(), currency.clone())?,
                    Money::parse(value, currency.clone())?
                ),
                None => assert_eq!(actual, Err(MoneyError::Inexact)),
            }
        }
    }
    Ok(())
}

#[test]
fn money_preserves_both_operands_and_reduces_exact_trailing_zeroes() -> Result<(), Box<dyn Error>> {
    let currency = Currency::new("KRW")?;
    let max = Money::parse("79228162514264337593543950335", currency.clone())?;
    let tenth = Money::parse("0.1", currency.clone())?;
    for result in [
        max.checked_add(&tenth),
        tenth.checked_add(&max),
        max.checked_sub(&tenth),
        tenth.checked_sub(&max),
    ] {
        assert_eq!(result, Err(MoneyError::Inexact));
    }
    let near = Money::parse("7922816251426433759354395033.5", currency.clone())?;
    let half = Money::parse("0.5", currency.clone())?;
    assert_eq!(
        near.checked_add(&half)?.amount(),
        "7922816251426433759354395034"
    );
    assert_eq!(
        half.checked_add(&near)?.amount(),
        "7922816251426433759354395034"
    );
    let a = Money::parse("1.20", currency.clone())?;
    let b = Money::parse("2.30", currency)?;
    assert_eq!(a.checked_sub(&b)?.amount(), "-1.10");
    assert_eq!(b.checked_sub(&a)?.amount(), "1.10");
    Ok(())
}

#[test]
fn utc_boundaries_and_clocks() -> Result<(), Box<dyn Error>> {
    use qb_types::time::{SystemClock, TradingCalendar, TradingDay};
    use time::UtcOffset;
    let offset = UtcOffset::from_hms(9, 0, 0)?;
    assert!(UtcInstant::from_offset(Date::MIN.midnight().assume_offset(offset)).is_err());
    assert!(UtcInstant::from_offset(
        Date::MAX
            .with_time(Time::MAX)
            .assume_offset(UtcOffset::from_hms(-9, 0, 0)?)
    )
    .is_err());
    let real = SystemClock.now()?.utc();
    assert_eq!(real.offset(), UtcOffset::UTC);
    let fixed = FixedClock(UtcInstant::from_offset(Date::MIN.midnight().assume_utc())?);
    assert_eq!(fixed.now()?.utc().date(), Date::MIN);
    assert_ne!(real.date(), fixed.now()?.utc().date());
    struct Calendar;
    impl TradingCalendar for Calendar {
        type Error = &'static str;
        fn is_trading_day(&self, date: Date) -> Result<bool, Self::Error> {
            if date == Date::MIN {
                Err("unknown")
            } else {
                Ok(date.day() == 20)
            }
        }
    }
    assert!(TradingDay::from_calendar(Date::MIN, &Calendar).is_err());
    assert!(TradingDay::from_calendar(
        Date::from_calendar_date(2026, Month::November, 19)?,
        &Calendar
    )?
    .is_none());
    assert_eq!(
        TradingDay::from_calendar(
            Date::from_calendar_date(2026, Month::November, 20)?,
            &Calendar
        )?
        .ok_or("missing day")?
        .date()
        .day(),
        20
    );
    Ok(())
}
