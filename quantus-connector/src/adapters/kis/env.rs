//! KIS origin host allowlist and credential/account/scope/symbol validators.
use qb_http_client::header::HeaderValue;

use crate::{
    adapters::kis::{KisAccount, KisCredentials},
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

/// Pinned official KIS mock/paper HTTPS REST API origin approved for opted-in `Broker<ReadOnly>`.
pub(crate) const KIS_APPROVED_EXTERNAL_READ_ORIGIN: &str =
    "https://openapivts.koreainvestment.com:29443";

/// Rejection reason for KIS origins outside the mock/loopback and pinned read-only allowlist.
pub(crate) const KIS_FORBIDDEN_ORIGIN_REASON: &str = "kis_kr_balance_forbidden_origin_host";

/// Returns `true` strictly when `origin` targets an allowlisted non-production host
/// (`127.0.0.1`, `localhost`, `[::1]`, or `*.mock.invalid`, without trailing `.`).
pub(crate) fn is_allowed_kis_mock_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some((scheme, authority)) = trimmed.split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")) {
        return false;
    }
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\'))
    {
        return false;
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((inside, rest)) = after_open.split_once(']') else {
            return false;
        };
        let port_ok = rest.is_empty() || rest.strip_prefix(':').is_some_and(is_valid_port);
        return port_ok && inside == "::1";
    }
    if authority.contains('[') || authority.contains(']') {
        return false;
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if port_opt.is_some_and(|p| !is_valid_port(p)) {
        return false;
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    let lower = host.to_ascii_lowercase();
    if lower == "127.0.0.1" || lower == "localhost" {
        return true;
    }
    let Some(prefix) = lower.strip_suffix(".mock.invalid") else {
        return false;
    };
    is_valid_subdomain_prefix(prefix)
}

/// Returns `true` strictly for the pinned official KIS mock HTTPS origin
/// (`https://openapivts.koreainvestment.com:29443`, optional single trailing `/`).
pub(crate) fn is_approved_kis_external_read_origin(origin: &str) -> bool {
    let trimmed = origin.strip_suffix('/').unwrap_or(origin);
    let Some(authority) = trimmed.strip_prefix("https://") else {
        return false;
    };
    let expected = KIS_APPROVED_EXTERNAL_READ_ORIGIN
        .strip_prefix("https://")
        .unwrap_or("");
    !expected.is_empty() && authority.eq_ignore_ascii_case(expected)
}

/// Enforces the strict mock/loopback origin allowlist (never allows external hosts).
pub(crate) fn require_allowed_kis_mock_origin(origin: &str) -> Result<(), ConnectorError> {
    if !is_allowed_kis_mock_origin(origin) {
        return Err(ConnectorError::invalid_config(KIS_FORBIDDEN_ORIGIN_REASON));
    }
    Ok(())
}

/// Enforces the read-only KIS origin allowlist, permitting the pinned official KIS mock HTTPS host
/// only when `allow_approved_external_read_hosts` is explicitly enabled.
pub(crate) fn require_allowed_kis_read_origin(
    origin: &str,
    allow_approved_external_read_hosts: bool,
) -> Result<(), ConnectorError> {
    if allow_approved_external_read_hosts && is_approved_kis_external_read_origin(origin) {
        return Ok(());
    }
    require_allowed_kis_mock_origin(origin)
}

fn is_valid_port(port: &str) -> bool {
    port.as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'1'..=b'9'))
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn is_valid_subdomain_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.split('.').all(|label| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes.len() <= 63
                && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}

pub(crate) fn validate_credentials(creds: &KisCredentials) -> Result<(), ConnectorError> {
    let token = creds.access_token.expose();
    if token.is_empty()
        || token.trim() != token
        || HeaderValue::from_str(&format!("Bearer {token}")).is_err()
    {
        return Err(ConnectorError::invalid_config("invalid_kis_access_token"));
    }
    let app_key = creds.app_key.expose();
    if app_key.is_empty() || app_key.trim() != app_key || HeaderValue::from_str(app_key).is_err() {
        return Err(ConnectorError::invalid_config("invalid_kis_app_key"));
    }
    let app_secret = creds.app_secret.expose();
    if app_secret.is_empty()
        || app_secret.trim() != app_secret
        || HeaderValue::from_str(app_secret).is_err()
    {
        return Err(ConnectorError::invalid_config("invalid_kis_app_secret"));
    }
    Ok(())
}

pub(crate) fn validate_account(account: &KisAccount) -> Result<(), ConnectorError> {
    if account.cano.len() != 8 || !account.cano.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConnectorError::invalid_config("invalid_kis_cano"));
    }
    if account.acnt_prdt_cd.len() != 2 || !account.acnt_prdt_cd.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ConnectorError::invalid_config("invalid_kis_acnt_prdt_cd"));
    }
    Ok(())
}

pub(crate) fn validate_mock_scope(
    scope: &Scope,
    expected_market: Market,
) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Kis {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if !matches!(scope.mode, Mode::Paper | Mode::Demo) {
        return Err(ConnectorError::unsupported("kis_live_mode_forbidden"));
    }
    if scope.market != expected_market {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    Ok(())
}

pub(crate) fn is_valid_kr_symbol(symbol: &str) -> bool {
    symbol.len() == 6 && symbol.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn is_valid_us_symbol(symbol: &str) -> bool {
    !symbol.is_empty()
        && symbol.len() <= 12
        && symbol
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::{
        is_allowed_kis_mock_origin, is_approved_kis_external_read_origin,
        require_allowed_kis_read_origin, KIS_APPROVED_EXTERNAL_READ_ORIGIN,
        KIS_FORBIDDEN_ORIGIN_REASON,
    };
    use crate::core::ConnectorError;

    #[test]
    fn host_allowlist_pins_only_loopback_mock_and_opted_in_official_vts() {
        for ok in [
            "http://127.0.0.1:8080",
            "https://localhost:29443",
            "http://[::1]:8080",
            "https://kis.mock.invalid",
            "https://kr.kis.mock.invalid:443",
        ] {
            assert!(is_allowed_kis_mock_origin(ok), "expected mock ok: {ok}");
            assert!(require_allowed_kis_read_origin(ok, false).is_ok());
        }
        assert!(is_approved_kis_external_read_origin(
            KIS_APPROVED_EXTERNAL_READ_ORIGIN
        ));
        assert!(is_approved_kis_external_read_origin(
            "https://openapivts.koreainvestment.com:29443/"
        ));
        assert_eq!(
            require_allowed_kis_read_origin(KIS_APPROVED_EXTERNAL_READ_ORIGIN, false),
            Err(ConnectorError::invalid_config(KIS_FORBIDDEN_ORIGIN_REASON))
        );
        assert!(require_allowed_kis_read_origin(KIS_APPROVED_EXTERNAL_READ_ORIGIN, true).is_ok());
        for bad in [
            "https://evil.example.com",
            "https://openapi.koreainvestment.com:9443",
            "http://openapivts.koreainvestment.com:29443",
            "https://openapivts.koreainvestment.com",
            "https://openapivts.koreainvestment.com:443",
            "https://sub.openapivts.koreainvestment.com:29443",
            "https://openapivts.koreainvestment.com.:29443",
            "https://openapivts.koreainvestment.com:29443/extra",
        ] {
            assert_eq!(
                require_allowed_kis_read_origin(bad, true),
                Err(ConnectorError::invalid_config(KIS_FORBIDDEN_ORIGIN_REASON)),
                "expected reject: {bad}"
            );
        }
    }
}
