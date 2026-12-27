/// Check ordinary KOSPI/KOSDAQ cash equity limit prices without rounding customer input.
/// ETF/ETN and other instruments need their own rules. This is a price check only.
/// Source: KRX, Quotation / Tick Size (GLB0602010201T3).
pub fn validate_krx_regular_limit(limit_won: u64) -> Result<(), &'static str> {
    let tick = match limit_won {
        0 => return Err("invalid_krx_limit_price"),
        1..2_000 => 1,
        2_000..5_000 => 5,
        5_000..20_000 => 10,
        20_000..50_000 => 50,
        50_000..200_000 => 100,
        200_000..500_000 => 500,
        _ => 1_000,
    };
    if !limit_won.is_multiple_of(tick) {
        return Err("invalid_krx_price_tick");
    }
    Ok(())
}
