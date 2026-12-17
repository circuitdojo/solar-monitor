//! Minimal API router: health + WebSocket + RS485 helpers

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use axum::{http::StatusCode, response::Response};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use solar_monitor_core as core;
use tokio::sync::broadcast;

pub mod combined;
pub mod quick_charge;

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

// Unified API error type
#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::BadRequest(m)
            | ApiError::NotFound(m)
            | ApiError::Conflict(m)
            | ApiError::Internal(m) => f.write_str(m),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
        };
        let body = contracts::ErrorResponseDto {
            error: status.canonical_reason().unwrap_or("error").to_string(),
            details: message,
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
        (status, Json(body)).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

pub struct AppState {
    pub registry: Arc<core::ProtocolRegistry>,
    pub store: Arc<solar_monitor_storage::DataStore>,
    pub tasks: tokio::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    pub devices: tokio::sync::Mutex<HashMap<String, core::DeviceConfig>>, // in-memory device registry
    pub tx: broadcast::Sender<contracts::DeviceData>,
    /// Combined parallel-system readings (see [`combined`]); kept off `tx`
    /// so storage and notifications only ever see real devices.
    pub combined_tx: broadcast::Sender<contracts::DeviceData>,
    pub notifier: Arc<solar_monitor_notify::Notifier>,
    pub quick_charge: quick_charge::QuickChargeManager,
    pub started_at: chrono::DateTime<chrono::Utc>,
}

pub fn router(state: Arc<AppState>) -> Router {
    let app = Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/status", get(system_status))
        .route("/api/v1/ws", get(ws_upgrade))
        .route("/api/v1/system/serial-ports", get(list_serial_ports))
        .route("/api/v1/protocols", get(list_protocols))
        .route("/api/v1/protocols/discovery", post(discover_devices))
        .route("/api/v1/devices/test-params", post(test_params))
        .route("/api/v1/devices", get(list_devices).post(add_device))
        .route(
            "/api/v1/devices/{id}",
            get(get_device).put(update_device).delete(remove_device),
        )
        .route("/api/v1/devices/{id}/settings", get(get_device_settings))
        .route(
            "/api/v1/devices/{id}/settings/{key}",
            axum::routing::put(write_device_setting),
        )
        .route("/api/v1/quick-charge", get(list_quick_charge))
        .route(
            "/api/v1/devices/{id}/quick-charge",
            get(get_quick_charge)
                .post(start_quick_charge)
                .delete(stop_quick_charge),
        )
        .route("/api/v1/devices/{id}/data", get(get_device_data_range))
        .route(
            "/api/v1/devices/{id}/data/bounds",
            get(get_device_data_bounds),
        )
        .route(
            "/api/v1/devices/{id}/data/energy",
            get(get_device_energy_summary),
        )
        .route("/api/v1/devices/{id}/data/latest", get(get_latest_data))
        .route("/api/v1/devices/export", get(export_devices))
        .route("/api/v1/devices/import", post(import_devices))
        .route("/api/v1/data/dashboard", get(dashboard_data))
        .route("/api/v1/combined", get(combined_info))
        .route("/api/v1/combined/data", get(get_combined_data_range))
        .route("/api/v1/combined/bounds", get(get_combined_data_bounds))
        .route("/api/v1/combined/energy", get(get_combined_energy_summary))
        .route(
            "/api/v1/notifications/channels",
            get(list_notification_channels).post(upsert_notification_channel),
        )
        .route(
            "/api/v1/notifications/channels/test",
            post(test_notification_channel),
        )
        .route(
            "/api/v1/notifications/channels/{id}",
            axum::routing::delete(delete_notification_channel),
        )
        .route(
            "/api/v1/notifications/rules",
            get(list_notification_rules).post(upsert_notification_rule),
        )
        .route(
            "/api/v1/notifications/rules/{id}",
            axum::routing::delete(delete_notification_rule),
        )
        .route("/api/v1/notifications/log", get(notification_log))
        .with_state(state.clone());

    #[cfg(feature = "embed-frontend")]
    {
        app.merge(frontend_embed_router())
    }
    #[cfg(not(feature = "embed-frontend"))]
    {
        app.merge(frontend_fs_router())
    }
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "healthy",
        version: solar_monitor_core::version(),
    })
}

