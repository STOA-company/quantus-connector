//! Pure Hyperliquid L1 action wire builders (signing input only) and strict typed L1 action enum.
//!
//! Nothing in this module sends or assembles a postable request: it only produces the canonical
//! MessagePack bytes that are hashed and signed. MessagePack hashing uses insertion-order field
//! sequences matching the official Hyperliquid SDK (`hyperliquid-python-sdk` and
//! `hyperliquid-rust-sdk`).
use rust_decimal::Decimal;
use serde_json::{json, Map, Value};

use crate::{
    adapters::hyperliquid::{
        account::HL_MAX_PERP_ASSET_INDEX,
        env::{hl_normalize_cloid, HlBuilderConfig},
        errors::HlError,
        precision::{hl_format_decimal_wire, hl_validate_size, HL_PERP_MAX_DECIMALS},
        signing_msgpack::HlMsgpackValue,
    },
    core::parse_strict_decimal,
};

/// Hyperliquid limit order time-in-force (`Alo` = post-only, `Ioc`, `Gtc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlTimeInForce {
    Alo,
    Ioc,
    Gtc,
}

impl HlTimeInForce {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Alo => "Alo",
            Self::Ioc => "Ioc",
            Self::Gtc => "Gtc",
        }
    }
}

/// Hyperliquid trigger order take-profit / stop-loss classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlTriggerKind {
    Tp,
    Sl,
}

impl HlTriggerKind {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Tp => "tp",
            Self::Sl => "sl",
        }
    }
}

/// Hyperliquid order type specification (`limit` or `trigger`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlOrderTypeSpec {
    Limit {
        tif: HlTimeInForce,
    },
    Trigger {
        is_market: bool,
        trigger_px: Decimal,
        tpsl: HlTriggerKind,
    },
}

/// Hyperliquid order action grouping (`"na"`, `"normalTpsl"`, `"positionTpsl"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HlGrouping {
    Na,
    NormalTpsl,
    PositionTpsl,
}

impl HlGrouping {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Na => "na",
            Self::NormalTpsl => "normalTpsl",
            Self::PositionTpsl => "positionTpsl",
        }
    }
}

/// Canonical single order entry in a Hyperliquid L1 `order` action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlOrderWire {
    pub asset: u32,
    pub is_buy: bool,
    pub limit_px_wire: String,
    pub sz_wire: String,
    pub reduce_only: bool,
    pub order_type: HlOrderTypeSpec,
    pub cloid: Option<String>,
}

impl HlOrderWire {
    pub fn build(
        asset: u32,
        is_buy: bool,
        limit_px: Decimal,
        size: Decimal,
        reduce_only: bool,
        order_type: HlOrderTypeSpec,
        cloid: Option<&str>,
    ) -> Result<Self, HlError> {
        if asset >= HL_MAX_PERP_ASSET_INDEX {
            return Err(HlError::invalid_order("hl_wire_non_perp_asset_index"));
        }
        if limit_px <= Decimal::ZERO || size <= Decimal::ZERO {
            return Err(HlError::precision("hl_wire_non_positive_px_or_sz"));
        }
        let size = hl_validate_size(size, HL_PERP_MAX_DECIMALS)?;
        if let HlOrderTypeSpec::Trigger { trigger_px, .. } = order_type {
            if trigger_px <= Decimal::ZERO {
                return Err(HlError::precision("hl_wire_non_positive_trigger_px"));
            }
        }
        let limit_px_wire = hl_format_decimal_wire(limit_px)?;
        let sz_wire = hl_format_decimal_wire(size)?;
        let norm_cloid = match cloid {
            Some(c) => Some(hl_normalize_cloid(c)?),
            None => None,
        };
        let wire = Self {
            asset,
            is_buy,
            limit_px_wire,
            sz_wire,
            reduce_only,
            order_type,
            cloid: norm_cloid,
        };
        wire.validate()?;
        Ok(wire)
    }

    /// Re-validates every field on this order wire before Msgpack hashing or JSON emission.
    pub fn validate(&self) -> Result<(), HlError> {
        if self.asset >= HL_MAX_PERP_ASSET_INDEX {
            return Err(HlError::invalid_order("hl_wire_non_perp_asset_index"));
        }
        let px = parse_strict_decimal(&self.limit_px_wire)
            .ok_or_else(|| HlError::precision("hl_wire_invalid_limit_px"))?;
        if px <= Decimal::ZERO || hl_format_decimal_wire(px)? != self.limit_px_wire {
            return Err(HlError::precision("hl_wire_non_canonical_limit_px"));
        }
        let sz = parse_strict_decimal(&self.sz_wire)
            .ok_or_else(|| HlError::precision("hl_wire_invalid_size"))?;
        let valid_sz = hl_validate_size(sz, HL_PERP_MAX_DECIMALS)?;
        if hl_format_decimal_wire(valid_sz)? != self.sz_wire {
            return Err(HlError::precision("hl_wire_non_canonical_size"));
        }
        if let HlOrderTypeSpec::Trigger { trigger_px, .. } = self.order_type {
            if trigger_px <= Decimal::ZERO {
                return Err(HlError::precision("hl_wire_non_positive_trigger_px"));
            }
            drop(hl_format_decimal_wire(trigger_px)?);
        }
        if let Some(ref c) = self.cloid {
            if hl_normalize_cloid(c)? != *c {
                return Err(HlError::invalid_order("hl_wire_non_canonical_cloid"));
            }
        }
        Ok(())
    }

