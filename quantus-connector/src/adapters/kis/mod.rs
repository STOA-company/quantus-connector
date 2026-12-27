//! Korea Investment & Securities (`kis`) mock/paper adapter types and read-only dispatcher.
pub(crate) mod cancel;
pub(crate) mod daily_orders;
pub(crate) mod dates;
pub(crate) mod env;
pub(crate) mod json;
pub(crate) mod kr_balance;
pub(crate) mod kr_holdings;
pub(crate) mod mock_token;
pub(crate) mod order_gate;
pub(crate) mod orders;
pub(crate) mod quote;
pub(crate) mod us_balance;
pub(crate) mod us_ledger;
pub(crate) mod us_ledger_wire;
pub(crate) mod wire;
pub(crate) mod write_policy;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Secret,
};

use crate::{
    adapters::kis::wire::KisTransport,
    core::{BalanceSnapshot, ConnectorError, Instrument, Market, Mode, Quote, Scope, Venue},
};

/// Upper bound on KIS continuation pages before refusing as `Observed::Unknown`.
pub const KIS_MAX_PAGES: usize = 20;

/// Redacted KIS API credentials (zero token auto-issuance, zero secret exposure in Debug/errors).
#[derive(Debug)]
pub struct KisCredentials {
    pub access_token: Secret<String>,
    pub app_key: Secret<String>,
    pub app_secret: Secret<String>,
    pub token_expires_at: Option<UtcInstant>,
}

impl KisCredentials {
    pub fn new(
        access_token: Secret<String>,
        app_key: Secret<String>,
        app_secret: Secret<String>,
    ) -> Self {
        Self {
            access_token,
            app_key,
            app_secret,
            token_expires_at: None,
        }
    }

    pub fn with_token_expires_at(mut self, expires_at: UtcInstant) -> Self {
        self.token_expires_at = Some(expires_at);
        self
    }
}

/// Validated KIS account identifier (`CANO` 8 digits + `ACNT_PRDT_CD` 2 digits).
///
/// `Debug` never prints the account number.
#[derive(Clone, PartialEq, Eq)]
pub struct KisAccount {
    pub cano: String,
    pub acnt_prdt_cd: String,
}

impl std::fmt::Debug for KisAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KisAccount")
            .field("cano", &"[REDACTED]")
            .field("acnt_prdt_cd", &"[REDACTED]")
            .finish()
    }
}

impl KisAccount {
    pub fn new(cano: impl Into<String>, acnt_prdt_cd: impl Into<String>) -> Self {
        Self {
            cano: cano.into(),
            acnt_prdt_cd: acnt_prdt_cd.into(),
        }
    }
}

/// Supported KIS US equity exchange venues.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KisUsVenue {
    Nasdaq,
    Nyse,
    Amex,
}

impl KisUsVenue {
    pub(crate) fn as_order_excg_cd(self) -> &'static str {
        match self {
            Self::Nasdaq => "NASD",
            Self::Nyse => "NYSE",
            Self::Amex => "AMEX",
        }
    }
}

/// Configuration for KIS read-only and single-POST mock/paper operations.
#[derive(Debug)]
pub struct KisConfig {
    pub base_url: String,
    pub credentials: KisCredentials,
    pub account: KisAccount,
    pub us_venue: Option<KisUsVenue>,
    pub is_integrated: bool,
    pub max_pages: usize,
    pub allow_approved_external_read_hosts: bool,
}

impl KisConfig {
    pub fn new(
        base_url: impl Into<String>,
        credentials: KisCredentials,
        account: KisAccount,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            account,
            us_venue: None,
            is_integrated: false,
            max_pages: KIS_MAX_PAGES,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_us_venue(mut self, venue: KisUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }

    pub fn with_integrated_margin(mut self, is_integrated: bool) -> Self {
        self.is_integrated = is_integrated;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Opts this config into pinned official KIS mock HTTPS read-only hosts on `Broker<ReadOnly>`.
    ///
    /// Write clients (`KisOrderClient`) ignore this flag and always enforce strict mock/loopback hosts.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

/// Normalized KIS order lifecycle status observed from broker ledgers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KisOrderStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Unknown,
}

/// Single-POST submission/cancellation acknowledgement status (never proves final execution/cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KisAckStatus {
    Accepted,
}

/// Combined KR halt judgement from `temp_stop_yn`, `iscd_stat_cls_code`, and optional halt notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KisHaltStatus {
    Trading,
    Halted,
    Unknown,
}

/// Supported KIS equity order types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KisOrderType {
    Limit,
    Market,
    AfterHoursClose,
}

pub(crate) struct KisAdapter {
    transport: KisTransport,
}

impl KisAdapter {
    pub(crate) fn new(config: KisConfig) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: KisTransport::new_for_read_only(config)?,
        })
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        quote::fetch_kr_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn kr_quote_with_halt<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        halt_notice: Option<bool>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<quote::KisKrQuoteSnapshot>, ConnectorError> {
        quote::fetch_kr_quote_with_halt(
            &self.transport,
            scope,
            instrument,
            halt_notice,
            clock,
            deadline,
        )
        .await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        if scope.venue != Venue::Kis {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        if !matches!(scope.mode, Mode::Paper | Mode::Demo) {
            return Err(ConnectorError::unsupported("kis_live_mode_forbidden"));
        }
        match scope.market {
            Market::Kr => {
                kr_balance::fetch_kr_mock_balance_snapshot(&self.transport, scope, clock, deadline)
                    .await
            }
            Market::Us => {
                us_balance::fetch_us_mock_balance_snapshot(&self.transport, scope, clock, deadline)
                    .await
            }
            Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
        }
    }

    pub(crate) async fn daily_orders_reconcile<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &daily_orders::KisDailyOrderQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<daily_orders::KisDailyOrderReconcileReport>, ConnectorError> {
        daily_orders::reconcile_daily_orders(&self.transport, scope, query, clock, deadline).await
    }

    pub(crate) async fn us_mock_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        window: Option<&us_ledger::KisUsLedgerWindow>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<us_ledger::KisUsOpenOrdersSnapshot>, ConnectorError> {
        us_ledger::fetch_us_mock_open_orders(
            &self.transport,
            scope,
            symbol,
            window,
            clock,
            deadline,
        )
        .await
    }

    pub(crate) async fn us_mock_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &us_ledger::KisUsOrderLookup,
        window: Option<&us_ledger::KisUsLedgerWindow>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<us_ledger::KisUsOrderRow>, ConnectorError> {
        us_ledger::fetch_us_mock_order_status(
            &self.transport,
            scope,
            lookup,
            window,
            clock,
            deadline,
        )
        .await
    }

    pub(crate) async fn us_mock_cash<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<us_balance::KisUsCashSnapshot>, ConnectorError> {
        us_balance::fetch_us_mock_cash(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn kr_mock_holdings<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<kr_holdings::KisKrHoldingsSnapshot>, ConnectorError> {
        kr_holdings::fetch_kr_mock_holdings(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn us_mock_holdings<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<us_balance::KisUsHoldingsSnapshot>, ConnectorError> {
        us_balance::fetch_us_mock_holdings(&self.transport, scope, clock, deadline).await
    }
}
