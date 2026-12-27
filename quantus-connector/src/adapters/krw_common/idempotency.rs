//! Pre-flight idempotency-key validation and canonical/native symbol conversion for KRW venues.
//!
//! All validators run strictly BEFORE any HTTP call or ledger claim.
use crate::adapters::krw_common::KrwVenue;

/// Parsed canonical spot symbol (`BASE/QUOTE`, uppercase ASCII alphanumeric).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSpotSymbol {
    pub base: String,
    pub quote: String,
    pub canonical: String,
}

impl ParsedSpotSymbol {
    /// Returns `QUOTE-BASE` notation used by Upbit and Bithumb (e.g. `KRW-BTC`).
    pub fn to_krw_v1_native(&self) -> String {
        format!("{}-{}", self.quote, self.base)
    }

    /// Returns lowercase `base_quote` notation used by Korbit v2 (e.g. `btc_krw`).
    pub fn to_korbit_native(&self) -> String {
        format!(
            "{}_{}",
            self.base.to_ascii_lowercase(),
            self.quote.to_ascii_lowercase()
        )
    }

    pub fn is_krw_quote(&self) -> bool {
        self.quote == "KRW"
    }
}

/// Parses a canonical spot symbol `"BASE/QUOTE"` (strict uppercase ASCII alphanumeric parts).
pub fn parse_canonical_spot_symbol(symbol: &str) -> Result<ParsedSpotSymbol, String> {
    let Some((base, quote)) = symbol.split_once('/') else {
        return Err("invalid_spot_symbol_format".to_owned());
    };
    if quote.contains('/') || !is_symbol_asset(base) || !is_symbol_asset(quote) {
        return Err("invalid_spot_symbol_format".to_owned());
    }
    let base_up = base.to_ascii_uppercase();
    let quote_up = quote.to_ascii_uppercase();
    Ok(ParsedSpotSymbol {
        canonical: format!("{base_up}/{quote_up}"),
        base: base_up,
        quote: quote_up,
    })
}

/// Converts Upbit/Bithumb native `"QUOTE-BASE"` (e.g. `"KRW-BTC"`) to [`ParsedSpotSymbol`].
pub fn parse_krw_v1_native_symbol(native: &str) -> Result<ParsedSpotSymbol, String> {
    let Some((quote, base)) = native.split_once('-') else {
        return Err("invalid_krw_v1_native_symbol".to_owned());
    };
    if base.contains('-') || !is_symbol_asset(quote) || !is_symbol_asset(base) {
        return Err("invalid_krw_v1_native_symbol".to_owned());
    }
    let base_up = base.to_ascii_uppercase();
    let quote_up = quote.to_ascii_uppercase();
    Ok(ParsedSpotSymbol {
        canonical: format!("{base_up}/{quote_up}"),
        base: base_up,
        quote: quote_up,
    })
}

/// Converts Korbit native `"base_quote"` (e.g. `"btc_krw"`) to [`ParsedSpotSymbol`].
pub fn parse_korbit_native_symbol(native: &str) -> Result<ParsedSpotSymbol, String> {
    let Some((base, quote)) = native.split_once('_') else {
        return Err("invalid_korbit_native_symbol".to_owned());
    };
    if quote.contains('_') || !is_symbol_asset(base) || !is_symbol_asset(quote) {
        return Err("invalid_korbit_native_symbol".to_owned());
    }
    let base_up = base.to_ascii_uppercase();
    let quote_up = quote.to_ascii_uppercase();
    Ok(ParsedSpotSymbol {
        canonical: format!("{base_up}/{quote_up}"),
        base: base_up,
        quote: quote_up,
    })
}

fn is_symbol_asset(part: &str) -> bool {
    !part.is_empty() && part.len() <= 20 && part.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Validates Upbit `identifier`: `^[A-Za-z0-9_.-]{1,64}$`.
///
/// Restricted to characters `urlencode` leaves untouched so Upbit's unencoded SHA-512 hash
/// always matches our urlencoded `query_hash`.
pub fn is_valid_upbit_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Validates Bithumb `client_order_id`: `^[A-Za-z0-9_-]{1,36}$`.
///
/// Note `.` is NOT allowed on Bithumb (unlike Upbit and Korbit).
pub fn is_valid_bithumb_client_order_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 36
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Validates Korbit `clientOrderId`: `^[0-9a-zA-Z.:_-]{1,36}$`.
pub fn is_valid_korbit_client_order_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 36
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'_' | b'-'))
}

/// Validates a venue-specific client order ID pre-flight.
pub fn validate_client_order_id(venue: KrwVenue, value: &str) -> Result<(), &'static str> {
    let ok = match venue {
        KrwVenue::Upbit => is_valid_upbit_identifier(value),
        KrwVenue::Bithumb => is_valid_bithumb_client_order_id(value),
        KrwVenue::Korbit => is_valid_korbit_client_order_id(value),
    };
    if ok {
        Ok(())
    } else {
        Err(match venue {
            KrwVenue::Upbit => "invalid_upbit_identifier",
            KrwVenue::Bithumb => "invalid_bithumb_client_order_id",
            KrwVenue::Korbit => "invalid_korbit_client_order_id",
        })
    }
}

/// Validates an exchange-assigned order ID (`uuid` / `order_id` / `orderId`) pre-flight.
pub fn is_valid_exchange_order_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