async fn ws_upgrade(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_ws(state, socket))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WsEnvelope<T> {
    message_type: &'static str,
    timestamp: String,
    data: T,
}

async fn handle_ws(state: Arc<AppState>, mut socket: WebSocket) {
    let mut rx = state.tx.subscribe();
    let mut combined_rx = state.combined_tx.subscribe();
    // Basic loop: forward device data to client as JSON
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(data) => {
                        let env = WsEnvelope { message_type: "device_data", timestamp: Utc::now().to_rfc3339(), data };
                        if let Ok(text) = serde_json::to_string(&env)
                            && socket.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                    Err(_) => break,
                }
            }
            msg = combined_rx.recv() => {
                match msg {
                    Ok(data) => {
                        let env = WsEnvelope { message_type: "combined_data", timestamp: Utc::now().to_rfc3339(), data };
                        if let Ok(text) = serde_json::to_string(&env)
                            && socket.send(Message::Text(text.into())).await.is_err() { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                // heartbeat
                if socket.send(Message::Text("{\"messageType\":\"heartbeat\"}".into())).await.is_err() { break; }
            }
        }
    }
}

async fn list_serial_ports() -> Json<Vec<String>> {
    Json(solar_monitor_protocols::transport::ports::list_port_specs())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveryRequest {
    serial_ports: Vec<String>,
    timeout_seconds: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredDeviceDto {
    id: String,
    name: String,
    device_type: contracts::DeviceType,
    protocol: String,
    connection_params: std::collections::HashMap<String, String>,
}

async fn discover_devices(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(req): Json<DiscoveryRequest>,
) -> ApiResult<Json<Vec<DiscoveredDeviceDto>>> {
    let scan = core::ScanConfig {
        serial_ports: req.serial_ports,
        timeout_seconds: req.timeout_seconds.unwrap_or(3),
    };

    let mut found = Vec::new();
    for proto in state.registry.protocols() {
        let devices = match proto.discover_devices(&scan).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("discovery via {} failed: {}", proto.protocol_name(), e);
                continue;
            }
        };
        for d in devices {
            found.push(DiscoveredDeviceDto {
                id: d.id,
                name: d.name,
                device_type: d.device_type,
                protocol: d.protocol,
                connection_params: d.connection_params,
            });
        }
    }

    Ok(Json(found))
}

async fn list_devices(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::DeviceListItemDto>>> {
    // Read from persistent storage
    let configs = state
        .store
        .list_device_configs()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    // Snapshot of active tasks for isPolling
    let tasks = state.tasks.lock().await;
    let list = configs
        .into_iter()
        .map(|c| {
            let is_polling = tasks.contains_key(&c.id);
            let supports_settings = state
                .registry
                .get_protocol(&c.protocol)
                .map(|p| p.metadata().capabilities.supports_settings)
                .unwrap_or(false);
            contracts::DeviceListItemDto {
                id: c.id,
                name: c.name,
                device_type: c.device_type,
                protocol_name: c.protocol,
                enabled: c.enabled,
                poll_interval_seconds: c.poll_interval_seconds,
                connection_params: c.connection_params,
                is_polling,
                supports_settings,
            }
        })
        .collect();

    Ok(Json(list))
}

async fn add_device(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(req): Json<contracts::AddDeviceRequestDto>,
) -> ApiResult<Json<serde_json::Value>> {
    // Server-minted id: clients never choose it, so a create can't collide
    // with (and silently overwrite) an existing device.
    let id = uuid::Uuid::new_v4().to_string();
    let cfg = core::DeviceConfig {
        id: id.clone(),
        name: req.name.clone(),
        device_type: req.device_type,
        protocol: req.protocol_name.clone(),
        connection_params: req.connection_params.clone(),
        enabled: req.enabled,
        poll_interval_seconds: req.poll_interval_seconds,
    };

    // Persist device (disabled devices are stored too — they just don't poll)
    state
        .store
        .upsert_device_config(&cfg)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    // Save to in-memory map
    {
        let mut devices = state.devices.lock().await;
        devices.insert(id.clone(), cfg.clone());
    }

    // Spawn polling task
    if cfg.enabled {
        start_polling(state.clone(), cfg)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }

    Ok(Json(serde_json::json!({ "status": "ok", "id": id })))
}

async fn get_latest_data(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<Option<contracts::DeviceData>>> {
    let data = state
        .store
        .get_latest_device_data(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(data))
}

pub async fn start_polling(state: Arc<AppState>, cfg: core::DeviceConfig) -> anyhow::Result<()> {
    // Avoid duplicate tasks
    {
        let tasks = state.tasks.lock().await;
        if tasks.contains_key(&cfg.id) {
            return Ok(());
        }
    }

    let proto = state
        .registry
        .get_protocol(&cfg.protocol)
        .ok_or_else(|| anyhow::anyhow!("unknown protocol '{}'", cfg.protocol))?;

    // Connect before spawning, to validate params
    let mut conn = proto.connect(&cfg).await?;
    let id = cfg.id.clone();
    let poll_every = cfg.poll_interval_seconds.max(5);
    let store = state.store.clone();
    let tx = state.tx.clone();
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(poll_every as u64));
        loop {
            interval.tick().await;
            match conn.read_data().await {
                Ok(data) => {
                    let _ = store.store_device_data(&data).await;
                    let _ = tx.send(data);
                }
                Err(e) => {
                    tracing::warn!("poll {} failed: {}", id, e);
                }
            }
        }
    });

    let mut tasks = state.tasks.lock().await;
    tasks.insert(cfg.id.clone(), handle);
    Ok(())
}

