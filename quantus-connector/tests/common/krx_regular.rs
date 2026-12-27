//! Ordinary KRX equity limit orders. KRX Quotation / Tick Size (GLB0602010201T3)
//! and Trading Hours (GLB0602010201T1). Both domestic adapters receive these same inputs.
use qb_types::time::{FixedClock, UtcInstant};
use quantus_connector::{validate_krx_regular_limit, OrderSide};
use time::OffsetDateTime;

#[derive(Clone, Copy)]
pub struct Limit {
    pub symbol: &'static str,
    pub side: OrderSide,
    pub won: u64,
    pub shares: u64,
}

pub fn limits() -> Vec<Limit> {
    // First and last 20 ticks of each band, including the jumps. The top band is unbounded.
    let bands = [
        (1, 1_999, 1),
        (2_000, 4_995, 5),
        (5_000, 19_990, 10),
        (20_000, 49_950, 50),
        (50_000, 199_900, 100),
        (200_000, 499_500, 500),
        (500_000, 1_000_000, 1_000),
    ];
    let mut cases = Vec::new();
    assert!(validate_krx_regular_limit(0).is_err());
    for (first, last, step) in bands {
        for n in 0..20 {
            for (symbol, won) in [("005930", first + n * step), ("000660", last - n * step)] {
                assert_eq!(validate_krx_regular_limit(won), Ok(()), "{won}");
                if step > 1 {
                    assert!(validate_krx_regular_limit(won + 1).is_err(), "{won} + 1");
                }
                for shares in [1, 2, 7, 10, 101, 997] {
                    for side in [OrderSide::Buy, OrderSide::Sell] {
                        cases.push(Limit {
                            symbol,
                            side,
                            won,
                            shares,
                        });
                    }
                }
            }
        }
    }
    assert_eq!(cases.len(), 3360);
    cases
}

// 2026-09-17 KST. Neither venue puts a timestamp in a domestic order body.
// Exercise the adapter clock at open, noon, and the last whole second before close.
pub fn regular_clock(batch: usize) -> Result<FixedClock, Box<dyn std::error::Error>> {
    let offset = match batch % 3 {
        0 => 0,
        1 => 10_800,
        _ => 23_399,
    };
    let at = OffsetDateTime::from_unix_timestamp(1_789_603_200 + offset)?;
    Ok(FixedClock(UtcInstant::from_offset(at)?))
}
