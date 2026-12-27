//! Loads the OKX AI Builder Code from `OKX_AI_BUILDER_TAG`; no tag value exists in this crate.
//!
//! The tag adds 0% to customer fees: it is an identifier only, and neither this loader nor the
//! order wire has a fee-rate input or field.
use crate::{adapters::okx_auth::OkxBrokerCode, core::ConnectorError};

/// Environment variable that holds the tag issued by OKX.
pub const OKX_AI_BUILDER_TAG_ENV: &str = "OKX_AI_BUILDER_TAG";

/// Reads the tag through `lookup`.
///
/// Unset or empty means no tag (`None`). Surrounding whitespace is trimmed, and the rest must
/// match `[A-Za-z0-9]{1,16}`. A blank (whitespace-only) or malformed value is an error, so a
/// misconfigured tag never turns into silently unattributed orders.
pub fn load_okx_builder_tag(
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> Result<Option<OkxBrokerCode>, ConnectorError> {
    match lookup(OKX_AI_BUILDER_TAG_ENV) {
        Some(raw) if !raw.is_empty() => {
            if !raw.is_ascii() {
                return Err(ConnectorError::invalid_config("invalid_okx_ai_builder_tag"));
            }
            OkxBrokerCode::parse(raw.trim())
                .map(Some)
                .map_err(|_| ConnectorError::invalid_config("invalid_okx_ai_builder_tag"))
        }
        Some(_) | None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::load_okx_builder_tag;

    #[test]
    fn rejects_non_ascii_nbsp_padded_17_char_tag() {
        let res = load_okx_builder_tag(|_| Some("\u{00a0}ABCDEFGHIJKLMNOP".to_owned()));
        assert!(res.is_err());
    }
}
