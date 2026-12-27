//! Explicit per-venue adapter configuration builder for [`crate::Broker::read_only`].
use crate::adapters::{
    binance::BinanceConfig, bitget::BitgetConfig, bybit::BybitConfig, dbfi::types::DbfiConfig,
    grvt::GrvtConfig, hyperliquid::HlConfig, kb::types::KbConfig, kis::KisConfig,
    kiwoom::types::KiwoomConfig, ls::types::LsConfig, meritz::types::MeritzConfig,
    nh::types::NhConfig, okx::OkxConfig, toss::TossConfig,
};

/// Configuration for building a read-only `Broker`.
#[derive(Debug, Default)]
pub struct BrokerConfig {
    pub dbfi: Option<DbfiConfig>,
    pub binance: Option<BinanceConfig>,
    pub bitget: Option<BitgetConfig>,
    pub bybit: Option<BybitConfig>,
    pub okx: Option<OkxConfig>,
    pub kis: Option<KisConfig>,
    pub kiwoom: Option<KiwoomConfig>,
    pub grvt: Option<GrvtConfig>,
    pub hyperliquid: Option<HlConfig>,
    pub toss: Option<TossConfig>,
    pub nh: Option<NhConfig>,
    pub ls: Option<LsConfig>,
    pub kb: Option<KbConfig>,
    pub meritz: Option<MeritzConfig>,
}

impl BrokerConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_dbfi(mut self, config: DbfiConfig) -> Self {
        self.dbfi = Some(config);
        self
    }

    pub fn with_binance(mut self, config: BinanceConfig) -> Self {
        self.binance = Some(config);
        self
    }

    /// Configures the read-only Bitget V2/V3 adapter.
    ///
    /// ```compile_fail,E0599
    /// use quantus_connector::{BitgetConfig, Broker, ConfirmedIntent, ReadOnly, WritePermit};
    /// fn forbidden_bitget_write(
    ///     broker: &Broker<ReadOnly>,
    ///     _cfg: Option<BitgetConfig>,
    ///     permit: WritePermit,
    ///     intent: ConfirmedIntent,
    /// ) {
    ///     let _ = broker.place_order(permit, intent);
    /// }
    /// ```
    pub fn with_bitget(mut self, config: BitgetConfig) -> Self {
        self.bitget = Some(config);
        self
    }

    pub fn with_bybit(mut self, config: BybitConfig) -> Self {
        self.bybit = Some(config);
        self
    }

    pub fn with_okx(mut self, config: OkxConfig) -> Self {
        self.okx = Some(config);
        self
    }

    pub fn with_kis(mut self, config: KisConfig) -> Self {
        self.kis = Some(config);
        self
    }

    pub fn with_kiwoom(mut self, config: KiwoomConfig) -> Self {
        self.kiwoom = Some(config);
        self
    }

    pub fn with_grvt(mut self, config: GrvtConfig) -> Self {
        self.grvt = Some(config);
        self
    }

    pub fn with_hyperliquid(mut self, config: HlConfig) -> Self {
        self.hyperliquid = Some(config);
        self
    }

    pub fn with_toss(mut self, config: TossConfig) -> Self {
        self.toss = Some(config);
        self
    }

    pub fn with_nh(mut self, config: NhConfig) -> Self {
        self.nh = Some(config);
        self
    }

    pub fn with_ls(mut self, config: LsConfig) -> Self {
        self.ls = Some(config);
        self
    }

    pub fn with_kb(mut self, config: KbConfig) -> Self {
        self.kb = Some(config);
        self
    }

    /// Configures the read-only Meritz adapter.
    ///
    /// A `Broker<ReadOnly>` configured with [`MeritzConfig`] cannot invoke write methods:
    ///
    /// ```compile_fail,E0599
    /// use quantus_connector::{Broker, ConfirmedIntent, MeritzConfig, ReadOnly, WritePermit};
    /// fn forbidden_meritz_write(
    ///     broker: &Broker<ReadOnly>,
    ///     _cfg: Option<MeritzConfig>,
    ///     permit: WritePermit,
    ///     intent: ConfirmedIntent,
    /// ) {
    ///     let _ = broker.place_order(permit, intent);
    /// }
    /// ```
    pub fn with_meritz(mut self, config: MeritzConfig) -> Self {
        self.meritz = Some(config);
        self
    }
}
