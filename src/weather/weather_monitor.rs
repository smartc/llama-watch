use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::alpaca::models::MonitorComment;
use crate::config::models::{AppConfig, ComparisonOperator, MonitorStatus, ThresholdConfig, WeatherSafetyThresholds};
use crate::monitors::apply_reading;
use super::observation::{Reading, Readings, WeatherProperty};
use super::observing_conditions::{WeatherDataAccessor, WeatherDeviceKind};

/// State of one weather threshold. Each has its own committed state and hold time,
/// like an MQTT or Alpaca monitor, and is shown as one in the web UI and the debug log.
#[derive(Debug, Clone, Serialize)]
pub struct WeatherThresholdStatus {
    #[serde(flatten)]
    pub monitor: MonitorStatus,
    pub device_number: u32,
    pub property: WeatherProperty,
    pub unit: &'static str,
    pub operator: ComparisonOperator,
    pub safe_when_true: bool,
    /// Per-measurement timeout, if it overrides the device's
    pub timeout_seconds: Option<i64>,
    /// Why the last check failed, e.g. "12.4 m/s, safe when < 10" or "No data"
    #[serde(skip)]
    reason: Option<String>,
    /// A fresh reading has been committed. Until then, the first one is committed at
    /// once (no hold time), as MQTT and Alpaca monitors do with their first value.
    #[serde(skip)]
    has_reading: bool,
}

/// Monitor ID of a weather threshold, e.g. "weather-0-wind_gust"
pub fn threshold_id(device_number: u32, property: WeatherProperty) -> String {
    format!("weather-{}-{}", device_number, property.key())
}

/// The device number and property in a `threshold_id`
pub fn parse_threshold_id(id: &str) -> Option<(u32, WeatherProperty)> {
    let (number, key) = id.strip_prefix("weather-")?.split_once('-')?;
    let property = WeatherProperty::ALL.into_iter().find(|p| p.key() == key)?;
    Some((number.parse().ok()?, property))
}

impl WeatherThresholdStatus {
    /// A threshold that hasn't been checked yet: UNSAFE. `source_name` is None for the aggregate.
    fn new(
        device_number: u32,
        source_name: Option<&str>,
        property: WeatherProperty,
        threshold: &ThresholdConfig,
        hold_time_seconds: u64,
    ) -> Self {
        Self {
            monitor: MonitorStatus {
                id: threshold_id(device_number, property),
                name: match source_name {
                    Some(source) => format!("{} ({})", property.label(), source),
                    None => property.label().to_string(),
                },
                monitor_type: "WEATHER".to_string(),
                is_safe: false,
                current_value: None,
                threshold: threshold.threshold,
                last_update: None,
                error: None,
                raw_payload: None,
                enabled: true,
                hold_time_seconds,
                pending_is_safe: None,
                pending_since: None,
                include_in_safety: threshold.include_in_safety,
                warning: None,
            },
            device_number,
            property,
            unit: property.unit(),
            operator: threshold.operator.clone(),
            safe_when_true: threshold.safe_when_true,
            timeout_seconds: threshold.timeout_seconds,
            reason: None,
            has_reading: false,
        }
    }

    /// Take over the state this threshold had before a config change, including a
    /// hold time that is running
    fn restore(&mut self, previous: &WeatherThresholdStatus) {
        self.has_reading = previous.has_reading;
        self.monitor.is_safe = previous.monitor.is_safe;
        self.monitor.current_value = previous.monitor.current_value;
        self.monitor.last_update = previous.monitor.last_update;
        self.monitor.pending_is_safe = previous.monitor.pending_is_safe;
        self.monitor.pending_since = previous.monitor.pending_since;
    }

