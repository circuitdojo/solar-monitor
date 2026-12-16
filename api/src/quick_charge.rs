//! Timed quick-charge sessions backed by each inverter's curated AC-charge
//! settings (`SettingsAccess`) and persisted in SQLite.
//!
//! The EG4 6000XP Modbus register map has no dedicated "quick charge" coil;
//! quick charging works the same way the vendor app does — temporarily enabling
//! AC charging by time on window 3 (`00:00-23:59`, immune to inverter RTC
//! drift) with SOC limit 100%, while leaving the user's configured charge
//! current limits untouched. The original values are persisted to SQLite
//! *before* any register is written and restored automatically when the timer
//! expires, when stopped manually, or on restart after power loss.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use contracts::{QuickChargeStatusDto, SettingValueDto};
use solar_monitor_core::SettingsAccess;
use solar_monitor_storage::QuickChargeSession;

use crate::{ApiError, ApiResult, AppState, device_settings_access};

pub const DEFAULT_DURATION_MINUTES: u32 = 60;
pub const MIN_DURATION_MINUTES: u32 = 5;
pub const MAX_DURATION_MINUTES: u32 = 240;

const REQUIRED_KEYS: &[&str] = &[
    "ac_charge_soc_limit",
    "ac_charge_window_3",
    "ac_charge_type",
    "ac_charge_enabled",
];

/// Restore order: disable AC charge first, then restore mode/window/limits.
const RESTORE_ORDER: &[&str] = &[
    "ac_charge_enabled",
    "ac_charge_type",
    "ac_charge_window_3",
    "ac_charge_power_percent",
    "ac_charge_soc_limit",
];

/// Serializes quick-charge transitions so concurrent clicks, manual stops, and
/// timer expiry can never race or clobber a saved snapshot.
#[derive(Default)]
pub struct QuickChargeManager {
    op_lock: tokio::sync::Mutex<()>,
}

impl QuickChargeManager {
    pub fn new() -> Self {
        Self::default()
    }
}

pub fn session_to_dto(s: QuickChargeSession) -> QuickChargeStatusDto {
    QuickChargeStatusDto {
        device_id: s.device_id,
        active: true,
        started_at: Some(s.started_at),
        ends_at: Some(s.ends_at),
        duration_minutes: Some(s.duration_minutes),
        restoring: s.restoring,
        last_error: s.last_error,
    }
}

pub fn inactive_dto(device_id: String) -> QuickChargeStatusDto {
    QuickChargeStatusDto {
        device_id,
        active: false,
        started_at: None,
        ends_at: None,
        duration_minutes: None,
        restoring: false,
        last_error: None,
    }
}

fn setting_to_write_value(v: &SettingValueDto) -> String {
    match v {
        SettingValueDto::Number { value, .. } => format!("{value}"),
        SettingValueDto::Toggle { enabled } => {
            if *enabled {
                "true".into()
            } else {
                "false".into()
            }
        }
        SettingValueDto::Choice { value, .. } => value.to_string(),
        SettingValueDto::TimeWindow { start, end } => format!("{start}-{end}"),
    }
}

