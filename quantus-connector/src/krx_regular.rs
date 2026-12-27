//! KRX ordinary-share limit diagnostics for KB/Meritz domestic requests.
//! Regular continuous/closing trade hours on a normal trading day (KST).
//! Does not determine trading days, auctions before open, halts, ETFs or NXT.
//! This check cannot authorize dispatch.
use qb_types::time::UtcInstant;

/// https://global.krx.co.kr/contents/GLB/06/0602/0602010201/GLB0602010201T3.jsp
pub fn krx_regular_stock_check(price: &str, now: UtcInstant) -> Result<(), &'static str> {
    let won = price
        .parse::<u64>()
        .ok()
        .filter(|v| *v > 0 && price.bytes().all(|b| b.is_ascii_digit()))
        .ok_or("invalid_price_unit")?;
    let step = match won {
        ..2_000 => 1,
        2_000..5_000 => 5,
        5_000..20_000 => 10,
        20_000..50_000 => 50,
        50_000..200_000 => 100,
        200_000..500_000 => 500,
        _ => 1000,
    };
    if !won.is_multiple_of(step) {
        return Err("invalid_price_unit");
    }
    let (_, local) = now.kst().ok_or("outside_regular_session")?;
    let minute = u16::from(local.time().hour()) * 60 + u16::from(local.time().minute());
    if !(540..930).contains(&minute) {
        return Err("outside_regular_session");
    }
    Ok(())
}
