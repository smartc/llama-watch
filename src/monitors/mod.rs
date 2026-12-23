pub mod alpaca_monitor;
pub mod homeassistant_monitor;
pub mod mqtt_monitor;

use anyhow::Result;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};

use crate::config::models::{AppConfig, GroupLogic, MonitorGroupConfig, MonitorStatus};
use alpaca_monitor::AlpacaMonitorManager;
use homeassistant_monitor::{HomeAssistantClient, HomeAssistantMonitorManager};
use mqtt_monitor::MqttMonitorManager;

/// Status of a monitor group
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MonitorGroupStatus {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub logic: GroupLogic,
    pub is_safe: bool,
    pub enabled: bool,
    /// Member statuses (id, name, is_safe)
    pub member_statuses: Vec<GroupMemberStatus>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupMemberStatus {
    pub id: String,
    pub name: String,
    pub is_safe: bool,
    pub error: Option<String>,
}

pub struct MonitorState {
    mqtt_manager: MqttMonitorManager,
    alpaca_manager: AlpacaMonitorManager,
    homeassistant_manager: HomeAssistantMonitorManager,
    /// Monitor groups configuration
    groups: HashMap<String, MonitorGroupConfig>,
    /// Last known safe state before monitor reconfiguration
    /// Holds true if we were safe, false otherwise. None means never determined.
    last_stable_safe_state: Option<bool>,
    /// The config has enabled monitors that count toward safety, whether or not they
    /// could be started. True until `initialize` has read the config.
    safety_monitors_configured: bool,
}

impl MonitorState {
    pub fn new() -> Self {
        Self {
            mqtt_manager: MqttMonitorManager::new(),
            alpaca_manager: AlpacaMonitorManager::new(),
            homeassistant_manager: HomeAssistantMonitorManager::new(),
            groups: HashMap::new(),
            last_stable_safe_state: None,
            safety_monitors_configured: true,
        }
    }

    pub async fn initialize(&mut self, config: &AppConfig) -> Result<()> {
        self.safety_monitors_configured = config.mqtt_monitors.values().any(|m| m.enabled && m.include_in_safety)
            || config.alpaca_monitors.values().any(|m| m.enabled && m.include_in_safety)
            || config.home_assistant_monitors.values().any(|m| m.enabled && m.include_in_safety);

        // Initialize MQTT monitors (only enabled ones)
        for (_, mqtt_config) in &config.mqtt_monitors {
            if !mqtt_config.enabled {
                continue; // Skip disabled monitors
            }
            if let Some(server_config) = config.mqtt_servers.get(&mqtt_config.server_id) {
                self.mqtt_manager
                    .add_monitor(mqtt_config.clone(), server_config.clone())
                    .await?;
            }
        }

        // Initialize ASCOM Alpaca monitors (only enabled ones)
        for (_, alpaca_config) in &config.alpaca_monitors {
            if !alpaca_config.enabled {
                continue; // Skip disabled monitors
            }
            self.alpaca_manager
                .add_monitor(alpaca_config.clone())
                .await?;
        }

        // Initialize Home Assistant monitors (only enabled ones)
        if let Some(connection) = &config.home_assistant {
            let client = HomeAssistantClient::new(connection.clone())?;
            for ha_config in config.home_assistant_monitors.values().filter(|m| m.enabled) {
                self.homeassistant_manager.add_monitor(ha_config.clone(), client.clone());
            }
        }

        // Load monitor groups
        self.groups = config.monitor_groups.clone();

        Ok(())
    }

    pub async fn reload(&mut self, config: &AppConfig) -> Result<()> {
        // Capture current stable state before reload (if all monitors have data)
        if self.all_monitors_have_data() {
            let current_safe = self.is_safe_ignoring_pending();
            self.last_stable_safe_state = Some(current_safe);
        }

        // Save current monitor states before shutdown
        let saved_states: HashMap<String, MonitorStatus> = self
            .get_all_statuses()
            .into_iter()
            .map(|status| (status.id.clone(), status))
            .collect();

        // Shutdown all existing monitors
        self.mqtt_manager.shutdown().await;
        self.alpaca_manager.shutdown().await;
        self.homeassistant_manager.shutdown().await;

        // Clear and reinitialize
        self.mqtt_manager = MqttMonitorManager::new();
        self.alpaca_manager = AlpacaMonitorManager::new();
        self.homeassistant_manager = HomeAssistantMonitorManager::new();
        self.groups = HashMap::new();

        // Initialize with new config
        self.initialize(config).await?;

        // Restore monitor states (preserve is_safe, clear pending states)
        for (id, old_status) in saved_states {
            // Only restore if the monitor still exists after reload
            if let Some(_) = self.mqtt_manager.restore_state(&id, &old_status) {
                continue;
            }
            if self.alpaca_manager.restore_state(&id, &old_status).is_some() {
                continue;
            }
            self.homeassistant_manager.restore_state(&id, &old_status);
        }

        Ok(())
    }

    /// Safety of these monitors, or None when the config has none that count toward it,
    /// so weather can decide alone. Configured monitors that failed to start are UNSAFE,
    /// not None.
    pub fn safety(&self) -> Option<bool> {
        self.safety_monitors_configured.then(|| self.is_safe())
    }

    fn is_safe(&self) -> bool {
        let all_statuses = self.get_all_statuses();

        // Filter to only monitors that should contribute to safety
        let safety_statuses: Vec<&MonitorStatus> = all_statuses
            .iter()
            .filter(|s| s.include_in_safety)
            .collect();

        if safety_statuses.is_empty() {
            // No monitors configured/enabled for safety - cannot determine safety, report unsafe
            return false;
        }

        // Check if any safety monitors are still initializing (no data yet)
        let has_initializing = safety_statuses.iter().any(|s| s.last_update.is_none());

        if has_initializing {
            // If we have monitors that are initializing, use graceful handling
            // Check the monitors that DO have data
            let monitors_with_data: Vec<&MonitorStatus> = safety_statuses
                .iter()
                .filter(|s| s.last_update.is_some())
                .cloned()
                .collect();

            if monitors_with_data.is_empty() {
                // All monitors are initializing, return last stable state or default unsafe
                // (We can't claim it's safe if we have no data)
                return self.last_stable_safe_state.unwrap_or(false);
            }

            // Check if any monitor with data is unsafe (considering group logic)
            let is_safe_with_data = self.evaluate_safety_with_groups(&monitors_with_data);

            if !is_safe_with_data {
                // We have real unsafe data, report unsafe immediately
                return false;
            }

            // All monitors with data are safe, but some are still initializing
            // Hold the last stable state or default to unsafe (conservative approach)
            return self.last_stable_safe_state.unwrap_or(false);
        }

        // All safety monitors have data - calculate normal safety with group logic
        self.evaluate_safety_with_groups(&safety_statuses)
    }

    /// Evaluate safety considering monitor groups
    /// Returns true if overall system is safe, false otherwise
    fn evaluate_safety_with_groups(&self, statuses: &[&MonitorStatus]) -> bool {
        // Build a map of monitor id -> status for quick lookup
        let status_map: HashMap<&str, &MonitorStatus> = statuses
            .iter()
            .map(|s| (s.id.as_str(), *s))
            .collect();

        // Track which monitors are in groups
        let mut grouped_monitors: HashSet<&str> = HashSet::new();

        // Evaluate each enabled group
        for group in self.groups.values() {
            if !group.enabled {
                continue;
            }

            // Collect unsafe states for group members
            let mut member_unsafe_states = Vec::new();

            for member_id in &group.members {
                if let Some(status) = status_map.get(member_id.as_str()) {
                    grouped_monitors.insert(member_id.as_str());
                    // A member is "unsafe" if is_safe is false OR has an error
                    let is_unsafe = !status.is_safe || status.error.is_some();
                    member_unsafe_states.push(is_unsafe);
                } else {
                    // Member not found in current statuses - could be a weather monitor
                    // For now, treat missing members as safe (they may not have data yet)
                    grouped_monitors.insert(member_id.as_str());
                    member_unsafe_states.push(false);
                }
            }

            // Evaluate group logic
            if group.logic.evaluate_unsafe(&member_unsafe_states) {
                // Group is unsafe according to its logic
                return false;
            }
        }

        // Evaluate ungrouped monitors - all must be safe
        for status in statuses {
            if grouped_monitors.contains(status.id.as_str()) {
                continue; // Already evaluated in a group
            }

            // For ungrouped monitors, ANY unsafe = system unsafe
            if !status.is_safe || status.error.is_some() {
                return false;
            }
        }

        true
    }

    /// Check safety ignoring monitors that are pending (used during reload)
    fn is_safe_ignoring_pending(&self) -> bool {
        let all_statuses = self.get_all_statuses();

        // Filter to only monitors that should contribute to safety
        let safety_statuses: Vec<_> = all_statuses
            .iter()
            .filter(|s| s.include_in_safety)
            .collect();

        if safety_statuses.is_empty() {
            return false; // No safety monitors = unsafe
        }

        // Only check monitors that have data
        let monitors_with_data: Vec<&MonitorStatus> = safety_statuses
            .iter()
            .filter(|s| s.last_update.is_some())
            .map(|s| *s)
            .collect();

        if monitors_with_data.is_empty() {
            // No data yet from any monitors - can't determine safety
            // This would only happen during initial startup, defer to last_stable_safe_state
            return self.last_stable_safe_state.unwrap_or(false);
        }

        // Use group-aware safety evaluation
        self.evaluate_safety_with_groups(&monitors_with_data)
    }

    /// Get all monitor group statuses
    pub fn get_group_statuses(&self) -> Vec<MonitorGroupStatus> {
        let all_statuses = self.get_all_statuses();
        let status_map: HashMap<&str, &MonitorStatus> = all_statuses
            .iter()
            .map(|s| (s.id.as_str(), s))
            .collect();

        self.groups
            .values()
            .map(|group| {
                let mut member_statuses = Vec::new();
                let mut member_unsafe_states = Vec::new();

                for member_id in &group.members {
                    if let Some(status) = status_map.get(member_id.as_str()) {
                        let is_unsafe = !status.is_safe || status.error.is_some();
                        member_unsafe_states.push(is_unsafe);
                        member_statuses.push(GroupMemberStatus {
                            id: status.id.clone(),
                            name: status.name.clone(),
                            is_safe: status.is_safe && status.error.is_none(),
                            error: status.error.clone(),
                        });
                    } else {
                        // Member not found - might be a weather monitor or not yet initialized
                        member_unsafe_states.push(false);
                        member_statuses.push(GroupMemberStatus {
                            id: member_id.clone(),
                            name: member_id.clone(),
                            is_safe: true,
                            error: Some("Monitor not found".to_string()),
                        });
                    }
                }

                let group_is_unsafe = group.logic.evaluate_unsafe(&member_unsafe_states);

                MonitorGroupStatus {
                    id: group.id.clone(),
                    name: group.name.clone(),
                    description: group.description.clone(),
                    logic: group.logic.clone(),
                    is_safe: !group_is_unsafe,
                    enabled: group.enabled,
                    member_statuses,
                    error: None,
                }
            })
            .collect()
    }

    /// Check if all configured monitors have received at least one update
    fn all_monitors_have_data(&self) -> bool {
        let all_statuses = self.get_all_statuses();
        !all_statuses.is_empty() && all_statuses.iter().all(|s| s.last_update.is_some())
    }

    /// Get structured safety comments about unsafe monitors
    pub fn get_safety_comments(&self) -> Option<crate::alpaca::models::SafetyComments> {
        use crate::alpaca::models::{MonitorComment, SafetyComments};

        let all_statuses = self.get_all_statuses();

        // Filter to only monitors that contribute to safety
        let safety_statuses: Vec<_> = all_statuses
            .iter()
            .filter(|s| s.include_in_safety)
            .collect();

        if safety_statuses.is_empty() {
            return None;
        }

        let mut unsafe_monitors = Vec::new();

        for status in safety_statuses {
            if let Some(error) = &status.error {
                unsafe_monitors.push(MonitorComment {
                    monitor: status.name.clone(),
                    reason: format!("Error - {}", error),
                    value: status.current_value,
                    threshold: status.threshold,
                });
            } else if !status.is_safe {
                unsafe_monitors.push(MonitorComment {
                    monitor: status.name.clone(),
                    reason: "Unsafe condition".to_string(),
                    value: status.current_value,
                    threshold: status.threshold,
                });
            }
        }

        if unsafe_monitors.is_empty() {
            None
        } else {
            Some(SafetyComments { unsafe_monitors })
        }
    }

    pub fn get_all_statuses(&self) -> Vec<MonitorStatus> {
        let mut statuses = Vec::new();
        statuses.extend(self.mqtt_manager.get_statuses());
        statuses.extend(self.alpaca_manager.get_statuses());
        statuses.extend(self.homeassistant_manager.get_statuses());
        statuses
    }

}

/// Record a good reading. The first reading, and any with no hold time, is committed at
/// once; later changes must last `hold_time_seconds` first.
pub(crate) fn apply_reading(
    s: &mut MonitorStatus,
    value: f64,
    is_safe: bool,
    measured_at: DateTime<Utc>,
    now: DateTime<Utc>,
) {
    let commit_now = s.hold_time_seconds == 0 || s.last_update.is_none() || is_safe == s.is_safe;
    s.current_value = Some(value);
    s.last_update = Some(measured_at);
    s.error = None;
    s.warning = None;
    if commit_now {
        s.is_safe = is_safe;
        s.pending_is_safe = None;
        s.pending_since = None;
    } else if s.pending_is_safe != Some(is_safe) {
        s.pending_is_safe = Some(is_safe);
        s.pending_since = Some(now);
    } else {
        commit_elapsed_hold(s, now);
    }
}

fn commit_elapsed_hold(s: &mut MonitorStatus, now: DateTime<Utc>) {
    if let (Some(pending), Some(since)) = (s.pending_is_safe, s.pending_since) {
        if now.signed_duration_since(since).num_seconds() >= s.hold_time_seconds as i64 {
            s.is_safe = pending;
            s.pending_is_safe = None;
            s.pending_since = None;
        }
    }
}

/// A monitor's status now: commits a change whose hold time has passed, and reports
/// UNSAFE when the last reading is older than the timeout (`timeout_seconds` > 0).
pub(crate) fn current_status(
    status: &parking_lot::RwLock<MonitorStatus>,
    timeout_seconds: i64,
    now: DateTime<Utc>,
) -> MonitorStatus {
    let mut s = {
        let mut s = status.write();
        commit_elapsed_hold(&mut s, now);
        s.clone()
    };
    match s.last_update {
        Some(last) if timeout_seconds > 0 => {
            let elapsed = now.signed_duration_since(last).num_seconds();
            if elapsed > timeout_seconds {
                s.is_safe = false;
                s.error = Some(timeout_error(elapsed, timeout_seconds, s.warning.as_deref()));
                s.warning = None;
            }
        }
        // Keep the reason when the first read failed (e.g. a rejected token)
        None if timeout_seconds >= 0 && s.error.is_none() => {
            s.error = Some("No data received yet".to_string());
        }
        _ => {}
    }
    s
}

/// Record a failed read: a lost connection, a failed poll or a payload that
/// can't be read. Wi-Fi sensors drop off for a few seconds now and then, so
/// while the last good reading is younger than `timeout_seconds` the monitor
/// keeps its committed state and shows the failure as a warning; `get_status`
/// turns it UNSAFE once the reading is older than the timeout. Before the first
/// reading, or with the timeout off (`timeout_seconds <= 0`), there is nothing
/// to hold and it is UNSAFE at once.
///
/// Returns true when the failure is being held (not yet unsafe).
pub(crate) fn record_read_failure(
    s: &mut MonitorStatus,
    error: String,
    timeout_seconds: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let within_timeout = timeout_seconds > 0
        && s.last_update
            .is_some_and(|last| now.signed_duration_since(last).num_seconds() <= timeout_seconds);
    if within_timeout {
        s.warning = Some(error);
        true
    } else {
        s.error = Some(error);
        s.is_safe = false;
        s.warning = None;
        false
    }
}

/// The error a monitor shows once its last reading is older than its timeout,
/// with the last read failure (if any) so the log says why data stopped.
pub(crate) fn timeout_error(elapsed_seconds: i64, timeout_seconds: i64, warning: Option<&str>) -> String {
    let mut error = format!(
        "Timeout: No data received for {} seconds (timeout: {}s)",
        elapsed_seconds, timeout_seconds
    );
    if let Some(warning) = warning {
        error.push_str(&format!("; last error: {}", warning));
    }
    error
}

#[cfg(test)]
mod read_failure_tests {
    use super::*;
    use chrono::{Duration, Utc};

    fn status(is_safe: bool, last_update: Option<chrono::DateTime<Utc>>) -> MonitorStatus {
        MonitorStatus {
            id: "m".into(),
            name: "m".into(),
            monitor_type: "MQTT".into(),
            is_safe,
            current_value: last_update.map(|_| 0.0),
            threshold: 0.0,
            last_update,
            error: None,
            raw_payload: None,
            enabled: true,
            hold_time_seconds: 60,
            pending_is_safe: None,
            pending_since: None,
            include_in_safety: true,
            warning: None,
        }
    }

    #[test]
    fn hold_time_delays_changes_but_not_the_first_reading() {
        let t0 = Utc::now();
        let at = |secs| t0 + Duration::seconds(secs);
        let lock = parking_lot::RwLock::new(status(false, None));

        apply_reading(&mut lock.write(), 13.0, true, t0, t0);
        assert!(current_status(&lock, 300, t0).is_safe);

        // Drops: held for 60 s, then committed
        apply_reading(&mut lock.write(), 11.0, false, at(10), at(10));
        let s = current_status(&lock, 300, at(69));
        assert!(s.is_safe && s.pending_is_safe == Some(false));
        assert!(!current_status(&lock, 300, at(70)).is_safe);

        // A dip shorter than the hold time never commits
        apply_reading(&mut lock.write(), 13.0, true, at(80), at(80));
        apply_reading(&mut lock.write(), 11.0, false, at(90), at(90));
        let s = current_status(&lock, 300, at(200));
        assert!(!s.is_safe && s.pending_is_safe.is_none());
    }

    #[test]
    fn brief_failure_keeps_safe_state() {
        let now = Utc::now();
        let mut s = status(true, Some(now - Duration::seconds(10)));
        assert!(record_read_failure(&mut s, "connection reset".into(), 300, now));
        assert!(s.is_safe);
        assert!(s.error.is_none());
        assert_eq!(s.warning.as_deref(), Some("connection reset"));
    }

    #[test]
    fn failure_after_timeout_is_unsafe() {
        let now = Utc::now();
        let mut s = status(true, Some(now - Duration::seconds(301)));
        assert!(!record_read_failure(&mut s, "connection reset".into(), 300, now));
        assert!(!s.is_safe);
        assert_eq!(s.error.as_deref(), Some("connection reset"));
    }

    #[test]
    fn failure_before_first_reading_is_unsafe() {
        let now = Utc::now();
        let mut s = status(false, None);
        assert!(!record_read_failure(&mut s, "refused".into(), 300, now));
        assert!(!s.is_safe);
        assert!(s.error.is_some());
    }

    #[test]
    fn failure_with_timeout_off_is_unsafe() {
        let now = Utc::now();
        for timeout in [0, -1] {
            let mut s = status(true, Some(now));
            assert!(!record_read_failure(&mut s, "refused".into(), timeout, now));
            assert!(!s.is_safe);
        }
    }

    #[test]
    fn timeout_error_names_last_failure() {
        assert_eq!(
            timeout_error(312, 300, Some("refused")),
            "Timeout: No data received for 312 seconds (timeout: 300s); last error: refused"
        );
        assert_eq!(timeout_error(312, 300, None), "Timeout: No data received for 312 seconds (timeout: 300s)");
    }
}
