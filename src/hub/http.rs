use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ureq::http::Uri;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

use crate::catalog::state::Publish;
use crate::config::{BUILT_IN_HUB_URL, Config, HubAddress, Secret};
use crate::hub::pool::BoolCallback;
use crate::hub::tunnel::TlsSetup;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(8);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPLOAD_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

static HUB_URL_SUGGESTION_LOGGED: std::sync::Once = std::sync::Once::new();

pub struct HubClient {
    hub: HubAddress,
    relayed: bool,
    replaced_roots: bool,
    switch_refused: std::sync::Once,
    token: Secret,
    interrupted: BoolCallback,
    health_agent: ureq::Agent,
    heartbeat_agent: ureq::Agent,
}

impl fmt::Debug for HubClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HubClient")
            .field("base", &self.hub.base)
            .finish_non_exhaustive()
    }
}

impl HubClient {
    pub fn new(cfg: &Config, tls: &TlsSetup) -> Self {
        Self {
            hub: cfg.hub.clone(),
            relayed: cfg.hub_relay.is_some(),
            replaced_roots: tls.ca_certificates().is_some(),
            switch_refused: std::sync::Once::new(),
            token: Secret::from(cfg.token.expose()),
            interrupted: Arc::new(|| false),
            health_agent: build_agent(cfg, tls, HEALTH_TIMEOUT, Some(HEALTH_TIMEOUT)),
            heartbeat_agent: build_agent(cfg, tls, HEARTBEAT_TIMEOUT, None),
        }
    }

    pub fn interrupted_by(mut self, interrupted: BoolCallback) -> Self {
        self.interrupted = interrupted;
        self
    }

    pub fn from_config(cfg: &Config) -> Result<Self, io::Error> {
        let tls = TlsSetup::new(cfg)?;
        Ok(Self::new(cfg, &tls))
    }

    pub fn rtt_ms(&self) -> Result<f64, HubError> {
        let started = Instant::now();
        let url = format!("{}/bridge/health", self.hub.base);
        let response = self
            .health_agent
            .get(&url)
            .header("User-Agent", "Vas3kDonor/1.2")
            .call()
            .map_err(|error| self.map_error(error))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HubError::Auth(status));
        }
        if !(200..300).contains(&status) {
            return Err(HubError::Status(status));
        }
        let _ = self.read_capped(response)?;
        Ok((started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0)
    }

    pub fn heartbeat(
        &self,
        heartbeat: &Heartbeat,
        publish: Option<&Publish>,
    ) -> Result<HeartbeatReply, HubError> {
        let prefix = heartbeat_prefix(heartbeat, publish.is_some());
        let suffix = b"}";
        let (file, file_len) = match publish {
            Some(item) => {
                let file = File::open(&item.path).map_err(|error| {
                    HubError::NotOffered(format!("cannot open publish file: {error}"))
                })?;
                let actual_len = file
                    .metadata()
                    .map_err(|error| {
                        HubError::NotOffered(format!("cannot inspect publish file: {error}"))
                    })?
                    .len();
                if actual_len != item.len {
                    return Err(HubError::PublishChanged);
                }
                (Some(file), item.len)
            }
            None => (None, 0),
        };
        let content_length = (prefix.len() as u64)
            .checked_add(file_len)
            .and_then(|length| length.checked_add(suffix.len() as u64))
            .ok_or_else(|| self.transport("heartbeat body too large"))?;
        let offered = Arc::new(AtomicBool::new(false));
        let file_reader: Box<dyn Read> = match file {
            Some(file) => Box::new(CatalogReader {
                file: file.take(file_len),
                interrupted: Arc::clone(&self.interrupted),
                offered: Arc::clone(&offered),
            }),
            None => Box::new(io::empty()),
        };
        let reader = Cursor::new(prefix)
            .chain(file_reader)
            .chain(Cursor::new(suffix));
        let body = ureq::SendBody::from_owned_reader(reader);
        let url = format!("{}/bridge/api/heartbeat", self.hub.base);
        let response = self
            .heartbeat_agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Content-Length", content_length.to_string())
            .header("X-Donor-Token", self.token.expose())
            .header("User-Agent", "Vas3kDonor/1.2")
            .send(body)
            .map_err(|error| match self.map_error(error) {
                HubError::Transport(message)
                    if publish.is_some() && !offered.load(Ordering::Acquire) =>
                {
                    HubError::NotOffered(message)
                }
                error => error,
            })?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HubError::Auth(status));
        }
        if !(200..300).contains(&status) {
            return Err(HubError::Status(status));
        }
        let bytes = self.read_capped(response)?;
        let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
        let paused = parsed
            .as_ref()
            .and_then(|value| value.get("paused"))
            .is_some_and(truthy);
        if let Some(suggestion) = parsed
            .as_ref()
            .and_then(|value| value.get("hub_url"))
            .and_then(serde_json::Value::as_str)
        {
            self.follow_suggestion(suggestion.trim_end_matches('/'));
        }
        Ok(HeartbeatReply { paused })
    }

    fn follow_suggestion(&self, suggestion: &str) {
        if suggestion == self.hub.base {
            return;
        }
        if self.relayed || suggestion != BUILT_IN_HUB_URL {
            HUB_URL_SUGGESTION_LOGGED.call_once(|| {
                log::debug!("ignoring hub_url suggestion");
            });
        } else if self.replaced_roots {
            self.switch_refused.call_once(|| {
                log::info!("Not switching HUB_URL -> {BUILT_IN_HUB_URL}: HUB_CA_FILE is set");
            });
        } else if self.hub.switch_to_built_in() {
            log::info!("Switching HUB_URL -> {BUILT_IN_HUB_URL}");
        }
    }

    fn map_error(&self, error: ureq::Error) -> HubError {
        let status = match &error {
            ureq::Error::StatusCode(status) => Some(*status),
            _ => None,
        };
        match status {
            Some(status @ (401 | 403)) => HubError::Auth(status),
            Some(status) => HubError::Status(status),
            None => self.transport(error.to_string()),
        }
    }

    fn transport(&self, message: impl Into<String>) -> HubError {
        let message = message.into();
        let token = self.token.expose();
        let message = if token.is_empty() {
            message
        } else {
            message.replace(token, "[redacted]")
        };
        HubError::Transport(message)
    }

    fn read_capped(
        &self,
        mut response: ureq::http::Response<ureq::Body>,
    ) -> Result<Vec<u8>, HubError> {
        let mut bytes = Vec::new();
        let reader = response.body_mut().as_reader();
        reader
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| self.transport(error.to_string()))?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(self.transport("hub response body too large"));
        }
        Ok(bytes)
    }
}