async fn remove_device(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    // Stop task if running
    if let Some(handle) = state.tasks.lock().await.remove(&id) {
        handle.abort();
    }
    // Remove from in-memory registry
    state.devices.lock().await.remove(&id);
    let _ = state.store.delete_quick_charge_session(&id).await;
    let _ = state.store.delete_device_config(&id).await;
    Ok(Json(serde_json::json!({"status": "removed", "id": id })))
}

async fn test_params(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(req): Json<contracts::TestConnectionParamsDto>,
) -> ApiResult<Json<contracts::TestConnectionResponseDto>> {
    // Build a transient DeviceConfig
    let cfg = core::DeviceConfig {
        id: format!("test-{}", req.protocol_name),
        name: "test".to_string(),
        device_type: req.device_type,
        protocol: req.protocol_name,
        connection_params: req.connection_params,
        enabled: false,
        poll_interval_seconds: 30,
    };
    let resp = match state
        .registry
        .get_protocol(&cfg.protocol)
        .ok_or_else(|| anyhow::anyhow!("unsupported protocol"))
    {
        Ok(p) => match p.connect(&cfg).await {
            Ok(_) => contracts::TestConnectionResponseDto {
                ok: true,
                message: None,
            },
            Err(e) => contracts::TestConnectionResponseDto {
                ok: false,
                message: Some(e.to_string()),
            },
        },
        Err(e) => contracts::TestConnectionResponseDto {
            ok: false,
            message: Some(e.to_string()),
        },
    };
    Ok(Json(resp))
}

// ----- New endpoints per spec -----

