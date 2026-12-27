//! KB transport construction checks (credential header validity and TR name shape).
use qb_http_client::header::HeaderValue;

use crate::{adapters::kb::types::KbCredentials, core::ConnectorError};

pub(crate) fn validate_credentials(creds: &KbCredentials) -> Result<(), ConnectorError> {
    let app_key = creds.app_key.expose();
    if app_key.is_empty()
        || app_key.trim() != app_key
        || app_key.len() > 128
        || app_key.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(ConnectorError::invalid_config("kb_invalid_app_key"));
    }
    HeaderValue::from_str(app_key)
        .map_err(|_| ConnectorError::invalid_config("kb_invalid_app_key"))?;

    let token = creds.token.expose();
    if token.is_empty()
        || token.trim() != token
        || token.len() > 4096
        || token.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(ConnectorError::invalid_config("kb_invalid_token"));
    }
    HeaderValue::from_str(&format!("bearer {token}"))
        .map_err(|_| ConnectorError::invalid_config("kb_invalid_token"))?;
    Ok(())
}

pub(crate) fn is_valid_tr_name(tr: &str) -> bool {
    !tr.is_empty()
        && tr.len() <= 16
        && tr
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}