    pub fn to_msgpack(&self) -> Result<HlMsgpackValue, HlError> {
        self.validate()?;
        let t_val = match self.order_type {
            HlOrderTypeSpec::Limit { tif } => HlMsgpackValue::map(vec![(
                "limit",
                HlMsgpackValue::map(vec![("tif", HlMsgpackValue::str_val(tif.as_wire_str()))]),
            )]),
            HlOrderTypeSpec::Trigger {
                is_market,
                trigger_px,
                tpsl,
            } => {
                let trig_wire = hl_format_decimal_wire(trigger_px)?;
                HlMsgpackValue::map(vec![(
                    "trigger",
                    HlMsgpackValue::map(vec![
                        ("isMarket", HlMsgpackValue::Bool(is_market)),
                        ("triggerPx", HlMsgpackValue::str_val(trig_wire)),
                        ("tpsl", HlMsgpackValue::str_val(tpsl.as_wire_str())),
                    ]),
                )])
            }
        };
        let mut fields = vec![
            ("a", HlMsgpackValue::Uint(u64::from(self.asset))),
            ("b", HlMsgpackValue::Bool(self.is_buy)),
            ("p", HlMsgpackValue::str_val(&self.limit_px_wire)),
            ("s", HlMsgpackValue::str_val(&self.sz_wire)),
            ("r", HlMsgpackValue::Bool(self.reduce_only)),
            ("t", t_val),
        ];
        if let Some(c) = &self.cloid {
            fields.push(("c", HlMsgpackValue::str_val(c)));
        }
        Ok(HlMsgpackValue::map(fields))
    }

    pub fn to_json(&self) -> Result<Value, HlError> {
        self.validate()?;
        let t_json = match self.order_type {
            HlOrderTypeSpec::Limit { tif } => json!({ "limit": { "tif": tif.as_wire_str() } }),
            HlOrderTypeSpec::Trigger {
                is_market,
                trigger_px,
                tpsl,
            } => {
                let trig_wire = hl_format_decimal_wire(trigger_px)?;
                json!({
                    "trigger": {
                        "isMarket": is_market,
                        "triggerPx": trig_wire,
                        "tpsl": tpsl.as_wire_str(),
                    }
                })
            }
        };
        let mut obj = Map::new();
        obj.insert("a".to_owned(), Value::from(self.asset));
        obj.insert("b".to_owned(), Value::Bool(self.is_buy));
        obj.insert("p".to_owned(), Value::String(self.limit_px_wire.clone()));
        obj.insert("s".to_owned(), Value::String(self.sz_wire.clone()));
        obj.insert("r".to_owned(), Value::Bool(self.reduce_only));
        obj.insert("t".to_owned(), t_json);
        if let Some(c) = &self.cloid {
            obj.insert("c".to_owned(), Value::String(c.clone()));
        }
        Ok(Value::Object(obj))
    }
}

/// Strictly typed L1 trading actions accepted by [`crate::HlSignerPort::sign_l1_action`].
///
/// Custody, transfer, withdrawal, bridge, and `multiSig` actions cannot be represented here and
/// are structurally un-signable through the trading L1 signer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlTypedL1Action {
    Order {
        orders: Vec<HlOrderWire>,
        grouping: HlGrouping,
        builder: Option<HlBuilderConfig>,
    },
    Cancel {
        cancels: Vec<(u32, u64)>,
    },
    CancelByCloid {
        cancels: Vec<(u32, String)>,
    },
}

impl HlTypedL1Action {
    /// Validates all children and builds canonical MessagePack + JSON wire representations.
    pub fn to_msgpack_and_json(&self) -> Result<(HlMsgpackValue, Value), HlError> {
        match self {
            Self::Order {
                orders,
                grouping,
                builder,
            } => hl_build_order_action(orders, *grouping, builder.as_ref()),
            Self::Cancel { cancels } => hl_build_cancel_action(cancels),
            Self::CancelByCloid { cancels } => hl_build_cancel_by_cloid_action(cancels),
        }
    }
}

