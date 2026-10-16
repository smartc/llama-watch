//! UDP broadcast of the overall safe/unsafe state as a `SafetySensor` packet,
//! so the ROR controller uses the same debounced safety state as NINA.

use serde::Serialize;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::alpaca::safety_monitor::{overall_is_safe, SharedMonitorState};
use crate::config::models::{AppConfig, SafetyBroadcastConfig};
use crate::weather::WeatherMonitorManager;

/// How often the safety state is checked for changes
const CHECK_PERIOD: Duration = Duration::from_secs(1);
/// Extra packets sent after a state change, one per `CHECK_PERIOD`, in case
/// the first is lost on Wi-Fi
const CHANGE_REPEATS: u32 = 2;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SafetySensorPacket<'a> {
    serial_number: &'a str,
    device_type: &'static str,
    name: &'a str,
    is_safe: bool,
    amb_temp: Option<f64>, // Not sent: the packet carries safety state only
}

fn packet(serial_number: &str, name: &str, is_safe: bool) -> Vec<u8> {
    serde_json::to_vec(&SafetySensorPacket {
        serial_number,
        device_type: "SafetySensor",
        name,
        is_safe,
        amb_temp: None,
    })
    .expect("packet serializes")
}

/// Serial number for the packet: the MAC address as hex without colons. It
/// must not change across restarts, since the controller keys its settings on it.
fn serial_number() -> String {
    match mac_address::get_mac_address() {
        Ok(Some(mac)) => hex::encode_upper(mac.bytes()),
        _ => {
            warn!("No MAC address found; safety broadcast uses serial number 'LLAMAWATCH'");
            "LLAMAWATCH".to_string()
        }
    }
}

/// Decides when to send: immediately on a state change (plus a few repeats),
/// otherwise once per interval
#[derive(Debug, Default)]
struct Schedule {
    last_state: Option<bool>,
    last_sent: Option<Instant>,
    repeats_left: u32,
}

impl Schedule {
    /// Called once per `CHECK_PERIOD`. Checks run slightly early or late, so the
    /// interval is allowed half a period of slack rather than slipping a whole one.
    fn due(&mut self, now: Instant, is_safe: bool, interval: Duration) -> bool {
        let send = if self.last_state != Some(is_safe) {
            self.repeats_left = CHANGE_REPEATS;
            true
        } else if self.repeats_left > 0 {
            self.repeats_left -= 1;
            true
        } else {
            self.last_sent
                .map_or(true, |t| now.duration_since(t) + CHECK_PERIOD / 2 >= interval)
        };
        if send {
            self.last_state = Some(is_safe);
            self.last_sent = Some(now);
        }
        send
    }
}

pub struct SafetyBroadcaster {
    config: Arc<RwLock<AppConfig>>,
    monitor_state: SharedMonitorState,
    weather_monitors: Arc<RwLock<WeatherMonitorManager>>,
}