struct CatalogReader {
    file: io::Take<File>,
    interrupted: BoolCallback,
    offered: Arc<AtomicBool>,
}

impl Read for CatalogReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let interrupted = (self.interrupted)();
        self.offered.store(!interrupted, Ordering::Release);
        if interrupted {
            return Err(io::Error::other(
                "catalog upload ended by a stop or a pause",
            ));
        }
        self.file.read(buffer)
    }
}

#[derive(Debug)]
struct HubResolver {
    relay: Option<String>,
    lookup: DefaultResolver,
}

impl Resolver for HubResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        match &self.relay {
            Some(relay) => {
                let relay = Uri::try_from(relay).map_err(ureq::http::Error::from)?;
                self.lookup.resolve(&relay, config, timeout)
            }
            None => self.lookup.resolve(uri, config, timeout),
        }
    }
}

fn build_agent(
    cfg: &Config,
    tls: &TlsSetup,
    reply_timeout: Duration,
    global_timeout: Option<Duration>,
) -> ureq::Agent {
    let tls_config = match tls.ca_certificates() {
        Some(certificates) => {
            let converted: Vec<ureq::tls::Certificate<'static>> = certificates
                .iter()
                .map(|der| ureq::tls::Certificate::from_der(der).to_owned())
                .collect();
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::new_with_certs(&converted))
                .build()
        }
        None => ureq::tls::TlsConfig::builder().build(),
    };
    let config = ureq::config::Config::builder()
        .tls_config(tls_config)
        .timeout_global(global_timeout)
        .timeout_per_call(None)
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_send_request(Some(reply_timeout))
        .timeout_send_body(None)
        .timeout_per_write(Some(UPLOAD_WRITE_TIMEOUT))
        .timeout_recv_response(Some(reply_timeout))
        .timeout_recv_body(Some(reply_timeout))
        .timeout_per_read(Some(reply_timeout))
        .max_redirects(0)
        .proxy(None)
        .build();
    let resolver = HubResolver {
        relay: cfg
            .hub_relay
            .as_ref()
            .map(|relay| format!("https://{relay}")),
        lookup: DefaultResolver::default(),
    };
    ureq::Agent::with_parts(config, DefaultConnector::default(), resolver)
}

fn heartbeat_prefix(heartbeat: &Heartbeat, include_items: bool) -> Vec<u8> {
    let mut text = String::new();
    text.push_str(concat!(
        "{\"agent_version\":\"",
        env!("CARGO_PKG_VERSION"),
        "-rust\",\"measured_mbps\":"
    ));
    text.push_str(&number(heartbeat.pledged_mbps));
    text.push_str(",\"pledged_mbps\":");
    text.push_str(&number(heartbeat.pledged_mbps));
    text.push_str(",\"rtt_ms\":");
    text.push_str(&number(heartbeat.rtt_ms));
    text.push_str(",\"scanning\":");
    text.push_str(if heartbeat.scanning { "true" } else { "false" });
    if let Some(observed) = heartbeat.observed_mbps {
        text.push_str(",\"observed_mbps\":");
        text.push_str(&number(observed));
    }
    if include_items {
        text.push_str(",\"items\":");
    }
    text.into_bytes()
}

fn truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(value) => *value,
        serde_json::Value::Number(value) => value.as_f64() != Some(0.0),
        serde_json::Value::String(value) => !value.is_empty(),
        serde_json::Value::Array(value) => !value.is_empty(),
        serde_json::Value::Object(value) => !value.is_empty(),
    }
}

fn number(value: f64) -> String {
    serde_json::to_string(&value).unwrap_or_else(|_| "0".to_owned())
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Heartbeat {
    pub pledged_mbps: f64,
    pub rtt_ms: f64,
    pub scanning: bool,
    pub observed_mbps: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatReply {
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    Auth(u16),
    Status(u16),
    Transport(String),
    NotOffered(String),
    PublishChanged,
}

impl fmt::Display for HubError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::Auth(status) => write!(formatter, "hub authentication rejected ({status})"),
            HubError::Status(status) => write!(formatter, "unexpected hub status ({status})"),
            HubError::Transport(message) | HubError::NotOffered(message) => {
                formatter.write_str(message)
            }
            HubError::PublishChanged => formatter.write_str("publish file changed"),
        }
    }
}

impl std::error::Error for HubError {}
