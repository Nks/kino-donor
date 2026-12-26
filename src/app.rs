use std::io;

use crate::catalog::ignore::{Rule, parse_env};
use crate::catalog::index::SharedIndex;
use crate::catalog::state::StateDir;
use crate::config::Config;
use crate::fsroot::Roots;
use crate::media::subs::FailureMemory;
use crate::serve::permits::Permits;
use crate::serve::ratelimit::{RateLimiter, Throughput};
use crate::shutdown::Stop;
use crate::usage::{Usage, UsageSettings};

#[derive(Debug, Default)]
pub struct Events {
    pub failures: FailureMemory,
    pub rules: Vec<Rule>,
}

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
    pub usage: Usage,
    pub access_log: bool,
}

impl App {
    pub fn new(cfg: Config) -> io::Result<Self> {
        let usage_settings = UsageSettings {
            daily_limit_gb: cfg.daily_limit_gb,
            monthly_limit_gb: cfg.monthly_limit_gb,
            active_hours: cfg.active_hours.clone(),
            timezone: cfg.tz.clone(),
            state_dir: cfg.state_dir.clone(),
            access_log: cfg.access_log,
        };
        let usage = Usage::open(&usage_settings)?;
        let state = StateDir::open(&cfg.state_dir)?;
        let index = SharedIndex::new();
        if let Some(loaded) = state.load_index() {
            index.store(loaded);
        }
        let events = Events {
            failures: FailureMemory::new(),
            rules: parse_env(&cfg.exclude_dirs),
        };
        let access_log = cfg.access_log;
        let roots = Roots::open(&cfg);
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
            events,
            usage,
            access_log,
        })
    }
}