pub async fn start(
    state: &AppState,
    device_id: &str,
    duration_minutes: Option<u32>,
) -> ApiResult<QuickChargeStatusDto> {
    let duration = duration_minutes.unwrap_or(DEFAULT_DURATION_MINUTES);
    if !(MIN_DURATION_MINUTES..=MAX_DURATION_MINUTES).contains(&duration) {
        return Err(ApiError::BadRequest(format!(
            "durationMinutes must be between {MIN_DURATION_MINUTES} and {MAX_DURATION_MINUTES}"
        )));
    }

    let _guard = state.quick_charge.op_lock.lock().await;

    if let Some(existing) = state
        .store
        .get_quick_charge_session(device_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    {
        let msg = if existing.restoring {
            "previous quick charge session is still restoring inverter settings"
        } else {
            "quick charge is already active for this device"
        };
        return Err(ApiError::Conflict(msg.into()));
    }

    let access = device_settings_access(state, device_id).await?;
    let current = access
        .read_settings()
        .await
        .map_err(|e| ApiError::Internal(format!("failed to read inverter settings: {e}")))?;

    let by_key: HashMap<&str, &SettingValueDto> = current
        .iter()
        .map(|d| (d.key.as_str(), &d.setting))
        .collect();

    for &key in REQUIRED_KEYS {
        if !by_key.contains_key(key) {
            return Err(ApiError::BadRequest(format!(
                "quick charge is not supported by this device (missing setting '{key}')"
            )));
        }
    }

    if let Some(SettingValueDto::Number { value, .. }) = by_key.get("ac_charge_current")
        && *value <= 0.0
    {
        return Err(ApiError::BadRequest(
            "AC charge current limit is 0 A — raise it in Settings before starting Quick Charge"
                .into(),
        ));
    }

    // Build overrides in safe write order: limits/window/mode first, enable last.
    // Never touch ac_charge_current or charge_current (hardware/breaker limits).
    // Skip any key that already holds the desired value to avoid unnecessary
    // holding-register writes on start and restore.
    let mut desired: Vec<(&str, &str)> = vec![("ac_charge_soc_limit", "100")];
    if let Some(SettingValueDto::Number { value, .. }) = by_key.get("ac_charge_power_percent")
        && *value <= 0.0
    {
        desired.push(("ac_charge_power_percent", "100"));
    }
    desired.push(("ac_charge_window_3", "00:00-23:59"));
    desired.push(("ac_charge_type", "1"));
    desired.push(("ac_charge_enabled", "true"));

    let mut overrides: Vec<(&str, &str)> = Vec::with_capacity(desired.len());
    let mut previous_settings = HashMap::with_capacity(desired.len());
    for (key, target) in desired {
        let orig = setting_to_write_value(by_key[key]);
        if orig != target {
            overrides.push((key, target));
            previous_settings.insert(key.to_string(), orig);
        }
    }

    let now = Utc::now();
    let ends_at = now + chrono::Duration::minutes(duration as i64);
    let mut session = QuickChargeSession {
        device_id: device_id.to_string(),
        started_at: now,
        ends_at,
        duration_minutes: duration,
        previous_settings: previous_settings.clone(),
        // Start marked `restoring: true` until every write succeeds: if the
        // process crashes mid-write, startup reconciliation restores the
        // partially modified registers immediately instead of leaving a
        // phantom active session.
        restoring: true,
        last_error: None,
    };

    // Persist snapshot BEFORE touching any holding register so crash/reboot
    // mid-write can still restore the original configuration.
    state
        .store
        .upsert_quick_charge_session(&session)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    let mut written: Vec<&str> = Vec::with_capacity(overrides.len());
    for &(key, val) in &overrides {
        // Record `key` BEFORE writing: write_setting may mutate a holding
        // register and then fail on read-back (or on the second register of a
        // TimeWindow), so `key` itself must be included in rollback.
        written.push(key);
        if let Err(e) = access.write_setting(key, val).await {
            let err_msg = format!("failed to write '{key}': {e}");
            let to_restore: HashMap<String, String> = written
                .iter()
                .filter_map(|&rk| {
                    previous_settings
                        .get(rk)
                        .map(|orig| (rk.to_string(), orig.clone()))
                })
                .collect();
            if let Err(re) = restore_settings(access.as_ref(), &to_restore).await {
                let re_msg = format!("rollback failed: {re}");
                // Keep session in restoring state so the supervisor retries
                // only the keys that were actually touched.
                session.previous_settings = to_restore;
                session.restoring = true;
                session.ends_at = Utc::now();
                session.last_error = Some(re_msg.clone());
                let _ = state.store.upsert_quick_charge_session(&session).await;
                return Err(ApiError::Internal(format!("{err_msg}; {re_msg}")));
            }
            let _ = state.store.delete_quick_charge_session(device_id).await;
            return Err(ApiError::Internal(err_msg));
        }
    }

    session.restoring = false;
    state
        .store
        .upsert_quick_charge_session(&session)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?;

    tracing::info!(
        "quick charge started for device {} ({} min, until {})",
        device_id,
        duration,
        ends_at
    );
    Ok(session_to_dto(session))
}

pub async fn stop(state: &AppState, device_id: &str) -> ApiResult<QuickChargeStatusDto> {
    // Verify device exists when idle too, matching settings endpoints.
    state
        .store
        .get_device_config(device_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(|| ApiError::NotFound("device not found".into()))?;

    let _guard = state.quick_charge.op_lock.lock().await;
    let Some(mut session) = state
        .store
        .get_quick_charge_session(device_id)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    else {
        return Ok(inactive_dto(device_id.to_string()));
    };

    let access = device_settings_access(state, device_id).await?;
    match restore_settings(access.as_ref(), &session.previous_settings).await {
        Ok(()) => {
            state
                .store
                .delete_quick_charge_session(device_id)
                .await
                .map_err(|e| ApiError::Internal(e.to_string()))?;
            tracing::info!(
                "quick charge stopped and settings restored for {}",
                device_id
            );
            Ok(inactive_dto(device_id.to_string()))
        }
        Err(e) => {
            let msg = format!("failed to restore inverter settings: {e}");
            session.restoring = true;
            session.ends_at = session.ends_at.min(Utc::now());
            session.last_error = Some(msg.clone());
            let _ = state.store.upsert_quick_charge_session(&session).await;
            Err(ApiError::Internal(msg))
        }
    }
}

async fn restore_settings(
    access: &dyn SettingsAccess,
    previous: &HashMap<String, String>,
) -> anyhow::Result<()> {
    if previous.is_empty() {
        return Ok(());
    }
    let current: HashMap<String, String> = access
        .read_settings()
        .await?
        .into_iter()
        .map(|d| (d.key, setting_to_write_value(&d.setting)))
        .collect();

    let mut seen = std::collections::HashSet::new();
    let mut first_err: Option<anyhow::Error> = None;
    let ordered = RESTORE_ORDER
        .iter()
        .copied()
        .chain(previous.keys().map(String::as_str));
    for key in ordered {
        if !seen.insert(key) {
            continue;
        }
        let Some(orig) = previous.get(key) else {
            continue;
        };
        if current.get(key) == Some(orig) {
            continue;
        }
        if let Err(e) = access.write_setting(key, orig).await
            && first_err.is_none()
        {
            first_err = Some(anyhow::anyhow!("'{key}': {e}"));
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Check all persisted quick-charge sessions and restore any that have expired
/// or are pending retry. Public so tests and startup can invoke it directly.
pub async fn reconcile_due(state: &AppState) {
    let sessions = match state.store.list_quick_charge_sessions().await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("quick charge reconcile: failed to list sessions: {e}");
            return;
        }
    };

    let now = Utc::now();
    for due in sessions
        .into_iter()
        .filter(|s| s.restoring || s.ends_at <= now)
    {
        let _guard = state.quick_charge.op_lock.lock().await;
        // Re-read under lock in case a manual stop already completed it.
        let Ok(Some(mut session)) = state.store.get_quick_charge_session(&due.device_id).await
        else {
            continue;
        };
        if !session.restoring && session.ends_at > Utc::now() {
            continue;
        }

        match state.store.get_device_config(&session.device_id).await {
            Ok(None) => {
                tracing::warn!(
                    "dropping quick charge session for removed device {}",
                    session.device_id
                );
                let _ = state
                    .store
                    .delete_quick_charge_session(&session.device_id)
                    .await;
                continue;
            }
            Err(e) => {
                tracing::warn!("quick charge reconcile db error: {e}");
                continue;
            }
            Ok(Some(_)) => {}
        }

        let access = match device_settings_access(state, &session.device_id).await {
            Ok(a) => a,
            Err(e) => {
                let msg = e.to_string();
                tracing::warn!(
                    "quick charge restore unavailable for {}: {}",
                    session.device_id,
                    msg
                );
                session.restoring = true;
                session.last_error = Some(msg);
                let _ = state.store.upsert_quick_charge_session(&session).await;
                continue;
            }
        };

        match restore_settings(access.as_ref(), &session.previous_settings).await {
            Ok(()) => {
                if let Err(e) = state
                    .store
                    .delete_quick_charge_session(&session.device_id)
                    .await
                {
                    tracing::warn!(
                        "quick charge restored {} but failed to delete session row: {}",
                        session.device_id,
                        e
                    );
                } else {
                    tracing::info!(
                        "quick charge expired and settings restored for {}",
                        session.device_id
                    );
                }
            }
            Err(e) => {
                let msg = format!("restore retry pending: {e}");
                tracing::warn!(
                    "quick charge restore failed for {} (will retry): {}",
                    session.device_id,
                    e
                );
                session.restoring = true;
                session.last_error = Some(msg);
                let _ = state.store.upsert_quick_charge_session(&session).await;
            }
        }
    }
}

/// Spawn the background quick-charge supervisor: runs immediately on startup
/// (restoring any session that expired while the service was down) and then
/// every 10 seconds.
pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            reconcile_due(&state).await;
        }
    });
}
