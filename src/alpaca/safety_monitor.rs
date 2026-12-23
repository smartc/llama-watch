use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Json, IntoResponse, Response},
};
use parking_lot::RwLock as SyncRwLock;
use std::sync::{atomic::{AtomicU32, Ordering}, Arc};
use tokio::sync::RwLock;

use super::models::{AlpacaForm, AlpacaResponse, ConnectedRequest, SafetyComments, QueryParams, ActionRequest, CommandRequest};
use crate::monitors::MonitorState;
use crate::weather::WeatherMonitorManager;

pub struct SafetyMonitor {
    pub connected: SyncRwLock<bool>,
    pub server_transaction_id: AtomicU32,
    pub device_name: String,
    pub location: String,
    pub description: String,
    pub driver_info: String,
    pub driver_version: String,
}

impl SafetyMonitor {
    pub fn new(device_name: String, location: String) -> Self {
        Self {
            connected: SyncRwLock::new(false), // Start disconnected per ASCOM standard
            server_transaction_id: AtomicU32::new(0),
            device_name,
            location,
            description: "LLAMA Safety Monitor - Monitors MQTT and ASCOM Alpaca endpoints".to_string(),
            driver_info: format!("LLAMA Safety Monitor Driver v{}", env!("CARGO_PKG_VERSION")),
            driver_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }

    fn next_transaction_id(&self) -> u32 {
        self.server_transaction_id.fetch_add(1, Ordering::SeqCst)
    }

    /// Check if device is connected (user toggled connection on)
    pub async fn is_connected(&self, _monitor_state: &SharedMonitorState) -> bool {
        *self.connected.read()
    }
}

pub type SafetyMonitorState = Arc<SafetyMonitor>;
pub type SharedMonitorState = Arc<RwLock<MonitorState>>;

// Handler state
pub struct AppState {
    pub safety_monitor: SafetyMonitorState,
    pub monitor_state: SharedMonitorState,
    pub weather_monitors: Arc<RwLock<WeatherMonitorManager>>,
}

pub type SharedAppState = Arc<AppState>;

/// Overall safety as reported by `IsSafe` while connected: all monitors safe
/// (with their hold times and timeouts applied) and all weather thresholds safe.
/// Either is enough on its own when nothing of the other kind counts toward safety;
/// with neither, safety can't be determined and it is UNSAFE.
/// The UDP safety broadcast uses this too, so NINA and the roof always agree.
pub async fn overall_is_safe(
    monitor_state: &MonitorState,
    weather_monitors: &RwLock<WeatherMonitorManager>,
) -> bool {
    combine(monitor_state.safety(), weather_monitors.read().await.is_safe().await)
}

fn combine(monitors: Option<bool>, weather: Option<bool>) -> bool {
    match (monitors, weather) {
        (None, None) => false,
        (monitors, weather) => monitors.unwrap_or(true) && weather.unwrap_or(true),
    }
}

// GET /api/v1/safetymonitor/{device}/issafe
pub async fn is_safe(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<bool>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    // If not connected, return false (not an error) per ASCOM standard
    if !state.safety_monitor.is_connected(&state.monitor_state).await {
        return Json(AlpacaResponse::success(
            false,
            params.client_transaction_i_d,
            server_id,
        )).into_response();
    }

    let monitor_state = state.monitor_state.read().await;
    let is_safe = overall_is_safe(&monitor_state, &state.weather_monitors).await;

    // If unsafe, say why in the Comments field: MQTT and Alpaca monitors first,
    // then each failing weather threshold
    if !is_safe {
        let mut unsafe_monitors = monitor_state.get_safety_comments()
            .map(|c| c.unsafe_monitors)
            .unwrap_or_default();
        unsafe_monitors.extend(state.weather_monitors.read().await.safety_comments().await);
        if !unsafe_monitors.is_empty() {
            return Json(AlpacaResponse::success_with_comments(
                is_safe,
                params.client_transaction_i_d,
                server_id,
                SafetyComments { unsafe_monitors },
            )).into_response();
        }
    }

    Json(AlpacaResponse::success(
        is_safe,
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/connected
pub async fn get_connected(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<bool>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    // Connected = user-enabled AND monitors are ready (configured + have data)
    let connected = state.safety_monitor.is_connected(&state.monitor_state).await;

    Json(AlpacaResponse::success(
        connected,
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// PUT /api/v1/safetymonitor/{device}/connected
pub async fn put_connected(
    Path(device): Path<u32>,
    State(state): State<SharedAppState>,
    AlpacaForm(request): AlpacaForm<ConnectedRequest>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<()>::error(
                request.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    *state.safety_monitor.connected.write() = request.connected;

    Json(AlpacaResponse::success(
        (),
        request.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/name
pub async fn get_name(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<String>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    Json(AlpacaResponse::success(
        state.safety_monitor.device_name.clone(),
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/description
pub async fn get_description(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<String>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    Json(AlpacaResponse::success(
        state.safety_monitor.description.clone(),
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/driverinfo
pub async fn get_driver_info(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<String>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    Json(AlpacaResponse::success(
        state.safety_monitor.driver_info.clone(),
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/driverversion
pub async fn get_driver_version(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<String>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    Json(AlpacaResponse::success(
        state.safety_monitor.driver_version.clone(),
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/interfaceversion
pub async fn get_interface_version(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<u32>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    Json(AlpacaResponse::success(
        1, // SafetyMonitor interface version 1
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// GET /api/v1/safetymonitor/{device}/supportedactions
pub async fn get_supported_actions(
    Path(device): Path<u32>,
    Query(params): Query<QueryParams>,
    State(state): State<SharedAppState>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<Vec<String>>::error(
                params.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    Json(AlpacaResponse::success(
        Vec::<String>::new(), // No custom actions supported
        params.client_transaction_i_d,
        server_id,
    )).into_response()
}

// PUT /api/v1/safetymonitor/{device}/action
pub async fn put_action(
    Path(device): Path<u32>,
    State(state): State<SharedAppState>,
    AlpacaForm(request): AlpacaForm<ActionRequest>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<String>::error(
                request.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    if !state.safety_monitor.is_connected(&state.monitor_state).await {
        return Json(AlpacaResponse::<String>::error(
            request.client_transaction_i_d,
            server_id,
            0x407,
            "Device not connected".to_string(),
        )).into_response();
    }

    // No custom actions are supported
    Json(AlpacaResponse::<String>::error(
        request.client_transaction_i_d,
        server_id,
        0x40C,
        format!("Action '{}' is not supported", request.action),
    )).into_response()
}

// PUT /api/v1/safetymonitor/{device}/commandblind
pub async fn put_command_blind(
    Path(device): Path<u32>,
    State(state): State<SharedAppState>,
    AlpacaForm(request): AlpacaForm<CommandRequest>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<()>::error(
                request.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    if !state.safety_monitor.is_connected(&state.monitor_state).await {
        return Json(AlpacaResponse::<()>::error(
            request.client_transaction_i_d,
            server_id,
            0x407,
            "Device not connected".to_string(),
        )).into_response();
    }

    // CommandBlind is not implemented
    Json(AlpacaResponse::<()>::error(
        request.client_transaction_i_d,
        server_id,
        0x40C,
        "CommandBlind is not implemented".to_string(),
    )).into_response()
}

// PUT /api/v1/safetymonitor/{device}/commandbool
pub async fn put_command_bool(
    Path(device): Path<u32>,
    State(state): State<SharedAppState>,
    AlpacaForm(request): AlpacaForm<CommandRequest>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<bool>::error(
                request.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    if !state.safety_monitor.is_connected(&state.monitor_state).await {
        return Json(AlpacaResponse::<bool>::error(
            request.client_transaction_i_d,
            server_id,
            0x407,
            "Device not connected".to_string(),
        )).into_response();
    }

    // CommandBool is not implemented
    Json(AlpacaResponse::<bool>::error(
        request.client_transaction_i_d,
        server_id,
        0x40C,
        "CommandBool is not implemented".to_string(),
    )).into_response()
}

// PUT /api/v1/safetymonitor/{device}/commandstring
pub async fn put_command_string(
    Path(device): Path<u32>,
    State(state): State<SharedAppState>,
    AlpacaForm(request): AlpacaForm<CommandRequest>,
) -> Response {
    let server_id = state.safety_monitor.next_transaction_id();

    if device != 0 {
        return (
            StatusCode::BAD_REQUEST,
            Json(AlpacaResponse::<String>::error(
                request.client_transaction_i_d,
                server_id,
                0x400,
                "Invalid device number".to_string(),
            )),
        ).into_response();
    }

    if !state.safety_monitor.is_connected(&state.monitor_state).await {
        return Json(AlpacaResponse::<String>::error(
            request.client_transaction_i_d,
            server_id,
            0x407,
            "Device not connected".to_string(),
        )).into_response();
    }

    // CommandString is not implemented
    Json(AlpacaResponse::<String>::error(
        request.client_transaction_i_d,
        server_id,
        0x40C,
        "CommandString is not implemented".to_string(),
    )).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::AppConfig;

    #[test]
    fn either_kind_can_decide_alone_but_nothing_is_unsafe() {
        assert!(!combine(None, None));
        assert!(combine(None, Some(true)));
        assert!(!combine(None, Some(false)));
        assert!(combine(Some(true), None));
        assert!(!combine(Some(false), None));
        assert!(combine(Some(true), Some(true)));
        assert!(!combine(Some(true), Some(false)));
        assert!(!combine(Some(false), Some(true)));
    }

    #[tokio::test]
    async fn monitors_that_could_not_start_still_count() {
        let monitor = |include_in_safety: bool| serde_json::from_value(serde_json::json!({
            "id": "m", "name": "M", "server_id": "missing", "topic": "t", "json_path": null,
            "threshold": 1.0, "operator": "lessthan", "safe_when_true": true, "timeout_seconds": 60,
            "include_in_safety": include_in_safety,
        })).unwrap();

        let mut state = MonitorState::new();
        assert_eq!(state.safety(), Some(false)); // config not read yet

        let mut config = AppConfig::new();
        state.initialize(&config).await.unwrap();
        assert_eq!(state.safety(), None);

        // Its server doesn't exist, so it never runs: UNSAFE rather than left to weather
        config.mqtt_monitors.insert("m".to_string(), monitor(true));
        state.reload(&config).await.unwrap();
        assert_eq!(state.safety(), Some(false));

        config.mqtt_monitors.insert("m".to_string(), monitor(false));
        state.reload(&config).await.unwrap();
        assert_eq!(state.safety(), None);
    }
}