    /// Check the current reading. Missing or timed-out data is UNSAFE at once, the first
    /// fresh reading is committed at once, and later changes wait for the hold time.
    fn check(&mut self, threshold: &ThresholdConfig, default_timeout: i64, reading: Option<&Reading>, now: DateTime<Utc>) {
        let was_safe = self.monitor.is_safe;
        let Some(reading) = reading else {
            self.monitor.current_value = None;
            self.data_problem("No data".to_string());
            return;
        };

        // Per-measurement timeout overrides the device's; <= 0 turns it off
        let timeout = threshold.timeout_seconds.unwrap_or(default_timeout);
        let age = (now - reading.timestamp).num_seconds();
        if timeout > 0 && age > timeout {
            self.monitor.current_value = Some(reading.value);
            self.monitor.last_update = Some(reading.timestamp);
            self.data_problem(format!("No data for {} s (timeout {} s)", age, timeout));
            return;
        }

        let is_safe = check_threshold(reading.value, threshold);
        self.reason = (!is_safe).then(|| {
            format!("{}, safe when {}", format_value(self.property, reading.value), safe_condition(threshold))
        });
        if !self.has_reading {
            self.monitor.last_update = None; // apply_reading commits the first reading at once
        }
        apply_reading(&mut self.monitor, reading.value, is_safe, reading.timestamp, now);
        if !self.has_reading || self.monitor.is_safe != was_safe {
            info!("Weather monitor {} is {}", self.monitor.name, if self.monitor.is_safe { "SAFE" } else { "UNSAFE" });
        }
        self.has_reading = true;
    }

    fn data_problem(&mut self, problem: String) {
        if self.monitor.is_safe {
            warn!("Weather monitor {} UNSAFE: {}", self.monitor.name, problem);
        }
        self.monitor.is_safe = false;
        self.monitor.pending_is_safe = None;
        self.monitor.pending_since = None;
        self.monitor.error = Some(problem.clone());
        self.reason = Some(problem);
    }

    /// `UnsafeMonitors` entry for a threshold whose committed state is UNSAFE: why its
    /// last check failed, or (when it passed but the hold time hasn't) the hold.
    fn comment(&self, now: DateTime<Utc>) -> MonitorComment {
        let reason = if let Some(reason) = &self.reason {
            reason.clone()
        } else if let (Some(true), Some(since)) = (self.monitor.pending_is_safe, self.monitor.pending_since) {
            let elapsed = (now - since).num_seconds().max(0);
            format!("Safe again, waiting for the {} s hold time ({} s so far)", self.monitor.hold_time_seconds, elapsed)
        } else {
            "Unsafe condition".to_string()
        };
        MonitorComment {
            monitor: self.monitor.name.clone(),
            reason,
            value: self.monitor.current_value,
            threshold: self.monitor.threshold,
        }
    }
}

/// Safety of the thresholds that count toward it: None when none do
pub fn combined_safety<'a>(statuses: impl IntoIterator<Item = &'a WeatherThresholdStatus>) -> Option<bool> {
    statuses.into_iter()
        .filter(|s| s.monitor.include_in_safety)
        .map(|s| s.monitor.is_safe)
        .reduce(|a, b| a && b)
}

/// The thresholds of one weather device
struct WeatherMonitor {
    kind: WeatherDeviceKind,
    thresholds: WeatherSafetyThresholds,
    statuses: RwLock<Vec<WeatherThresholdStatus>>,
}

impl WeatherMonitor {
    fn new(
        kind: WeatherDeviceKind,
        name: &str,
        thresholds: WeatherSafetyThresholds,
        previous: &HashMap<String, WeatherThresholdStatus>,
    ) -> Self {
        let source_name = match kind {
            WeatherDeviceKind::Aggregate => None,
            WeatherDeviceKind::Source(_) => Some(name),
        };
        let statuses = thresholds.configured().into_iter().map(|(property, threshold)| {
            let mut status = WeatherThresholdStatus::new(
                kind.device_number(), source_name, property, threshold, thresholds.hold_time_seconds,
            );
            if let Some(previous) = previous.get(&status.monitor.id) {
                status.restore(previous);
            }
            status
        }).collect();
        Self { kind, thresholds, statuses: RwLock::new(statuses) }
    }

