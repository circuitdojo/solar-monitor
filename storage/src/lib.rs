//! SQLite storage implementation for universal device data

use anyhow::Result;
use chrono::{DateTime, DurationRound, Utc};
use contracts::{
    DeviceData, DeviceMetrics, DeviceStatus, DeviceType, EnergySummaryDto, HealthStatus,
};
use solar_monitor_core::DeviceConfig;
use sqlx::SqlitePool;
use sqlx::sqlite::SqlitePoolOptions;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct QuickChargeSession {
    pub device_id: String,
    pub started_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub duration_minutes: u32,
    pub previous_settings: HashMap<String, String>,
    pub restoring: bool,
    pub last_error: Option<String>,
}

pub struct DataStore {
    pool: SqlitePool,
}

impl DataStore {
    pub async fn new(database_path: &str) -> Result<Self> {
        // Ensure parent directory exists (best-effort)
        if let Some(parent) = std::path::Path::new(database_path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }

        // Build connection URL.
        // Special-case in-memory to ensure correct behavior with pools.
        let (url, max_conns) = if database_path == ":memory:" {
            // Shared-cache memory so all pooled connections see same DB.
            ("sqlite::memory:?cache=shared".to_string(), 1u32)
        } else {
            // Best-effort: pre-create the SQLite file to avoid implicit creation issues.
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(false)
                .open(database_path);
            (format!("sqlite://{}?mode=rwc", database_path), 5u32)
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(max_conns)
            .connect(&url)
            .await?;

        // Run embedded migrations from the workspace migrations directory
        // Path is relative to this crate at compile time
        sqlx::migrate!("../migrations").run(&pool).await?;

        Ok(Self { pool })
    }

    pub async fn store_device_data(&self, data: &DeviceData) -> Result<()> {
        let metrics_json = serde_json::to_string(&data.metrics)?;
        let status_json = serde_json::to_string(&data.status)?;
        let device_type_str = device_type_to_str(data.device_type.clone());

        sqlx::query(
            r#"
            INSERT INTO device_data (
                device_id, timestamp, device_type, metrics, status, raw_data
            ) VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&data.device_id)
        .bind(data.timestamp)
        .bind(&device_type_str)
        .bind(&metrics_json)
        .bind(&status_json)
        .bind(&data.raw_data)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn get_latest_device_data(&self, device_id: &str) -> Result<Option<DeviceData>> {
        let row = sqlx::query(
            "SELECT * FROM device_data WHERE device_id = ? ORDER BY timestamp DESC LIMIT 1",
        )
        .bind(device_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(row_to_device_data))
    }

    /// Range query over full-resolution rows merged with hourly aggregates
    /// (older data lives only in device_data_hourly after downsampling; its
    /// points carry the hour's average, timestamped at the bucket start).
    pub async fn get_device_data_range(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        limit: Option<u32>,
    ) -> Result<Vec<DeviceData>> {
        self.get_device_data_range_bucketed(device_id, start_time, end_time, limit, None)
            .await
    }

    /// Range query with optional server-side time bucketing (`bucket_seconds`).
    ///
    /// - `None` or `Some(0)`: full-resolution rows from `device_data` plus
    ///   pruned hourly rows from `device_data_hourly` strictly before the
    ///   earliest raw hour in range.
    /// - `Some(b)` with `b < 3600`: one representative raw sample per `b`-second
    ///   epoch bucket (via covering-index `GROUP BY`), plus pruned hourly rows
    ///   strictly earlier than the raw coverage.
    /// - `Some(b)` with `b >= 3600`: reads `device_data_hourly` (re-aggregating
    ///   hourly averages into `b`-second buckets when `b > 3600`) plus any
    ///   uncovered raw hours (e.g. the current in-progress hour).
    ///
    /// Bucketed points carry epoch-aligned timestamps (`floor(ts / b) * b`) so
    /// parallel inverters line up on identical timestamps for combined history.
    pub async fn get_device_data_range_bucketed(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        limit: Option<u32>,
        bucket_seconds: Option<u32>,
    ) -> Result<Vec<DeviceData>> {
        let limit = limit.unwrap_or(1000).min(10_000) as usize;
        let bucket_secs = bucket_seconds
            .filter(|&b| b > 0)
            .map(|b| b.min(7 * 86_400) as i64);

        match bucket_secs {
            None => {
                let raw = sqlx::query(
                    r#"
                    SELECT * FROM device_data
                    WHERE device_id = ? AND timestamp BETWEEN ? AND ?
                    ORDER BY timestamp ASC
                    LIMIT ?
                    "#,
                )
                .bind(device_id)
                .bind(start_time)
                .bind(end_time)
                .bind(limit as i64)
                .fetch_all(&self.pool)
                .await?;
                let raw_points: Vec<DeviceData> = raw.into_iter().map(row_to_device_data).collect();

                let mut out = self
                    .fetch_hourly_before_raw(device_id, start_time, end_time, &raw_points, limit)
                    .await?;
                out.extend(raw_points);
                out.sort_by_key(|d| d.timestamp);
                out.truncate(limit);
                Ok(out)
            }
            Some(b) if b < 3600 => {
                let raw_points = self
                    .fetch_raw_bucketed(device_id, start_time, end_time, b, limit)
                    .await?;
                let mut out = self
                    .fetch_hourly_before_raw(device_id, start_time, end_time, &raw_points, limit)
                    .await?;
                out.extend(raw_points);
                out.sort_by_key(|d| d.timestamp);
                out.truncate(limit);
                Ok(out)
            }
            Some(b) => {
                self.fetch_coarse_bucketed(device_id, start_time, end_time, b, limit)
                    .await
            }
        }
    }

    async fn fetch_hourly_before_raw(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        raw_points: &[DeviceData],
        limit: usize,
    ) -> Result<Vec<DeviceData>> {
        let rows = if let Some(first_raw) = raw_points.first() {
            let cutoff = align_bucket(first_raw.timestamp, 3600);
            if cutoff <= start_time {
                return Ok(Vec::new());
            }
            sqlx::query(
                r#"
                SELECT device_id, hour_start, device_type, metrics_avg
                FROM device_data_hourly
                WHERE device_id = ? AND hour_start >= ? AND hour_start < ?
                ORDER BY hour_start ASC
                LIMIT ?
                "#,
            )
            .bind(device_id)
            .bind(start_time)
            .bind(cutoff)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                r#"
                SELECT device_id, hour_start, device_type, metrics_avg
                FROM device_data_hourly
                WHERE device_id = ? AND hour_start BETWEEN ? AND ?
                ORDER BY hour_start ASC
                LIMIT ?
                "#,
            )
            .bind(device_id)
            .bind(start_time)
            .bind(end_time)
            .bind(limit as i64)
            .fetch_all(&self.pool)
            .await?
        };

        Ok(rows.into_iter().map(hourly_row_to_device_data).collect())
    }

    async fn fetch_raw_bucketed(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        bucket_secs: i64,
        limit: usize,
    ) -> Result<Vec<DeviceData>> {
        // Inner subquery hits the covering index idx_device_data_device_time
        // (device_id, timestamp, id) without touching JSON table pages.
        let rows = sqlx::query(
            r#"
            SELECT * FROM device_data
            WHERE id IN (
                SELECT MAX(id) FROM device_data
                WHERE device_id = ? AND timestamp BETWEEN ? AND ?
                GROUP BY (CAST(strftime('%s', timestamp) AS INTEGER) / ?)
            )
            ORDER BY timestamp ASC
            LIMIT ?
            "#,
        )
        .bind(device_id)
        .bind(start_time)
        .bind(end_time)
        .bind(bucket_secs)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let mut d = row_to_device_data(r);
                let aligned = align_bucket(d.timestamp, bucket_secs);
                d.timestamp = aligned;
                d.status.last_seen = aligned;
                d
            })
            .collect())
    }

    async fn fetch_coarse_bucketed(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        bucket_secs: i64,
        limit: usize,
    ) -> Result<Vec<DeviceData>> {
        use sqlx::Row;

        let hourly_rows = sqlx::query(
            r#"
            SELECT device_id, hour_start, device_type, metrics_avg
            FROM device_data_hourly
            WHERE device_id = ? AND hour_start BETWEEN ? AND ?
            ORDER BY hour_start ASC
            "#,
        )
        .bind(device_id)
        .bind(start_time)
        .bind(end_time)
        .fetch_all(&self.pool)
        .await?;

        let mut covered_hours: HashSet<DateTime<Utc>> = HashSet::with_capacity(hourly_rows.len());
        let mut first_hourly: Option<DateTime<Utc>> = None;
        let mut last_hourly: Option<DateTime<Utc>> = None;
        let mut by_bucket: BTreeMap<DateTime<Utc>, DeviceData> = BTreeMap::new();

        if bucket_secs == 3600 {
            for r in hourly_rows {
                let d = hourly_row_to_device_data(r);
                covered_hours.insert(d.timestamp);
                first_hourly.get_or_insert(d.timestamp);
                last_hourly = Some(d.timestamp);
                by_bucket.insert(d.timestamp, d);
            }
        } else {
            // Group hourly JSON payloads into multi-hour buckets and average them.
            let mut grouped: BTreeMap<DateTime<Utc>, (String, Vec<serde_json::Value>)> =
                BTreeMap::new();
            for r in hourly_rows {
                let hour_start: DateTime<Utc> = r.get("hour_start");
                let dtype: String = r.get("device_type");
                let metrics_json: String = r.get("metrics_avg");
                covered_hours.insert(hour_start);
                first_hourly.get_or_insert(hour_start);
                last_hourly = Some(hour_start);
                let b_ts = align_bucket(hour_start, bucket_secs);
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&metrics_json) {
                    grouped
                        .entry(b_ts)
                        .or_insert_with(|| (dtype, Vec::new()))
                        .1
                        .push(val);
                }
            }
            for (b_ts, (dtype, vals)) in grouped {
                let (avg, _, _) = aggregate_json(&vals);
                let metrics: DeviceMetrics = serde_json::from_value(avg).unwrap_or_default();
                by_bucket.insert(
                    b_ts,
                    DeviceData {
                        device_id: device_id.to_string(),
                        timestamp: b_ts,
                        device_type: str_to_device_type(&dtype),
                        metrics,
                        status: DeviceStatus {
                            is_connected: true,
                            last_seen: b_ts,
                            health: HealthStatus::Healthy,
                            error_message: None,
                        },
                        raw_data: None,
                    },
                );
            }
        }

        // Fill any portions not yet rolled up into device_data_hourly
        // (e.g. the current in-progress hour, or before first rollup runs).
        let mut raw_fill = Vec::new();
        if let (Some(first_h), Some(last_h)) = (first_hourly, last_hourly) {
            if first_h > start_time {
                let head_end = first_h - chrono::Duration::nanoseconds(1);
                if head_end >= start_time {
                    raw_fill.extend(
                        self.fetch_raw_bucketed(
                            device_id,
                            start_time,
                            head_end,
                            bucket_secs,
                            limit,
                        )
                        .await?,
                    );
                }
            }
            let tail_start = (last_h + chrono::Duration::hours(1)).max(start_time);
            if tail_start <= end_time {
                raw_fill.extend(
                    self.fetch_raw_bucketed(device_id, tail_start, end_time, bucket_secs, limit)
                        .await?,
                );
            }
        } else {
            raw_fill.extend(
                self.fetch_raw_bucketed(device_id, start_time, end_time, bucket_secs, limit)
                    .await?,
            );
        }

        for d in raw_fill {
            let h = align_bucket(d.timestamp, 3600);
            if !covered_hours.contains(&h) {
                by_bucket.entry(d.timestamp).or_insert(d);
            }
        }

        let mut out: Vec<DeviceData> = by_bucket.into_values().collect();
        out.truncate(limit);
        Ok(out)
    }

    /// Earliest and latest stored timestamps for a device across both
    /// `device_data` and `device_data_hourly`.
    pub async fn get_device_data_bounds(
        &self,
        device_id: &str,
    ) -> Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
        use sqlx::Row;

        let raw = sqlx::query(
            r#"
            SELECT
                (SELECT timestamp FROM device_data WHERE device_id = ? ORDER BY timestamp ASC LIMIT 1) AS lo,
                (SELECT timestamp FROM device_data WHERE device_id = ? ORDER BY timestamp DESC LIMIT 1) AS hi
            "#,
        )
        .bind(device_id)
        .bind(device_id)
        .fetch_one(&self.pool)
        .await?;
        let raw_lo: Option<DateTime<Utc>> = raw.get("lo");
        let raw_hi: Option<DateTime<Utc>> = raw.get("hi");

        let hourly = sqlx::query(
            r#"
            SELECT
                (SELECT hour_start FROM device_data_hourly WHERE device_id = ? ORDER BY hour_start ASC LIMIT 1) AS lo,
                (SELECT hour_start FROM device_data_hourly WHERE device_id = ? ORDER BY hour_start DESC LIMIT 1) AS hi
            "#,
        )
        .bind(device_id)
        .bind(device_id)
        .fetch_one(&self.pool)
        .await?;
        let hourly_lo: Option<DateTime<Utc>> = hourly.get("lo");
        let hourly_hi: Option<DateTime<Utc>> = hourly.get("hi");

        let earliest = match (raw_lo, hourly_lo) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let latest = match (raw_hi, hourly_hi) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        Ok((earliest, latest))
    }

    /// Aggregate energy totals (kWh) over `[start_time, end_time]` for a single
    /// device by accumulating positive deltas and midnight resets across its
    /// daily `*_day_kwh` counters.
    ///
    /// Uses `device_data_hourly` (`metrics_min`/`metrics_max`) for completed
    /// hours strictly inside the window (so long ranges like 30d/90d/1y stay
    /// fast and are never smeared by multi-hour averaging) and reads raw rows
    /// from `device_data` for partial boundary hours and unrolled spans.
    pub async fn get_device_energy_summary(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> Result<EnergySummaryDto> {
        if start_time > end_time {
            return Ok(EnergySummaryDto::default());
        }

        let start_hour = align_bucket(start_time, 3600);
        let end_hour = align_bucket(end_time, 3600);
        let first_full_hour = if start_time == start_hour {
            start_hour
        } else {
            start_hour + chrono::Duration::hours(1)
        };

        // 1. Load hourly aggregates for hours starting in [first_full_hour, end_time).
        let mut hourly: BTreeMap<DateTime<Utc>, (EnergyCounters, EnergyCounters)> =
            if first_full_hour < end_time {
                self.fetch_hourly_energy_points(device_id, first_full_hour, end_time)
                    .await?
            } else {
                BTreeMap::new()
            };

        // 2. Load raw checkpoints for any uncovered or partial boundary spans.
        let mut raw_head = Vec::new();
        let mut raw_tail = Vec::new();

        if let (Some(&first_h), Some(&last_h)) = (hourly.keys().next(), hourly.keys().next_back()) {
            if first_h > start_time {
                let head_end = first_h - chrono::Duration::nanoseconds(1);
                if head_end >= start_time {
                    raw_head = self
                        .fetch_raw_energy_points(device_id, start_time, head_end)
                        .await?;
                }
            }

            // If `end_time` falls before the end of `last_h`, prefer raw rows
            // inside `[last_h, end_time]` so we don't include energy accrued
            // after `end_time`. Distinguish pruned history (no raw rows exist
            // anywhere in `last_h`) from an outage in `[last_h, end_time]` with
            // raw rows later in `(end_time, last_h + 1h)`.
            if last_h == end_hour && end_time < end_hour + chrono::Duration::seconds(3599) {
                let partial_start = last_h.max(start_time);
                let partial = self
                    .fetch_raw_energy_points(device_id, partial_start, end_time)
                    .await?;
                if !partial.is_empty() || self.has_raw_rows_in_hour(device_id, last_h).await? {
                    hourly.remove(&last_h);
                    raw_tail = partial;
                }
            } else {
                let tail_start = (last_h + chrono::Duration::hours(1)).max(start_time);
                if tail_start <= end_time {
                    raw_tail = self
                        .fetch_raw_energy_points(device_id, tail_start, end_time)
                        .await?;
                }
            }
        } else {
            raw_head = self
                .fetch_raw_energy_points(device_id, start_time, end_time)
                .await?;
        }

        if raw_head.is_empty() && hourly.is_empty() && raw_tail.is_empty() {
            return Ok(EnergySummaryDto::default());
        }

        // 3. Seed baseline from the most recent reading in `[start_time - 1h, start_time)`
        // so the first in-range increment (or a midnight reset right at `start_time`)
        // is captured without pulling in stale readings from days-long outages.
        // When `raw_head` is non-empty, never fall back to `start_hour`'s hourly
        // `metrics_max` (which reflects values up to `start_hour + 59m59s`, AFTER
        // `raw_head[0]`).
        let mut acc = EnergyAccumulator::default();
        let raw_starts_in_start_hour = raw_head
            .first()
            .is_some_and(|(ts, _)| align_bucket(*ts, 3600) == start_hour);
        let hourly_seed_cutoff = if raw_starts_in_start_hour {
            start_hour
        } else {
            start_time
        };
        if let Some((ts, c)) = self
            .fetch_energy_seed_before(device_id, start_time, hourly_seed_cutoff)
            .await?
        {
            acc.seed(ts, &c);
        }

        for (ts, c) in &raw_head {
            acc.push(*ts, c);
        }

        let hourly_vec: Vec<(DateTime<Utc>, EnergyCounters, EnergyCounters)> = hourly
            .into_iter()
            .map(|(h, (min_c, max_c))| (h, min_c, max_c))
            .collect();
        // When `raw_tail` is empty, peek one reading after the final hourly
        // bucket (within < 24h) so `push_hourly` can confirm clean midnight
        // resets on historical windows without false positives on fast/slow clocks.
        let tail_lookahead = if raw_tail.is_empty()
            && let Some((last_h, _, _)) = hourly_vec.last()
        {
            self.fetch_energy_lookahead_after(device_id, *last_h + chrono::Duration::hours(1))
                .await?
        } else {
            None
        };
        for (i, (hour_start, min_c, max_c)) in hourly_vec.iter().enumerate() {
            let hour_end = *hour_start + chrono::Duration::seconds(3599);
            let next_min = if let Some((next_h, next_min_c, _)) = hourly_vec.get(i + 1) {
                (*next_h - *hour_start < chrono::Duration::hours(24)).then_some(next_min_c)
            } else if let Some((tail_ts, tail_c)) = raw_tail.first() {
                (*tail_ts - hour_end < chrono::Duration::hours(24)).then_some(tail_c)
            } else {
                tail_lookahead.as_ref()
            };
            acc.push_hourly(*hour_start, min_c, max_c, next_min);
        }

        for (ts, c) in &raw_tail {
            acc.push(*ts, c);
        }

        Ok(acc.finish())
    }

    async fn has_raw_rows_in_hour(
        &self,
        device_id: &str,
        hour_start: DateTime<Utc>,
    ) -> Result<bool> {
        let hour_end = hour_start + chrono::Duration::hours(1);
        let row = sqlx::query(
            "SELECT 1 FROM device_data WHERE device_id = ? AND timestamp >= ? AND timestamp < ? LIMIT 1",
        )
        .bind(device_id)
        .bind(hour_start)
        .bind(hour_end)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.is_some())
    }

    async fn fetch_hourly_energy_points(
        &self,
        device_id: &str,
        from: DateTime<Utc>,
        to_exclusive: DateTime<Utc>,
    ) -> Result<BTreeMap<DateTime<Utc>, (EnergyCounters, EnergyCounters)>> {
        use sqlx::Row;

        let rows = sqlx::query(
            r#"
            SELECT
                hour_start,
                json_extract(metrics_min, '$.customMetrics') AS min_cm,
                json_extract(metrics_max, '$.customMetrics') AS max_cm
            FROM device_data_hourly
            WHERE device_id = ? AND hour_start >= ? AND hour_start < ?
            ORDER BY hour_start ASC
            "#,
        )
        .bind(device_id)
        .bind(from)
        .bind(to_exclusive)
        .fetch_all(&self.pool)
        .await?;

        let mut out = BTreeMap::new();
        for r in rows {
            let hour_start: DateTime<Utc> = r.get("hour_start");
            let min_c = EnergyCounters::from_json(r.get("min_cm"));
            let max_c = EnergyCounters::from_json(r.get("max_cm"));
            out.insert(hour_start, (min_c, max_c));
        }
        Ok(out)
    }

    async fn fetch_raw_energy_points(
        &self,
        device_id: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(DateTime<Utc>, EnergyCounters)>> {
        use sqlx::Row;

        let rows = sqlx::query(
            r#"
            SELECT
                timestamp,
                json_extract(metrics, '$.customMetrics') AS cm
            FROM device_data
            WHERE device_id = ? AND timestamp BETWEEN ? AND ?
            ORDER BY timestamp ASC
            "#,
        )
        .bind(device_id)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let ts: DateTime<Utc> = r.get("timestamp");
                (ts, EnergyCounters::from_json(r.get("cm")))
            })
            .collect())
    }

    async fn fetch_energy_seed_before(
        &self,
        device_id: &str,
        start_time: DateTime<Utc>,
        hourly_cutoff: DateTime<Utc>,
    ) -> Result<Option<(DateTime<Utc>, EnergyCounters)>> {
        use sqlx::Row;

        let window_start = start_time - chrono::Duration::hours(1);

        let raw = sqlx::query(
            r#"
            SELECT
                timestamp,
                json_extract(metrics, '$.customMetrics') AS cm
            FROM device_data
            WHERE device_id = ? AND timestamp >= ? AND timestamp < ?
            ORDER BY timestamp DESC
            LIMIT 1
            "#,
        )
        .bind(device_id)
        .bind(window_start)
        .bind(start_time)
        .fetch_optional(&self.pool)
        .await?;

        if let Some(r) = raw {
            let ts: DateTime<Utc> = r.get("timestamp");
            return Ok(Some((ts, EnergyCounters::from_json(r.get("cm")))));
        }

        let hourly_window_start = hourly_cutoff - chrono::Duration::hours(1);
        let hourly = sqlx::query(
            r#"
            SELECT
                hour_start,
                json_extract(metrics_max, '$.customMetrics') AS cm
            FROM device_data_hourly
            WHERE device_id = ? AND hour_start >= ? AND hour_start < ?
            ORDER BY hour_start DESC
            LIMIT 1
            "#,
        )
        .bind(device_id)
        .bind(hourly_window_start)
        .bind(hourly_cutoff)
        .fetch_optional(&self.pool)
        .await?;

        Ok(hourly.map(|r| {
            let hour_start: DateTime<Utc> = r.get("hour_start");
            (
                hour_start + chrono::Duration::seconds(3599),
                EnergyCounters::from_json(r.get("cm")),
            )
        }))
    }

    async fn fetch_energy_lookahead_after(
        &self,
        device_id: &str,
        after: DateTime<Utc>,
    ) -> Result<Option<EnergyCounters>> {
        use sqlx::Row;

        let horizon = after + chrono::Duration::hours(23);

        let raw = sqlx::query(
            r#"
            SELECT
                timestamp,
                json_extract(metrics, '$.customMetrics') AS cm
            FROM device_data
            WHERE device_id = ? AND timestamp >= ? AND timestamp < ?
            ORDER BY timestamp ASC
            LIMIT 1
            "#,
        )
        .bind(device_id)
        .bind(after)
        .bind(horizon)
        .fetch_optional(&self.pool)
        .await?
        .map(|r| {
            let ts: DateTime<Utc> = r.get("timestamp");
            (ts, EnergyCounters::from_json(r.get("cm")))
        });

        let hourly = sqlx::query(
            r#"
            SELECT
                hour_start,
                json_extract(metrics_min, '$.customMetrics') AS cm
            FROM device_data_hourly
            WHERE device_id = ? AND hour_start >= ? AND hour_start < ?
            ORDER BY hour_start ASC
            LIMIT 1
            "#,
        )
        .bind(device_id)
        .bind(after)
        .bind(horizon)
        .fetch_optional(&self.pool)
        .await?
        .map(|r| {
            let hour_start: DateTime<Utc> = r.get("hour_start");
            (hour_start, EnergyCounters::from_json(r.get("cm")))
        });

        // Pick whichever source is chronologically earlier so a raw row hours
        // later (after a retention-prune cutoff) never shadows an immediately
        // adjacent pruned hourly bucket.
        Ok(match (raw, hourly) {
            (Some((raw_ts, raw_c)), Some((hour_start, hourly_c))) => {
                if hour_start + chrono::Duration::hours(1) <= raw_ts {
                    Some(hourly_c)
                } else {
                    Some(raw_c)
                }
            }
            (Some((_, c)), None) | (None, Some((_, c))) => Some(c),
            (None, None) => None,
        })
    }

    /// Roll up completed hours (strictly before the current UTC hour) from
    /// `device_data` into `device_data_hourly` without deleting raw rows, so
    /// long-range chart queries (30d/90d/1y) stay fast while full-resolution
    /// rows remain intact for the retention window.
    pub async fn rollup_completed_hours(&self) -> Result<u64> {
        use sqlx::Row;

        let current_hour = Utc::now().duration_trunc(chrono::Duration::hours(1))?;
        let device_rows =
            sqlx::query("SELECT DISTINCT device_id FROM device_data WHERE timestamp < ?")
                .bind(current_hour)
                .fetch_all(&self.pool)
                .await?;

        let mut hours_written = 0u64;
        for dr in device_rows {
            let device_id: String = dr.get("device_id");
            let last_hourly: Option<DateTime<Utc>> = sqlx::query(
                "SELECT hour_start FROM device_data_hourly WHERE device_id = ? ORDER BY hour_start DESC LIMIT 1",
            )
            .bind(&device_id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.get("hour_start"));

            let mut scan_from = last_hourly.map(|h| h + chrono::Duration::hours(1));
            loop {
                let next = if let Some(from) = scan_from {
                    sqlx::query(
                        "SELECT timestamp, device_type FROM device_data
                         WHERE device_id = ? AND timestamp >= ? AND timestamp < ?
                         ORDER BY timestamp ASC LIMIT 1",
                    )
                    .bind(&device_id)
                    .bind(from)
                    .bind(current_hour)
                    .fetch_optional(&self.pool)
                    .await?
                } else {
                    sqlx::query(
                        "SELECT timestamp, device_type FROM device_data
                         WHERE device_id = ? AND timestamp < ?
                         ORDER BY timestamp ASC LIMIT 1",
                    )
                    .bind(&device_id)
                    .bind(current_hour)
                    .fetch_optional(&self.pool)
                    .await?
                };
                let Some(r) = next else { break };
                let ts: DateTime<Utc> = r.get("timestamp");
                let device_type: String = r.get("device_type");
                let hour_start = ts.duration_trunc(chrono::Duration::hours(1))?;
                let hour_end = hour_start + chrono::Duration::hours(1);

                let samples = sqlx::query(
                    "SELECT metrics FROM device_data
                     WHERE device_id = ? AND timestamp >= ? AND timestamp < ?",
                )
                .bind(&device_id)
                .bind(hour_start)
                .bind(hour_end)
                .fetch_all(&self.pool)
                .await?;
                let values: Vec<serde_json::Value> = samples
                    .iter()
                    .filter_map(|r| serde_json::from_str(&r.get::<String, _>("metrics")).ok())
                    .collect();
                let count = values.len() as i64;
                let (avg, min, max) = aggregate_json(&values);

                sqlx::query(
                    r#"
                    INSERT OR REPLACE INTO device_data_hourly
                        (device_id, hour_start, device_type, metrics_avg, metrics_min, metrics_max, sample_count)
                    VALUES (?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(&device_id)
                .bind(hour_start)
                .bind(&device_type)
                .bind(serde_json::to_string(&avg)?)
                .bind(serde_json::to_string(&min)?)
                .bind(serde_json::to_string(&max)?)
                .bind(count)
                .execute(&self.pool)
                .await?;

                hours_written += 1;
                scan_from = Some(hour_end);
            }
        }
        Ok(hours_written)
    }

    /// Fold full-resolution rows older than `keep_full_days` into hourly
    /// avg/min/max aggregates, then delete them. Only complete hour buckets
    /// (entirely before the hour-aligned cutoff) are touched. Returns
    /// (raw rows pruned, hourly rows written).
    pub async fn downsample_and_prune(&self, keep_full_days: u32) -> Result<(u64, u64)> {
        use sqlx::Row;

        let cutoff = (Utc::now() - chrono::Duration::days(keep_full_days as i64))
            .duration_trunc(chrono::Duration::hours(1))?;

        let mut rows_pruned = 0u64;
        let mut hours_written = 0u64;
        loop {
            // Oldest remaining raw row before the cutoff picks the next bucket
            let oldest = sqlx::query(
                "SELECT device_id, timestamp, device_type FROM device_data
                 WHERE timestamp < ? ORDER BY timestamp ASC LIMIT 1",
            )
            .bind(cutoff)
            .fetch_optional(&self.pool)
            .await?;
            let Some(r) = oldest else { break };
            let device_id: String = r.get("device_id");
            let ts: DateTime<Utc> = r.get("timestamp");
            let device_type: String = r.get("device_type");
            let hour_start = ts.duration_trunc(chrono::Duration::hours(1))?;
            let hour_end = hour_start + chrono::Duration::hours(1);

            let samples = sqlx::query(
                "SELECT metrics FROM device_data
                 WHERE device_id = ? AND timestamp >= ? AND timestamp < ?",
            )
            .bind(&device_id)
            .bind(hour_start)
            .bind(hour_end)
            .fetch_all(&self.pool)
            .await?;
            let values: Vec<serde_json::Value> = samples
                .iter()
                .filter_map(|r| serde_json::from_str(&r.get::<String, _>("metrics")).ok())
                .collect();
            let count = values.len() as i64;
            let (avg, min, max) = aggregate_json(&values);

            let mut tx = self.pool.begin().await?;
            sqlx::query(
                r#"
                INSERT OR REPLACE INTO device_data_hourly
                    (device_id, hour_start, device_type, metrics_avg, metrics_min, metrics_max, sample_count)
                VALUES (?, ?, ?, ?, ?, ?, ?)
                "#,
            )
            .bind(&device_id)
            .bind(hour_start)
            .bind(&device_type)
            .bind(serde_json::to_string(&avg)?)
            .bind(serde_json::to_string(&min)?)
            .bind(serde_json::to_string(&max)?)
            .bind(count)
            .execute(&mut *tx)
            .await?;
            let deleted = sqlx::query(
                "DELETE FROM device_data
                 WHERE device_id = ? AND timestamp >= ? AND timestamp < ?",
            )
            .bind(&device_id)
            .bind(hour_start)
            .bind(hour_end)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            rows_pruned += deleted.rows_affected();
            hours_written += 1;
        }
        Ok((rows_pruned, hours_written))
    }

    // Device config persistence
    pub async fn upsert_device_config(&self, cfg: &DeviceConfig) -> Result<()> {
        let dtype = device_type_to_str(cfg.device_type.clone());
        let params = serde_json::to_string(&cfg.connection_params)?;
        sqlx::query(
            r#"
            INSERT INTO devices (id, name, device_type, protocol, connection_params, enabled, poll_interval_seconds)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name,
                device_type=excluded.device_type,
                protocol=excluded.protocol,
                connection_params=excluded.connection_params,
                enabled=excluded.enabled,
                poll_interval_seconds=excluded.poll_interval_seconds
            "#,
        )
        .bind(&cfg.id)
        .bind(&cfg.name)
        .bind(&dtype)
        .bind(&cfg.protocol)
        .bind(&params)
        .bind(cfg.enabled as i32)
        .bind(cfg.poll_interval_seconds as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_device_config(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM devices WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_device_configs(&self) -> Result<Vec<DeviceConfig>> {
        let rows = sqlx::query("SELECT * FROM devices ORDER BY created_at ASC")
            .fetch_all(&self.pool)
            .await?;
        use sqlx::Row;
        let mut out = Vec::new();
        for r in rows {
            let id: String = r.get("id");
            let name: String = r.get("name");
            let dt: String = r.get("device_type");
            let protocol: String = r.get("protocol");
            let params: String = r.get("connection_params");
            let enabled: i64 = r.get("enabled");
            let poll: i64 = r.get("poll_interval_seconds");
            let device_type = match dt.as_str() {
                "solarinverter" => DeviceType::SolarInverter,
                "batterysystem" => DeviceType::BatterySystem,
                "chargecontroller" => DeviceType::ChargeController,
                "energymeter" => DeviceType::EnergyMeter,
                _ => DeviceType::SolarInverter,
            };
            let connection_params: std::collections::HashMap<String, String> =
                serde_json::from_str(&params).unwrap_or_default();
            out.push(DeviceConfig {
                id,
                name,
                device_type,
                protocol,
                connection_params,
                enabled: enabled != 0,
                poll_interval_seconds: poll as u32,
            });
        }
        Ok(out)
    }

    pub async fn get_device_config(&self, id: &str) -> Result<Option<DeviceConfig>> {
        let row = sqlx::query("SELECT * FROM devices WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| {
            use sqlx::Row;
            let id: String = r.get("id");
            let name: String = r.get("name");
            let dt: String = r.get("device_type");
            let protocol: String = r.get("protocol");
            let params: String = r.get("connection_params");
            let enabled: i64 = r.get("enabled");
            let poll: i64 = r.get("poll_interval_seconds");
            let device_type = match dt.as_str() {
                "solarinverter" => DeviceType::SolarInverter,
                "batterysystem" => DeviceType::BatterySystem,
                "chargecontroller" => DeviceType::ChargeController,
                "energymeter" => DeviceType::EnergyMeter,
                _ => DeviceType::SolarInverter,
            };
            let connection_params: std::collections::HashMap<String, String> =
                serde_json::from_str(&params).unwrap_or_default();
            DeviceConfig {
                id,
                name,
                device_type,
                protocol,
                connection_params,
                enabled: enabled != 0,
                poll_interval_seconds: poll as u32,
            }
        }))
    }
}

impl DataStore {
    // Notification channels

    pub async fn upsert_notification_channel(
        &self,
        ch: &contracts::NotificationChannelDto,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO notification_channels (id, name, kind, config, enabled)
            VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name,
                kind=excluded.kind,
                config=excluded.config,
                enabled=excluded.enabled
            "#,
        )
        .bind(&ch.id)
        .bind(&ch.name)
        .bind(enum_str(&ch.kind)?)
        .bind(serde_json::to_string(&ch.config)?)
        .bind(ch.enabled as i32)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_notification_channels(
        &self,
    ) -> Result<Vec<contracts::NotificationChannelDto>> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT * FROM notification_channels ORDER BY created_at ASC")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let kind_s: String = r.get("kind");
            let config_s: String = r.get("config");
            out.push(contracts::NotificationChannelDto {
                id: r.get("id"),
                name: r.get("name"),
                kind: enum_from_str(&kind_s)?,
                config: serde_json::from_str(&config_s)?,
                enabled: r.get::<i64, _>("enabled") != 0,
            });
        }
        Ok(out)
    }

    pub async fn delete_notification_channel(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM notification_channels WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // Notification rules

    pub async fn upsert_notification_rule(
        &self,
        rule: &contracts::NotificationRuleDto,
    ) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO notification_rules
                (id, name, event, device_id, params, channel_ids, enabled, cooldown_seconds)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name,
                event=excluded.event,
                device_id=excluded.device_id,
                params=excluded.params,
                channel_ids=excluded.channel_ids,
                enabled=excluded.enabled,
                cooldown_seconds=excluded.cooldown_seconds
            "#,
        )
        .bind(&rule.id)
        .bind(&rule.name)
        .bind(enum_str(&rule.event)?)
        .bind(&rule.device_id)
        .bind(serde_json::to_string(&rule.params)?)
        .bind(serde_json::to_string(&rule.channel_ids)?)
        .bind(rule.enabled as i32)
        .bind(rule.cooldown_seconds as i64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_notification_rules(&self) -> Result<Vec<contracts::NotificationRuleDto>> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT * FROM notification_rules ORDER BY created_at ASC")
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let event_s: String = r.get("event");
            let params_s: String = r.get("params");
            let channels_s: String = r.get("channel_ids");
            out.push(contracts::NotificationRuleDto {
                id: r.get("id"),
                name: r.get("name"),
                event: enum_from_str(&event_s)?,
                device_id: r.get("device_id"),
                params: serde_json::from_str(&params_s)?,
                channel_ids: serde_json::from_str(&channels_s)?,
                enabled: r.get::<i64, _>("enabled") != 0,
                cooldown_seconds: r.get::<i64, _>("cooldown_seconds") as u32,
            });
        }
        Ok(out)
    }

    pub async fn delete_notification_rule(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM notification_rules WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // Notification delivery log

    /// Retention cap: newest rows kept, oldest pruned on insert.
    const NOTIFICATION_LOG_CAP: i64 = 1000;

    /// Returns the id of the inserted row (used to amend the outcome when a
    /// retried delivery later succeeds).
    pub async fn append_notification_log(
        &self,
        entry: &contracts::NotificationLogEntryDto,
    ) -> Result<i64> {
        let id = sqlx::query(
            r#"
            INSERT INTO notification_log
                (timestamp, rule_id, rule_name, device_id, title, body,
                 channel_id, channel_name, ok, error)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(entry.timestamp)
        .bind(&entry.rule_id)
        .bind(&entry.rule_name)
        .bind(&entry.device_id)
        .bind(&entry.title)
        .bind(&entry.body)
        .bind(&entry.channel_id)
        .bind(&entry.channel_name)
        .bind(entry.ok as i32)
        .bind(&entry.error)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();
        sqlx::query(
            "DELETE FROM notification_log WHERE id NOT IN
             (SELECT id FROM notification_log ORDER BY id DESC LIMIT ?)",
        )
        .bind(Self::NOTIFICATION_LOG_CAP)
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Amend a log entry's outcome — a delivery that failed on the first
    /// attempt and succeeded (or finally gave up) on a retry.
    pub async fn update_notification_log_result(
        &self,
        id: i64,
        ok: bool,
        error: Option<&str>,
    ) -> Result<()> {
        sqlx::query("UPDATE notification_log SET ok = ?, error = ? WHERE id = ?")
            .bind(ok as i32)
            .bind(error)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn list_notification_log(
        &self,
        limit: u32,
    ) -> Result<Vec<contracts::NotificationLogEntryDto>> {
        use sqlx::Row;
        let rows = sqlx::query("SELECT * FROM notification_log ORDER BY id DESC LIMIT ?")
            .bind(limit.min(1000) as i64)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| contracts::NotificationLogEntryDto {
                id: r.get("id"),
                timestamp: r.get("timestamp"),
                rule_id: r.get("rule_id"),
                rule_name: r.get("rule_name"),
                device_id: r.get("device_id"),
                title: r.get("title"),
                body: r.get("body"),
                channel_id: r.get("channel_id"),
                channel_name: r.get("channel_name"),
                ok: r.get::<i64, _>("ok") != 0,
                error: r.get("error"),
            })
            .collect())
    }

    // Quick charge sessions

    pub async fn upsert_quick_charge_session(&self, s: &QuickChargeSession) -> Result<()> {
        let prev_json = serde_json::to_string(&s.previous_settings)?;
        sqlx::query(
            r#"
            INSERT INTO quick_charge_sessions
                (device_id, started_at, ends_at, duration_minutes, previous_settings, restoring, last_error)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(device_id) DO UPDATE SET
                started_at=excluded.started_at,
                ends_at=excluded.ends_at,
                duration_minutes=excluded.duration_minutes,
                previous_settings=excluded.previous_settings,
                restoring=excluded.restoring,
                last_error=excluded.last_error
            "#,
        )
        .bind(&s.device_id)
        .bind(s.started_at)
        .bind(s.ends_at)
        .bind(s.duration_minutes as i64)
        .bind(&prev_json)
        .bind(s.restoring as i32)
        .bind(&s.last_error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_quick_charge_session(
        &self,
        device_id: &str,
    ) -> Result<Option<QuickChargeSession>> {
        let row = sqlx::query("SELECT * FROM quick_charge_sessions WHERE device_id = ?")
            .bind(device_id)
            .fetch_optional(&self.pool)
            .await?;
        row.map(row_to_quick_charge_session).transpose()
    }

    pub async fn list_quick_charge_sessions(&self) -> Result<Vec<QuickChargeSession>> {
        let rows = sqlx::query("SELECT * FROM quick_charge_sessions ORDER BY started_at ASC")
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(row_to_quick_charge_session).collect()
    }

    pub async fn delete_quick_charge_session(&self, device_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM quick_charge_sessions WHERE device_id = ?")
            .bind(device_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

fn align_bucket(ts: DateTime<Utc>, bucket_secs: i64) -> DateTime<Utc> {
    let secs = ts.timestamp().div_euclid(bucket_secs) * bucket_secs;
    DateTime::from_timestamp(secs, 0).unwrap_or(ts)
}

fn hourly_row_to_device_data(r: sqlx::sqlite::SqliteRow) -> DeviceData {
    use sqlx::Row;
    let timestamp: DateTime<Utc> = r.get("hour_start");
    let metrics_json: String = r.get("metrics_avg");
    DeviceData {
        device_id: r.get("device_id"),
        timestamp,
        device_type: str_to_device_type(&r.get::<String, _>("device_type")),
        metrics: serde_json::from_str(&metrics_json).unwrap_or_default(),
        status: DeviceStatus {
            is_connected: true,
            last_seen: timestamp,
            health: HealthStatus::Healthy,
            error_message: None,
        },
        raw_data: None,
    }
}

fn row_to_quick_charge_session(r: sqlx::sqlite::SqliteRow) -> Result<QuickChargeSession> {
    use sqlx::Row;
    let prev_json: String = r.get("previous_settings");
    Ok(QuickChargeSession {
        device_id: r.get("device_id"),
        started_at: r.get("started_at"),
        ends_at: r.get("ends_at"),
        duration_minutes: r.get::<i64, _>("duration_minutes") as u32,
        previous_settings: serde_json::from_str(&prev_json)?,
        restoring: r.get::<i64, _>("restoring") != 0,
        last_error: r.get("last_error"),
    })
}

/// Store serde-renamed enums as their bare JSON string (e.g. "gridState").
fn enum_str<T: serde::Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string(v)?.trim_matches('"').to_string())
}

fn enum_from_str<T: serde::de::DeserializeOwned>(s: &str) -> Result<T> {
    Ok(serde_json::from_str(&format!("\"{}\"", s))?)
}

fn row_to_device_data(r: sqlx::sqlite::SqliteRow) -> DeviceData {
    // Use column getters by name
    // We must map the row struct; since query! macro returns a struct, but here we used dynamic Row for flexibility
    use sqlx::Row;

    let device_id: String = r.get("device_id");
    let timestamp: DateTime<Utc> = r.get("timestamp");
    let device_type: String = r.get("device_type");
    let metrics_json: String = r.get("metrics");
    let status_json: String = r.get("status");
    let raw_data: Option<String> = r.try_get("raw_data").ok();

    let device_type = match device_type.as_str() {
        "solarinverter" => DeviceType::SolarInverter,
        "batterysystem" => DeviceType::BatterySystem,
        "chargecontroller" => DeviceType::ChargeController,
        "energymeter" => DeviceType::EnergyMeter,
        _ => DeviceType::SolarInverter,
    };

    let metrics: DeviceMetrics = serde_json::from_str(&metrics_json).unwrap_or_default();
    let status: DeviceStatus = serde_json::from_str(&status_json).unwrap_or(DeviceStatus {
        is_connected: false,
        last_seen: timestamp,
        health: HealthStatus::Offline,
        error_message: Some("unavailable".to_string()),
    });

    DeviceData {
        device_id,
        timestamp,
        device_type,
        metrics,
        status,
        raw_data,
    }
}

fn str_to_device_type(s: &str) -> DeviceType {
    match s {
        "solarinverter" => DeviceType::SolarInverter,
        "batterysystem" => DeviceType::BatterySystem,
        "chargecontroller" => DeviceType::ChargeController,
        "energymeter" => DeviceType::EnergyMeter,
        _ => DeviceType::SolarInverter,
    }
}

/// Recursively aggregate JSON metric samples into (avg, min, max), keeping
/// the DeviceMetrics shape: numeric leaves are aggregated; objects recurse
/// over the union of keys (so intermittent customMetrics like gen_power
/// still aggregate); anything else (strings, arrays, bools) carries the
/// last non-null sample in all three outputs.
fn aggregate_json(
    samples: &[serde_json::Value],
) -> (serde_json::Value, serde_json::Value, serde_json::Value) {
    use serde_json::Value;

    let present: Vec<&Value> = samples.iter().filter(|v| !v.is_null()).collect();
    let Some(last) = present.last() else {
        return (Value::Null, Value::Null, Value::Null);
    };

    if present.iter().all(|v| v.is_object()) {
        let mut keys: Vec<&String> = present
            .iter()
            .flat_map(|v| v.as_object().unwrap().keys())
            .collect();
        keys.sort();
        keys.dedup();
        let mut avg = serde_json::Map::new();
        let mut min = serde_json::Map::new();
        let mut max = serde_json::Map::new();
        for key in keys {
            let children: Vec<Value> = present
                .iter()
                .filter_map(|v| v.as_object().unwrap().get(key).cloned())
                .collect();
            let (a, lo, hi) = aggregate_json(&children);
            avg.insert(key.clone(), a);
            min.insert(key.clone(), lo);
            max.insert(key.clone(), hi);
        }
        return (Value::Object(avg), Value::Object(min), Value::Object(max));
    }

    let nums: Vec<f64> = present.iter().filter_map(|v| v.as_f64()).collect();
    if !nums.is_empty() {
        let n = |f: f64| {
            serde_json::Number::from_f64(f)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        };
        let avg = nums.iter().sum::<f64>() / nums.len() as f64;
        let lo = nums.iter().cloned().fold(f64::INFINITY, f64::min);
        let hi = nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        return (n(avg), n(lo), n(hi));
    }

    ((*last).clone(), (*last).clone(), (*last).clone())
}

fn device_type_to_str(dt: DeviceType) -> String {
    match dt {
        DeviceType::SolarInverter => "solarinverter",
        DeviceType::BatterySystem => "batterysystem",
        DeviceType::ChargeController => "chargecontroller",
        DeviceType::EnergyMeter => "energymeter",
    }
    .to_string()
}

#[derive(Default, serde::Deserialize)]
struct EnergyCounters {
    #[serde(rename = "pv1_day_kwh")]
    pv1: Option<f64>,
    #[serde(rename = "pv2_day_kwh")]
    pv2: Option<f64>,
    #[serde(rename = "pv3_day_kwh")]
    pv3: Option<f64>,
    #[serde(rename = "load_day_kwh")]
    load: Option<f64>,
    #[serde(rename = "charge_day_kwh")]
    charge: Option<f64>,
    #[serde(rename = "discharge_day_kwh")]
    discharge: Option<f64>,
    #[serde(rename = "import_day_kwh")]
    import: Option<f64>,
    #[serde(rename = "export_day_kwh")]
    export: Option<f64>,
    #[serde(rename = "gen_day_kwh")]
    generator: Option<f64>,
}

impl EnergyCounters {
    fn from_json(raw: Option<String>) -> Self {
        raw.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct CounterAcc {
    total: f64,
    prev: Option<(DateTime<Utc>, f64)>,
    seen: bool,
}

impl CounterAcc {
    const RESET_EPS: f64 = 1e-6;

    fn seed(&mut self, ts: DateTime<Utc>, val: Option<f64>) {
        if let Some(v) = val.filter(|v| v.is_finite()) {
            self.prev = Some((ts, v));
        }
    }

    fn push(&mut self, ts: DateTime<Utc>, val: Option<f64>) {
        let Some(v) = val.filter(|v| v.is_finite()) else {
            return;
        };
        self.seen = true;
        if let Some((prev_ts, prev_v)) = self.prev {
            let elapsed = ts.signed_duration_since(prev_ts);
            if elapsed >= chrono::Duration::hours(24) || v + Self::RESET_EPS < prev_v {
                self.total += v.max(0.0);
            } else if v > prev_v {
                self.total += v - prev_v;
            }
        }
        self.prev = Some((ts, v));
    }

    fn push_hourly(
        &mut self,
        hour_start: DateTime<Utc>,
        min_val: Option<f64>,
        max_val: Option<f64>,
        next_min_val: Option<f64>,
    ) {
        let Some(max_v) = max_val.filter(|v| v.is_finite()) else {
            return;
        };
        let min_v = min_val.filter(|v| v.is_finite());
        let next_min = next_min_val.filter(|v| v.is_finite());
        let ts = hour_start + chrono::Duration::seconds(3599);

        if self.prev.is_none()
            && let Some(lo) = min_v
        {
            self.seed(hour_start, Some(lo));
        }

        self.seen = true;
        if let Some((prev_ts, prev_v)) = self.prev {
            let elapsed = ts.signed_duration_since(prev_ts);
            let dropped_below_prev = max_v + Self::RESET_EPS < prev_v;
            // Detect a clean midnight reset whose hour-0 accumulation matched or
            // exceeded yesterday's total: the hour dipped below `prev_v` and
            // next-hour data confirms the counter stayed at/above `max_v`
            // (ruling out fast-clock and slow-clock resets without 2x overcounting).
            let reset_within_hour = min_v.is_some_and(|lo| lo + Self::RESET_EPS < prev_v)
                && next_min.is_some_and(|nm| nm + Self::RESET_EPS >= max_v);
            if elapsed >= chrono::Duration::hours(24) || dropped_below_prev || reset_within_hour {
                self.total += max_v.max(0.0);
            } else if max_v > prev_v {
                self.total += max_v - prev_v;
            }
        }
        self.prev = Some((ts, max_v));
    }
}

#[derive(Default)]
struct EnergyAccumulator {
    pv1: CounterAcc,
    pv2: CounterAcc,
    pv3: CounterAcc,
    load: CounterAcc,
    charge: CounterAcc,
    discharge: CounterAcc,
    import: CounterAcc,
    export: CounterAcc,
    generator: CounterAcc,
}

impl EnergyAccumulator {
    fn seed(&mut self, ts: DateTime<Utc>, c: &EnergyCounters) {
        self.pv1.seed(ts, c.pv1);
        self.pv2.seed(ts, c.pv2);
        self.pv3.seed(ts, c.pv3);
        self.load.seed(ts, c.load);
        self.charge.seed(ts, c.charge);
        self.discharge.seed(ts, c.discharge);
        self.import.seed(ts, c.import);
        self.export.seed(ts, c.export);
        self.generator.seed(ts, c.generator);
    }

    fn push(&mut self, ts: DateTime<Utc>, c: &EnergyCounters) {
        self.pv1.push(ts, c.pv1);
        self.pv2.push(ts, c.pv2);
        self.pv3.push(ts, c.pv3);
        self.load.push(ts, c.load);
        self.charge.push(ts, c.charge);
        self.discharge.push(ts, c.discharge);
        self.import.push(ts, c.import);
        self.export.push(ts, c.export);
        self.generator.push(ts, c.generator);
    }

    fn push_hourly(
        &mut self,
        hour_start: DateTime<Utc>,
        min_c: &EnergyCounters,
        max_c: &EnergyCounters,
        next_min: Option<&EnergyCounters>,
    ) {
        self.pv1.push_hourly(
            hour_start,
            min_c.pv1,
            max_c.pv1,
            next_min.and_then(|c| c.pv1),
        );
        self.pv2.push_hourly(
            hour_start,
            min_c.pv2,
            max_c.pv2,
            next_min.and_then(|c| c.pv2),
        );
        self.pv3.push_hourly(
            hour_start,
            min_c.pv3,
            max_c.pv3,
            next_min.and_then(|c| c.pv3),
        );
        self.load.push_hourly(
            hour_start,
            min_c.load,
            max_c.load,
            next_min.and_then(|c| c.load),
        );
        self.charge.push_hourly(
            hour_start,
            min_c.charge,
            max_c.charge,
            next_min.and_then(|c| c.charge),
        );
        self.discharge.push_hourly(
            hour_start,
            min_c.discharge,
            max_c.discharge,
            next_min.and_then(|c| c.discharge),
        );
        self.import.push_hourly(
            hour_start,
            min_c.import,
            max_c.import,
            next_min.and_then(|c| c.import),
        );
        self.export.push_hourly(
            hour_start,
            min_c.export,
            max_c.export,
            next_min.and_then(|c| c.export),
        );
        self.generator.push_hourly(
            hour_start,
            min_c.generator,
            max_c.generator,
            next_min.and_then(|c| c.generator),
        );
    }

    fn finish(self) -> EnergySummaryDto {
        let round = |v: f64| (v * 1000.0).round() / 1000.0;
        let has_data = self.pv1.seen
            || self.pv2.seen
            || self.pv3.seen
            || self.load.seen
            || self.charge.seen
            || self.discharge.seen
            || self.import.seen
            || self.export.seen
            || self.generator.seen;
        EnergySummaryDto {
            solar_kwh: round(self.pv1.total + self.pv2.total + self.pv3.total),
            load_kwh: round(self.load.total),
            charged_kwh: round(self.charge.total),
            discharged_kwh: round(self.discharge.total),
            imported_kwh: round(self.import.total),
            exported_kwh: round(self.export.total),
            generator_kwh: self.generator.seen.then(|| round(self.generator.total)),
            has_data,
        }
    }
}
