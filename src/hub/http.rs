use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::time::{Duration, Instant};

use crate::catalog::state::Publish;
use crate::config::Config;
use crate::hub::tunnel::TlsSetup;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(8);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

pub struct HubClient {
    base: String,
    token: String,
    health_agent: ureq::Agent,
    heartbeat_agent: ureq::Agent,
}

impl fmt::Debug for HubClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HubClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl HubClient {
    pub fn new(cfg: &Config, tls: &TlsSetup) -> Self {
        let scheme = if cfg.hub.https { "https" } else { "http" };
        Self {
            base: format!(
                "{scheme}://{}:{}{}",
                cfg.hub.host, cfg.hub.port, cfg.hub.base
            ),
            token: cfg.token.expose().to_owned(),
            health_agent: build_agent(tls, HEALTH_TIMEOUT),
            heartbeat_agent: build_agent(tls, HEARTBEAT_TIMEOUT),
        }
    }

    pub fn from_config(cfg: &Config) -> Result<Self, io::Error> {
        let tls = TlsSetup::new(cfg)?;
        Ok(Self::new(cfg, &tls))
    }

    pub fn rtt_ms(&self) -> Result<f64, HubError> {
        let started = Instant::now();
        let url = format!("{}/bridge/health", self.base);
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
        let _ = read_capped(response)?;
        Ok((started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0)
    }

    pub fn heartbeat(
        &self,
        heartbeat: &Heartbeat,
        publish: Option<&Publish>,
    ) -> Result<HeartbeatReply, HubError> {
        let prefix = heartbeat_prefix(heartbeat, publish.is_some());
        let mut body = prefix;
        if let Some(item) = publish {
            let mut file = File::open(&item.path).map_err(|error| {
                HubError::Transport(format!("cannot open publish file: {error}"))
            })?;
            let mut file_bytes = Vec::new();
            file.read_to_end(&mut file_bytes).map_err(|error| {
                HubError::Transport(format!("cannot read publish file: {error}"))
            })?;
            body.extend_from_slice(&file_bytes);
        }
        body.push(b'}');
        let url = format!("{}/bridge/api/heartbeat", self.base);
        let response = self
            .heartbeat_agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("X-Donor-Token", &self.token)
            .header("User-Agent", "Vas3kDonor/1.2")
            .send(body)
            .map_err(|error| self.map_error(error))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(HubError::Auth(status));
        }
        if !(200..300).contains(&status) {
            return Err(HubError::Status(status));
        }
        let bytes = read_capped(response)?;
        let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
        let paused = parsed
            .as_ref()
            .and_then(|value| value.get("paused"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if let Some(suggestion) = parsed
            .as_ref()
            .and_then(|value| value.get("hub_url"))
            .and_then(serde_json::Value::as_str)
        {
            if suggestion.trim_end_matches('/') != self.base {
                log::debug!("ignoring hub_url suggestion: {suggestion}");
            }
        }
        Ok(HeartbeatReply { paused })
    }

    fn map_error(&self, error: ureq::Error) -> HubError {
        let status = match &error {
            ureq::Error::StatusCode(status) => Some(*status),
            _ => None,
        };
        match status {
            Some(status @ (401 | 403)) => HubError::Auth(status),
            Some(status) => HubError::Status(status),
            None => {
                let message = error.to_string().replace(&self.token, "[redacted]");
                HubError::Transport(message)
            }
        }
    }
}

fn build_agent(tls: &TlsSetup, timeout: Duration) -> ureq::Agent {
    let tls_config = match tls.ca_certificates() {
        Some(certificates) => {
            let converted: Vec<ureq::tls::Certificate<'static>> = certificates
                .iter()
                .map(|der| {
                    ureq::tls::Certificate::from_der(Box::leak(der.clone().into_boxed_slice()))
                })
                .collect();
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::new_with_certs(&converted))
                .build()
        }
        None => ureq::tls::TlsConfig::builder().build(),
    };
    let config = ureq::config::Config::builder()
        .tls_config(tls_config)
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .proxy(None)
        .build();
    ureq::Agent::new_with_config(config)
}

fn read_capped(mut response: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, HubError> {
    let mut bytes = Vec::new();
    let reader = response.body_mut().as_reader();
    reader
        .take((MAX_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| HubError::Transport(error.to_string()))?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(HubError::Transport(
            "hub response body too large".to_owned(),
        ));
    }
    Ok(bytes)
}

fn heartbeat_prefix(heartbeat: &Heartbeat, include_items: bool) -> Vec<u8> {
    let mut text = String::new();
    text.push_str("{\"agent_version\":\"3.0.0-rust\",\"measured_mbps\":");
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
}

impl fmt::Display for HubError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::Auth(status) => write!(formatter, "hub authentication rejected ({status})"),
            HubError::Status(status) => write!(formatter, "unexpected hub status ({status})"),
            HubError::Transport(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for HubError {}
