//! Unified [`Broker`] typestate handle and adapter accessors.
use std::fmt;
use std::marker::PhantomData;

use crate::{
    adapters::{
        binance::BinanceAdapter, bitget::BitgetAdapter, bybit::BybitAdapter, dbfi::DbfiAdapter,
        grvt::GrvtAdapter, hyperliquid::HlAdapter, kb::KbAdapter, kis::KisAdapter,
        kiwoom::KiwoomAdapter, ls::LsAdapter, meritz::MeritzAdapter, nh::NhAdapter,
        okx::OkxAdapter, toss::TossAdapter,
    },
    broker_config::BrokerConfig,
    core::{ConfirmedIntent, ConnectorError, ReadOnly, Venue, WriteCapable, WritePermit},
    mcp,
};

/// Unified connector handle whose default typestate is [`ReadOnly`].
///
/// Write methods do not exist on `Broker<ReadOnly>`:
///
/// ```compile_fail,E0599
/// use quantus_connector::{Broker, ConfirmedIntent, ReadOnly, WritePermit};
/// fn forbidden_place(broker: &Broker<ReadOnly>, permit: WritePermit, intent: ConfirmedIntent) {
///     let _ = broker.place_order(permit, intent);
/// }
/// ```
///
/// ```compile_fail,E0599
/// use quantus_connector::{Broker, ConfirmedIntent, ReadOnly, WritePermit};
/// fn forbidden_cancel(broker: &Broker<ReadOnly>, permit: WritePermit, intent: ConfirmedIntent) {
///     let _ = broker.cancel_order(permit, intent);
/// }
/// ```
///
/// A KB-configured [`Broker<ReadOnly>`] cannot invoke write operations:
///
/// ```compile_fail,E0599
/// use quantus_connector::{
///     Broker, BrokerConfig, ConfirmedIntent, KbConfig, ReadOnly, WritePermit,
/// };
/// fn forbidden_kb_write(
///     cfg: KbConfig,
///     permit: WritePermit,
///     intent: ConfirmedIntent,
/// ) {
///     if let Ok(broker) = Broker::<ReadOnly>::read_only(BrokerConfig::new().with_kb(cfg)) {
///         let _ = broker.place_order(permit, intent);
///     }
/// }
/// ```
///
/// An LS-configured `Broker<ReadOnly>` has no write methods:
///
/// ```compile_fail,E0599
/// use qb_types::Secret;
/// use quantus_connector::{Broker, BrokerConfig, ConfirmedIntent, LsConfig, WritePermit};
/// fn forbidden_ls_readonly_write(permit: WritePermit, intent: ConfirmedIntent) {
///     if let Ok(broker) = Broker::read_only(
///         BrokerConfig::new().with_ls(LsConfig::new(
///             "https://127.0.0.1:8080",
///             Secret::new("tok".to_owned()),
///         )),
///     ) {
///         let _ = broker.place_order(permit, intent);
///     }
/// }
/// ```
///
/// [`KisOrderClient::place_order`] cannot be called without a [`KisWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{KisOrderClient, KisOrderRequest, Scope};
/// fn unguarded_kis_place(
///     client: &KisOrderClient,
///     scope: &Scope,
///     req: &KisOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.place_order(scope, req, clock, deadline);
/// }
/// ```
///
/// `KisOrderClient::cancel_order_against_rows` is crate-private and cannot be called outside this crate:
///
/// ```compile_fail,E0624
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{KisCancelRequest, KisOpenOrderRef, KisOrderClient};
/// fn bypass_cancel_ledger(
///     client: &KisOrderClient,
///     req: &KisCancelRequest,
///     rows: &[KisOpenOrderRef],
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.cancel_order_against_rows(req, rows, clock, deadline);
/// }
/// ```
///
/// [`KisOpenOrderRef`] fields are sealed so callers outside this crate cannot construct forged rows:
///
/// ```compile_fail,E0451
/// use quantus_connector::KisOpenOrderRef;
/// fn forge_open_order_ref() -> KisOpenOrderRef {
///     KisOpenOrderRef {}
/// }
/// ```
///
/// `Broker::read_only` cannot be widened to `Broker<WriteCapable>`:
///
/// ```compile_fail,E0308
/// use quantus_connector::{Broker, BrokerConfig, ConnectorError, WriteCapable};
/// fn escalate() -> Result<Broker<WriteCapable>, ConnectorError> {
///     Broker::read_only(BrokerConfig::new())
/// }
/// ```
///
/// A [`WritePermit`] is single-use and cannot be reused across calls:
///
/// ```compile_fail,E0382
/// use quantus_connector::{Broker, ConfirmedIntent, WriteCapable, WritePermit};
/// fn reuse_permit(
///     broker: &Broker<WriteCapable>,
///     permit: WritePermit,
///     first: ConfirmedIntent,
///     second: ConfirmedIntent,
/// ) {
///     let _ = broker.place_order(permit, first);
///     let _ = broker.place_order(permit, second);
/// }
/// ```
/// `McpServer::new` requires `Broker<ReadOnly>` and rejects `Broker<WriteCapable>`:
///
/// ```compile_fail,E0308
/// use quantus_connector::{Broker, McpServer, StaticMcpPolicy, WriteCapable};
/// fn reject_write_broker(broker: Broker<WriteCapable>, policy: StaticMcpPolicy) {
///     let _ = McpServer::new(broker, policy);
/// }
/// ```
///
/// An NH-configured `Broker<ReadOnly>` cannot invoke `place_order` or `cancel_order`:
///
/// ```compile_fail,E0599
/// use quantus_connector::{Broker, BrokerConfig, ConfirmedIntent, NhConfig, WritePermit};
/// fn forbidden_nh_place(config: NhConfig, permit: WritePermit, intent: ConfirmedIntent) {
///     if let Ok(broker) = Broker::read_only(BrokerConfig::new().with_nh(config)) {
///         let _ = broker.place_order(permit, intent);
///     }
/// }
/// ```
///
/// ```compile_fail,E0599
/// use quantus_connector::{Broker, BrokerConfig, ConfirmedIntent, NhConfig, WritePermit};
/// fn forbidden_nh_cancel(config: NhConfig, permit: WritePermit, intent: ConfirmedIntent) {
///     if let Ok(broker) = Broker::read_only(BrokerConfig::new().with_nh(config)) {
///         let _ = broker.cancel_order(permit, intent);
///     }
/// }
/// ```
pub struct Broker<M = ReadOnly> {
    dbfi: Option<DbfiAdapter>,
    binance: Option<BinanceAdapter>,
    bitget: Option<BitgetAdapter>,
    bybit: Option<BybitAdapter>,
    okx: Option<OkxAdapter>,
    kis: Option<KisAdapter>,
    kiwoom: Option<KiwoomAdapter>,
    grvt: Option<GrvtAdapter>,
    hyperliquid: Option<HlAdapter>,
    toss: Option<TossAdapter>,
    nh: Option<NhAdapter>,
    ls: Option<LsAdapter>,
    kb: Option<KbAdapter>,
    meritz: Option<MeritzAdapter>,
    flags: mcp::BrokerAdapterFlags,
    operator_approval_ref: Option<String>,
    _mode: PhantomData<M>,
}