async fn system_status(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<contracts::SystemStatusDto>> {
    let uptime = chrono::Utc::now() - state.started_at;

    // Locks for counts and estimated data rate
    let devices = state.devices.lock().await;
    let active_devices = devices.len() as u32;
    let estimated_rate: f64 = devices
        .values()
        .filter(|c| c.enabled && c.poll_interval_seconds > 0)
        .map(|c| 1.0f64 / (c.poll_interval_seconds as f64))
        .sum();
    drop(devices);

    let active_connections = state.tasks.lock().await.len() as u32;
    let active_clients = state.tx.receiver_count() as u32;

    // System metrics via sysinfo
    let mut sys = sysinfo::System::new_all();
    sys.refresh_memory();
    sys.refresh_cpu_all();

    // Memory percent
    let total_mem = sys.total_memory() as f64; // in KiB
    let used_mem = sys.used_memory() as f64; // in KiB
    let mem_percent = if total_mem > 0.0 {
        (used_mem / total_mem) * 100.0
    } else {
        0.0
    };

    // CPU percent
    let cpu_percent = sys.global_cpu_usage() as f64; // 0..100

    // Disk usage (sum of all disks)
    let mut total_space: u128 = 0;
    let mut avail_space: u128 = 0;
    let mut disks = sysinfo::Disks::new_with_refreshed_list();
    for d in disks.iter_mut() {
        d.refresh();
        total_space += d.total_space() as u128;
        avail_space += d.available_space() as u128;
    }
    let used_space = total_space.saturating_sub(avail_space);
    let used_mb = (used_space as f64) / (1024.0 * 1024.0);
    let total_mb = (total_space as f64) / (1024.0 * 1024.0);
    let disk_percent = if total_mb > 0.0 {
        (used_mb / total_mb) * 100.0
    } else {
        0.0
    };

    let status = contracts::SystemStatusDto {
        uptime_seconds: uptime.num_seconds() as u64,
        version: solar_monitor_core::version().to_string(),
        active_devices,
        active_connections,
        active_clients,
        data_points_per_second: estimated_rate,
        memory_usage: contracts::ResourceUsageDto {
            current: mem_percent,
            peak: 0.0,
            average: 0.0,
            unit: "percent".into(),
        },
        cpu_usage: contracts::ResourceUsageDto {
            current: cpu_percent,
            peak: 0.0,
            average: 0.0,
            unit: "percent".into(),
        },
        storage_usage: contracts::StorageUsageDto {
            used_mb,
            total_mb,
            percent: disk_percent,
        },
    };
    Ok(Json(status))
}

async fn list_protocols(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::ProtocolInfoDto>>> {
    let protos = state
        .registry
        .list_protocols()
        .into_iter()
        .map(|m| contracts::ProtocolInfoDto {
            protocol_name: m.protocol_name.to_string(),
            name: m.name.to_string(),
            version: m.version.to_string(),
            description: m.description.to_string(),
            supported_device_types: m.supported_device_types.to_vec(),
            capabilities: contracts::ProtocolCapabilitiesDto {
                supports_discovery: m.capabilities.supports_discovery,
                supports_settings: m.capabilities.supports_settings,
                supports_real_time: m.capabilities.supports_real_time,
                max_concurrent_connections: m.capabilities.max_concurrent_connections,
            },
        })
        .collect::<Vec<_>>();
    Ok(Json(protos))
}

async fn get_device(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<contracts::DeviceConfigDto>> {
    let cfg = state
        .store
        .get_device_config(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("device not found".to_string()))?;
    Ok(Json(to_dto(&cfg)))
}

async fn update_device(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(req): Json<contracts::AddDeviceRequestDto>,
) -> ApiResult<Json<serde_json::Value>> {
    // Update-only: creating happens via POST with a server-minted id.
    state
        .store
        .get_device_config(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("device not found".into()))?;
    let cfg = core::DeviceConfig {
        id: id.clone(),
        name: req.name.clone(),
        device_type: req.device_type,
        protocol: req.protocol_name.clone(),
        connection_params: req.connection_params.clone(),
        enabled: req.enabled,
        poll_interval_seconds: req.poll_interval_seconds,
    };
    state
        .store
        .upsert_device_config(&cfg)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    // Replace in-memory config
    state
        .devices
        .lock()
        .await
        .insert(cfg.id.clone(), cfg.clone());

    // Stop any running task so the new interval/params take effect, then
    // restart if enabled (start_polling no-ops when a task already exists).
    if let Some(h) = state.tasks.lock().await.remove(&cfg.id) {
        h.abort();
    }
    if cfg.enabled {
        start_polling(state.clone(), cfg)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
    }
    Ok(Json(serde_json::json!({"status":"updated","id": id })))
}

/// Resolve a device's settings access via its protocol, or fail with a
/// client error if the device/protocol is unknown or has no settings.
async fn device_settings_access(
    state: &AppState,
    id: &str,
) -> Result<Box<dyn core::SettingsAccess>, ApiError> {
    let cfg = state
        .store
        .get_device_config(id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("device not found".into()))?;
    let proto = state
        .registry
        .get_protocol(&cfg.protocol)
        .ok_or_else(|| ApiError::BadRequest(format!("unknown protocol '{}'", cfg.protocol)))?;
    proto
        .settings(&cfg)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "settings not supported for protocol '{}'",
                cfg.protocol
            ))
        })
}

