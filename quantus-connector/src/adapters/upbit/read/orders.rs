use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use super::UpbitReadClient;
use crate::{
    adapters::{
        krw_common::{
            env::validate_krw_read_scope,
            idempotency::parse_canonical_spot_symbol,
            json::KrwJson,
            order::{KrwMyTrade, KrwOrderLookup, KrwOrderSnapshot, KrwReconcileTarget},
            v1_parse::parse_v1_order,
            v1_read::v1_unknown_200,
            KrwObserved, KrwScope, KrwVenue,
        },
        upbit::{
            errors::UPBIT_ERROR_POLICY,
            read_helpers::{fetch_upbit_orders, resolve_upbit_lookup_param, row_canonical_symbol},
            reconcile::reconcile_upbit_order,
        },
    },
    core::ConnectorError,
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

impl UpbitReadClient {
    /// Queries `GET /v1/order` enforcing strictly ONE of `uuid` or `identifier` (pre-flight).
    pub async fn fetch_order<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        lookup: &KrwOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderSnapshot>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Upbit, scope)?;
        let sym =
            parse_canonical_spot_symbol(&lookup.symbol).map_err(ConnectorError::invalid_config)?;
        self.lookup_order(scope, lookup, Some(&sym.canonical), clock, deadline)
            .await
    }

    /// Legacy probes carry an exchange UUID or client identifier without a market.
    /// Derive the symbol from the returned native market, never from a guessed pair.
    pub async fn fetch_order_by_id<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        lookup: &KrwOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderSnapshot>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Upbit, scope)?;
        self.lookup_order(scope, lookup, None, clock, deadline)
            .await
    }

    async fn lookup_order<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        lookup: &KrwOrderLookup,
        expected: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderSnapshot>, ConnectorError> {
        let param = match resolve_upbit_lookup_param(lookup) {
            Ok(pair) => pair,
            Err(error) => return Ok(KrwObserved::Unknown { error: *error }),
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = match self
            .private_get(scope, "/v1/order", &[param], observed_at, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        let symbol = row_canonical_symbol(&payload);
        if parse_canonical_spot_symbol(&symbol).is_err()
            || expected.is_some_and(|s| s != symbol)
            || payload.get(param.0).and_then(KrwJson::as_str) != Some(param.1)
        {
            return Ok(v1_unknown_200(UPBIT_ERROR_POLICY, "upbit_lookup_mismatch"));
        }
        match parse_v1_order(&symbol, &payload, "identifier", observed_at) {
            Ok(order) => Ok(KrwObserved::Known(order)),
            Err(reason) => Ok(v1_unknown_200(UPBIT_ERROR_POLICY, &reason)),
        }
    }

    pub async fn fetch_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwOrderSnapshot>>, ConnectorError> {
        fetch_upbit_orders(self, scope, symbol, false, clock, deadline).await
    }

    /// Latest page of closed (filled and cancelled) orders, retaining unfilled cancellations.
    pub async fn fetch_recent_orders<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwOrderSnapshot>>, ConnectorError> {
        fetch_upbit_orders(self, scope, symbol, true, clock, deadline).await
    }

    pub async fn fetch_my_trades<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        since_ms: Option<i64>,
        limit: Option<usize>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwMyTrade>>, ConnectorError> {
        crate::adapters::upbit::read_helpers::fetch_upbit_my_trades(
            self, scope, symbol, since_ms, limit, clock, deadline,
        )
        .await
    }

    pub async fn reconcile_order<L, C>(
        &self,
        scope: &KrwScope,
        target: &KrwReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_upbit_order(self, scope, target, ledger, clock, deadline).await
    }
}