    async fn check(&self, readings: &Readings, now: DateTime<Utc>) {
        let mut statuses = self.statuses.write().await;
        // Both lists are in `configured()` order
        for (status, (property, threshold)) in statuses.iter_mut().zip(self.thresholds.configured()) {
            status.check(threshold, self.thresholds.timeout_seconds, readings.get(&property), now);
        }
    }

    /// Check the thresholds every 5 seconds
    fn start(self: Arc<Self>, weather_data: Arc<WeatherDataAccessor>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
                let readings = weather_data.readings(self.kind).await;
                self.check(&readings, Utc::now()).await;
            }
        })
    }
}

/// "12.4 m/s", "95.0%", "-4.6°C"
fn format_value(property: WeatherProperty, value: f64) -> String {
    let unit = property.unit();
    if unit.is_empty() || unit == "%" || unit.starts_with('°') {
        format!("{:.1}{}", value, unit)
    } else {
        format!("{:.1} {}", value, unit)
    }
}

/// The safe range a threshold describes, e.g. "< 10" or "≤ 0"
fn safe_condition(threshold: &ThresholdConfig) -> String {
    let symbol = match (&threshold.operator, threshold.safe_when_true) {
        (ComparisonOperator::GreaterThan, true) => ">",
        (ComparisonOperator::GreaterThan, false) => "≤",
        (ComparisonOperator::LessThan, true) => "<",
        (ComparisonOperator::LessThan, false) => "≥",
        (ComparisonOperator::Equal, true) => "=",
        (ComparisonOperator::Equal, false) => "≠",
    };
    format!("{} {}", symbol, threshold.threshold)
}

fn check_threshold(value: f64, threshold: &ThresholdConfig) -> bool {
    threshold.operator.compare(value, threshold.threshold) == threshold.safe_when_true
}

/// Manager for all weather monitors
pub struct WeatherMonitorManager {
    monitors: Vec<Arc<WeatherMonitor>>, // in device-number order
    tasks: Vec<JoinHandle<()>>,
}

impl WeatherMonitorManager {
    pub fn new() -> Self {
        Self {
            monitors: Vec::new(),
            tasks: Vec::new(),
        }
    }

    /// Replace all monitors with those the configuration asks for. A threshold that
    /// existed before keeps its committed state and hold time; a new one starts UNSAFE
    /// and commits its first fresh reading immediately. All are checked once before this
    /// returns, so a new threshold with good data doesn't cause an UNSAFE blip.
    pub async fn rebuild(&mut self, config: &AppConfig, weather_data: Arc<WeatherDataAccessor>) {
        let previous: HashMap<String, WeatherThresholdStatus> = self.get_all_statuses().await.into_iter()
            .map(|status| (status.monitor.id.clone(), status))
            .collect();
        self.shutdown();

        for (kind, name, thresholds) in monitored_devices(config) {
            let monitor = Arc::new(WeatherMonitor::new(kind, &name, thresholds, &previous));
            // Not `readings()`: status handlers hold the config lock while waiting for this manager
            let readings = weather_data.readings_with(config, kind).await;
            monitor.check(&readings, Utc::now()).await;
            self.tasks.push(monitor.clone().start(weather_data.clone()));
            self.monitors.push(monitor);
            info!("Started weather safety monitor for device {}: {}", kind.device_number(), name);
        }
    }

    fn shutdown(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.monitors.clear();
    }

    /// Every threshold, by device number and then property
    pub async fn get_all_statuses(&self) -> Vec<WeatherThresholdStatus> {
        let mut statuses = Vec::new();
        for monitor in &self.monitors {
            statuses.extend(monitor.statuses.read().await.iter().cloned());
        }
        statuses
    }

