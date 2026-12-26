use std::io;
use std::sync::Arc;

use crate::catalog::ignore::{Rule, parse_env};
use crate::catalog::index::SharedIndex;
use crate::catalog::state::StateDir;
use crate::config::Config;
use crate::fsroot::Roots;
use crate::media::subs::FailureMemory;
use crate::serve::permits::Permits;
use crate::serve::ratelimit::{RateLimiter, Throughput};
use crate::shutdown::Stop;
use crate::usage::Usage;

pub struct App {
    pub cfg: Arc<Config>,
    pub roots: Roots,
    pub index: SharedIndex,
    pub state: StateDir,
    pub limiter: RateLimiter,
    pub throughput: Throughput,
    pub transfers: Permits,
    pub subs: Permits,
    pub stop: Stop,
    pub failures: FailureMemory,
    pub rules: Vec<Rule>,
    pub usage: Usage,
}

impl App {
    pub fn new(cfg: impl Into<Arc<Config>>) -> io::Result<Self> {
        let cfg = cfg.into();
        let usage = Usage::open(cfg.as_ref())?;
        let state = StateDir::open(&cfg.state_dir)?;
        let index = SharedIndex::new();
        if let Some(loaded) = state.load_index() {
            index.store(loaded);
        }
        let failures = FailureMemory::new();
        let rules = parse_env(&cfg.exclude_dirs);
        let roots = Roots::open(cfg.as_ref());
        let limiter = RateLimiter::new(cfg.pledged_mbps, cfg.rate_limit_enabled);
        let throughput = Throughput::new();
        let transfers = Permits::new(cfg.max_active_transfers);
        let subs = Permits::new(cfg.max_sub_extractions);
        let stop = Stop::new();
        Ok(Self {
            cfg,
            roots,
            index,
            state,
            limiter,
            throughput,
            transfers,
            subs,
            stop,
            failures,
            rules,
            usage,
        })
    }
}