/// Builds BOTH canonical MessagePack (for L1 hashing) and the JSON action body of an `order`
/// action with optional validated `builder: { b, f, s? }` (`s` is omitted without sub-builders).
pub fn hl_build_order_action(
    orders: &[HlOrderWire],
    grouping: HlGrouping,
    builder: Option<&HlBuilderConfig>,
) -> Result<(HlMsgpackValue, Value), HlError> {
    if orders.is_empty() {
        return Err(HlError::invalid_order("hl_empty_order_batch"));
    }
    let mut mp_orders = Vec::with_capacity(orders.len());
    let mut js_orders = Vec::with_capacity(orders.len());
    for wire in orders {
        mp_orders.push(wire.to_msgpack()?);
        js_orders.push(wire.to_json()?);
    }
    let mut mp_fields = vec![
        ("type", HlMsgpackValue::str_val("order")),
        ("orders", HlMsgpackValue::Array(mp_orders)),
        ("grouping", HlMsgpackValue::str_val(grouping.as_wire_str())),
    ];
    let mut js_obj = Map::new();
    js_obj.insert("type".to_owned(), Value::String("order".to_owned()));
    js_obj.insert("orders".to_owned(), Value::Array(js_orders));
    js_obj.insert(
        "grouping".to_owned(),
        Value::String(grouping.as_wire_str().to_owned()),
    );
    if let Some(b) = builder {
        b.validate()?;
        let mut mp_builder = vec![
            ("b", HlMsgpackValue::str_val(&b.builder_address)),
            ("f", HlMsgpackValue::Uint(u64::from(b.fee_tenths_bp))),
        ];
        let mut js_builder = Map::new();
        js_builder.insert("b".to_owned(), Value::from(b.builder_address.as_str()));
        js_builder.insert("f".to_owned(), Value::from(b.fee_tenths_bp));
        if !b.sub_builders.is_empty() {
            let mp_subs = b.sub_builders.iter().map(|sub| {
                HlMsgpackValue::map(vec![
                    ("b", HlMsgpackValue::str_val(&sub.address)),
                    ("s", HlMsgpackValue::Uint(u64::from(sub.share))),
                ])
            });
            mp_builder.push(("s", HlMsgpackValue::Array(mp_subs.collect())));
            let js_subs = b.sub_builders.iter();
            let js_subs = js_subs.map(|sub| json!({ "b": sub.address, "s": sub.share }));
            js_builder.insert("s".to_owned(), Value::Array(js_subs.collect()));
        }
        mp_fields.push(("builder", HlMsgpackValue::map(mp_builder)));
        js_obj.insert("builder".to_owned(), Value::Object(js_builder));
    }
    Ok((HlMsgpackValue::map(mp_fields), Value::Object(js_obj)))
}

/// Builds BOTH MessagePack and JSON representations of a Hyperliquid L1 `cancel` action.
pub fn hl_build_cancel_action(cancels: &[(u32, u64)]) -> Result<(HlMsgpackValue, Value), HlError> {
    if cancels.is_empty() {
        return Err(HlError::invalid_order("hl_empty_cancel_batch"));
    }
    let mut mp_items = Vec::with_capacity(cancels.len());
    let mut js_items = Vec::with_capacity(cancels.len());
    for &(asset, oid) in cancels {
        if asset >= HL_MAX_PERP_ASSET_INDEX {
            return Err(HlError::invalid_order("hl_cancel_non_perp_asset_index"));
        }
        if oid == 0 {
            return Err(HlError::invalid_order("hl_cancel_zero_oid"));
        }
        mp_items.push(HlMsgpackValue::map(vec![
            ("a", HlMsgpackValue::Uint(u64::from(asset))),
            ("o", HlMsgpackValue::Uint(oid)),
        ]));
        js_items.push(json!({ "a": asset, "o": oid }));
    }
    let mp = HlMsgpackValue::map(vec![
        ("type", HlMsgpackValue::str_val("cancel")),
        ("cancels", HlMsgpackValue::Array(mp_items)),
    ]);
    let js = json!({ "type": "cancel", "cancels": js_items });
    Ok((mp, js))
}

/// Builds BOTH MessagePack and JSON representations of a Hyperliquid L1 `cancelByCloid` action.
pub fn hl_build_cancel_by_cloid_action(
    cancels: &[(u32, String)],
) -> Result<(HlMsgpackValue, Value), HlError> {
    if cancels.is_empty() {
        return Err(HlError::invalid_order("hl_empty_cancel_by_cloid_batch"));
    }
    let mut mp_items = Vec::with_capacity(cancels.len());
    let mut js_items = Vec::with_capacity(cancels.len());
    for (asset, raw_cloid) in cancels {
        if *asset >= HL_MAX_PERP_ASSET_INDEX {
            return Err(HlError::invalid_order("hl_cancel_non_perp_asset_index"));
        }
        let cloid = hl_normalize_cloid(raw_cloid)?;
        mp_items.push(HlMsgpackValue::map(vec![
            ("asset", HlMsgpackValue::Uint(u64::from(*asset))),
            ("cloid", HlMsgpackValue::str_val(&cloid)),
        ]));
        js_items.push(json!({ "asset": asset, "cloid": cloid }));
    }
    let mp = HlMsgpackValue::map(vec![
        ("type", HlMsgpackValue::str_val("cancelByCloid")),
        ("cancels", HlMsgpackValue::Array(mp_items)),
    ]);
    let js = json!({ "type": "cancelByCloid", "cancels": js_items });
    Ok((mp, js))
}
