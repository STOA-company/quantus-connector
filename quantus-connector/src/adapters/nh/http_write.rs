//! Guarded single-attempt writes using the shared NH transport.
use qb_types::time::{Deadline, UtcInstant};

use super::{
    errors::NhOrderError,
    http::{NhHttpResponse, NhTransport},
    mock_origin::validate_nh_write_origins,
    order_wire::{
        NH_KR_BUY_PATH, NH_KR_CANCEL_PATH, NH_KR_SELL_PATH, NH_US_BUY_PATH, NH_US_CANCEL_PATH,
        NH_US_SELL_PATH,
    },
};

pub(crate) enum NhPostError {
    PreSend(String),
    Transport(String),
}

impl NhPostError {
    pub(super) fn into_reason(self) -> String {
        match self {
            Self::PreSend(reason) | Self::Transport(reason) => reason,
        }
    }
}

impl NhTransport {
    pub(super) fn check_token_valid(&self, now: UtcInstant) -> Result<(), &'static str> {
        self.auth.check_not_expiring(now)
    }

    pub(super) fn require_mock_for_write(&self) -> Result<(), NhOrderError> {
        validate_nh_write_origins(
            self.env,
            self.brand,
            &self.origin,
            &self.auth_origin,
            self.allow_official_mock_server,
        )
    }

    pub(super) async fn post_write_json(
        &self,
        path: &str,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<NhHttpResponse, NhPostError> {
        self.require_mock_for_write()
            .map_err(|err| NhPostError::PreSend(err.to_string()))?;
        if !matches!(
            path,
            NH_KR_BUY_PATH
                | NH_KR_SELL_PATH
                | NH_KR_CANCEL_PATH
                | NH_US_BUY_PATH
                | NH_US_SELL_PATH
                | NH_US_CANCEL_PATH
        ) {
            return Err(NhPostError::PreSend("nh_invalid_write_target".to_owned()));
        }
        self.post_raw(&self.origin, path, body, None, deadline)
            .await
    }
}
