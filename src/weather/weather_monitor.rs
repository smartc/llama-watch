use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::alpaca::models::MonitorComment;
use crate::config::models::{AppConfig, ComparisonOperator, MonitorStatus, ThresholdConfig, WeatherSafetyThresholds};
use super::observation::{Readings, WeatherProperty};
use super::observing_conditions::{WeatherDataAccessor, WeatherDeviceKind};

#[derive(Debug, Clone)]
pub struct WeatherMonitorStatus {
    pub is_safe: bool,
    pub last_update: Option<DateTime<Utc>>,
    pub error: Option<String>,
    pub enabled: bool,
    pub measurements: HashMap<String, MeasurementStatus>,
    /// Why each failing threshold is unsafe, from the last check
    pub unsafe_reasons: Vec<UnsafeReason>,
    /// A complete reading has been committed. Until then, the first one is committed
    /// at once (no hold time), as MQTT and Alpaca monitors do with their first value.
    pub has_reading: bool,
    // Hold time management
    pub pending_is_safe: Option<bool>,
    pub pending_since: Option<DateTime<Utc>>,
}

impl WeatherMonitorStatus {
    /// As a `MonitorStatus` row for the debug log. Weather monitors have one
    /// committed state per device, so the row is per device; unsafe thresholds
    /// are listed in `error` when there is no other error to show.
    pub fn to_monitor_status(&self, device_number: u32) -> MonitorStatus {
        let error = self.error.clone().or_else(|| {
            let mut unsafe_properties: Vec<&str> = self.measurements.iter()
                .filter(|(_, m)| !m.is_safe)
                .map(|(name, _)| name.as_str())
                .collect();
            unsafe_properties.sort_unstable();
            (!unsafe_properties.is_empty()).then(|| format!("unsafe: {}", unsafe_properties.join(", ")))
        });
        MonitorStatus {
            id: format!("weather-{}", device_number),
            name: if device_number == 0 {
                "Weather device 0 (aggregate)".to_string()
            } else {
                format!("Weather device {}", device_number)
            },
            monitor_type: "WEATHER".to_string(),
            is_safe: self.is_safe,
            current_value: None,
            threshold: 0.0,
            last_update: self.last_update,
            error,
            raw_payload: None,
            enabled: self.enabled,
            hold_time_seconds: 0,
            pending_is_safe: self.pending_is_safe,
            pending_since: self.pending_since,
            include_in_safety: true,
            warning: None,
        }
    }
}

/// A threshold that failed its last check
#[derive(Debug, Clone, PartialEq)]
pub struct UnsafeReason {
    /// Measurement label, e.g. "Wind Gust"
    pub measurement: String,
    /// e.g. "12.4 m/s, safe when < 10" or "No data"
    pub reason: String,
    pub value: Option<f64>,
    pub threshold: f64,
}

#[derive(Debug, Clone)]
pub struct MeasurementStatus {
    pub threshold: f64,
    pub is_safe: bool,
    pub timeout_seconds: Option<i64>,
}

/// Result of checking readings against safety thresholds
#[derive(Debug)]
pub struct Evaluation {
    /// All thresholds are within their safe range
    pub all_safe: bool,
    pub measurements: HashMap<String, MeasurementStatus>,
    pub unsafe_reasons: Vec<UnsafeReason>,
    /// Missing or timed-out data. Makes the monitor UNSAFE immediately,
    /// bypassing the hold time.
    pub problem: Option<String>,
    pub latest_update: Option<DateTime<Utc>>,
}