    /// `UnsafeMonitors` entries for every UNSAFE threshold that counts toward safety.
    /// Thresholds of the aggregate are named on their own ("Wind Gust"); those of a
    /// source carry its name ("Wind Gust (Tempest)").
    pub async fn safety_comments(&self) -> Vec<MonitorComment> {
        let now = Utc::now();
        self.get_all_statuses().await.iter()
            .filter(|s| s.monitor.include_in_safety && !s.monitor.is_safe)
            .map(|s| s.comment(now))
            .collect()
    }

    /// Whether all thresholds that count toward safety are safe; None when there are none
    pub async fn is_safe(&self) -> Option<bool> {
        combined_safety(&self.get_all_statuses().await)
    }
}

/// Devices with safety thresholds enabled: the aggregate (when it has an
/// enabled source), then any enabled source with its own thresholds
fn monitored_devices(config: &AppConfig) -> Vec<(WeatherDeviceKind, String, WeatherSafetyThresholds)> {
    let mut monitored = Vec::new();
    let any_source_enabled = config.weather_devices.values().any(|d| d.enabled);

    if let Some(aggregate) = &config.weather_aggregate {
        if let Some(thresholds) = aggregate.safety_thresholds.as_ref().filter(|t| t.enabled) {
            if any_source_enabled {
                monitored.push((WeatherDeviceKind::Aggregate, aggregate.name.clone(), thresholds.clone()));
            }
        }
    }

    for (number, device) in &config.weather_devices {
        if let Some(thresholds) = device.safety_thresholds.as_ref().filter(|t| t.enabled && device.enabled) {
            monitored.push((WeatherDeviceKind::Source(*number), device.name.clone(), thresholds.clone()));
        }
    }
    monitored.sort_by_key(|(kind, _, _)| kind.device_number());
    monitored
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    const HOLD: u64 = 60;

    /// Unsafe above 0 mm/h
    fn rain(timeout: Option<i64>) -> ThresholdConfig {
        ThresholdConfig {
            threshold: 0.0,
            operator: ComparisonOperator::GreaterThan,
            safe_when_true: false,
            timeout_seconds: timeout,
            include_in_safety: true,
        }
    }

    fn status() -> WeatherThresholdStatus {
        WeatherThresholdStatus::new(0, None, WeatherProperty::RainRate, &rain(None), HOLD)
    }

    fn reading(value: f64, age: i64, now: DateTime<Utc>) -> Reading {
        Reading { value, timestamp: now - Duration::seconds(age), source_device: 1 }
    }

    /// Check a fresh reading taken `at` seconds after `start`
    fn check(s: &mut WeatherThresholdStatus, value: f64, start: DateTime<Utc>, at: i64) {
        let now = start + Duration::seconds(at);
        s.check(&rain(None), 300, Some(&reading(value, 0, now)), now);
    }

    #[test]
    fn ids_round_trip() {
        assert_eq!(threshold_id(0, WeatherProperty::WindGust), "weather-0-wind_gust");
        for property in WeatherProperty::ALL {
            assert_eq!(parse_threshold_id(&threshold_id(12, property)), Some((12, property)));
        }
        assert_eq!(parse_threshold_id("weather-0-nope"), None);
        assert_eq!(parse_threshold_id("weather-x-wind_gust"), None);
        assert_eq!(parse_threshold_id("roof"), None);
    }

    #[test]
    fn first_reading_skips_the_hold_time() {
        let start = Utc::now();
        let mut s = status();
        check(&mut s, 0.0, start, 0);
        assert!(s.monitor.is_safe && s.monitor.pending_is_safe.is_none());

        // Later changes wait for the hold time
        check(&mut s, 1.0, start, 5);
        assert!(s.monitor.is_safe);
        assert_eq!(s.monitor.pending_is_safe, Some(false));
        check(&mut s, 1.0, start, 64);
        assert!(s.monitor.is_safe);
        check(&mut s, 1.0, start, 65);
        assert!(!s.monitor.is_safe);
    }

    #[test]
    fn first_unsafe_reading_is_committed_too() {
        let start = Utc::now();
        let mut s = status();
        check(&mut s, 1.0, start, 0);
        assert!(!s.monitor.is_safe && s.has_reading && s.monitor.pending_is_safe.is_none());

        // Clearing up after that is a change, so it waits for the hold time
        check(&mut s, 0.0, start, 5);
        assert!(!s.monitor.is_safe);
        assert_eq!(s.monitor.pending_is_safe, Some(true));
    }

    #[test]
    fn missing_or_stale_data_is_unsafe_at_once() {
        let start = Utc::now();
        let mut s = status();
        check(&mut s, 0.0, start, 0);
        s.check(&rain(None), 300, None, start);
        assert!(!s.monitor.is_safe);
        assert_eq!(s.monitor.error.as_deref(), Some("No data"));

        // Good data again: the error clears, but turning safe waits for the hold time
        check(&mut s, 0.0, start, 5);
        assert!(!s.monitor.is_safe && s.monitor.error.is_none());
        check(&mut s, 0.0, start, 65);
        assert!(s.monitor.is_safe);

        s.check(&rain(Some(120)), 300, Some(&reading(0.0, 200, start)), start);
        assert!(!s.monitor.is_safe);
        assert_eq!(s.monitor.error.as_deref(), Some("No data for 200 s (timeout 120 s)"));
    }

    #[test]
    fn missing_or_stale_data_does_not_count_as_the_first_reading() {
        let start = Utc::now();
        let mut s = status();
        s.check(&rain(None), 300, None, start);
        assert!(!s.monitor.is_safe && !s.has_reading);
        s.check(&rain(None), 300, Some(&reading(0.0, 400, start)), start);
        assert!(!s.monitor.is_safe && !s.has_reading);
        check(&mut s, 0.0, start, 5);
        assert!(s.monitor.is_safe);
    }

    #[test]
    fn per_measurement_timeout_overrides_the_default() {
        let now = Utc::now();
        let is_safe = |timeout, age| {
            let mut s = status();
            s.check(&rain(timeout), 300, Some(&reading(0.0, age, now)), now);
            s.monitor.is_safe
        };
        assert!(is_safe(None, 200));
        assert!(!is_safe(None, 301));
        assert!(!is_safe(Some(120), 200));
        assert!(is_safe(Some(-1), 10_000));
    }

    fn thresholds(gust_counts: bool) -> WeatherSafetyThresholds {
        WeatherSafetyThresholds {
            enabled: true,
            timeout_seconds: 300,
            hold_time_seconds: HOLD,
            rain_rate: Some(rain(None)),
            wind_gust: Some(ThresholdConfig {
                threshold: 10.0,
                operator: ComparisonOperator::LessThan,
                safe_when_true: true,
                timeout_seconds: None,
                include_in_safety: gust_counts,
            }),
            ..Default::default()
        }
    }

    async fn check_both(monitor: &WeatherMonitor, gust: f64, rain: f64, now: DateTime<Utc>) -> Vec<WeatherThresholdStatus> {
        let readings = Readings::from([
            (WeatherProperty::WindGust, reading(gust, 0, now)),
            (WeatherProperty::RainRate, reading(rain, 0, now)),
        ]);
        monitor.check(&readings, now).await;
        monitor.statuses.read().await.clone()
    }

    #[tokio::test]
    async fn each_threshold_has_its_own_hold_time() {
        let start = Utc::now();
        let at = |s| start + Duration::seconds(s);
        let monitor = WeatherMonitor::new(WeatherDeviceKind::Aggregate, "Agg", thresholds(true), &HashMap::new());
        assert_eq!(combined_safety(&check_both(&monitor, 5.0, 0.0, at(0)).await), Some(true));

        // Gusts are unsafe for 40 s, then rain takes over: neither lasts its hold time yet
        check_both(&monitor, 12.0, 0.0, at(5)).await;
        check_both(&monitor, 5.0, 1.0, at(45)).await;
        let statuses = check_both(&monitor, 5.0, 1.0, at(70)).await;
        assert_eq!(combined_safety(&statuses), Some(true));

        let statuses = check_both(&monitor, 5.0, 1.0, at(105)).await;
        assert_eq!(combined_safety(&statuses), Some(false));
        let gust = statuses.iter().find(|s| s.property == WeatherProperty::WindGust).unwrap();
        assert!(gust.monitor.is_safe);
    }

    #[tokio::test]
    async fn a_threshold_left_out_of_safety_is_checked_but_not_counted() {
        let now = Utc::now();
        let monitor = WeatherMonitor::new(WeatherDeviceKind::Aggregate, "Agg", thresholds(false), &HashMap::new());
        let statuses = check_both(&monitor, 12.0, 0.0, now).await;
        let gust = statuses.iter().find(|s| s.property == WeatherProperty::WindGust).unwrap();
        assert!(!gust.monitor.is_safe);
        assert_eq!(combined_safety(&statuses), Some(true));

        let mut manager = WeatherMonitorManager::new();
        manager.monitors.push(Arc::new(monitor));
        assert!(manager.safety_comments().await.is_empty());

        // With none counted, weather has no say
        assert_eq!(combined_safety([gust]), None);
        assert_eq!(WeatherMonitorManager::new().is_safe().await, None);
    }

    #[tokio::test]
    async fn a_config_change_keeps_state_and_running_hold_times() {
        let start = Utc::now();
        let at = |s| start + Duration::seconds(s);
        let monitor = WeatherMonitor::new(WeatherDeviceKind::Aggregate, "Agg", thresholds(true), &HashMap::new());
        check_both(&monitor, 5.0, 0.0, at(0)).await;
        let before = check_both(&monitor, 12.0, 0.0, at(5)).await;

        let previous = before.into_iter().map(|s| (s.monitor.id.clone(), s)).collect();
        let rebuilt = WeatherMonitor::new(WeatherDeviceKind::Aggregate, "Agg", thresholds(true), &previous);
        assert_eq!(combined_safety(&check_both(&rebuilt, 12.0, 0.0, at(40)).await), Some(true));
        assert_eq!(combined_safety(&check_both(&rebuilt, 12.0, 0.0, at(65)).await), Some(false));
    }

    #[test]
    fn comments_give_the_reason_or_the_hold() {
        let start = Utc::now();
        let mut s = WeatherThresholdStatus::new(3, Some("Tempest"), WeatherProperty::RainRate, &rain(None), HOLD);
        check(&mut s, 1.25, start, 0);
        let comment = s.comment(start);
        assert_eq!(comment.monitor, "Rain Rate (Tempest)");
        assert_eq!(comment.reason, format!("{}, safe when ≤ 0", format_value(WeatherProperty::RainRate, 1.25)));
        assert_eq!(comment.value, Some(1.25));

        // Safe again but still UNSAFE until the hold time passes
        check(&mut s, 0.0, start, 10);
        let held = s.comment(start + Duration::seconds(30));
        assert_eq!(held.reason, "Safe again, waiting for the 60 s hold time (20 s so far)");

        s.check(&rain(None), 300, None, start);
        assert_eq!(s.comment(start).reason, "No data");
        assert_eq!(s.comment(start).value, None);
        assert_eq!(status().monitor.name, "Rain Rate");
    }

    #[test]
    fn formats_values_and_conditions() {
        assert_eq!(format_value(WeatherProperty::Humidity, 95.04), "95.0%");
        assert_eq!(format_value(WeatherProperty::Temperature, -4.62), "-4.6°C");
        assert_eq!(safe_condition(thresholds(true).wind_gust.as_ref().unwrap()), "< 10");
    }
}
