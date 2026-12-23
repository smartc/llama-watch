//! Home Assistant monitors: poll an entity's state (or one of its attributes)
//! from Home Assistant's REST API and compare it with a threshold.

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use reqwest::{redirect, Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::config::models::{HomeAssistantConfig, HomeAssistantMonitorConfig, MonitorStatus};

pub const MONITOR_TYPE: &str = "Home Assistant";
const POLL_INTERVAL: Duration = Duration::from_secs(10);

/// The parts of a Home Assistant state object that are used here.
#[derive(Debug, Clone, Deserialize)]
struct EntityState {
    entity_id: String,
    state: String,
    #[serde(default)]
    attributes: serde_json::Map<String, Value>,
    /// When the state or an attribute last changed
    last_updated: DateTime<Utc>,
    /// When the integration last wrote the state, changed or not (absent on old versions)
    #[serde(default)]
    last_reported: Option<DateTime<Utc>>,
}

impl EntityState {
    fn reported_at(&self) -> DateTime<Utc> {
        self.last_reported.unwrap_or(self.last_updated)
    }

    /// The numeric value of the state, or of `attribute` when given. "unavailable",
    /// "unknown" and anything else that isn't a finite number is an error: NaN would
    /// compare false and could read as safe.
    fn value(&self, attribute: Option<&str>) -> Result<f64> {
        // An unavailable entity can keep old attributes, so check the state first
        if matches!(self.state.as_str(), "unavailable" | "unknown") {
            bail!("{} is {} in Home Assistant", self.entity_id, self.state);
        }
        let (what, number) = match attribute {
            None => (format!("{} state '{}'", self.entity_id, self.state), self.state.trim().parse().ok()),
            Some(name) => {
                let value = self.attributes.get(name)
                    .ok_or_else(|| anyhow!("{} has no attribute '{}'", self.entity_id, name))?;
                let number = value.as_f64().or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()));
                (format!("{} attribute '{}' ({})", self.entity_id, name, value), number)
            }
        };
        number.filter(|n: &f64| n.is_finite()).ok_or_else(|| anyhow!("{} is not a number", what))
    }

    fn attribute_text(&self, name: &str) -> Option<String> {
        self.attributes.get(name).and_then(Value::as_str).map(str::to_string)
    }
}

/// A numeric entity, for the web UI's entity picker.
#[derive(Debug, Clone, Serialize)]
pub struct EntityInfo {
    pub entity_id: String,
    pub name: String,
    pub value: f64,
    pub unit: Option<String>,
    pub device_class: Option<String>,
    pub last_reported: DateTime<Utc>,
}

/// Home Assistant REST client. Errors never contain the access token.
#[derive(Clone)]
pub struct HomeAssistantClient {
    client: Client,
    connection: HomeAssistantConfig,
}

impl HomeAssistantClient {
    pub fn new(connection: HomeAssistantConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            // The token goes only to the configured address
            .redirect(redirect::Policy::none())
            .build()
            .context("Failed to create HTTP client")?;
        Ok(Self { client, connection })
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        let response = self.client
            .get(format!("{}{}", self.connection.url, path))
            .bearer_auth(&self.connection.token)
            .send()
            .await
            .context("Can't reach Home Assistant")?;
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            bail!("Home Assistant rejected the access token");
        }
        if status.is_redirection() {
            let target = response.headers().get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok()).unwrap_or("another address");
            bail!("Home Assistant redirects to {}: use that address in the URL", target);
        }
        Ok(response)
    }

    async fn entity(&self, entity_id: &str) -> Result<EntityState> {
        let response = self.get(&format!("/api/states/{}", entity_id)).await?;
        if response.status() == StatusCode::NOT_FOUND {
            bail!("Home Assistant has no entity {}", entity_id);
        }
        if !response.status().is_success() {
            bail!("Home Assistant returned HTTP {}", response.status());
        }
        response.json().await.context("Can't read the Home Assistant response")
    }

    /// All entities whose state is a number, sorted by name.
    pub async fn numeric_entities(&self) -> Result<Vec<EntityInfo>> {
        let response = self.get("/api/states").await?;
        if !response.status().is_success() {
            bail!("Home Assistant returned HTTP {}", response.status());
        }
        let states: Vec<EntityState> = response.json().await
            .context("Unexpected response: is this a Home Assistant address?")?;
        let mut entities: Vec<EntityInfo> = states.iter()
            .filter_map(|s| s.value(None).ok().map(|value| EntityInfo {
                entity_id: s.entity_id.clone(),
                name: s.attribute_text("friendly_name").unwrap_or_else(|| s.entity_id.clone()),
                value,
                unit: s.attribute_text("unit_of_measurement"),
                device_class: s.attribute_text("device_class"),
                last_reported: s.reported_at(),
            }))
            .collect();
        entities.sort_by_key(|e| e.name.to_lowercase());
        Ok(entities)
    }
}

