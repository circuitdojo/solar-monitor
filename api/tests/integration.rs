use axum::{Router, http::Request};
use http_body_util::BodyExt;
use tower::ServiceExt; // for `oneshot` // for `collect`

use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use contracts as dto;
use serde_json::json;
use solar_monitor_api as api;
use solar_monitor_core as core;
use std::sync::Arc;

async fn test_state(_db_path: &str) -> Arc<api::AppState> {
    let registry = Arc::new(solar_monitor_protocols::create_registry());
    let store = Arc::new(
        solar_monitor_storage::DataStore::new(":memory:")
            .await
            .unwrap(),
    );
    let (tx, _rx) = tokio::sync::broadcast::channel::<contracts::DeviceData>(16);
    let notifier = solar_monitor_notify::Notifier::new(store.clone())
        .await
        .unwrap();
    Arc::new(api::AppState {
        registry,
        store,
        tasks: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        devices: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        tx,
        combined_tx: tokio::sync::broadcast::channel(16).0,
        notifier,
        quick_charge: api::quick_charge::QuickChargeManager::new(),
        started_at: chrono::Utc::now(),
    })
}

async fn test_app(db_path: &str) -> Router {
    let state = test_state(db_path).await;
    api::router(state)
}

async fn test_state_with_mock() -> Arc<api::AppState> {
    // Build a registry with a mock protocol that does not require serial ports
    struct MockProto;
    struct MockConn {
        n: u64,
    }
    #[async_trait]
    impl core::DeviceProtocol for MockProto {
        fn protocol_name(&self) -> &'static str {
            "mock-proto"
        }
        fn metadata(&self) -> core::ProtocolMetadata {
            core::ProtocolMetadata {
                protocol_name: "mock-proto",
                name: "Mock",
                version: "0.0.1",
                description: "Test mock",
                supported_device_types: &[dto::DeviceType::SolarInverter],
                capabilities: core::ProtocolCapabilities {
                    supports_discovery: false,
                    supports_settings: false,
                    supports_real_time: true,
                    max_concurrent_connections: Some(10),
                },
            }
        }
        fn supported_device_types(&self) -> Vec<dto::DeviceType> {
            vec![dto::DeviceType::SolarInverter]
        }
        async fn discover_devices(
            &self,
            _scan: &core::ScanConfig,
        ) -> anyhow::Result<Vec<core::DiscoveredDevice>> {
            Ok(vec![])
        }
        async fn connect(
            &self,
            _config: &core::DeviceConfig,
        ) -> anyhow::Result<Box<dyn core::DeviceConnection>> {
            Ok(Box::new(MockConn { n: 0 }))
        }
        async fn settings(
            &self,
            _config: &core::DeviceConfig,
        ) -> anyhow::Result<Option<Box<dyn core::SettingsAccess>>> {
            Ok(None)
        }
    }
    #[async_trait]
    impl core::DeviceConnection for MockConn {
        async fn read_data(&mut self) -> anyhow::Result<dto::DeviceData> {
            self.n += 1;
            Ok(dto::DeviceData {
                device_id: "devX".into(),
                timestamp: chrono::Utc::now(),
                device_type: dto::DeviceType::SolarInverter,
                metrics: dto::DeviceMetrics::default(),
                status: dto::DeviceStatus {
                    is_connected: true,
                    last_seen: chrono::Utc::now(),
                    health: dto::HealthStatus::Healthy,
                    error_message: None,
                },
                raw_data: None,
            })
        }
        fn is_connected(&self) -> bool {
            true
        }
        async fn health_check(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let mut reg = core::ProtocolRegistry::new();
    reg.register_protocol(Arc::new(MockProto));
    let registry = Arc::new(reg);
    let store = Arc::new(
        solar_monitor_storage::DataStore::new(":memory:")
            .await
            .unwrap(),
    );
    let (tx, _rx) = tokio::sync::broadcast::channel::<contracts::DeviceData>(16);
    let notifier = solar_monitor_notify::Notifier::new(store.clone())
        .await
        .unwrap();
    Arc::new(api::AppState {
        registry,
        store,
        tasks: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        devices: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        tx,
        combined_tx: tokio::sync::broadcast::channel(16).0,
        notifier,
        quick_charge: api::quick_charge::QuickChargeManager::new(),
        started_at: chrono::Utc::now(),
    })
}

#[tokio::test]
async fn health_status_protocols_and_devices_list() {
    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-output");
    std::fs::create_dir_all(&base).unwrap();
    let db_path = base.join(format!(
        "api-{}.sqlite",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let app = test_app(&db_path.to_string_lossy()).await;

    // Health
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["status"], "healthy");

    // Status
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/status")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("uptimeSeconds").is_some());
    assert!(v.get("version").is_some());

    // Protocols
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/protocols")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let protos = v.as_array().unwrap();
    assert!(!protos.is_empty());
    assert!(protos[0].get("protocolName").is_some());
    assert!(protos[0]["capabilities"].get("supportsSettings").is_some());

    // Devices (empty)
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/devices")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.is_array());
    assert_eq!(v.as_array().unwrap().len(), 0);
}

async fn post_json(app: &Router, uri: &str, body: serde_json::Value) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn put_json(app: &Router, uri: &str, body: serde_json::Value) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn delete(app: &Router, uri: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn get(app: &Router, uri: &str) -> axum::response::Response {
    app.clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// POST a device create request and return the server-minted id.
async fn create_device(app: &Router, body: serde_json::Value) -> String {
    let res = post_json(app, "/api/v1/devices", body).await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn devices_crud_and_errors() {
    let app = test_app(":memory:").await;

    // Not found returns ApiError JSON
    let res = get(&app, "/api/v1/devices/nonexistent").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("error").is_some());

    // Create device via POST; the server mints the id
    let create_body = json!({
        "name": "Inverter A",
        "deviceType": "solarInverter",
        "protocolName": "eg4-6000xp-modbus",
        "enabled": false,
        "pollIntervalSeconds": 30,
        "connectionParams": {"serial_port": "/dev/ttyS1", "baud_rate": "9600"}
    });
    let id = create_device(&app, create_body).await;

    // Get device
    let res = get(&app, &format!("/api/v1/devices/{id}")).await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], id.as_str());
    assert_eq!(v["enabled"], false);

    // Update device (rename, keep disabled to avoid polling)
    let put_body = json!({
        "name": "Inverter A2",
        "deviceType": "solarInverter",
        "protocolName": "eg4-6000xp-modbus",
        "enabled": false,
        "pollIntervalSeconds": 60,
        "connectionParams": {"serial_port": "/dev/ttyS1", "baud_rate": "9600"}
    });
    let res = put_json(&app, &format!("/api/v1/devices/{id}"), put_body.clone()).await;
    assert!(res.status().is_success());

    // PUT is update-only: an unknown id must 404, not create
    let res = put_json(&app, "/api/v1/devices/no-such-device", put_body).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = get(&app, &format!("/api/v1/devices/{id}")).await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["name"], "Inverter A2");
    assert_eq!(v["pollIntervalSeconds"], 60);

    // Latest data (none)
    let res = get(&app, &format!("/api/v1/devices/{id}/data/latest")).await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.is_null());

    // Range (empty)
    let res = get(&app, &format!("/api/v1/devices/{id}/data")).await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.as_array().unwrap().is_empty());

    // Dashboard (empty)
    let res = get(&app, "/api/v1/data/dashboard").await;
    assert!(res.status().is_success());

    // Export (has one)
    let res = get(&app, "/api/v1/devices/export").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);

    // Delete device
    let res = delete(&app, &format!("/api/v1/devices/{id}")).await;
    assert!(res.status().is_success());
    let res = get(&app, &format!("/api/v1/devices/{id}")).await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn settings_unknown_protocol_and_range_validation() {
    let app = test_app(":memory:").await;

    // Create a disabled device with a protocol no longer in the registry
    // (e.g. an orphaned row from the removed PI30 driver)
    let create_body = json!({
        "name": "Inverter B",
        "deviceType": "solarInverter",
        "protocolName": "eg4-pi30-rs485",
        "enabled": false,
        "pollIntervalSeconds": 30,
        "connectionParams": {"serial_port": "/dev/ttyS9", "baud_rate": "9600"}
    });
    let id = create_device(&app, create_body).await;

    // It still lists, but without settings support
    let res = get(&app, "/api/v1/devices").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let dev = v
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["id"] == id.as_str())
        .unwrap();
    assert_eq!(dev["supportsSettings"], false);

    // Settings endpoint rejects the unknown protocol with a client error
    let res = get(&app, &format!("/api/v1/devices/{id}/settings")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("error").is_some());
    assert!(v["details"].as_str().unwrap().contains("unknown protocol"));

    // Range validation: bad timestamp should return 400 with error JSON
    let res = get(&app, "/api/v1/devices/dev2/data?start=not-a-time").await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("error").is_some());
}

