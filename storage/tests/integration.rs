use chrono::Utc;
use contracts as dto;
use solar_monitor_core as core;
use solar_monitor_storage::DataStore;

#[tokio::test]
async fn storage_round_trip() {
    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-output");
    std::fs::create_dir_all(&base).unwrap();
    let db_path = base.join(format!(
        "storage-{}.sqlite",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db_path_str = db_path.to_string_lossy().to_string();

    let store = DataStore::new(&db_path_str).await.expect("init store");

    // Upsert device config
    let cfg = core::DeviceConfig {
        id: "dev1".into(),
        name: "Device One".into(),
        device_type: dto::DeviceType::SolarInverter,
        protocol: "eg4-pi30-rs485".into(),
        connection_params: std::collections::HashMap::from([
            ("serial_port".into(), "/dev/ttyS1".into()),
            ("baud_rate".into(), "9600".into()),
        ]),
        enabled: true,
        poll_interval_seconds: 30,
    };
    store.upsert_device_config(&cfg).await.expect("upsert cfg");

    let list = store.list_device_configs().await.expect("list cfgs");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "dev1");

    // Store a datapoint
    let data = dto::DeviceData {
        device_id: "dev1".into(),
        timestamp: Utc::now(),
        device_type: dto::DeviceType::SolarInverter,
        metrics: dto::DeviceMetrics {
            pv_voltage: Some(100.0),
            pv_current: Some(5.0),
            ..Default::default()
        },
        status: dto::DeviceStatus {
            is_connected: true,
            last_seen: Utc::now(),
            health: dto::HealthStatus::Healthy,
            error_message: None,
        },
        raw_data: Some("(mock)".into()),
    };
    store.store_device_data(&data).await.expect("store data");

    let got = store
        .get_latest_device_data("dev1")
        .await
        .expect("get latest");
    assert!(got.is_some());
    let got = got.unwrap();
    assert_eq!(got.device_id, "dev1");
    assert_eq!(got.metrics.pv_voltage, Some(100.0));
}

#[tokio::test]
async fn downsampling_aggregates_and_prunes() {
    let store = DataStore::new(":memory:").await.expect("init store");

    let sample = |ts: chrono::DateTime<Utc>, pv: f64, gen_w: Option<f64>| dto::DeviceData {
        device_id: "dev1".into(),
        timestamp: ts,
        device_type: dto::DeviceType::SolarInverter,
        metrics: dto::DeviceMetrics {
            pv_power_watts: Some(pv),
            operating_mode: Some("Normal".into()),
            custom_metrics: gen_w
                .map(|g| std::collections::HashMap::from([("gen_power".to_string(), g)]))
                .unwrap_or_default(),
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

    // Three samples in one hour bucket, 3 days old; gen_power intermittent
    let old_hour = (Utc::now() - chrono::Duration::days(3))
        .date_naive()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        .and_utc();
    for (offset_min, pv, gen_w) in [
        (5, 100.0, Some(500.0)),
        (25, 200.0, None),
        (45, 300.0, Some(1500.0)),
    ] {
        store
            .store_device_data(&sample(
                old_hour + chrono::Duration::minutes(offset_min),
                pv,
                gen_w,
            ))
            .await
            .unwrap();
    }
    // A fresh sample that must survive at full resolution
    let fresh_ts = Utc::now();
    store
        .store_device_data(&sample(fresh_ts, 999.0, None))
        .await
        .unwrap();

    let (pruned, hours) = store.downsample_and_prune(1).await.unwrap();
    assert_eq!(pruned, 3, "old rows folded");
    assert_eq!(hours, 1, "one hourly bucket written");

    // Second run is a no-op
    let (pruned2, _) = store.downsample_and_prune(1).await.unwrap();
    assert_eq!(pruned2, 0);

    // Range query merges: one hourly point (avg) + one fresh raw point
    let all = store
        .get_device_data_range(
            "dev1",
            old_hour - chrono::Duration::hours(1),
            Utc::now(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    let hourly = &all[0];
    assert_eq!(hourly.timestamp, old_hour);
    assert_eq!(
        hourly.metrics.pv_power_watts,
        Some(200.0),
        "avg of 100/200/300"
    );
    assert_eq!(
        hourly.metrics.custom_metrics.get("gen_power"),
        Some(&1000.0),
        "avg over the samples where gen_power was present"
    );
    assert_eq!(hourly.metrics.operating_mode.as_deref(), Some("Normal"));
    let fresh = &all[1];
    assert_eq!(fresh.metrics.pv_power_watts, Some(999.0));
}

#[tokio::test]
async fn bucketed_range_rollup_and_bounds() {
    use chrono::DurationRound;

    let store = DataStore::new(":memory:").await.expect("init store");

    let mk = |ts: chrono::DateTime<Utc>, pv: f64| dto::DeviceData {
        device_id: "dev1".into(),
        timestamp: ts,
        device_type: dto::DeviceType::SolarInverter,
        metrics: dto::DeviceMetrics {
            pv_power_watts: Some(pv),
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

    // Empty bounds
    assert_eq!(
        store.get_device_data_bounds("dev1").await.unwrap(),
        (None, None)
    );

    // Insert 4 completed hours starting at a 4h-aligned timestamp yesterday,
    // plus one point in the current hour.
    let base_day = (Utc::now() - chrono::Duration::days(1))
        .date_naive()
        .and_hms_opt(8, 0, 0)
        .unwrap()
        .and_utc();
    for h in 0..4i64 {
        let hour = base_day + chrono::Duration::hours(h);
        // 3 samples per hour at +1m, +2m, +10m
        store
            .store_device_data(&mk(
                hour + chrono::Duration::minutes(1),
                (h as f64 + 1.0) * 100.0,
            ))
            .await
            .unwrap();
        store
            .store_device_data(&mk(
                hour + chrono::Duration::minutes(2),
                (h as f64 + 1.0) * 100.0,
            ))
            .await
            .unwrap();
        store
            .store_device_data(&mk(
                hour + chrono::Duration::minutes(10),
                (h as f64 + 1.0) * 100.0,
            ))
            .await
            .unwrap();
    }
    let now_hour = Utc::now()
        .duration_trunc(chrono::Duration::hours(1))
        .unwrap();
    let live_ts = now_hour + chrono::Duration::seconds(30);
    store.store_device_data(&mk(live_ts, 555.0)).await.unwrap();

    // Sub-hourly 5-min (300s) bucketing over the first hour collapses +1m and +2m
    // into one bucket (08:00) and keeps +10m in its own bucket (08:10).
    let sub = store
        .get_device_data_range_bucketed(
            "dev1",
            base_day,
            base_day + chrono::Duration::minutes(30),
            None,
            Some(300),
        )
        .await
        .unwrap();
    assert_eq!(sub.len(), 2);
    assert_eq!(sub[0].timestamp, base_day);
    assert_eq!(sub[1].timestamp, base_day + chrono::Duration::minutes(10));

    // Roll up completed hours (without pruning raw rows)
    let written = store.rollup_completed_hours().await.unwrap();
    assert_eq!(written, 4);
    assert_eq!(store.rollup_completed_hours().await.unwrap(), 0);

    // Full-resolution query must NOT duplicate raw and hourly rows
    let raw_hour = store
        .get_device_data_range(
            "dev1",
            base_day,
            base_day + chrono::Duration::minutes(30),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        raw_hour.len(),
        3,
        "only the 3 raw samples, no duplicate hourly row"
    );

    // 1-hour bucketed query returns 4 hourly points + 1 current-hour raw point
    let hourly = store
        .get_device_data_range_bucketed(
            "dev1",
            base_day,
            live_ts + chrono::Duration::minutes(1),
            None,
            Some(3600),
        )
        .await
        .unwrap();
    assert_eq!(hourly.len(), 5);
    assert_eq!(hourly[0].metrics.pv_power_watts, Some(100.0));
    assert_eq!(hourly[3].metrics.pv_power_watts, Some(400.0));
    assert_eq!(hourly[4].metrics.pv_power_watts, Some(555.0));

    // 4-hour bucketed query averages the 4 completed hours (100,200,300,400 -> 250)
    let four_h = store
        .get_device_data_range_bucketed(
            "dev1",
            base_day,
            base_day + chrono::Duration::hours(4),
            None,
            Some(14400),
        )
        .await
        .unwrap();
    assert_eq!(four_h.len(), 1);
    assert_eq!(four_h[0].timestamp, base_day);
    assert_eq!(four_h[0].metrics.pv_power_watts, Some(250.0));

    // Bounds span from earliest sample to latest sample
    let (lo, hi) = store.get_device_data_bounds("dev1").await.unwrap();
    assert_eq!(lo, Some(base_day)); // hourly starts at 08:00:00 (earlier than 08:01 raw)
    assert_eq!(hi, Some(live_ts));
}

#[tokio::test]
async fn quick_charge_session_persistence() {
    let store = DataStore::new(":memory:").await.expect("init store");
    assert!(
        store
            .get_quick_charge_session("dev1")
            .await
            .unwrap()
            .is_none()
    );

    let started = Utc::now();
    let ends = started + chrono::Duration::minutes(60);
    let mut session = solar_monitor_storage::QuickChargeSession {
        device_id: "dev1".into(),
        started_at: started,
        ends_at: ends,
        duration_minutes: 60,
        previous_settings: std::collections::HashMap::from([
            ("ac_charge_enabled".into(), "false".into()),
            ("ac_charge_type".into(), "0".into()),
        ]),
        restoring: false,
        last_error: None,
    };
    store.upsert_quick_charge_session(&session).await.unwrap();

    let got = store
        .get_quick_charge_session("dev1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.duration_minutes, 60);
    assert_eq!(
        got.previous_settings
            .get("ac_charge_enabled")
            .map(String::as_str),
        Some("false")
    );
    assert!(!got.restoring);

    session.restoring = true;
    session.last_error = Some("modbus timeout".into());
    store.upsert_quick_charge_session(&session).await.unwrap();

    let list = store.list_quick_charge_sessions().await.unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].restoring);
    assert_eq!(list[0].last_error.as_deref(), Some("modbus timeout"));

    store.delete_quick_charge_session("dev1").await.unwrap();
    assert!(store.list_quick_charge_sessions().await.unwrap().is_empty());
}
