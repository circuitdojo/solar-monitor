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

#[tokio::test]
async fn energy_summary_across_raw_hourly_pruned_and_resets() {
    use chrono::DurationRound;

    let store = DataStore::new(":memory:").await.expect("init store");

    let mk = |ts: chrono::DateTime<Utc>,
              pv1: f64,
              pv2: f64,
              load: f64,
              charge: f64,
              discharge: f64,
              import: f64,
              export: f64,
              generator: Option<f64>| {
        let mut custom = std::collections::HashMap::from([
            ("pv1_day_kwh".into(), pv1),
            ("pv2_day_kwh".into(), pv2),
            ("pv3_day_kwh".into(), 0.0),
            ("load_day_kwh".into(), load),
            ("charge_day_kwh".into(), charge),
            ("discharge_day_kwh".into(), discharge),
            ("import_day_kwh".into(), import),
            ("export_day_kwh".into(), export),
        ]);
        if let Some(g) = generator {
            custom.insert("gen_day_kwh".into(), g);
        }
        dto::DeviceData {
            device_id: "inv1".into(),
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
        }
    };

    // Anchor 10 days ago at 00:00 UTC so downsample_and_prune(5) prunes all of it.
    let day0 = (Utc::now() - chrono::Duration::days(10))
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();

    // Empty window
    let empty = store
        .get_device_energy_summary("inv1", day0, day0 + chrono::Duration::hours(24))
        .await
        .unwrap();
    assert!(!empty.has_data);
    assert_eq!(empty.solar_kwh, 0.0);
    assert_eq!(empty.generator_kwh, None);

    // Day 0 (24 hours): pv1 0 -> 12.0, pv2 0 -> 6.0 (solar 18.0), load 0 -> 24.0
    // (1.0 kWh/h), charge 0 -> 4.8, discharge 0 -> 2.4, import 0 -> 1.2, export 0 -> 0.6.
    for h in 0..24i64 {
        let h_start = day0 + chrono::Duration::hours(h);
        let f = h as f64;
        // Start-of-hour and end-of-hour readings so partial-hour windows are exact.
        store
            .store_device_data(&mk(
                h_start + chrono::Duration::minutes(1),
                f * 0.5,
                f * 0.25,
                f * 1.0,
                f * 0.2,
                f * 0.1,
                f * 0.05,
                f * 0.025,
                None,
            ))
            .await
            .unwrap();
        store
            .store_device_data(&mk(
                h_start + chrono::Duration::minutes(59),
                (f + 1.0) * 0.5,
                (f + 1.0) * 0.25,
                (f + 1.0) * 1.0,
                (f + 1.0) * 0.2,
                (f + 1.0) * 0.1,
                (f + 1.0) * 0.05,
                (f + 1.0) * 0.025,
                None,
            ))
            .await
            .unwrap();
    }

    // Day 1 (24 hours) with a 10-second slow-clock midnight reset in hour 0:
    // at 00:00:05 it still reads Day 0's end value, then resets to 0 and builds
    // pv1 10.0, pv2 5.0 (solar 15.0), load 12.0 (0.5 kWh/h), generator 3.0.
    let day1 = day0 + chrono::Duration::days(1);
    store
        .store_device_data(&mk(
            day1 + chrono::Duration::seconds(5),
            12.0,
            6.0,
            24.0,
            4.8,
            2.4,
            1.2,
            0.6,
            None,
        ))
        .await
        .unwrap();
    for h in 0..24i64 {
        let h_start = day1 + chrono::Duration::hours(h);
        let f = h as f64;
        // Enable generator from hour 1 onward (0 -> 3.0 kWh over hours 1..24)
        // so we also verify an intermittent counter appearing mid-window.
        let gen_lo = (h >= 1).then(|| (h - 1) as f64 * (3.0 / 23.0));
        let gen_hi = (h >= 1).then(|| h as f64 * (3.0 / 23.0));
        store
            .store_device_data(&mk(
                h_start + chrono::Duration::minutes(1),
                f * (10.0 / 24.0),
                f * (5.0 / 24.0),
                f * 0.5,
                0.0,
                0.0,
                0.0,
                0.0,
                gen_lo,
            ))
            .await
            .unwrap();
        store
            .store_device_data(&mk(
                h_start + chrono::Duration::minutes(59),
                (f + 1.0) * (10.0 / 24.0),
                (f + 1.0) * (5.0 / 24.0),
                (f + 1.0) * 0.5,
                0.0,
                0.0,
                0.0,
                0.0,
                gen_hi,
            ))
            .await
            .unwrap();
    }

    // 1. Sub-hour / mid-hour 2h raw window on Day 0: 10:30 -> 12:30.
    // Readings inside [10:30, 12:30] are 10:59 (h10 end), 11:01..11:59 (h11), 12:01 (h12 start).
    // Seed before 10:30 is 10:01 (h10 start). Delta = h12_start - h10_start = 2 hours.
    let mid_raw = store
        .get_device_energy_summary(
            "inv1",
            day0 + chrono::Duration::hours(10) + chrono::Duration::minutes(30),
            day0 + chrono::Duration::hours(12) + chrono::Duration::minutes(30),
        )
        .await
        .unwrap();
    assert!(mid_raw.has_data);
    assert!(
        (mid_raw.load_kwh - 2.0).abs() < 1e-3,
        "got {}",
        mid_raw.load_kwh
    );
    assert!(
        (mid_raw.solar_kwh - 1.5).abs() < 1e-3,
        "got {}",
        mid_raw.solar_kwh
    );
    assert_eq!(mid_raw.generator_kwh, None);

    // 2. Full 2-day raw window (day0..day2): 18 + 15 = 33 solar, 24 + 12 = 36 load, 3 gen.
    let two_days_raw = store
        .get_device_energy_summary("inv1", day0, day1 + chrono::Duration::days(1))
        .await
        .unwrap();
    assert!(two_days_raw.has_data);
    assert!(
        (two_days_raw.solar_kwh - 33.0).abs() < 1e-3,
        "got {}",
        two_days_raw.solar_kwh
    );
    assert!(
        (two_days_raw.load_kwh - 36.0).abs() < 1e-3,
        "got {}",
        two_days_raw.load_kwh
    );
    assert!((two_days_raw.charged_kwh - 4.8).abs() < 1e-3);
    assert!((two_days_raw.discharged_kwh - 2.4).abs() < 1e-3);
    assert!((two_days_raw.imported_kwh - 1.2).abs() < 1e-3);
    assert!((two_days_raw.exported_kwh - 0.6).abs() < 1e-3);
    assert!((two_days_raw.generator_kwh.unwrap() - 3.0).abs() < 1e-3);

    // 3. Roll up completed hours (raw still present!) and verify partial-hour
    // head/tail boundaries still use raw rows without leaking outside [start, end].
    let rolled = store.rollup_completed_hours().await.unwrap();
    assert_eq!(rolled, 48);
    let mid_mixed = store
        .get_device_energy_summary(
            "inv1",
            day0 + chrono::Duration::hours(10) + chrono::Duration::minutes(30),
            day0 + chrono::Duration::hours(12) + chrono::Duration::minutes(30),
        )
        .await
        .unwrap();
    assert!(mid_mixed.has_data);
    assert!(
        (mid_mixed.load_kwh - 2.0).abs() < 1e-3,
        "got {}",
        mid_mixed.load_kwh
    );
    assert!(
        (mid_mixed.solar_kwh - 1.5).abs() < 1e-3,
        "got {}",
        mid_mixed.solar_kwh
    );

    // 4. Prune raw rows (hourly only) and verify Day 0, Day 1 (pickDate 23:59:59.999
    // shape), and 2-day totals match!
    let (pruned, hours) = store.downsample_and_prune(5).await.unwrap();
    assert!(pruned > 0);
    assert_eq!(hours, 48);

    // Day 0 (first-ever recorded day, no prior seed)
    let d0_pruned = store
        .get_device_energy_summary("inv1", day0, day1 - chrono::Duration::milliseconds(1))
        .await
        .unwrap();
    assert!(d0_pruned.has_data);
    assert!(
        (d0_pruned.solar_kwh - 18.0).abs() < 1e-3,
        "got {}",
        d0_pruned.solar_kwh
    );
    assert!(
        (d0_pruned.load_kwh - 24.0).abs() < 1e-3,
        "got {}",
        d0_pruned.load_kwh
    );
    assert_eq!(d0_pruned.generator_kwh, None);

    // Day 1 via pickDate shape: end = day2 - 1ms, start = end - 24h (= day1 - 1ms).
    // Includes slow-clock midnight reset in hour 0 of Day 1 — must NOT double-count Day 0!
    let pick_end = day1 + chrono::Duration::days(1) - chrono::Duration::milliseconds(1);
    let pick_start = pick_end - chrono::Duration::hours(24);
    let d1_pruned = store
        .get_device_energy_summary("inv1", pick_start, pick_end)
        .await
        .unwrap();
    assert!(d1_pruned.has_data);
    assert!(
        (d1_pruned.solar_kwh - 15.0).abs() < 1e-3,
        "got {}",
        d1_pruned.solar_kwh
    );
    assert!(
        (d1_pruned.load_kwh - 12.0).abs() < 1e-3,
        "got {}",
        d1_pruned.load_kwh
    );
    assert!((d1_pruned.generator_kwh.unwrap() - 3.0).abs() < 1e-3);

    // 2-day pruned window
    let two_days_pruned = store
        .get_device_energy_summary("inv1", day0, day1 + chrono::Duration::days(1))
        .await
        .unwrap();
    assert!((two_days_pruned.solar_kwh - 33.0).abs() < 1e-3);
    assert!((two_days_pruned.load_kwh - 36.0).abs() < 1e-3);
    assert!((two_days_pruned.generator_kwh.unwrap() - 3.0).abs() < 1e-3);

    // 5. After a multi-day outage (now, 8 days later), a 1h window with 2 raw samples
    // must NOT seed from Day 1's old reading and must only report the 1h delta.
    let now_hour = Utc::now()
        .duration_trunc(chrono::Duration::hours(1))
        .unwrap();
    store
        .store_device_data(&mk(
            now_hour + chrono::Duration::minutes(1),
            8.0,
            2.0,
            10.0,
            0.0,
            0.0,
            0.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            now_hour + chrono::Duration::minutes(30),
            8.5,
            2.2,
            10.8,
            0.0,
            0.0,
            0.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    let recent_1h = store
        .get_device_energy_summary("inv1", now_hour, now_hour + chrono::Duration::hours(1))
        .await
        .unwrap();
    assert!(recent_1h.has_data);
    assert!(
        (recent_1h.solar_kwh - 0.7).abs() < 1e-3,
        "got {}",
        recent_1h.solar_kwh
    );
    assert!(
        (recent_1h.load_kwh - 0.8).abs() < 1e-3,
        "got {}",
        recent_1h.load_kwh
    );
}

#[tokio::test]
async fn energy_summary_edge_cases() {
    let store = DataStore::new(":memory:").await.expect("init store");

    let mk = |dev: &str,
              ts: chrono::DateTime<Utc>,
              pv1: f64,
              load: f64,
              import: f64,
              generator: Option<f64>| {
        let mut custom = std::collections::HashMap::from([
            ("pv1_day_kwh".into(), pv1),
            ("load_day_kwh".into(), load),
            ("import_day_kwh".into(), import),
        ]);
        if let Some(g) = generator {
            custom.insert("gen_day_kwh".into(), g);
        }
        dto::DeviceData {
            device_id: dev.into(),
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
        }
    };

    let base = (Utc::now() - chrono::Duration::days(3))
        .date_naive()
        .and_hms_opt(14, 0, 0)
        .unwrap()
        .and_utc();

    // Case 1: Mid-hour start at 14:10 with non-zero counters after rollup.
    // Query starting at 14:05 must NOT seed from hour 14:00's future metrics_max.
    store
        .store_device_data(&mk(
            "mid",
            base + chrono::Duration::minutes(10),
            15.0,
            10.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "mid",
            base + chrono::Duration::minutes(55),
            17.0,
            11.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "mid",
            base + chrono::Duration::hours(1) + chrono::Duration::minutes(30),
            18.0,
            12.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store.rollup_completed_hours().await.unwrap();

    let s = store
        .get_device_energy_summary(
            "mid",
            base + chrono::Duration::minutes(5),
            base + chrono::Duration::hours(2),
        )
        .await
        .unwrap();
    assert!(s.has_data);
    assert!((s.solar_kwh - 3.0).abs() < 1e-3, "got {}", s.solar_kwh);
    assert!((s.load_kwh - 2.0).abs() < 1e-3, "got {}", s.load_kwh);

    // Case 2: Clean midnight reset in device_data_hourly where hour 0 exceeds
    // yesterday's total (e.g. midnight TOU/Quick Charge: Day 0 import = 2.0,
    // Day 1 hour 0 resets to 0.0 and imports 5.0), PLUS slow-clock +0.1 tick
    // on load (24.2 -> 24.3 -> 0.0 -> 0.7 -> 1.4) in the same hour.
    let mid_day = (Utc::now() - chrono::Duration::days(3))
        .date_naive()
        .and_hms_opt(23, 0, 0)
        .unwrap()
        .and_utc();
    // Day 0 hour 23: load 23.5 -> 24.2, import 1.5 -> 2.0
    store
        .store_device_data(&mk(
            "tou",
            mid_day + chrono::Duration::minutes(1),
            0.0,
            23.5,
            1.5,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "tou",
            mid_day + chrono::Duration::minutes(59),
            0.0,
            24.2,
            2.0,
            None,
        ))
        .await
        .unwrap();
    // Day 1 hour 0: import resets cleanly 0.0 -> 5.0 (surpasses 2.0!);
    // load has a slow clock ticking 24.2 -> 24.3 before resetting 0.0 -> 0.7.
    let d1h0 = mid_day + chrono::Duration::hours(1);
    store
        .store_device_data(&mk(
            "tou",
            d1h0 + chrono::Duration::seconds(5),
            0.0,
            24.3,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "tou",
            d1h0 + chrono::Duration::minutes(1),
            0.0,
            0.0,
            0.5,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "tou",
            d1h0 + chrono::Duration::minutes(59),
            0.0,
            0.7,
            5.0,
            None,
        ))
        .await
        .unwrap();
    // Day 1 hour 1: load 0.7 -> 1.4, import 5.0 -> 5.5
    let d1h1 = d1h0 + chrono::Duration::hours(1);
    store
        .store_device_data(&mk(
            "tou",
            d1h1 + chrono::Duration::minutes(1),
            0.0,
            0.7,
            5.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "tou",
            d1h1 + chrono::Duration::minutes(59),
            0.0,
            1.4,
            5.5,
            None,
        ))
        .await
        .unwrap();
    store.rollup_completed_hours().await.unwrap();

    // Expected over [23:00, 02:00]:
    // import: (2.0 - 1.5) + 5.0 + (5.5 - 5.0) = 6.0
    // load:   (24.2 - 23.5) + 0.1 (slow-clock pre-reset) + 0.7 + 0.7 = 2.2
    let tou = store
        .get_device_energy_summary("tou", mid_day, d1h1 + chrono::Duration::hours(1))
        .await
        .unwrap();
    assert!(
        (tou.imported_kwh - 6.0).abs() < 1e-3,
        "got {}",
        tou.imported_kwh
    );
    assert!((tou.load_kwh - 2.2).abs() < 1e-3, "got {}", tou.load_kwh);

    // Same data queried ending right at 01:00 (d1h1): lookahead confirms the
    // clean import reset (0.5 + 5.0 = 5.5) while rejecting a 2x overcount on
    // the slow-clock load tick (0.7 + 0.1 = 0.8).
    let tou_end_01 = store
        .get_device_energy_summary("tou", mid_day, d1h1)
        .await
        .unwrap();
    assert!(
        (tou_end_01.imported_kwh - 5.5).abs() < 1e-3,
        "got {}",
        tou_end_01.imported_kwh
    );
    assert!(
        (tou_end_01.load_kwh - 0.8).abs() < 1e-3,
        "got {}",
        tou_end_01.load_kwh
    );

    // Fast-clock midnight reset in hour 23 rolled up into device_data_hourly
    // and queried via pickDate shape (end = 23:59:59.999): must NOT double-count
    // hour 23 (~47 kWh instead of 24 kWh), with or without next-day data.
    let fast_day = (Utc::now() - chrono::Duration::days(4))
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    store
        .store_device_data(&mk(
            "fast",
            fast_day + chrono::Duration::minutes(1),
            0.0,
            0.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "fast",
            fast_day + chrono::Duration::hours(22) + chrono::Duration::minutes(59),
            0.0,
            23.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "fast",
            fast_day + chrono::Duration::hours(23) + chrono::Duration::minutes(1),
            0.0,
            23.1,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "fast",
            fast_day
                + chrono::Duration::hours(23)
                + chrono::Duration::minutes(59)
                + chrono::Duration::seconds(20),
            0.0,
            24.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "fast",
            fast_day
                + chrono::Duration::hours(23)
                + chrono::Duration::minutes(59)
                + chrono::Duration::seconds(55),
            0.0,
            0.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store.rollup_completed_hours().await.unwrap();

    let fast_end = fast_day + chrono::Duration::days(1) - chrono::Duration::milliseconds(1);
    let fast_start = fast_end - chrono::Duration::hours(24);
    let fast_no_next = store
        .get_device_energy_summary("fast", fast_start, fast_end)
        .await
        .unwrap();
    assert!(
        (fast_no_next.load_kwh - 24.0).abs() < 1e-3,
        "fast-clock double count: {}",
        fast_no_next.load_kwh
    );

    store
        .store_device_data(&mk(
            "fast",
            fast_day + chrono::Duration::days(1) + chrono::Duration::minutes(5),
            0.0,
            0.2,
            0.0,
            None,
        ))
        .await
        .unwrap();
    let fast_with_next = store
        .get_device_energy_summary("fast", fast_start, fast_end)
        .await
        .unwrap();
    assert!(
        (fast_with_next.load_kwh - 24.0).abs() < 1e-3,
        "fast-clock double count with next day: {}",
        fast_with_next.load_kwh
    );

    // Retention-boundary lookahead: prune fast_day and next day's hour 0 into
    // device_data_hourly, then add an unpruned raw sample 20h later with
    // load = 25.0 >= 24.0. Lookahead must pick the adjacent pruned hourly
    // bucket (0.2) rather than jumping to the later raw sample (25.0).
    store.downsample_and_prune(2).await.unwrap();
    store
        .store_device_data(&mk(
            "fast",
            fast_day + chrono::Duration::days(1) + chrono::Duration::hours(20),
            0.0,
            25.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    let fast_prune_boundary = store
        .get_device_energy_summary("fast", fast_start, fast_end)
        .await
        .unwrap();
    assert!(
        (fast_prune_boundary.load_kwh - 24.0).abs() < 1e-3,
        "prune-boundary lookahead double count: {}",
        fast_prune_boundary.load_kwh
    );

    // Case 3: Raw mid-hour fast-clock reset AND mid-hour intermittent generator
    // run (both start and end inside the same unrolled hour).
    let raw_h = (Utc::now() - chrono::Duration::days(2))
        .date_naive()
        .and_hms_opt(23, 0, 0)
        .unwrap()
        .and_utc();
    store
        .store_device_data(&mk(
            "raw_mid",
            raw_h + chrono::Duration::seconds(5),
            0.0,
            23.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "raw_mid",
            raw_h + chrono::Duration::minutes(20),
            0.0,
            23.3,
            0.0,
            Some(0.0),
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "raw_mid",
            raw_h + chrono::Duration::minutes(40),
            0.0,
            23.7,
            0.0,
            Some(2.5),
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "raw_mid",
            raw_h + chrono::Duration::minutes(59) + chrono::Duration::seconds(25),
            0.0,
            24.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "raw_mid",
            raw_h + chrono::Duration::minutes(59) + chrono::Duration::seconds(55),
            0.0,
            0.0,
            0.0,
            None,
        ))
        .await
        .unwrap();

    let raw_res = store
        .get_device_energy_summary("raw_mid", raw_h, raw_h + chrono::Duration::hours(1))
        .await
        .unwrap();
    assert!(raw_res.has_data);
    assert!(
        (raw_res.load_kwh - 1.0).abs() < 1e-3,
        "got {}",
        raw_res.load_kwh
    );
    assert_eq!(raw_res.generator_kwh, Some(2.5));

    // Case 4: Partial tail hour with raw outage during [last_h, end_time] and
    // raw data later in (end_time, last_h + 1h) after rollup must NOT leak
    // post-end_time energy from device_data_hourly[last_h].
    let tail_h = (Utc::now() - chrono::Duration::days(2))
        .date_naive()
        .and_hms_opt(10, 0, 0)
        .unwrap()
        .and_utc();
    store
        .store_device_data(&mk(
            "outage",
            tail_h + chrono::Duration::minutes(1),
            0.0,
            5.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "outage",
            tail_h + chrono::Duration::minutes(59),
            0.0,
            6.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    // Next hour (11:00) only has samples AFTER 11:30
    store
        .store_device_data(&mk(
            "outage",
            tail_h + chrono::Duration::hours(1) + chrono::Duration::minutes(40),
            0.0,
            6.5,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store
        .store_device_data(&mk(
            "outage",
            tail_h + chrono::Duration::hours(1) + chrono::Duration::minutes(55),
            0.0,
            9.0,
            0.0,
            None,
        ))
        .await
        .unwrap();
    store.rollup_completed_hours().await.unwrap();

    let cut = store
        .get_device_energy_summary(
            "outage",
            tail_h,
            tail_h + chrono::Duration::hours(1) + chrono::Duration::minutes(30),
        )
        .await
        .unwrap();
    assert!(cut.has_data);
    assert!(
        (cut.load_kwh - 1.0).abs() < 1e-3,
        "leaked post-end energy: {}",
        cut.load_kwh
    );
}
