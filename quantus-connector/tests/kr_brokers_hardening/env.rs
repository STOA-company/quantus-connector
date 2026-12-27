//! One loopback server plus one read-only broker, with a fixed clock.
use qb_types::time::FixedClock;
use quantus_connector::{Broker, Market, ReadOnly, Scope};

use crate::{
    configs::{broker, clock, runtime, scope, Kr},
    server::{Captured, Loopback, Reply, TestResult},
};

pub struct Env {
    pub rt: tokio::runtime::Runtime,
    pub clock: FixedClock,
    pub broker: Broker<ReadOnly>,
    pub kr: Scope,
    pub us: Scope,
    server: Loopback,
}

impl Env {
    pub fn new(venue: Kr, replies: Vec<Reply>) -> TestResult<Self> {
        Self::over(venue, Loopback::start(replies)?)
    }

    pub fn always(venue: Kr, reply: Reply) -> TestResult<Self> {
        Self::over(venue, Loopback::always(reply)?)
    }

    fn over(venue: Kr, server: Loopback) -> TestResult<Self> {
        Ok(Self {
            rt: runtime()?,
            clock: clock()?,
            broker: broker(venue, &server.origin)?,
            kr: scope(venue, Market::Kr),
            us: scope(venue, Market::Us),
            server,
        })
    }

    pub fn finish(self) -> TestResult<Vec<Captured>> {
        self.server.finish()
    }
}