#[tokio::test]
async fn settings_404_and_discovery_empty() {
    let app = test_app(":memory:").await;

    // Settings on a non-existent device should be 404 with error JSON
    let res = get(&app, "/api/v1/devices/does-not-exist/settings").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.get("error").is_some());

    // Discovery with empty serialPorts should return an empty array
    let res = post_json(
        &app,
        "/api/v1/protocols/discovery",
        json!({
            "serialPorts": [],
            "timeoutSeconds": 1
        }),
    )
    .await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn add_disabled_device_is_persisted() {
    let app = test_app(":memory:").await;

    let id = create_device(
        &app,
        json!({
            "name": "Added disabled",
            "deviceType": "solarInverter",
            "protocolName": "eg4-6000xp-modbus",
            "enabled": false,
            "pollIntervalSeconds": 30,
            "connectionParams": {"serial_port": "/dev/ttyS8", "baud_rate": "19200"}
        }),
    )
    .await;

    // The device must exist afterwards (previously it was silently dropped)
    let res = get(&app, &format!("/api/v1/devices/{id}")).await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["id"], id.as_str());
    assert_eq!(v["enabled"], false);
}

#[tokio::test]
async fn update_restarts_polling_task() {
    let state = test_state_with_mock().await;
    let app = api::router(state.clone());

    let body = |interval: u32| {
        json!({
            "name": "Mock",
            "deviceType": "solarInverter",
            "protocolName": "mock-proto",
            "enabled": true,
            "pollIntervalSeconds": interval,
            "connectionParams": {}
        })
    };
    let id = create_device(&app, body(5)).await;
    let first = {
        let tasks = state.tasks.lock().await;
        assert_eq!(tasks.len(), 1);
        // JoinHandle identity via its raw id
        format!("{:?}", tasks.get(&id).unwrap().id())
    };

    // Update with a new interval: the old task must be replaced, not kept
    let res = put_json(&app, &format!("/api/v1/devices/{id}"), body(60)).await;
    assert!(res.status().is_success());
    let second = {
        let tasks = state.tasks.lock().await;
        assert_eq!(tasks.len(), 1);
        format!("{:?}", tasks.get(&id).unwrap().id())
    };
    assert_ne!(first, second, "polling task should be restarted on update");

    // Disabling stops the task
    let mut off = body(60);
    off["enabled"] = json!(false);
    let res = put_json(&app, &format!("/api/v1/devices/{id}"), off).await;
    assert!(res.status().is_success());
    assert_eq!(state.tasks.lock().await.len(), 0);
}

