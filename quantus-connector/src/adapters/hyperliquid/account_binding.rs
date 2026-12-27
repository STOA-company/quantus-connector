//! Trusted account-to-wallet destination binding verified on every write and reconciliation.
use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_address, HlEnv},
        errors::{HlError, HlErrorKind},
    },
    core::is_clean_text,
};

/// Trusted account-to-wallet destination binding verified on every write and reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlAccountBinding {
    pub account_id: String,
    pub env: HlEnv,
    pub master_address: String,
    pub authorized_signer_address: String,
    pub vault_address: Option<String>,
}

impl HlAccountBinding {
    /// Constructs and normalizes a fail-closed account binding (rejecting zero/invalid addresses).
    pub fn new(
        account_id: impl Into<String>,
        env: HlEnv,
        master_address: &str,
        authorized_signer_address: &str,
        vault_address: Option<&str>,
    ) -> Result<Self, HlError> {
        let raw = Self {
            account_id: account_id.into(),
            env,
            master_address: master_address.to_owned(),
            authorized_signer_address: authorized_signer_address.to_owned(),
            vault_address: vault_address.map(str::to_owned),
        };
        raw.normalized()
    }

    /// Validates and returns a canonically normalized copy of this binding.
    pub fn normalized(&self) -> Result<Self, HlError> {
        let acct = self.account_id.trim();
        if acct.is_empty() || !is_clean_text(acct) {
            return Err(HlError::invalid_order("hl_invalid_account_id"));
        }
        let master = normalize_nonzero_address(&self.master_address, "hl_master_address_zero")?;
        let signer =
            normalize_nonzero_address(&self.authorized_signer_address, "hl_signer_address_zero")?;
        let vault = match self.vault_address.as_deref() {
            Some(v) => Some(normalize_nonzero_address(v, "hl_vault_address_zero")?),
            None => None,
        };
        Ok(Self {
            account_id: acct.to_owned(),
            env: self.env,
            master_address: master,
            authorized_signer_address: signer,
            vault_address: vault,
        })
    }

    /// Returns the Hyperliquid trading wallet queried for positions, orderStatus, and userFills.
    pub fn trading_user_address(&self) -> &str {
        self.vault_address
            .as_deref()
            .unwrap_or(&self.master_address)
    }
}

pub(crate) fn normalize_nonzero_address(
    raw: &str,
    zero_reason: &'static str,
) -> Result<String, HlError> {
    let norm = hl_normalize_address(raw)?;
    if norm == "0x0000000000000000000000000000000000000000" {
        return Err(HlError::new(HlErrorKind::InvalidAddress, zero_reason));
    }
    Ok(norm)
}
