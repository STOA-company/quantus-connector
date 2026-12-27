//! Adapter-fetched order evidence: portfolio exposure and the wallet's margin mode per coin.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::json;

use crate::{
    adapters::hyperliquid::{
        account_binding::HlAccountBinding,
        env::{hl_normalize_coin, HlEnv},
        errors::HlError,
        order_evidence::{HlExposureEvidence, HlMarginModeEvidence},
        read::{validate_hl_read_scope, HlAdapter},
        read_parse_exec::hl_parse_active_asset_margin_mode,
    },
    core::{ConnectorError, Scope},
};

impl HlAdapter {
    /// Reads `openOrders` and then `clearinghouseState` (that order matters: a fill in between is
    /// counted twice, never missed) and binds both to `account` and `coin`.
    pub async fn fetch_exposure_evidence<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        account: &HlAccountBinding,
        coin: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlExposureEvidence>, ConnectorError> {
        let account = bound_account(account, self.env(), scope)?;
        let user = account.trading_user_address();
        let orders = match self.open_orders(scope, Some(user), deadline).await? {
            Observed::Known(rows) => rows,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        let state = match self
            .clearinghouse_state(scope, Some(user), clock, deadline)
            .await?
        {
            Observed::Known(s) => s,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        Ok(
            match HlExposureEvidence::from_wallet_reads(&account, coin, &orders, &state) {
                Ok(ev) => Observed::Known(ev),
                Err(err) => Observed::Unknown {
                    reason: err.to_string(),
                },
            },
        )
    }

    /// Queries `POST /info {"type": "activeAssetData", "user": ..., "coin": ...}` for the trading
    /// wallet's margin mode. Missing or unrecognized modes are `Unknown`, never assumed isolated.
    pub async fn fetch_margin_mode_evidence<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        account: &HlAccountBinding,
        coin: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlMarginModeEvidence>, ConnectorError> {
        let account = bound_account(account, self.env(), scope)?;
        let user = account.trading_user_address();
        let norm_coin = hl_normalize_coin(coin).map_err(HlError::into_connector_error)?;
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let body = json!({ "type": "activeAssetData", "user": user, "coin": norm_coin });
        // Taken before the request so the evidence never looks fresher than it is.
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let parsed = match self.http.post_info(&body, deadline).await {
            Ok(raw) => {
                hl_parse_active_asset_margin_mode(&raw, self.env(), user, &norm_coin, observed_at)
            }
            Err(err) => Err(err),
        };
        Ok(match parsed {
            Ok(ev) => Observed::Known(ev),
            Err(err) => Observed::Unknown {
                reason: err.to_string(),
            },
        })
    }
}

fn bound_account(
    account: &HlAccountBinding,
    env: HlEnv,
    scope: &Scope,
) -> Result<HlAccountBinding, ConnectorError> {
    let account = account
        .normalized()
        .map_err(HlError::into_connector_error)?;
    if account.env != env || account.account_id != scope.account_ref {
        return Err(ConnectorError::unsupported("hl_account_binding_mismatch"));
    }
    Ok(account)
}