#[tokio::test]
async fn notification_channels_and_rules_crud() {
    let app = test_app(":memory:").await;

    // Create a channel
    let res = post_json(
        &app,
        "/api/v1/notifications/channels",
        json!({
            "id": "ntfy1",
            "name": "Phone",
            "kind": "ntfy",
            "config": {"topic": "solar-test"},
            "enabled": true
        }),
    )
    .await;
    assert!(res.status().is_success());

    // Create a rule referencing it
    let res = post_json(
        &app,
        "/api/v1/notifications/rules",
        json!({
            "id": "rule1",
            "name": "Grid watch",
            "event": "gridState",
            "deviceId": null,
            "params": {"lostBelow": 80.0, "restoredAbove": 100.0},
            "channelIds": ["ntfy1"],
            "enabled": true,
            "cooldownSeconds": 300
        }),
    )
    .await;
    assert!(res.status().is_success());

    // Round trip
    let res = get(&app, "/api/v1/notifications/channels").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["kind"], "ntfy");
    assert_eq!(v[0]["config"]["topic"], "solar-test");

    let res = get(&app, "/api/v1/notifications/rules").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["event"], "gridState");
    assert_eq!(v[0]["params"]["lostBelow"], 80.0);
    assert_eq!(v[0]["channelIds"][0], "ntfy1");

    // Test-send with a broken channel config reports failure, not 500
    let res = post_json(
        &app,
        "/api/v1/notifications/channels/test",
        json!({
            "id": "x",
            "name": "bad",
            "kind": "ntfy",
            "config": {},
            "enabled": true
        }),
    )
    .await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["ok"], false);
    assert!(v["message"].as_str().unwrap().contains("topic"));

    // Delete both
    let res = delete(&app, "/api/v1/notifications/rules/rule1").await;
    assert!(res.status().is_success());
    let res = delete(&app, "/api/v1/notifications/channels/ntfy1").await;
    assert!(res.status().is_success());
    let res = get(&app, "/api/v1/notifications/channels").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(v.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn import_export_round_trip() {
    let app = test_app(":memory:").await;

    // Import two disabled devices
    let body = json!([
        {
            "id": "devA",
            "name": "Alpha",
            "deviceType": "solarInverter",
            "protocolName": "eg4-6000xp-modbus",
            "enabled": false,
            "pollIntervalSeconds": 15,
            "connectionParams": {"serial_port": "/dev/ttyS10", "baud_rate": "9600"}
        },
        {
            "id": "devB",
            "name": "Beta",
            "deviceType": "solarInverter",
            "protocolName": "eg4-6000xp-modbus",
            "enabled": false,
            "pollIntervalSeconds": 30,
            "connectionParams": {"serial_port": "/dev/ttyS11", "baud_rate": "9600"}
        }
    ]);
    let res = post_json(&app, "/api/v1/devices/import", body).await;
    assert!(res.status().is_success());

    // Export and verify both are present with expected fields
    let res = get(&app, "/api/v1/devices/export").await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);

    let mut ids: Vec<String> = arr
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["devA", "devB"]);

    // Check one entry's shape
    let a = arr.iter().find(|x| x["id"] == "devA").unwrap();
    assert_eq!(a["name"], "Alpha");
    assert_eq!(a["deviceType"], "solarInverter");
    assert_eq!(a["protocolName"], "eg4-6000xp-modbus");
    assert_eq!(a["enabled"], false);
    assert_eq!(a["pollIntervalSeconds"], 15);
    assert!(a["connectionParams"].is_object());
}