impl<M> Broker<M> {
    /// HTTP requests this handle has sent to `venue`, or `None` when the venue is not configured
    /// or its adapter does not count requests.
    pub fn http_attempts(&self, venue: Venue) -> Option<usize> {
        match venue {
            Venue::Ls => self.ls.as_ref().map(LsAdapter::http_attempts),
            Venue::Nh => self.nh.as_ref().map(NhAdapter::http_attempts),
            Venue::Kb => self.kb.as_ref().map(KbAdapter::http_attempts),
            Venue::Meritz => self.meritz.as_ref().map(MeritzAdapter::http_attempts),
            Venue::Kiwoom => self.kiwoom.as_ref().map(KiwoomAdapter::http_attempts),
            Venue::Bitget => self.bitget.as_ref().map(BitgetAdapter::http_attempts),
            Venue::Dbfi
            | Venue::Binance
            | Venue::Bybit
            | Venue::Okx
            | Venue::Grvt
            | Venue::Hyperliquid
            | Venue::Kis
            | Venue::Toss => None,
        }
    }

    pub(crate) fn adapter_flags(&self) -> mcp::BrokerAdapterFlags {
        self.flags
    }

    pub(crate) fn dbfi_adapter(&self) -> Option<&DbfiAdapter> {
        self.dbfi.as_ref()
    }

    pub(crate) fn binance_adapter(&self) -> Option<&BinanceAdapter> {
        self.binance.as_ref()
    }

    pub(crate) fn bitget_adapter(&self) -> Option<&BitgetAdapter> {
        self.bitget.as_ref()
    }

    pub(crate) fn bybit_adapter(&self) -> Option<&BybitAdapter> {
        self.bybit.as_ref()
    }

    pub(crate) fn okx_adapter(&self) -> Option<&OkxAdapter> {
        self.okx.as_ref()
    }

    pub(crate) fn kis_adapter(&self) -> Option<&KisAdapter> {
        self.kis.as_ref()
    }

    pub(crate) fn kiwoom_adapter(&self) -> Option<&KiwoomAdapter> {
        self.kiwoom.as_ref()
    }

    pub(crate) fn grvt_adapter(&self) -> Option<&GrvtAdapter> {
        self.grvt.as_ref()
    }

    pub(crate) fn hyperliquid_adapter(&self) -> Option<&HlAdapter> {
        self.hyperliquid.as_ref()
    }

    pub(crate) fn toss_adapter(&self) -> Option<&TossAdapter> {
        self.toss.as_ref()
    }

    pub(crate) fn nh_adapter(&self) -> Option<&NhAdapter> {
        self.nh.as_ref()
    }

