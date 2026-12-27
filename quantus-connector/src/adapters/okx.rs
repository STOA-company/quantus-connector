//! OKX V5 read-only account adapter: uncached `availBal` (`SettlementVerified`) and `acctLv` config measurement.
use qb_http_client::{Method, NoRetry, StatusCode};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};

use crate::{
    adapters::{
        okx_auth::{
            build_okx_auth_headers, normalize_asset_ccy, validate_auth_profile, OkxAuthProfile,
            OkxBrokerCode,
        },
        okx_parse::{
            classify_okx_non_ok_status, parse_account_config_body, parse_all_balances,
            parse_single_asset_balance,
        },
        okx_reconcile::{
            fetch_okx_open_orders, fetch_okx_order_status, reconcile_okx_order, OkxOrderLookup,
            OkxOrderStatusSnapshot, OkxReconcileTarget,
        },
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, BalanceSnapshot, ConnectorError,
        Market, Mode, Product, Scope, Venue, MAX_RESPONSE_BYTES,
    },
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

pub(crate) mod okx_builder_tag;
pub(crate) mod okx_origin;

pub(crate) const OKX_BALANCE_PATH: &str = "/api/v5/account/balance";
pub(crate) const OKX_ACCOUNT_CONFIG_PATH: &str = "/api/v5/account/config";
/// Default maximum age (seconds) of a caller-supplied OKX `acctLv` config snapshot (`5 minutes`).
pub const DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS: i64 = 300;
/// Default maximum pagination depth for OKX read-only order/fill endpoints.
pub const DEFAULT_OKX_MAX_PAGES: usize = 50;

/// Configuration for the OKX V5 adapter.
#[derive(Debug)]
pub struct OkxConfig {
    pub base_url: String,
    pub auth: OkxAuthProfile,
    pub broker_code: Option<OkxBrokerCode>,
    pub spot_config_max_age_secs: i64,
    pub max_pages: usize,
    pub allow_official_demo_host: bool,
}

impl OkxConfig {
    pub fn new(base_url: impl Into<String>, auth: OkxAuthProfile) -> Self {
        Self {
            base_url: base_url.into(),
            auth,
            broker_code: None,
            spot_config_max_age_secs: DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS,
            max_pages: DEFAULT_OKX_MAX_PAGES,
            allow_official_demo_host: false,
        }
    }

    pub fn with_broker_code(mut self, broker_code: OkxBrokerCode) -> Self {
        self.broker_code = Some(broker_code);
        self
    }

    /// Applies the tag from `load_okx_builder_tag`. `None` leaves this config unchanged.
    pub fn with_builder_tag(self, tag: Option<OkxBrokerCode>) -> Self {
        match tag {
            Some(tag) => self.with_broker_code(tag),
            None => self,
        }
    }

    /// Sets maximum allowed age in seconds (must be positive) for caller-supplied `OkxAccountConfig`.
    pub fn with_spot_config_max_age_secs(mut self, secs: i64) -> Self {
        self.spot_config_max_age_secs = secs;
        self
    }

    /// Sets maximum pagination depth (must be >= 1) for paginated OKX read-only queries.
    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Opts in to read-only access against `https://www.okx.com` under `Mode::Demo` (ignored by write clients).
    pub fn with_allow_official_demo_host(mut self, allow: bool) -> Self {
        self.allow_official_demo_host = allow;
        self
    }
}

/// Measured OKX account level (`acctLv`) from `GET /api/v5/account/config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxAccountLevel {
    Simple,
    SingleCurrencyMargin,
    MultiCurrencyMargin,
    PortfolioMargin,
}

impl OkxAccountLevel {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Simple => "1",
            Self::SingleCurrencyMargin => "2",
            Self::MultiCurrencyMargin => "3",
            Self::PortfolioMargin => "4",
        }
    }

    /// Derives the required OKX spot `tdMode` strictly from measured `acctLv`.
    pub fn spot_td_mode(self) -> OkxSpotTdMode {
        match self {
            Self::Simple | Self::SingleCurrencyMargin => OkxSpotTdMode::Cash,
            Self::MultiCurrencyMargin | Self::PortfolioMargin => OkxSpotTdMode::Cross,
        }
    }
}

/// OKX spot trade mode derived exclusively from measured `OkxAccountLevel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OkxSpotTdMode {
    Cash,
    Cross,
}

impl OkxSpotTdMode {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Cash => "cash",
            Self::Cross => "cross",
        }
    }
}