#[tokio::test]
async fn enabling_creates_task_and_delete_aborts() {
    let state = test_state_with_mock().await;
    let app = api::router(state.clone());

    // Enable device with mock-proto
    let body = json!({
        "name": "Mock",
        "deviceType": "solarInverter",
        "protocolName": "mock-proto",
        "enabled": true,
        "pollIntervalSeconds": 5,
        "connectionParams": {}
    });
    let id = create_device(&app, body).await;

    // Task should appear
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(state.tasks.lock().await.len(), 1);

    // Delete device and ensure task is removed
    let res = delete(&app, &format!("/api/v1/devices/{id}")).await;
    assert!(res.status().is_success());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(state.tasks.lock().await.len(), 0);
}

#[tokio::test]
async fn settings_unsupported_by_protocol_returns_400() {
    let state = test_state_with_mock().await;
    let app = api::router(state.clone());

    // Create device with mock protocol (disabled); mock exposes no settings
    let body = json!({
        "name": "MockNoSettings",
        "deviceType": "solarInverter",
        "protocolName": "mock-proto",
        "enabled": false,
        "pollIntervalSeconds": 5,
        "connectionParams": {}
    });
    let id = create_device(&app, body).await;

    let res = get(&app, &format!("/api/v1/devices/{id}/settings")).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        v["details"]
            .as_str()
            .unwrap()
            .contains("settings not supported")
    );
}

#[tokio::test]
async fn dashboard_includes_latest_data() {
    let state = test_state_with_mock().await;
    let app = api::router(state.clone());

    // Ensure device config exists
    let cfg = core::DeviceConfig {
        id: "devDash".into(),
        name: "DashDev".into(),
        device_type: dto::DeviceType::SolarInverter,
        protocol: "mock-proto".into(),
        connection_params: std::collections::HashMap::new(),
        enabled: false,
        poll_interval_seconds: 30,
    };
    state.store.upsert_device_config(&cfg).await.unwrap();

    // Insert two data points; latest should be returned
    let t1 = chrono::Utc::now() - chrono::Duration::seconds(60);
    let t2 = chrono::Utc::now();
    let d1 = dto::DeviceData {
        device_id: cfg.id.clone(),
        timestamp: t1,
        device_type: dto::DeviceType::SolarInverter,
        metrics: dto::DeviceMetrics {
            pv_voltage: Some(50.0),
            ..Default::default()
        },
        status: dto::DeviceStatus {
            is_connected: true,
            last_seen: t1,
            health: dto::HealthStatus::Healthy,
            error_message: None,
        },
        raw_data: None,
    };
    let mut d2 = d1.clone();
    d2.timestamp = t2;
    d2.metrics.pv_voltage = Some(75.0);
    state.store.store_device_data(&d1).await.unwrap();
    state.store.store_device_data(&d2).await.unwrap();

    let res = get(&app, "/api/v1/data/dashboard").await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert!(!arr.is_empty());
    let first = arr.iter().find(|x| x["deviceId"] == cfg.id).unwrap();
    assert_eq!(first["deviceId"], cfg.id);
}