/// Check readings against thresholds. A configured threshold whose property has
/// no data, or whose data is older than its timeout, counts as unsafe.
pub fn evaluate(thresholds: &WeatherSafetyThresholds, readings: &Readings, now: DateTime<Utc>) -> Evaluation {
    let latest_update = readings.values().map(|r| r.timestamp).max();
    if latest_update.is_none() {
        return Evaluation {
            all_safe: false,
            measurements: HashMap::new(),
            unsafe_reasons: Vec::new(),
            problem: Some("No weather data received yet".to_string()),
            latest_update,
        };
    }

    let mut measurements = HashMap::new();
    let mut all_safe = true;
    let mut problems = Vec::new();
    let mut unsafe_reasons = Vec::new();

    for (property, threshold) in thresholds.configured() {
        let Some(reading) = readings.get(&property) else {
            all_safe = false;
            problems.push(format!("No {} data", property.label()));
            unsafe_reasons.push(UnsafeReason {
                measurement: property.label().to_string(),
                reason: "No data".to_string(),
                value: None,
                threshold: threshold.threshold,
            });
            continue;
        };

        // Per-measurement timeout overrides the global one
        // timeout > 0: enabled, == 0: disabled, < 0: ignored
        let timeout = threshold.timeout_seconds.unwrap_or(thresholds.timeout_seconds);
        let age = (now - reading.timestamp).num_seconds();
        let timed_out = timeout > 0 && age > timeout;
        if timed_out {
            problems.push(format!("{} data timeout ({} seconds old)", property.label(), age));
        }

        let is_safe = !timed_out && check_threshold(reading.value, threshold);
        all_safe = all_safe && is_safe;
        if !is_safe {
            let reason = if timed_out {
                format!("No data for {} s (timeout {} s)", age, timeout)
            } else {
                format!("{}, safe when {}", format_value(property, reading.value), safe_condition(threshold))
            };
            unsafe_reasons.push(UnsafeReason {
                measurement: property.label().to_string(),
                reason,
                value: Some(reading.value),
                threshold: threshold.threshold,
            });
        }
        measurements.insert(property.label().to_string(), MeasurementStatus {
            threshold: threshold.threshold,
            is_safe,
            timeout_seconds: threshold.timeout_seconds,
        });
    }

    Evaluation {
        all_safe,
        measurements,
        unsafe_reasons,
        problem: (!problems.is_empty()).then(|| problems.join("; ")),
        latest_update,
    }
}

/// Individual weather monitor
pub struct WeatherMonitor {
    kind: WeatherDeviceKind,
    name: String,
    thresholds: WeatherSafetyThresholds,
    weather_data: Arc<WeatherDataAccessor>,
    status: Arc<RwLock<WeatherMonitorStatus>>,
}

impl WeatherMonitor {
    pub fn new(
        kind: WeatherDeviceKind,
        name: String,
        thresholds: WeatherSafetyThresholds,
        weather_data: Arc<WeatherDataAccessor>,
        previous_is_safe: Option<bool>,
    ) -> Self {
        let status = WeatherMonitorStatus {
            is_safe: previous_is_safe.unwrap_or(false),
            last_update: None,
            error: None,
            enabled: true,
            measurements: HashMap::new(),
            unsafe_reasons: Vec::new(),
            // A monitor rebuilt after a config change keeps its state and its hold time
            has_reading: previous_is_safe.is_some(),
            pending_is_safe: None,
            pending_since: None,
        };

        Self {
            kind,
            name,
            thresholds,
            weather_data,
            status: Arc::new(RwLock::new(status)),
        }
    }

    pub fn get_status(&self) -> Arc<RwLock<WeatherMonitorStatus>> {
        self.status.clone()
    }

    /// Start monitoring task
    pub fn start(self: Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.check_safety().await {
                    let mut status = self.status.write().await;
                    status.error = Some(format!("Monitor error: {}", e));
                    warn!("Weather monitor {} error: {}", self.name, e);
                }

                // Check every 5 seconds
                tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
            }
        })
    }

    async fn check_safety(&self) -> anyhow::Result<()> {
        let readings = self.weather_data.readings(self.kind).await;
        let now = Utc::now();
        let evaluation = evaluate(&self.thresholds, &readings, now);

        let mut status = self.status.write().await;
        apply_evaluation(&mut status, evaluation, self.thresholds.hold_time_seconds, &self.name, now);
        Ok(())
    }
}