    pub(crate) fn ls_adapter(&self) -> Option<&LsAdapter> {
        self.ls.as_ref()
    }

    pub(crate) fn kb_adapter(&self) -> Option<&KbAdapter> {
        self.kb.as_ref()
    }

    pub(crate) fn meritz_adapter(&self) -> Option<&MeritzAdapter> {
        self.meritz.as_ref()
    }
}

impl<M> fmt::Debug for Broker<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Broker")
            .field("dbfi_configured", &self.dbfi.is_some())
            .field("binance_configured", &self.binance.is_some())
            .field("bitget_configured", &self.bitget.is_some())
            .field("bybit_configured", &self.bybit.is_some())
            .field("okx_configured", &self.okx.is_some())
            .field("kis_configured", &self.kis.is_some())
            .field("kiwoom_configured", &self.kiwoom.is_some())
            .field("grvt_configured", &self.grvt.is_some())
            .field("hyperliquid_configured", &self.hyperliquid.is_some())
            .field("toss_configured", &self.toss.is_some())
            .field("nh_configured", &self.nh.is_some())
            .field("ls_configured", &self.ls.is_some())
            .field("kb_configured", &self.kb.is_some())
            .field("meritz_configured", &self.meritz.is_some())
            .finish()
    }
}

impl Broker<ReadOnly> {
    /// Constructs a read-only broker handle from explicit adapter configurations.
    pub fn read_only(config: BrokerConfig) -> Result<Self, ConnectorError> {
        Self::build_read_only(config, None)
    }

    /// Enables LS/NH/KB/Kiwoom/Meritz official read endpoints after both operator approval checks.
    pub fn read_only_with_operator_approval(
        config: BrokerConfig,
        approval_ref: &str,
        approval_env: &str,
    ) -> Result<Self, ConnectorError> {
        if approval_env.trim() != "true"
            || !(1..=64).contains(&approval_ref.len())
            || !approval_ref
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            return Err(ConnectorError::invalid_config(
                "operator_read_approval_required",
            ));
        }
        Self::build_read_only(config, Some(approval_ref))
    }

    /// Approval reference this handle was built with, if any.
    pub fn operator_approval_ref(&self) -> Option<&str> {
        self.operator_approval_ref.as_deref()
    }

    fn build_read_only(
        config: BrokerConfig,
        approval_ref: Option<&str>,
    ) -> Result<Self, ConnectorError> {
        let operator_approved = approval_ref.is_some();
        let flags = mcp::BrokerAdapterFlags::from_broker_config(&config);
        let dbfi = config.dbfi.map(DbfiAdapter::new).transpose()?;
        let binance = config.binance.map(BinanceAdapter::new).transpose()?;
        let bitget = config.bitget.map(BitgetAdapter::new).transpose()?;
        let bybit = config.bybit.map(BybitAdapter::new).transpose()?;
        let okx = config.okx.map(OkxAdapter::new).transpose()?;
        let kis = config.kis.map(KisAdapter::new).transpose()?;
        let kiwoom = config
            .kiwoom
            .map(|cfg| KiwoomAdapter::new(cfg, operator_approved))
            .transpose()?;
        let grvt = config.grvt.map(GrvtAdapter::new).transpose()?;
        let hyperliquid = config.hyperliquid.map(HlAdapter::new).transpose()?;
        let toss = config.toss.map(TossAdapter::new).transpose()?;
        let nh = config
            .nh
            .map(|cfg| NhAdapter::new(cfg, operator_approved))
            .transpose()?;
        let ls = config
            .ls
            .map(|cfg| LsAdapter::new(cfg, operator_approved))
            .transpose()?;
        let kb = config
            .kb
            .map(|cfg| KbAdapter::new(cfg, operator_approved))
            .transpose()?;
        let meritz = config
            .meritz
            .map(|cfg| MeritzAdapter::new(cfg, operator_approved))
            .transpose()?;
        Ok(Self {
            dbfi,
            binance,
            bitget,
            bybit,
            okx,
            kis,
            kiwoom,
            grvt,
            hyperliquid,
            toss,
            nh,
            ls,
            kb,
            meritz,
            flags,
            operator_approval_ref: approval_ref.map(ToOwned::to_owned),
            _mode: PhantomData,
        })
    }
}

impl Broker<WriteCapable> {
    /// Guarded order placement gate (move-consumes a sealed `WritePermit` and `ConfirmedIntent`).
    pub fn place_order(
        &self,
        _permit: WritePermit,
        _intent: ConfirmedIntent,
    ) -> Result<(), ConnectorError> {
        Err(ConnectorError::write_disabled("write_path_not_enabled"))
    }

    /// Guarded order cancellation gate (move-consumes a sealed `WritePermit` and `ConfirmedIntent`).
    pub fn cancel_order(
        &self,
        _permit: WritePermit,
        _intent: ConfirmedIntent,
    ) -> Result<(), ConnectorError> {
        Err(ConnectorError::write_disabled("write_path_not_enabled"))
    }
}