struct Reading {
    value: f64,
    is_safe: bool,
    measured_at: DateTime<Utc>,
    raw: String,
}

struct HomeAssistantMonitor {
    config: HomeAssistantMonitorConfig,
    status: Arc<RwLock<MonitorStatus>>,
}

impl HomeAssistantMonitor {
    fn new(config: HomeAssistantMonitorConfig) -> Self {
        let status = Arc::new(RwLock::new(config.initial_status()));
        Self { config, status }
    }

    fn get_status(&self) -> MonitorStatus {
        super::current_status(&self.status, self.config.timeout_seconds, Utc::now())
    }

    async fn read(config: &HomeAssistantMonitorConfig, client: &HomeAssistantClient) -> Result<Reading> {
        let entity = client.entity(&config.entity_id).await?;
        let value = entity.value(config.attribute.as_deref())?;
        let now = Utc::now();
        Ok(Reading {
            value,
            is_safe: config.operator.compare(value, config.threshold) == config.safe_when_true,
            // Home Assistant keeps serving the last state of a sensor that went quiet, so
            // the reading is as old as the entity's last report, not this poll. Its clock
            // may run slightly ahead of ours.
            measured_at: if config.use_reported_time { entity.reported_at().min(now) } else { now },
            raw: entity.state,
        })
    }

    async fn poll(config: &HomeAssistantMonitorConfig, client: &HomeAssistantClient, status: &RwLock<MonitorStatus>) {
        match Self::read(config, client).await {
            Ok(reading) => {
                let mut s = status.write();
                s.raw_payload = Some(reading.raw);
                super::apply_reading(&mut s, reading.value, reading.is_safe, reading.measured_at, Utc::now());
                info!(
                    "Home Assistant monitor '{}': value={}, safe={}, pending={:?}",
                    config.name, reading.value, s.is_safe, s.pending_is_safe
                );
            }
            Err(e) => {
                let held = super::record_read_failure(
                    &mut status.write(), format!("{:#}", e), config.timeout_seconds, Utc::now(),
                );
                if held {
                    warn!("Home Assistant monitor '{}' error (holding last reading until timeout): {:#}", config.name, e);
                } else {
                    error!("Home Assistant monitor '{}' error: {:#}", config.name, e);
                }
            }
        }
    }