/// Commit an evaluation to a monitor's status: data problems are UNSAFE at once, the
/// first complete reading is committed at once, and later changes wait for the hold time.
fn apply_evaluation(
    status: &mut WeatherMonitorStatus,
    evaluation: Evaluation,
    hold_time_seconds: u64,
    name: &str,
    now: DateTime<Utc>,
) {
    status.measurements = evaluation.measurements;
    status.unsafe_reasons = evaluation.unsafe_reasons;
    if evaluation.latest_update.is_some() {
        status.last_update = evaluation.latest_update;
    }

    if let Some(problem) = evaluation.problem {
        if status.is_safe {
            warn!("Weather monitor {} UNSAFE: {}", name, problem);
        }
        status.is_safe = false;
        status.error = Some(problem);
        status.pending_is_safe = None;
        status.pending_since = None;
        return;
    }
    status.error = None;
    let all_safe = evaluation.all_safe;
    let first_reading = !status.has_reading;
    status.has_reading = true;

    // Handle hold time state machine
    if hold_time_seconds == 0 || first_reading {
        // No hold time, or the first complete reading: commit it now
        if first_reading {
            info!("Weather monitor {} first reading: {}", name, if all_safe { "SAFE" } else { "UNSAFE" });
        }
        status.is_safe = all_safe;
        status.pending_is_safe = None;
        status.pending_since = None;
    } else {
        // Check if state is changing
        if all_safe != status.is_safe {
            // State wants to change
            if status.pending_is_safe == Some(all_safe) {
                // Already pending this state
                if let Some(pending_since) = status.pending_since {
                    let elapsed = (now - pending_since).num_seconds() as u64;
                    if elapsed >= hold_time_seconds {
                        // Hold time elapsed, commit the change
                        info!("Weather monitor {} state changing to {} after {} second hold",
                            name, if all_safe { "SAFE" } else { "UNSAFE" }, elapsed);
                        status.is_safe = all_safe;
                        status.pending_is_safe = None;
                        status.pending_since = None;
                    } else {
                        debug!("Weather monitor {} pending {} ({}/{} seconds)",
                            name, if all_safe { "SAFE" } else { "UNSAFE" },
                            elapsed, hold_time_seconds);
                    }
                }
            } else {
                // New pending state
                info!("Weather monitor {} wants to change to {}, starting hold timer",
                    name, if all_safe { "SAFE" } else { "UNSAFE" });
                status.pending_is_safe = Some(all_safe);
                status.pending_since = Some(now);
            }
        } else {
            // State matches current, clear pending
            if status.pending_is_safe.is_some() {
                debug!("Weather monitor {} returned to current state, clearing pending",
                    name);
                status.pending_is_safe = None;
                status.pending_since = None;
            }
        }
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

/// `UnsafeMonitors` entries for a weather monitor whose committed state is UNSAFE:
/// one per failing threshold, else the data problem, else (when the data is safe
/// again but the hold time hasn't passed) the hold.
fn monitor_comments(
    status: &WeatherMonitorStatus,
    device_name: Option<&str>,
    hold_time_seconds: u64,
    now: DateTime<Utc>,
) -> Vec<MonitorComment> {
    let monitor_name = |measurement: &str| match device_name {
        Some(device) => format!("{} ({})", measurement, device),
        None => measurement.to_string(),
    };
    if !status.unsafe_reasons.is_empty() {
        return status.unsafe_reasons.iter().map(|r| MonitorComment {
            monitor: monitor_name(&r.measurement),
            reason: r.reason.clone(),
            value: r.value,
            threshold: r.threshold,
        }).collect();
    }
    let reason = if let Some(error) = &status.error {
        error.clone()
    } else if let (Some(true), Some(since)) = (status.pending_is_safe, status.pending_since) {
        let elapsed = (now - since).num_seconds().max(0);
        format!("Safe again, waiting for the {} s hold time ({} s so far)", hold_time_seconds, elapsed)
    } else {
        "Unsafe condition".to_string()
    };
    vec![MonitorComment { monitor: monitor_name("Weather"), reason, value: None, threshold: 0.0 }]
}

fn check_threshold(value: f64, threshold: &ThresholdConfig) -> bool {
    let comparison_result = threshold.operator.compare(value, threshold.threshold);
    if threshold.safe_when_true {
        comparison_result
    } else {
        !comparison_result
    }
}

/// Manager for all weather monitors
pub struct WeatherMonitorManager {
    monitors: HashMap<u32, Arc<WeatherMonitor>>,
    tasks: HashMap<u32, JoinHandle<()>>,
}

impl WeatherMonitorManager {
    pub fn new() -> Self {
        Self {
            monitors: HashMap::new(),
            tasks: HashMap::new(),
        }
    }

    /// Replace all monitors with those the configuration asks for. A monitor
    /// that existed before keeps its committed safe/unsafe state and hold time; new
    /// monitors start UNSAFE and commit their first complete reading immediately.
    pub async fn rebuild(&mut self, config: &AppConfig, weather_data: Arc<WeatherDataAccessor>) {
        let previous: HashMap<u32, bool> = self.get_all_statuses().await.into_iter()
            .map(|(n, status)| (n, status.is_safe))
            .collect();
        self.shutdown().await;

        for (kind, name, thresholds) in monitored_devices(config) {
            let number = kind.device_number();
            let monitor = Arc::new(WeatherMonitor::new(
                kind, name.clone(), thresholds, weather_data.clone(), previous.get(&number).copied(),
            ));
            self.tasks.insert(number, monitor.clone().start());
            self.monitors.insert(number, monitor);
            info!("Started weather safety monitor for device {}: {}", number, name);
        }
    }

    pub async fn shutdown(&mut self) {
        for (_, task) in self.tasks.drain() {
            task.abort();
        }
        self.monitors.clear();
    }

    pub async fn get_all_statuses(&self) -> HashMap<u32, WeatherMonitorStatus> {
        let mut statuses = HashMap::new();
        for (device_number, monitor) in &self.monitors {
            let status = monitor.get_status().read().await.clone();
            statuses.insert(*device_number, status);
        }
        statuses
    }

    /// `UnsafeMonitors` entries for every weather monitor that is currently UNSAFE,
    /// in device-number order. Measurements from the aggregate are named on their own
    /// ("Wind Gust"); those from a source carry its name ("Wind Gust (Tempest)").
    pub async fn safety_comments(&self) -> Vec<MonitorComment> {
        let now = Utc::now();
        let mut numbers: Vec<u32> = self.monitors.keys().copied().collect();
        numbers.sort_unstable();
        let mut comments = Vec::new();
        for number in numbers {
            let monitor = &self.monitors[&number];
            let status = monitor.status.read().await;
            if !status.enabled || status.is_safe {
                continue;
            }
            let device_name = match monitor.kind {
                WeatherDeviceKind::Aggregate => None,
                WeatherDeviceKind::Source(_) => Some(monitor.name.as_str()),
            };
            comments.extend(monitor_comments(&status, device_name, monitor.thresholds.hold_time_seconds, now));
        }
        comments
    }

    /// Check if all enabled weather monitors are safe
    pub async fn are_all_safe(&self) -> bool {
        for monitor in self.monitors.values() {
            let status_lock = monitor.get_status();
            let status = status_lock.read().await;
            if status.enabled && !status.is_safe {
                return false;
            }
        }
        true
    }
}

/// Devices with safety thresholds enabled: the aggregate (when it has an
/// enabled source) and any enabled source with its own thresholds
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
    monitored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::ComparisonOperator;
    use crate::weather::observation::{Reading, WeatherProperty};
    use chrono::Duration;

    #[test]
    fn monitor_status_lists_unsafe_thresholds() {
        let measurement = |is_safe| MeasurementStatus { threshold: 0.0, is_safe, timeout_seconds: None };
        let mut status = WeatherMonitorStatus {
            is_safe: false,
            last_update: None,
            error: None,
            enabled: true,
            measurements: HashMap::from([
                ("rain_rate".to_string(), measurement(false)),
                ("humidity".to_string(), measurement(false)),
                ("temperature".to_string(), measurement(true)),
            ]),
            unsafe_reasons: Vec::new(),
            has_reading: true,
            pending_is_safe: None,
            pending_since: None,
        };
        let row = status.to_monitor_status(0);
        assert_eq!(row.id, "weather-0");
        assert!(!row.is_safe);
        assert_eq!(row.error.as_deref(), Some("unsafe: humidity, rain_rate"));

        // A data problem takes precedence
        status.error = Some("No data for temperature".to_string());
        assert_eq!(status.to_monitor_status(0).error.as_deref(), Some("No data for temperature"));
    }

    fn rain_threshold(timeout: Option<i64>) -> WeatherSafetyThresholds {
        WeatherSafetyThresholds {
            enabled: true,
            timeout_seconds: 300,
            hold_time_seconds: 60,
            rain_rate: Some(ThresholdConfig {
                threshold: 0.0,
                operator: ComparisonOperator::GreaterThan,
                safe_when_true: false,
                timeout_seconds: timeout,
            }),
            ..Default::default()
        }
    }

    fn readings(property: WeatherProperty, value: f64, age: i64, now: DateTime<Utc>) -> Readings {
        Readings::from([(property, Reading { value, timestamp: now - Duration::seconds(age), source_device: 1 })])
    }

    #[test]
    fn evaluates_thresholds() {
        let now = Utc::now();
        let dry = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 0.0, 5, now), now);
        assert!(dry.all_safe && dry.problem.is_none());

        let wet = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 1.2, 5, now), now);
        assert!(!wet.all_safe && wet.problem.is_none());
    }

    #[test]
    fn missing_threshold_property_is_unsafe() {
        let now = Utc::now();
        let eval = evaluate(&rain_threshold(None), &readings(WeatherProperty::WindSpeed, 1.0, 5, now), now);
        assert!(!eval.all_safe);
        assert_eq!(eval.problem.as_deref(), Some("No Rain Rate data"));
    }

    #[test]
    fn no_data_at_all_is_unsafe() {
        let eval = evaluate(&rain_threshold(None), &Readings::new(), Utc::now());
        assert!(!eval.all_safe);
        assert!(eval.problem.is_some());
    }

    #[test]
    fn per_measurement_timeout_overrides_global() {
        let now = Utc::now();
        let data = readings(WeatherProperty::RainRate, 0.0, 200, now);
        assert!(evaluate(&rain_threshold(None), &data, now).problem.is_none());

        let eval = evaluate(&rain_threshold(Some(120)), &data, now);
        assert!(!eval.all_safe);
        assert!(eval.problem.unwrap().contains("timeout"));

        // Negative timeout ignores data age
        let old = readings(WeatherProperty::RainRate, 0.0, 10_000, now);
        assert!(evaluate(&rain_threshold(Some(-1)), &old, now).all_safe);
    }

    fn status_with(reasons: Vec<UnsafeReason>, error: Option<&str>) -> WeatherMonitorStatus {
        WeatherMonitorStatus {
            is_safe: false,
            last_update: None,
            error: error.map(str::to_string),
            enabled: true,
            measurements: HashMap::new(),
            unsafe_reasons: reasons,
            has_reading: true,
            pending_is_safe: None,
            pending_since: None,
        }
    }

    #[test]
    fn unsafe_reasons_explain_each_failing_threshold() {
        let now = Utc::now();
        let wet = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 1.25, 5, now), now);
        assert_eq!(wet.unsafe_reasons, vec![UnsafeReason {
            measurement: "Rain Rate".to_string(),
            reason: format!("{}, safe when ≤ 0", format_value(WeatherProperty::RainRate, 1.25)),
            value: Some(1.25),
            threshold: 0.0,
        }]);

        let dry = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 0.0, 5, now), now);
        assert!(dry.unsafe_reasons.is_empty());

        let missing = evaluate(&rain_threshold(None), &readings(WeatherProperty::WindSpeed, 1.0, 5, now), now);
        assert_eq!(missing.unsafe_reasons[0].reason, "No data");
        assert_eq!(missing.unsafe_reasons[0].value, None);

        let stale = evaluate(&rain_threshold(Some(120)), &readings(WeatherProperty::RainRate, 0.0, 200, now), now);
        assert_eq!(stale.unsafe_reasons[0].reason, "No data for 200 s (timeout 120 s)");
    }

    #[test]
    fn formats_values_and_conditions() {
        assert_eq!(format_value(WeatherProperty::Humidity, 95.04), "95.0%");
        assert_eq!(format_value(WeatherProperty::Temperature, -4.62), "-4.6°C");
        let gust = ThresholdConfig {
            threshold: 10.0,
            operator: ComparisonOperator::LessThan,
            safe_when_true: true,
            timeout_seconds: None,
        };
        assert_eq!(safe_condition(&gust), "< 10");
    }

    #[test]
    fn comments_name_the_measurement_and_source() {
        let now = Utc::now();
        let reason = UnsafeReason {
            measurement: "Wind Gust".to_string(),
            reason: "12.4 m/s, safe when < 10".to_string(),
            value: Some(12.4),
            threshold: 10.0,
        };
        let status = status_with(vec![reason], None);

        let aggregate = monitor_comments(&status, None, 60, now);
        assert_eq!(aggregate.len(), 1);
        assert_eq!(aggregate[0].monitor, "Wind Gust");
        assert_eq!(aggregate[0].reason, "12.4 m/s, safe when < 10");
        assert_eq!(aggregate[0].value, Some(12.4));
        assert_eq!(aggregate[0].threshold, 10.0);

        let source = monitor_comments(&status, Some("Tempest"), 60, now);
        assert_eq!(source[0].monitor, "Wind Gust (Tempest)");
    }

    #[test]
    fn comments_fall_back_to_the_problem_or_the_hold() {
        let now = Utc::now();
        let no_data = monitor_comments(&status_with(vec![], Some("No weather data received yet")), None, 60, now);
        assert_eq!(no_data[0].monitor, "Weather");
        assert_eq!(no_data[0].reason, "No weather data received yet");

        // Safe again but still UNSAFE until the hold time passes
        let mut holding = status_with(vec![], None);
        holding.pending_is_safe = Some(true);
        holding.pending_since = Some(now - Duration::seconds(20));
        let held = monitor_comments(&holding, None, 60, now);
        assert_eq!(held[0].reason, "Safe again, waiting for the 60 s hold time (20 s so far)");
    }

    fn new_status(previous_is_safe: Option<bool>) -> WeatherMonitorStatus {
        let mut status = status_with(vec![], None);
        status.is_safe = previous_is_safe.unwrap_or(false);
        status.has_reading = previous_is_safe.is_some();
        status
    }

    #[test]
    fn first_reading_skips_the_hold_time() {
        let now = Utc::now();
        let dry = || evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 0.0, 5, now), now);
        let wet = || evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 1.0, 5, now), now);

        // A new monitor's first SAFE reading is committed at once
        let mut status = new_status(None);
        apply_evaluation(&mut status, dry(), 60, "test", now);
        assert!(status.is_safe && status.pending_is_safe.is_none());

        // Later changes wait for the hold time
        apply_evaluation(&mut status, wet(), 60, "test", now);
        assert!(status.is_safe);
        assert_eq!(status.pending_is_safe, Some(false));
        apply_evaluation(&mut status, wet(), 60, "test", now + Duration::seconds(61));
        assert!(!status.is_safe);
    }

    #[test]
    fn first_unsafe_reading_is_committed_too() {
        let now = Utc::now();
        let mut status = new_status(None);
        let wet = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 1.0, 5, now), now);
        apply_evaluation(&mut status, wet, 60, "test", now);
        assert!(!status.is_safe && status.has_reading && status.pending_is_safe.is_none());

        // Clearing up after that is a change, so it waits for the hold time
        let dry = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 0.0, 5, now), now);
        apply_evaluation(&mut status, dry, 60, "test", now);
        assert!(!status.is_safe);
        assert_eq!(status.pending_is_safe, Some(true));
    }

    #[test]
    fn missing_data_does_not_count_as_the_first_reading() {
        let now = Utc::now();
        let mut status = new_status(None);
        apply_evaluation(&mut status, evaluate(&rain_threshold(None), &Readings::new(), now), 60, "test", now);
        assert!(!status.is_safe && !status.has_reading);

        let dry = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 0.0, 5, now), now);
        apply_evaluation(&mut status, dry, 60, "test", now);
        assert!(status.is_safe);
    }

    #[test]
    fn rebuilt_monitor_keeps_its_hold_time() {
        let now = Utc::now();
        let mut status = new_status(Some(false));
        let dry = evaluate(&rain_threshold(None), &readings(WeatherProperty::RainRate, 0.0, 5, now), now);
        apply_evaluation(&mut status, dry, 60, "test", now);
        assert!(!status.is_safe);
        assert_eq!(status.pending_is_safe, Some(true));
    }
}
