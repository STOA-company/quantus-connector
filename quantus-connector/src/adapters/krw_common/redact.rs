//! Removes credential-shaped tokens from upstream text before it reaches an error, log, or ledger.
//!
//! Venues echo request material on authentication failures (Bybit returns the whole signed
//! `origin_string`, gateways echo the `Authorization` header), so upstream text is never trusted.
const MIN_TOKEN_LEN: usize = 16;
const MIN_LETTER_ONLY_LEN: usize = 32;
const REDACTED: &str = "[REDACTED]";

fn is_token_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '~' | '+' | '/')
}

/// `true` for API keys, secrets, signatures, JWTs, and other long mixed letter/digit runs.
pub(crate) fn looks_like_credential(token: &str) -> bool {
    let has_digit = token.bytes().any(|b| b.is_ascii_digit());
    let has_letter = token.bytes().any(|b| b.is_ascii_alphabetic());
    (token.len() >= MIN_TOKEN_LEN && has_digit && has_letter)
        || (token.len() >= MIN_LETTER_ONLY_LEN && token.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Replaces every credential-shaped run with `[REDACTED]`, keeping ordinary words and numbers.
pub(crate) fn redact_credentials(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut token = String::new();
    for ch in raw.chars() {
        if is_token_char(ch) {
            token.push(ch);
        } else {
            flush_token(&mut out, &mut token);
            out.push(ch);
        }
    }
    flush_token(&mut out, &mut token);
    out
}

fn flush_token(out: &mut String, token: &mut String) {
    if looks_like_credential(token) {
        out.push_str(REDACTED);
    } else {
        out.push_str(token);
    }
    token.clear();
}

/// `true` for venue codes such as `MIN_ORDER_AMOUNT_5000_KRW` whose words are all short.
pub(crate) fn is_symbolic_code(code: &str) -> bool {
    code.bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && code.split('_').all(|word| word.len() < MIN_TOKEN_LEN)
}