/// Measured snapshot from `GET /api/v5/account/config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OkxAccountConfig {
    pub account_level: OkxAccountLevel,
    pub spot_td_mode: OkxSpotTdMode,
    pub pos_mode: Option<String>,
    pub perm: Option<String>,
    pub observed_at: UtcInstant,
}

pub(crate) struct OkxAdapter {
    origin: String,
    auth: OkxAuthProfile,
    max_pages: usize,
    official_demo_host: bool,
    http: NoRetry,
}

impl OkxAdapter {
    pub(crate) fn new(config: OkxConfig) -> Result<Self, ConnectorError> {
        validate_auth_profile(&config.auth)?;
        if config.spot_config_max_age_secs <= 0 {
            return Err(ConnectorError::invalid_config(
                "invalid_okx_spot_config_max_age_secs",
            ));
        }
        if config.max_pages == 0 {
            return Err(ConnectorError::invalid_config("invalid_okx_max_pages"));
        }
        let origin = normalize_origin(&config.base_url, OKX_BALANCE_PATH)?;
        let official_demo_host = crate::adapters::okx::okx_origin::require_allowed_okx_read_origin(
            &origin,
            config.allow_official_demo_host,
        )?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            origin,
            auth: config.auth,
            max_pages: config.max_pages,
            official_demo_host,
            http,
        })
    }

    pub(crate) fn max_pages(&self) -> usize {
        self.max_pages
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        validate_okx_read_scope(scope)?;
        let (raw_body, observed_at) = match self
            .signed_get(scope.mode, OKX_BALANCE_PATH, clock, deadline)
            .await?
        {
            Ok(pair) => pair,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        Ok(parse_all_balances(&raw_body, scope.product, observed_at))
    }

    /// Always performs a fresh `GET /api/v5/account/balance?ccy=<ASSET>` (zero caching).
    pub(crate) async fn available_balance<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        asset: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        validate_okx_read_scope(scope)?;
        let ccy = normalize_asset_ccy(asset)?;
        let target = format!("{OKX_BALANCE_PATH}?ccy={ccy}");
        let (raw_body, observed_at) = match self
            .signed_get(scope.mode, &target, clock, deadline)
            .await?
        {
            Ok(pair) => pair,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        Ok(parse_single_asset_balance(
            &raw_body,
            &ccy,
            scope.product,
            observed_at,
        ))
    }

    /// Queries `GET /api/v5/account/config` and strictly classifies `acctLv`.
    pub(crate) async fn account_config<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<OkxAccountConfig>, ConnectorError> {
        validate_okx_read_scope(scope)?;
        let (raw_body, observed_at) = match self
            .signed_get(scope.mode, OKX_ACCOUNT_CONFIG_PATH, clock, deadline)
            .await?
        {
            Ok(pair) => pair,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        Ok(parse_account_config_body(&raw_body, observed_at))
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &OkxOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<OkxOrderStatusSnapshot>, ConnectorError> {
        fetch_okx_order_status(self, scope, lookup, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        inst_id: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<OkxOrderStatusSnapshot>>, ConnectorError> {
        fetch_okx_open_orders(self, scope, inst_id, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &OkxReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_okx_order(self, scope, target, ledger, clock, deadline).await
    }

    pub(crate) async fn signed_get<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        target: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Vec<u8>, UtcInstant), String>, ConnectorError> {
        if self.official_demo_host && mode != Mode::Demo {
            return Err(ConnectorError::unsupported(
                "okx_official_demo_host_requires_demo_mode",
            ));
        }
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if !NoRetry::preserves_target(&self.origin, target) {
            return Err(ConnectorError::invalid_config("invalid_okx_target"));
        }
        let headers =
            build_okx_auth_headers(&self.auth, mode, &Method::GET, target, "", observed_at)?;
        let url = format!("{}{target}", self.origin);
        let mut response = match self
            .http
            .send(deadline, Method::GET, &url, headers, Vec::new())
            .await
        {
            Ok(resp) => resp,
            Err(error) => return Ok(Err(classify_http_error(error))),
        };
        let status = response.status();
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Err(reason)),
        };
        if status != StatusCode::OK {
            return Ok(Err(classify_okx_non_ok_status(status, &raw_body)));
        }
        Ok(Ok((raw_body, observed_at)))
    }
}

pub(crate) fn validate_okx_read_scope(scope: &Scope) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Okx {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if !matches!(scope.mode, Mode::Paper | Mode::Demo) {
        return Err(ConnectorError::unsupported("unsupported_mode"));
    }
    match scope.product {
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_okx_product"))
        }
    }
}
