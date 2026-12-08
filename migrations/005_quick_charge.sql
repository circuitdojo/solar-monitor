-- Active quick-charge sessions: snapshot of the inverter's pre-override
-- AC-charge settings so they are reliably restored when the timer expires,
-- when the user stops early, or after a service restart/power loss.

CREATE TABLE IF NOT EXISTS quick_charge_sessions (
    device_id TEXT PRIMARY KEY,
    started_at DATETIME NOT NULL,
    ends_at DATETIME NOT NULL,
    duration_minutes INTEGER NOT NULL,
    previous_settings TEXT NOT NULL,     -- JSON map: { setting_key: original_value }
    restoring INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);