async fn get_device_settings(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<Vec<contracts::DeviceSettingDto>>> {
    let access = device_settings_access(&state, &id).await?;
    let settings = access
        .read_settings()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(settings))
}

async fn write_device_setting(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path((id, key)): axum::extract::Path<(String, String)>,
    Json(req): Json<contracts::WriteSettingRequestDto>,
) -> ApiResult<Json<contracts::DeviceSettingDto>> {
    let access = device_settings_access(&state, &id).await?;
    let setting = access
        .write_setting(&key, &req.value)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(Json(setting))
}

async fn list_quick_charge(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::QuickChargeStatusDto>>> {
    let sessions = state
        .store
        .list_quick_charge_sessions()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(
        sessions
            .into_iter()
            .map(quick_charge::session_to_dto)
            .collect(),
    ))
}

async fn get_quick_charge(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<contracts::QuickChargeStatusDto>> {
    state
        .store
        .get_device_config(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("device not found".into()))?;
    let dto = state
        .store
        .get_quick_charge_session(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .map(quick_charge::session_to_dto)
        .unwrap_or_else(|| quick_charge::inactive_dto(id));
    Ok(Json(dto))
}

async fn start_quick_charge(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    body: Option<Json<contracts::StartQuickChargeRequestDto>>,
) -> ApiResult<Json<contracts::QuickChargeStatusDto>> {
    let duration = body.and_then(|Json(b)| b.duration_minutes);
    let status = quick_charge::start(&state, &id, duration).await?;
    Ok(Json(status))
}

async fn stop_quick_charge(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<contracts::QuickChargeStatusDto>> {
    let status = quick_charge::stop(&state, &id).await?;
    Ok(Json(status))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RangeQuery {
    start: Option<String>,
    end: Option<String>,
    limit: Option<u32>,
    bucket_seconds: Option<u32>,
}

/// `[start, end]` from a range query; defaults to the last hour.
fn parse_range(
    q: &RangeQuery,
) -> ApiResult<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)> {
    let end = q
        .end
        .as_deref()
        .map(|s| chrono::DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&chrono::Utc)))
        .transpose()
        .map_err(|_| ApiError::BadRequest("invalid end timestamp".into()))?
        .unwrap_or_else(chrono::Utc::now);
    let start = q
        .start
        .as_deref()
        .map(|s| chrono::DateTime::parse_from_rfc3339(s).map(|d| d.with_timezone(&chrono::Utc)))
        .transpose()
        .map_err(|_| ApiError::BadRequest("invalid start timestamp".into()))?
        .unwrap_or_else(|| end - chrono::Duration::hours(1));
    if start > end {
        return Err(ApiError::BadRequest("start must not be after end".into()));
    }
    Ok((start, end))
}

async fn get_device_data_range(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<RangeQuery>,
) -> ApiResult<Json<Vec<contracts::DeviceData>>> {
    let (start, end) = parse_range(&q)?;
    let data = state
        .store
        .get_device_data_range_bucketed(&id, start, end, q.limit, q.bucket_seconds)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(data))
}

async fn get_device_data_bounds(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<contracts::DataBoundsDto>> {
    let (earliest, latest) = state
        .store
        .get_device_data_bounds(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(contracts::DataBoundsDto { earliest, latest }))
}

async fn get_device_energy_summary(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<RangeQuery>,
) -> ApiResult<Json<contracts::EnergySummaryDto>> {
    let (start, end) = parse_range(&q)?;
    let summary = state
        .store
        .get_device_energy_summary(&id, start, end)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(summary))
}

