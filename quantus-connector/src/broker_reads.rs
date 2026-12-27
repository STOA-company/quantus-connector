//! Common read-only routing methods on [`Broker`] across all configured venue adapters.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::{
        binance::BinanceAdapter, bitget::BitgetAdapter, bybit::BybitAdapter, dbfi::DbfiAdapter,
        grvt::GrvtAdapter, hyperliquid::HlAdapter, kb::KbAdapter, kis::KisAdapter,
        kiwoom::KiwoomAdapter, ls::LsAdapter, meritz::MeritzAdapter, nh::NhAdapter,
        okx::OkxAdapter, toss::TossAdapter,
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope, Venue},
    Broker,
};

impl<M> Broker<M> {
    /// Queries a single current price quote over a non-retrying transport.
    pub async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        match scope.venue {
            Venue::Dbfi => {
                let adapter = self
                    .dbfi_adapter()
                    .ok_or_else(|| ConnectorError::unsupported("dbfi_not_configured"))?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Kis => {
                let adapter = self.require_kis()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Kiwoom => {
                let adapter = self.require_kiwoom()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Bitget => {
                let adapter = self.require_bitget()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Bybit => {
                let adapter = self.require_bybit()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Binance => {
                let adapter = self.require_binance()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Okx => Err(ConnectorError::unsupported("okx_quote_not_supported")),
            Venue::Grvt => {
                let adapter = self.require_grvt()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Hyperliquid => {
                let adapter = self.require_hyperliquid()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Toss => {
                let adapter = self.require_toss()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Nh => {
                let adapter = self.require_nh()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Ls => {
                let adapter = self.require_ls()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Kb => {
                let adapter = self.require_kb()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
            Venue::Meritz => {
                let adapter = self.require_meritz()?;
                adapter.quote(scope, instrument, clock, deadline).await
            }
        }
    }

    /// Queries account balances with explicit available-balance semantics.
    pub async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        match scope.venue {
            Venue::Binance => {
                let adapter = self
                    .binance_adapter()
                    .ok_or_else(|| ConnectorError::unsupported("binance_not_configured"))?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Bitget => {
                let adapter = self.require_bitget()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Bybit => {
                let adapter = self.require_bybit()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Okx => {
                let adapter = self.require_okx()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Kis => {
                let adapter = self.require_kis()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Kiwoom => {
                let adapter = self.require_kiwoom()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Dbfi => {
                let adapter = self.require_dbfi()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Grvt => {
                let adapter = self.require_grvt()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Hyperliquid => {
                let adapter = self.require_hyperliquid()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Toss => {
                let adapter = self.require_toss()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Nh => {
                let adapter = self.require_nh()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Ls => {
                let adapter = self.require_ls()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Kb => {
                let adapter = self.require_kb()?;
                adapter.balances(scope, clock, deadline).await
            }
            Venue::Meritz => {
                let adapter = self.require_meritz()?;
                adapter.balances(scope, clock, deadline).await
            }
        }
    }

    pub(crate) fn require_dbfi(&self) -> Result<&DbfiAdapter, ConnectorError> {
        self.dbfi_adapter()
            .ok_or_else(|| ConnectorError::unsupported("dbfi_not_configured"))
    }

    pub(crate) fn require_binance(&self) -> Result<&BinanceAdapter, ConnectorError> {
        self.binance_adapter()
            .ok_or_else(|| ConnectorError::unsupported("binance_not_configured"))
    }

    pub(crate) fn require_bitget(&self) -> Result<&BitgetAdapter, ConnectorError> {
        self.bitget_adapter()
            .ok_or_else(|| ConnectorError::unsupported("bitget_not_configured"))
    }

    pub(crate) fn require_bybit(&self) -> Result<&BybitAdapter, ConnectorError> {
        self.bybit_adapter()
            .ok_or_else(|| ConnectorError::unsupported("bybit_not_configured"))
    }

    pub(crate) fn require_okx(&self) -> Result<&OkxAdapter, ConnectorError> {
        self.okx_adapter()
            .ok_or_else(|| ConnectorError::unsupported("okx_not_configured"))
    }

    pub(crate) fn require_kis(&self) -> Result<&KisAdapter, ConnectorError> {
        self.kis_adapter()
            .ok_or_else(|| ConnectorError::unsupported("kis_not_configured"))
    }

    pub(crate) fn require_kiwoom(&self) -> Result<&KiwoomAdapter, ConnectorError> {
        self.kiwoom_adapter()
            .ok_or_else(|| ConnectorError::unsupported("kiwoom_not_configured"))
    }

    pub(crate) fn require_grvt(&self) -> Result<&GrvtAdapter, ConnectorError> {
        self.grvt_adapter()
            .ok_or_else(|| ConnectorError::unsupported("grvt_not_configured"))
    }

    pub(crate) fn require_hyperliquid(&self) -> Result<&HlAdapter, ConnectorError> {
        self.hyperliquid_adapter()
            .ok_or_else(|| ConnectorError::unsupported("hyperliquid_not_configured"))
    }

    pub(crate) fn require_toss(&self) -> Result<&TossAdapter, ConnectorError> {
        self.toss_adapter()
            .ok_or_else(|| ConnectorError::unsupported("toss_not_configured"))
    }

    pub(crate) fn require_nh(&self) -> Result<&NhAdapter, ConnectorError> {
        self.nh_adapter()
            .ok_or_else(|| ConnectorError::unsupported("nh_not_configured"))
    }

    pub(crate) fn require_ls(&self) -> Result<&LsAdapter, ConnectorError> {
        self.ls_adapter()
            .ok_or_else(|| ConnectorError::unsupported("ls_not_configured"))
    }

    pub(crate) fn require_kb(&self) -> Result<&KbAdapter, ConnectorError> {
        self.kb_adapter()
            .ok_or_else(|| ConnectorError::unsupported("kb_not_configured"))
    }

    pub(crate) fn require_meritz(&self) -> Result<&MeritzAdapter, ConnectorError> {
        self.meritz_adapter()
            .ok_or_else(|| ConnectorError::unsupported("meritz_not_configured"))
    }
}
