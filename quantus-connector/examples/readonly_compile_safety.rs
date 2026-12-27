//! Run with `cargo run --locked -p quantus-connector --example readonly_compile_safety`.
//! No network connection or account is needed.
use std::io::{self, Write};

use qb_types::Secret;
use quantus_connector::{
    Broker, BrokerConfig, ConfirmedIntent, ConnectorError, HlEnv, HlErrorKind, HlFeatureGate,
    KrwCredentials, KrwOrderError, Mode, ReadOnly, UpbitConfig, UpbitOrderClient, WriteCapable,
    WritePermit,
};

/// Replace `WriteCapable` with `ReadOnly` here to reproduce E0599.
/// The library's compile-fail doctest checks that change automatically.
fn write_code(
    broker: &Broker<WriteCapable>,
    permit: WritePermit,
    intent: ConfirmedIntent,
) -> Result<(), ConnectorError> {
    broker.place_order(permit, intent)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::stdout().lock();
    let _broker: Broker<ReadOnly> = Broker::read_only(BrokerConfig::new())?;
    let _ = write_code;
    writeln!(out, "1. Broker<ReadOnly> has no place_order method.")?;

    let gate = HlFeatureGate::read_only_enabled();
    let Err(blocked) = gate.check_write_allowed(HlEnv::Testnet, Mode::Demo, None) else {
        return Err("the read-only gate must block writes".into());
    };
    if gate.allow_real_orders
        || blocked.kind != HlErrorKind::LiveModeForbidden
        || blocked.reason != "hl_allow_real_orders_false"
    {
        return Err("unexpected write gate result".into());
    }
    writeln!(out, "2. ALLOW_REAL_ORDERS=false blocked the write check.")?;

    let config = UpbitConfig::new(
        "https://api.upbit.com",
        KrwCredentials::new(
            Secret::new("example-key".to_owned()),
            Secret::new("example-secret".to_owned()),
        ),
    );
    match UpbitOrderClient::new(config) {
        Err(KrwOrderError::InvalidConfig { reason })
            if reason.contains("upbit_forbidden_write_origin_host") =>
        {
            writeln!(
                out,
                "3. Upbit refused the live order host before sending a request."
            )?;
        }
        _ => return Err("expected the live host guard to reject this configuration".into()),
    }
    Ok(())
}