    fn start(&self, client: HomeAssistantClient) -> JoinHandle<()> {
        let config = self.config.clone();
        let status = self.status.clone();
        tokio::spawn(async move {
            loop {
                Self::poll(&config, &client, &status).await;
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
    }
}

pub struct HomeAssistantMonitorManager {
    monitors: HashMap<String, HomeAssistantMonitor>,
    handles: Vec<JoinHandle<()>>,
}

impl HomeAssistantMonitorManager {
    pub fn new() -> Self {
        Self { monitors: HashMap::new(), handles: Vec::new() }
    }

    pub fn add_monitor(&mut self, config: HomeAssistantMonitorConfig, client: HomeAssistantClient) {
        let id = config.id.clone();
        let monitor = HomeAssistantMonitor::new(config);
        self.handles.push(monitor.start(client));
        self.monitors.insert(id, monitor);
    }

    pub fn get_statuses(&self) -> Vec<MonitorStatus> {
        self.monitors.values().map(|m| m.get_status()).collect()
    }

    pub fn restore_state(&self, id: &str, old_status: &MonitorStatus) -> Option<()> {
        let monitor = self.monitors.get(id)?;
        let mut status = monitor.status.write();
        status.is_safe = old_status.is_safe;
        status.current_value = old_status.current_value;
        status.last_update = old_status.last_update;
        status.pending_is_safe = None;
        status.pending_since = None;
        Some(())
    }

    pub async fn shutdown(&mut self) {
        for handle in self.handles.drain(..) {
            handle.abort();
        }
        self.monitors.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Path, http::HeaderMap, routing::get, Json, Router};
    use serde_json::json;

    fn entity(state: &str) -> EntityState {
        serde_json::from_value(json!({
            "entity_id": "sensor.roof_battery", "state": state,
            "attributes": {"voltage": 13.1, "text": "12.5", "friendly_name": "Roof"},
            "last_changed": "2026-12-23T19:00:00.123456+00:00",
            "last_updated": "2026-12-23T19:00:00.123456+00:00",
            "last_reported": "2026-12-23T20:00:00.123456+00:00"
        })).unwrap()
    }

    fn config(entity_id: &str) -> HomeAssistantMonitorConfig {
        serde_json::from_value(json!({
            "id": "roof", "name": "Roof", "entity_id": entity_id,
            "threshold": 11.8, "operator": "greaterthan", "safe_when_true": true
        })).unwrap()
    }

    #[test]
    fn reads_state_and_attributes() {
        assert_eq!(entity("14.14").value(None).unwrap(), 14.14);
        assert_eq!(entity("x").value(Some("voltage")).unwrap(), 13.1);
        assert_eq!(entity("x").value(Some("text")).unwrap(), 12.5);
        assert!(entity("14").value(Some("missing")).is_err());
    }

    #[test]
    fn rejects_states_that_are_not_finite_numbers() {
        for state in ["unavailable", "unknown", "on", "", "NaN", "inf"] {
            assert!(entity(state).value(None).is_err(), "{state}");
        }
        // Attributes of an unavailable entity are not trusted either
        assert!(entity("unavailable").value(Some("voltage")).is_err());
    }

    #[test]
    fn falls_back_to_last_updated() {
        let mut e = entity("1");
        assert_eq!(e.reported_at().to_rfc3339(), "2026-12-23T20:00:00.123456+00:00");
        e.last_reported = None;
        assert_eq!(e.reported_at(), e.last_updated);
    }

    /// A stand-in Home Assistant: sensor.good reported just now, sensor.stale 10 min ago.
    async fn fake_home_assistant() -> String {
        async fn state(Path(id): Path<String>, headers: HeaderMap) -> (axum::http::StatusCode, Json<Value>) {
            use axum::http::StatusCode;
            if headers.get("authorization").map(|v| v.as_bytes()) != Some(b"Bearer secret".as_slice()) {
                return (StatusCode::UNAUTHORIZED, Json(json!({})));
            }
            let (state, age) = match id.as_str() {
                "sensor.good" => ("14.1", 0),
                "sensor.low" => ("11.0", 0),
                "sensor.stale" => ("14.1", 600),
                "sensor.gone" => ("unavailable", 0),
                _ => return (StatusCode::NOT_FOUND, Json(json!({"message": "Entity not found."}))),
            };
            let at = (Utc::now() - chrono::Duration::seconds(age)).to_rfc3339();
            (StatusCode::OK, Json(json!({
                "entity_id": id, "state": state, "attributes": {}, "last_updated": at, "last_reported": at
            })))
        }
        let app = Router::new().route("/api/states/:id", get(state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    async fn status_after_poll(url: &str, token: &str, config: HomeAssistantMonitorConfig) -> MonitorStatus {
        let client = HomeAssistantClient::new(HomeAssistantConfig { url: url.into(), token: token.into() }).unwrap();
        let monitor = HomeAssistantMonitor::new(config);
        HomeAssistantMonitor::poll(&monitor.config, &client, &monitor.status).await;
        monitor.get_status()
    }

    #[tokio::test]
    async fn polls_entities() {
        let url = fake_home_assistant().await;

        let s = status_after_poll(&url, "secret", config("sensor.good")).await;
        assert!(s.is_safe && s.error.is_none());
        assert_eq!(s.current_value, Some(14.1));

        assert!(!status_after_poll(&url, "secret", config("sensor.low")).await.is_safe);

        for (entity_id, token, reason) in [
            ("sensor.gone", "secret", "unavailable"),
            ("sensor.typo", "secret", "no entity"),
            ("sensor.good", "wrong", "rejected the access token"),
        ] {
            let s = status_after_poll(&url, token, config(entity_id)).await;
            assert!(!s.is_safe);
            assert!(s.error.unwrap().contains(reason));
        }
    }

    #[tokio::test]
    async fn quiet_sensor_times_out_although_polls_succeed() {
        let url = fake_home_assistant().await;
        let s = status_after_poll(&url, "secret", config("sensor.stale")).await;
        assert!(!s.is_safe);
        assert!(s.error.unwrap().starts_with("Timeout"));

        let mut by_poll_time = config("sensor.stale");
        by_poll_time.use_reported_time = false;
        assert!(status_after_poll(&url, "secret", by_poll_time).await.is_safe);
    }
}