async fn combined_info(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> Json<contracts::CombinedInfoDto> {
    let resolved = combined::resolve(&*state.devices.lock().await, &state.registry);
    Json(match resolved {
        Ok(sys) => {
            let mut member_ids: Vec<String> = sys.poll_secs.into_keys().collect();
            member_ids.sort();
            contracts::CombinedInfoDto {
                available: true,
                member_ids,
                reason: None,
            }
        }
        Err(reason) => contracts::CombinedInfoDto {
            available: false,
            member_ids: Vec::new(),
            reason: Some(reason),
        },
    })
}

/// Combined history: each member's stored range, merged in time order and
/// run through the same accumulator as the live stream.
async fn get_combined_data_range(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<RangeQuery>,
) -> ApiResult<Json<Vec<contracts::DeviceData>>> {
    let (start, end) = parse_range(&q)?;
    let sys = combined::resolve(&*state.devices.lock().await, &state.registry)
        .map_err(ApiError::BadRequest)?;
    let mut rows = Vec::new();
    for id in sys.poll_secs.keys() {
        rows.extend(
            state
                .store
                .get_device_data_range_bucketed(id, start, end, q.limit, q.bucket_seconds)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?,
        );
    }
    rows.sort_by_key(|d| d.timestamp);
    let mut acc = combined::CombinedAccumulator::default();
    let out: Vec<_> = rows.into_iter().filter_map(|d| acc.push(d, &sys)).collect();
    Ok(Json(out))
}

async fn get_combined_data_bounds(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<contracts::DataBoundsDto>> {
    let sys = combined::resolve(&*state.devices.lock().await, &state.registry)
        .map_err(ApiError::BadRequest)?;
    // Combined readings exist only where all members have overlapping data:
    // earliest overlap is max(member earliest), latest is min(member latest).
    let mut earliest: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut latest: Option<chrono::DateTime<chrono::Utc>> = None;
    for id in sys.poll_secs.keys() {
        let (lo, hi) = state
            .store
            .get_device_data_bounds(id)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        let (Some(lo), Some(hi)) = (lo, hi) else {
            return Ok(Json(contracts::DataBoundsDto {
                earliest: None,
                latest: None,
            }));
        };
        earliest = Some(earliest.map_or(lo, |cur| cur.max(lo)));
        latest = Some(latest.map_or(hi, |cur| cur.min(hi)));
    }
    if let (Some(e), Some(l)) = (earliest, latest)
        && e > l
    {
        return Ok(Json(contracts::DataBoundsDto {
            earliest: None,
            latest: None,
        }));
    }
    Ok(Json(contracts::DataBoundsDto { earliest, latest }))
}

async fn get_combined_energy_summary(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<RangeQuery>,
) -> ApiResult<Json<contracts::EnergySummaryDto>> {
    let (start, end) = parse_range(&q)?;
    let sys = combined::resolve(&*state.devices.lock().await, &state.registry)
        .map_err(ApiError::BadRequest)?;
    let mut sum = contracts::EnergySummaryDto::default();
    let mut gen_sum: Option<f64> = None;
    for id in sys.poll_secs.keys() {
        let part = state
            .store
            .get_device_energy_summary(id, start, end)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        if !part.has_data {
            return Ok(Json(contracts::EnergySummaryDto::default()));
        }
        sum.solar_kwh += part.solar_kwh;
        sum.load_kwh += part.load_kwh;
        sum.charged_kwh += part.charged_kwh;
        sum.discharged_kwh += part.discharged_kwh;
        sum.imported_kwh += part.imported_kwh;
        sum.exported_kwh += part.exported_kwh;
        if let Some(g) = part.generator_kwh {
            gen_sum = Some(gen_sum.unwrap_or(0.0) + g);
        }
    }
    let round = |v: f64| (v * 1000.0).round() / 1000.0;
    sum.solar_kwh = round(sum.solar_kwh);
    sum.load_kwh = round(sum.load_kwh);
    sum.charged_kwh = round(sum.charged_kwh);
    sum.discharged_kwh = round(sum.discharged_kwh);
    sum.imported_kwh = round(sum.imported_kwh);
    sum.exported_kwh = round(sum.exported_kwh);
    sum.generator_kwh = gen_sum.map(round);
    sum.has_data = true;
    Ok(Json(sum))
}

async fn dashboard_data(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::DeviceData>>> {
    let configs = state
        .store
        .list_device_configs()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let mut out = Vec::new();
    for cfg in configs {
        if let Ok(Some(d)) = state.store.get_latest_device_data(&cfg.id).await {
            out.push(d);
        }
    }
    Ok(Json(out))
}

async fn export_devices(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::DeviceConfigDto>>> {
    let configs = state
        .store
        .list_device_configs()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(configs.into_iter().map(|c| to_dto(&c)).collect()))
}

async fn import_devices(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(devs): Json<Vec<contracts::DeviceConfigDto>>,
) -> ApiResult<Json<serde_json::Value>> {
    let mut imported = 0u32;
    for d in devs {
        let cfg = core::DeviceConfig {
            id: d.id.clone(),
            name: d.name.clone(),
            device_type: d.device_type,
            protocol: d.protocol_name.clone(),
            connection_params: d.connection_params.clone(),
            enabled: d.enabled,
            poll_interval_seconds: d.poll_interval_seconds,
        };
        state
            .store
            .upsert_device_config(&cfg)
            .await
            .map_err(|e| ApiError::Internal(e.to_string()))?;
        state
            .devices
            .lock()
            .await
            .insert(cfg.id.clone(), cfg.clone());
        if cfg.enabled {
            let _ = start_polling(state.clone(), cfg).await;
        }
        imported += 1;
    }
    Ok(Json(
        serde_json::json!({"status":"ok","imported": imported}),
    ))
}

fn to_dto(c: &core::DeviceConfig) -> contracts::DeviceConfigDto {
    contracts::DeviceConfigDto {
        id: c.id.clone(),
        name: c.name.clone(),
        device_type: c.device_type.clone(),
        protocol_name: c.protocol.clone(),
        enabled: c.enabled,
        poll_interval_seconds: c.poll_interval_seconds,
        connection_params: c.connection_params.clone(),
    }
}

// ----- Notifications -----

async fn list_notification_channels(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::NotificationChannelDto>>> {
    let channels = state
        .store
        .list_notification_channels()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(channels))
}

async fn upsert_notification_channel(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(ch): Json<contracts::NotificationChannelDto>,
) -> ApiResult<Json<serde_json::Value>> {
    if ch.id.is_empty() {
        return Err(ApiError::BadRequest("id must not be empty".into()));
    }
    state
        .store
        .upsert_notification_channel(&ch)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    state
        .notifier
        .reload()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(serde_json::json!({"status": "ok", "id": ch.id})))
}

async fn delete_notification_channel(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    state
        .store
        .delete_notification_channel(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    state
        .notifier
        .reload()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(serde_json::json!({"status": "removed", "id": id})))
}

/// Test a channel as configured in the request body (it need not be saved).
async fn test_notification_channel(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(ch): Json<contracts::NotificationChannelDto>,
) -> ApiResult<Json<contracts::TestConnectionResponseDto>> {
    let resp = match state.notifier.send_test(&ch).await {
        Ok(()) => contracts::TestConnectionResponseDto {
            ok: true,
            message: None,
        },
        Err(e) => contracts::TestConnectionResponseDto {
            ok: false,
            message: Some(e.to_string()),
        },
    };
    Ok(Json(resp))
}

async fn list_notification_rules(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> ApiResult<Json<Vec<contracts::NotificationRuleDto>>> {
    let rules = state
        .store
        .list_notification_rules()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(rules))
}

async fn upsert_notification_rule(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    Json(rule): Json<contracts::NotificationRuleDto>,
) -> ApiResult<Json<serde_json::Value>> {
    if rule.id.is_empty() {
        return Err(ApiError::BadRequest("id must not be empty".into()));
    }
    state
        .store
        .upsert_notification_rule(&rule)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    state
        .notifier
        .reload()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(serde_json::json!({"status": "ok", "id": rule.id})))
}

async fn delete_notification_rule(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    state
        .store
        .delete_notification_rule(&id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    state
        .notifier
        .reload()
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(serde_json::json!({"status": "removed", "id": id})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LogQuery {
    limit: Option<u32>,
}

async fn notification_log(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    axum::extract::Query(q): axum::extract::Query<LogQuery>,
) -> ApiResult<Json<Vec<contracts::NotificationLogEntryDto>>> {
    let entries = state
        .store
        .list_notification_log(q.limit.unwrap_or(100))
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    Ok(Json(entries))
}

#[cfg(feature = "embed-frontend")]
fn frontend_embed_router() -> Router {
    use axum::extract::Path;
    use rust_embed::RustEmbed;

    #[derive(RustEmbed)]
    #[folder = "../web/dist/"]
    struct WebAssets;

    fn serve(file_path: &str) -> Option<Response> {
        let content = WebAssets::get(file_path)?;
        let mime = mime_guess::from_path(file_path).first_or_octet_stream();
        Some(
            (
                axum::http::StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, mime.as_ref())],
                axum::body::Body::from(content.data),
            )
                .into_response(),
        )
    }

    async fn asset(Path(path): Path<String>) -> Response {
        let file_path = if path.is_empty() {
            "index.html"
        } else {
            path.as_str()
        };
        serve(file_path)
            .or_else(|| serve("index.html"))
            .unwrap_or_else(|| axum::http::StatusCode::NOT_FOUND.into_response())
    }

    Router::new()
        .route("/", get(|| async { asset(Path(String::new())).await }))
        .route("/{*path}", get(asset))
}

#[cfg(not(feature = "embed-frontend"))]
fn frontend_fs_router() -> Router {
    use tower_http::services::{ServeDir, ServeFile};
    let dist = concat!(env!("CARGO_MANIFEST_DIR"), "/../web/dist");
    // SPA fallback: deep links like /devices must serve index.html,
    // matching the embed-frontend router's behavior
    let service =
        ServeDir::new(dist).not_found_service(ServeFile::new(format!("{}/index.html", dist)));
    Router::new().fallback_service(service)
}

// Minimal OpenAPI document served as JSON when feature enabled
#[cfg(feature = "openapi")]
async fn openapi_json() -> Json<serde_json::Value> {
    let doc = serde_json::json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Solar Monitor API",
            "version": solar_monitor_core::version(),
            "description": "OpenAPI description for Solar Monitor endpoints"
        },
        "servers": [{ "url": "/" }],
        "paths": {
            "/api/v1/health": {"get": {"summary": "Health", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/status": {"get": {"summary": "System status", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/ws": {"get": {"summary": "WebSocket", "responses": {"101": {"description": "Switching Protocols"}}}},
            "/api/v1/system/serial-ports": {"get": {"summary": "List serial ports", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/protocols": {"get": {"summary": "List protocols", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/protocols/discovery": {"post": {"summary": "Discover devices", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/devices": {
                "get": {"summary": "List devices", "responses": {"200": {"description": "OK"}}},
                "post": {"summary": "Add device", "responses": {"200": {"description": "OK"}}}
            },
            "/api/v1/devices/{id}": {
                "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
                "get": {"summary": "Get device", "responses": {"200": {"description": "OK"}, "404": {"description": "Not Found"}}},
                "put": {"summary": "Update device", "responses": {"200": {"description": "OK"}}},
                "delete": {"summary": "Remove device", "responses": {"200": {"description": "OK"}}}
            },
            "/api/v1/devices/{id}/settings": {
                "get": {"summary": "Read device settings", "responses": {"200": {"description": "OK"}, "4XX": {"description": "Error"}}}
            },
            "/api/v1/devices/{id}/settings/{key}": {
                "put": {"summary": "Write device setting", "responses": {"200": {"description": "OK"}, "4XX": {"description": "Error"}}}
            },
            "/api/v1/devices/{id}/data": {
                "get": {"summary": "Device data range", "responses": {"200": {"description": "OK"}}}
            },
            "/api/v1/devices/{id}/data/latest": {
                "get": {"summary": "Latest device data", "responses": {"200": {"description": "OK"}}}
            },
            "/api/v1/devices/export": {"get": {"summary": "Export devices", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/devices/import": {"post": {"summary": "Import devices", "responses": {"200": {"description": "OK"}}}},
            "/api/v1/data/dashboard": {"get": {"summary": "Dashboard summary", "responses": {"200": {"description": "OK"}}}}
        }
    });
    Json(doc)
}

#[cfg(feature = "openapi")]
pub fn router_with_openapi(state: Arc<AppState>) -> Router {
    router(state).route("/openapi.json", get(openapi_json))
}
