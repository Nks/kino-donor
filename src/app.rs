use crate::catalog::index::SharedIndex;
use crate::catalog::state::StateDir;
use crate::config::Config;
use crate::fsroot::Roots;
use crate::serve::permits::Permits;
use crate::serve::ratelimit::{RateLimiter, Throughput};
use crate::shutdown::Stop;

#[derive(Debug)]
pub struct Events;

pub struct App {
    pub cfg: Config,
    pub roots: Roots,
    pub index: SharedIndex,
    pub state: StateDir,
    pub limiter: RateLimiter,
    pub throughput: Throughput,
    pub transfers: Permits,
    pub subs: Permits,
    pub stop: Stop,
    pub events: Events,
}