#[tokio::test]
async fn combined_info_and_history() {
    let state = test_state(":memory:").await;
    let app = api::router(state.clone());

    // One enabled device: no combined system
    let res = get(&app, "/api/v1/combined").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["available"], false);
    assert!(v["reason"].is_string());
    let res = get(&app, "/api/v1/combined/data").await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Two enabled devices of a combinable protocol (registered directly, so
    // no serial polling starts), each with interleaved stored readings.
    let proto = state.registry.protocols().next().unwrap().protocol_name();
    for id in ["inv1", "inv2"] {
        let cfg = core::DeviceConfig {
            id: id.into(),
            name: id.into(),
            device_type: dto::DeviceType::SolarInverter,
            protocol: proto.into(),
            connection_params: std::collections::HashMap::new(),
            enabled: true,
            poll_interval_seconds: 10,
        };
        state.devices.lock().await.insert(id.into(), cfg);
    }
    let base = chrono::Utc::now() - chrono::Duration::minutes(5);
    for (id, offset, pv, soc) in [
        ("inv1", 0, 1000.0, 80.0),
        ("inv2", 3, 500.0, 82.0),
        ("inv1", 10, 1100.0, 80.0),
        ("inv2", 13, 600.0, 82.0),
    ] {
        let ts = base + chrono::Duration::seconds(offset);
        let d = dto::DeviceData {
            device_id: id.into(),
            timestamp: ts,
            device_type: dto::DeviceType::SolarInverter,
            metrics: dto::DeviceMetrics {
                pv_power_watts: Some(pv),
                battery_soc_percentage: Some(soc),
                ..Default::default()
            },
            status: dto::DeviceStatus {
                is_connected: true,
                last_seen: ts,
                health: dto::HealthStatus::Healthy,
                error_message: None,
            },
            raw_data: None,
        };
        state.store.store_device_data(&d).await.unwrap();
    }

    let res = get(&app, "/api/v1/combined").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["available"], true);
    assert_eq!(v["memberIds"], json!(["inv1", "inv2"]));

    let res = get(&app, "/api/v1/combined/data").await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let arr = v.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["deviceId"], "combined");
    assert_eq!(arr[0]["metrics"]["pvPowerWatts"], 1500.0);
    assert_eq!(arr[0]["metrics"]["batterySocPercentage"], 81.0);
    assert_eq!(arr[1]["metrics"]["pvPowerWatts"], 1700.0);

    // Combined bounds and bucketed combined range
    let res = get(&app, "/api/v1/combined/bounds").await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let bounds: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(bounds["earliest"].is_string());
    assert!(bounds["latest"].is_string());

    let res = get(&app, "/api/v1/combined/data?bucketSeconds=300").await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let bucketed: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(!bucketed.as_array().unwrap().is_empty());

    // start > end rejected
    let res = get(
        &app,
        "/api/v1/devices/inv1/data?start=2026-02-01T00:00:00Z&end=2026-01-01T00:00:00Z",
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Single-device and combined energy endpoints
    let res = get(
        &app,
        "/api/v1/devices/inv1/data/energy?start=2026-02-01T00:00:00Z&end=2026-01-01T00:00:00Z",
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let t0 = base - chrono::Duration::hours(2);
    for (id, offset_m, pv1, load, gen_kwh) in [
        ("inv1", 0, 1.0, 2.0, None),
        ("inv1", 30, 2.5, 3.2, None),
        ("inv2", 0, 0.5, 1.0, Some(0.0)),
        ("inv2", 30, 1.5, 1.8, Some(0.7)),
    ] {
        let ts = t0 + chrono::Duration::minutes(offset_m);
        let mut custom = std::collections::HashMap::from([
            ("pv1_day_kwh".into(), pv1),
            ("load_day_kwh".into(), load),
        ]);
        if let Some(g) = gen_kwh {
            custom.insert("gen_day_kwh".into(), g);
        }
        let d = dto::DeviceData {
            device_id: id.into(),
            timestamp: ts,
            device_type: dto::DeviceType::SolarInverter,
            metrics: dto::DeviceMetrics {
                custom_metrics: custom,
                ..Default::default()
            },
            status: dto::DeviceStatus {
                is_connected: true,
                last_seen: ts,
                health: dto::HealthStatus::Healthy,
                error_message: None,
            },
            raw_data: None,
        };
        state.store.store_device_data(&d).await.unwrap();
    }

    let q_start =
        (t0 - chrono::Duration::minutes(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let q_end =
        (t0 + chrono::Duration::minutes(40)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let res = get(
        &app,
        &format!("/api/v1/devices/inv1/data/energy?start={q_start}&end={q_end}"),
    )
    .await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let e1: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(e1["hasData"], true);
    assert_eq!(e1["solarKwh"], 1.5);
    assert_eq!(e1["loadKwh"], 1.2);
    assert!(e1["generatorKwh"].is_null());

    let res = get(
        &app,
        &format!("/api/v1/combined/energy?start={q_start}&end={q_end}"),
    )
    .await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let ec: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(ec["hasData"], true);
    assert_eq!(ec["solarKwh"], 2.5);
    assert_eq!(ec["loadKwh"], 2.0);
    assert_eq!(ec["generatorKwh"], 0.7);

    // Partial coverage (only inv1 has data in an earlier window): combined must
    // report hasData = false rather than a partial total.
    let solo_ts = t0 - chrono::Duration::hours(4);
    state
        .store
        .store_device_data(&dto::DeviceData {
            device_id: "inv1".into(),
            timestamp: solo_ts,
            device_type: dto::DeviceType::SolarInverter,
            metrics: dto::DeviceMetrics {
                custom_metrics: std::collections::HashMap::from([("load_day_kwh".into(), 5.0)]),
                ..Default::default()
            },
            status: dto::DeviceStatus {
                is_connected: true,
                last_seen: solo_ts,
                health: dto::HealthStatus::Healthy,
                error_message: None,
            },
            raw_data: None,
        })
        .await
        .unwrap();
    let p_start =
        (solo_ts - chrono::Duration::minutes(5)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let p_end =
        (solo_ts + chrono::Duration::minutes(5)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let res = get(
        &app,
        &format!("/api/v1/combined/energy?start={p_start}&end={p_end}"),
    )
    .await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let partial: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(partial["hasData"], false);
}

#[tokio::test]
async fn quick_charge_lifecycle_reconcile_and_failure_recovery() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    // Minimal in-memory SettingsAccess exposing the AC-charge settings plus
    // a configurable fault injector to verify rollback & retry recovery.
    #[derive(Clone)]
    struct FakeSettings {
        values: Arc<Mutex<HashMap<String, String>>>,
        fail_key: Arc<Mutex<Option<String>>>,
        /// When true, `fail_key` mutates the backing register BEFORE returning
        /// an error (simulating a post-write read-back timeout on RS485).
        mutate_before_fail: Arc<Mutex<bool>>,
    }

    impl FakeSettings {
        fn new() -> Self {
            Self {
                values: Arc::new(Mutex::new(HashMap::from([
                    ("ac_charge_enabled".into(), "false".into()),
                    ("ac_charge_type".into(), "3".into()),
                    ("ac_charge_window_3".into(), "01:00-04:00".into()),
                    ("ac_charge_soc_limit".into(), "80".into()),
                    ("ac_charge_power_percent".into(), "0".into()),
                    ("ac_charge_current".into(), "45".into()),
                ]))),
                fail_key: Arc::new(Mutex::new(None)),
                mutate_before_fail: Arc::new(Mutex::new(false)),
            }
        }
        fn get(&self, k: &str) -> String {
            self.values.lock().unwrap().get(k).cloned().unwrap()
        }
    }

    #[async_trait]
    impl core::SettingsAccess for FakeSettings {
        async fn read_settings(&self) -> anyhow::Result<Vec<dto::DeviceSettingDto>> {
            let m = self.values.lock().unwrap();
            let toggle = |k: &str| dto::DeviceSettingDto {
                key: k.into(),
                label: k.into(),
                group: "AC charge".into(),
                confirm: None,
                setting: dto::SettingValueDto::Toggle {
                    enabled: m[k] == "true",
                },
            };
            let num = |k: &str| dto::DeviceSettingDto {
                key: k.into(),
                label: k.into(),
                group: "AC charge".into(),
                confirm: None,
                setting: dto::SettingValueDto::Number {
                    value: m[k].parse().unwrap(),
                    min: 0.0,
                    max: 140.0,
                    step: 1.0,
                    unit: None,
                },
            };
            let choice = |k: &str| dto::DeviceSettingDto {
                key: k.into(),
                label: k.into(),
                group: "AC charge".into(),
                confirm: None,
                setting: dto::SettingValueDto::Choice {
                    value: m[k].parse().unwrap(),
                    options: vec![0, 1, 2, 3, 4, 5],
                    labels: None,
                    unit: None,
                },
            };
            let tw = |k: &str| {
                let (s, e) = m[k].split_once('-').unwrap();
                dto::DeviceSettingDto {
                    key: k.into(),
                    label: k.into(),
                    group: "AC charge".into(),
                    confirm: None,
                    setting: dto::SettingValueDto::TimeWindow {
                        start: s.into(),
                        end: e.into(),
                    },
                }
            };
            Ok(vec![
                toggle("ac_charge_enabled"),
                choice("ac_charge_type"),
                tw("ac_charge_window_3"),
                num("ac_charge_soc_limit"),
                num("ac_charge_power_percent"),
                num("ac_charge_current"),
            ])
        }

        async fn write_setting(
            &self,
            key: &str,
            value: &str,
        ) -> anyhow::Result<dto::DeviceSettingDto> {
            {
                let mut fail = self.fail_key.lock().unwrap();
                if fail.as_deref() == Some(key) {
                    if *self.mutate_before_fail.lock().unwrap() {
                        // Simulate write succeeding on inverter followed by read-back error,
                        // then clear the fault so the subsequent rollback write can succeed.
                        self.values.lock().unwrap().insert(key.into(), value.into());
                        *fail = None;
                    }
                    anyhow::bail!("simulated modbus failure on {key}");
                }
            }
            self.values.lock().unwrap().insert(key.into(), value.into());
            let all = self.read_settings().await?;
            Ok(all.into_iter().find(|s| s.key == key).unwrap())
        }
    }

    struct FakeProto {
        settings: FakeSettings,
    }
    #[async_trait]
    impl core::DeviceProtocol for FakeProto {
        fn protocol_name(&self) -> &'static str {
            "fake-qc"
        }
        fn metadata(&self) -> core::ProtocolMetadata {
            core::ProtocolMetadata {
                protocol_name: "fake-qc",
                name: "Fake QC",
                version: "1.0",
                description: "test",
                supported_device_types: &[dto::DeviceType::SolarInverter],
                capabilities: core::ProtocolCapabilities {
                    supports_discovery: false,
                    supports_settings: true,
                    supports_real_time: false,
                    max_concurrent_connections: None,
                },
            }
        }
        fn supported_device_types(&self) -> Vec<dto::DeviceType> {
            vec![dto::DeviceType::SolarInverter]
        }
        async fn discover_devices(
            &self,
            _: &core::ScanConfig,
        ) -> anyhow::Result<Vec<core::DiscoveredDevice>> {
            Ok(vec![])
        }
        async fn connect(
            &self,
            _: &core::DeviceConfig,
        ) -> anyhow::Result<Box<dyn core::DeviceConnection>> {
            anyhow::bail!("unused")
        }
        async fn settings(
            &self,
            _: &core::DeviceConfig,
        ) -> anyhow::Result<Option<Box<dyn core::SettingsAccess>>> {
            Ok(Some(Box::new(self.settings.clone())))
        }
    }

    let fake_settings = FakeSettings::new();
    let mut reg = core::ProtocolRegistry::new();
    reg.register_protocol(Arc::new(FakeProto {
        settings: fake_settings.clone(),
    }));
    let store = Arc::new(
        solar_monitor_storage::DataStore::new(":memory:")
            .await
            .unwrap(),
    );
    let (tx, _rx) = tokio::sync::broadcast::channel::<contracts::DeviceData>(16);
    let notifier = solar_monitor_notify::Notifier::new(store.clone())
        .await
        .unwrap();
    let state = Arc::new(api::AppState {
        registry: Arc::new(reg),
        store: store.clone(),
        tasks: tokio::sync::Mutex::new(HashMap::new()),
        devices: tokio::sync::Mutex::new(HashMap::new()),
        tx,
        combined_tx: tokio::sync::broadcast::channel(16).0,
        notifier,
        quick_charge: api::quick_charge::QuickChargeManager::new(),
        started_at: chrono::Utc::now(),
    });
    let app = api::router(state.clone());

    let id = create_device(
        &app,
        json!({
            "name": "InvQC",
            "deviceType": "solarInverter",
            "protocolName": "fake-qc",
            "enabled": false,
            "pollIntervalSeconds": 10,
            "connectionParams": {}
        }),
    )
    .await;

    // Invalid duration rejected
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 2 }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Zero AC charge current limit is rejected cleanly before writing anything
    fake_settings
        .values
        .lock()
        .unwrap()
        .insert("ac_charge_current".into(), "0".into());
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 60 }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    fake_settings
        .values
        .lock()
        .unwrap()
        .insert("ac_charge_current".into(), "45".into());

    // Non-mutating write failure (e.g. Modbus exception rejecting a register):
    // rollback must see the failing key is still at its original value, avoid
    // rewriting it, restore earlier keys, and NOT leave a stuck restoring session.
    *fake_settings.mutate_before_fail.lock().unwrap() = false;
    *fake_settings.fail_key.lock().unwrap() = Some("ac_charge_type".into());
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 60 }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fake_settings.get("ac_charge_enabled"), "false");
    assert_eq!(fake_settings.get("ac_charge_type"), "3");
    assert_eq!(fake_settings.get("ac_charge_window_3"), "01:00-04:00");
    assert_eq!(fake_settings.get("ac_charge_soc_limit"), "80");
    assert_eq!(fake_settings.get("ac_charge_power_percent"), "0");
    assert!(store.get_quick_charge_session(&id).await.unwrap().is_none());
    *fake_settings.fail_key.lock().unwrap() = None;

    // Mid-write read-back failure (register mutated before error) must roll back
    // the failing key itself too, not leave AC charging enabled.
    *fake_settings.mutate_before_fail.lock().unwrap() = true;
    *fake_settings.fail_key.lock().unwrap() = Some("ac_charge_enabled".into());
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 60 }),
    )
    .await;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fake_settings.get("ac_charge_enabled"), "false");
    assert_eq!(fake_settings.get("ac_charge_type"), "3");
    assert_eq!(fake_settings.get("ac_charge_window_3"), "01:00-04:00");
    assert_eq!(fake_settings.get("ac_charge_soc_limit"), "80");
    assert_eq!(fake_settings.get("ac_charge_power_percent"), "0");
    assert!(store.get_quick_charge_session(&id).await.unwrap().is_none());
    *fake_settings.mutate_before_fail.lock().unwrap() = false;
    *fake_settings.fail_key.lock().unwrap() = None;

    // Normal start applies overrides without touching ac_charge_current
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 30 }),
    )
    .await;
    assert!(res.status().is_success());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let status: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status["active"], true);
    assert_eq!(status["durationMinutes"], 30);
    assert_eq!(fake_settings.get("ac_charge_enabled"), "true");
    assert_eq!(fake_settings.get("ac_charge_type"), "1");
    assert_eq!(fake_settings.get("ac_charge_window_3"), "00:00-23:59");
    assert_eq!(fake_settings.get("ac_charge_soc_limit"), "100");
    assert_eq!(fake_settings.get("ac_charge_power_percent"), "100");
    assert_eq!(fake_settings.get("ac_charge_current"), "45");

    // Starting again while active returns 409 Conflict (snapshot protected)
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);

    // List active sessions includes this device
    let res = get(&app, "/api/v1/quick-charge").await;
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    // Stop restores all original settings
    let res = delete(&app, &format!("/api/v1/devices/{id}/quick-charge")).await;
    assert!(res.status().is_success());
    assert_eq!(fake_settings.get("ac_charge_enabled"), "false");
    assert_eq!(fake_settings.get("ac_charge_type"), "3");
    assert_eq!(fake_settings.get("ac_charge_window_3"), "01:00-04:00");
    assert_eq!(fake_settings.get("ac_charge_soc_limit"), "80");
    assert_eq!(fake_settings.get("ac_charge_power_percent"), "0");
    assert_eq!(fake_settings.get("ac_charge_current"), "45");

    // Start again, backdate ends_at so it's expired, simulate transient error on
    // first reconcile, then verify second reconcile finishes restoring.
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 60 }),
    )
    .await;
    assert!(res.status().is_success());
    let mut sess = store.get_quick_charge_session(&id).await.unwrap().unwrap();
    sess.ends_at = chrono::Utc::now() - chrono::Duration::seconds(5);
    store.upsert_quick_charge_session(&sess).await.unwrap();

    *fake_settings.fail_key.lock().unwrap() = Some("ac_charge_type".into());
    api::quick_charge::reconcile_due(&state).await;
    let stuck = store.get_quick_charge_session(&id).await.unwrap().unwrap();
    assert!(stuck.restoring);
    assert!(stuck.last_error.is_some());

    *fake_settings.fail_key.lock().unwrap() = None;
    api::quick_charge::reconcile_due(&state).await;
    assert!(store.get_quick_charge_session(&id).await.unwrap().is_none());
    assert_eq!(fake_settings.get("ac_charge_enabled"), "false");
    assert_eq!(fake_settings.get("ac_charge_type"), "3");
    assert_eq!(fake_settings.get("ac_charge_window_3"), "01:00-04:00");

    // Keys already at the Quick Charge target (e.g. ac_charge_soc_limit = 100)
    // must be skipped on both start and restore.
    fake_settings
        .values
        .lock()
        .unwrap()
        .insert("ac_charge_soc_limit".into(), "100".into());
    *fake_settings.fail_key.lock().unwrap() = Some("ac_charge_soc_limit".into());
    let res = post_json(
        &app,
        &format!("/api/v1/devices/{id}/quick-charge"),
        json!({ "durationMinutes": 30 }),
    )
    .await;
    assert!(res.status().is_success());
    let res = delete(&app, &format!("/api/v1/devices/{id}/quick-charge")).await;
    assert!(res.status().is_success());
    assert!(store.get_quick_charge_session(&id).await.unwrap().is_none());
}