impl SafetyBroadcaster {
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        monitor_state: SharedMonitorState,
        weather_monitors: Arc<RwLock<WeatherMonitorManager>>,
    ) -> Self {
        Self { config, monitor_state, weather_monitors }
    }

    /// Run in the background. Settings are read from the shared config on every
    /// check, so changes made in the web UI apply without a restart.
    pub fn spawn(self) {
        tokio::spawn(async move { self.run().await });
    }

    async fn run(self) {
        let serial = serial_number();
        let mut schedule = Schedule::default();
        let mut socket: Option<(Ipv4Addr, UdpSocket)> = None;
        let mut active: Option<SafetyBroadcastConfig> = None;
        let mut last_error: Option<String> = None;

        let mut ticker = tokio::time::interval(CHECK_PERIOD);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;

            let settings = self.config.read().await.safety_broadcast.clone();
            if !settings.enabled {
                if active.take().is_some() {
                    info!("📡 Safety broadcast disabled");
                }
                socket = None;
                schedule = Schedule::default();
                continue;
            }
            // validate() guarantees both parse
            let (Ok(interface), Ok(address)) = (
                settings.interface.trim().parse::<Ipv4Addr>(),
                settings.broadcast_address.trim().parse::<Ipv4Addr>(),
            ) else {
                continue;
            };
            if active.as_ref() != Some(&settings) {
                info!(
                    "📡 Safety broadcast to {}:{} every {}s from {} (serial {})",
                    address, settings.port, settings.interval_seconds, interface, serial
                );
                active = Some(settings.clone());
            }

            if socket.as_ref().map(|(bound, _)| *bound) != Some(interface) {
                socket = match bind(interface).await {
                    Ok(s) => Some((interface, s)),
                    Err(e) => {
                        report_error(&mut last_error, format!("bind to {} failed: {}", interface, e));
                        continue;
                    }
                };
            }

            let is_safe = {
                let monitor_state = self.monitor_state.read().await;
                overall_is_safe(&monitor_state, &self.weather_monitors).await
            };
            let interval = Duration::from_secs(settings.interval_seconds);
            if !schedule.due(Instant::now(), is_safe, interval) {
                continue;
            }

            let Some((_, sock)) = socket.as_ref() else { continue };
            let target = SocketAddrV4::new(address, settings.port);
            match sock.send_to(&packet(&serial, &settings.name, is_safe), target).await {
                Ok(_) => {
                    if last_error.take().is_some() {
                        info!("📡 Safety broadcast sending again");
                    }
                }
                Err(e) => report_error(&mut last_error, format!("send to {} failed: {}", target, e)),
            }
        }
    }
}

async fn bind(interface: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let socket = UdpSocket::bind(SocketAddrV4::new(interface, 0)).await?;
    socket.set_broadcast(true)?;
    Ok(socket)
}

/// Log an error only when it differs from the last one, so a persistent
/// failure doesn't log every second
fn report_error(last_error: &mut Option<String>, error: String) {
    if last_error.as_deref() != Some(error.as_str()) {
        warn!("📡 Safety broadcast {}", error);
        *last_error = Some(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(30);

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn packet_matches_safety_sensor_format() {
        let value: serde_json::Value = serde_json::from_slice(&packet("AABBCCDDEEFF", "Llama-Watch", true)).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "serialNumber": "AABBCCDDEEFF",
                "deviceType": "SafetySensor",
                "name": "Llama-Watch",
                "isSafe": true,
                "ambTemp": null
            })
        );
    }

    #[test]
    fn sends_first_check_then_repeats_then_interval() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        let sent: Vec<u64> = (0..=65).filter(|&t| schedule.due(start + secs(t), false, INTERVAL)).collect();
        // Initial packet counts as a change: two repeats, then every 30 s
        assert_eq!(sent, vec![0, 1, 2, 32, 62]);
    }

    #[test]
    fn state_change_sends_immediately_with_repeats() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        for t in 0..=10 {
            schedule.due(start + secs(t), true, INTERVAL);
        }
        let sent: Vec<u64> = (11..=20).filter(|&t| schedule.due(start + secs(t), t < 15, INTERVAL)).collect();
        assert_eq!(sent, vec![15, 16, 17]);
    }

    #[test]
    fn early_check_does_not_slip_the_interval() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        for t in 0..=2 {
            schedule.due(start + secs(t), true, INTERVAL);
        }
        // A check a few microseconds short of the interval still sends
        assert!(schedule.due(start + secs(32) - Duration::from_micros(50), true, INTERVAL));
    }

    #[test]
    fn flapping_sends_every_change() {
        let start = Instant::now();
        let mut schedule = Schedule::default();
        let sent: Vec<u64> = (0..4).filter(|&t| schedule.due(start + secs(t), t % 2 == 0, INTERVAL)).collect();
        assert_eq!(sent, vec![0, 1, 2, 3]);
    }
}
