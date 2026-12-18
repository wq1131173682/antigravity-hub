use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use once_cell::sync::Lazy;
use std::path::PathBuf;
use std::fs;

use super::platform_manager;

const QUOTA_WINDOW_FILE: &str = "quota_windows.json";

// ── Sliding-window tracker ──

/// A sliding usage window tracker using individual call timestamps.
/// Timestamps are pushed on record and expired ones cleaned on mutation;
/// read-side methods (len, is_empty) are O(1) and may count a few stale
/// entries between API calls, which is conservative and safe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageWindow {
    pub timestamps: VecDeque<i64>,
}

impl UsageWindow {
    pub fn new() -> Self {
        Self { timestamps: VecDeque::new() }
    }

    /// Record a call at `now` and evict entries older than `now - duration_secs`.
    pub fn record(&mut self, now: i64, duration_secs: i64) {
        let cutoff = now - duration_secs;
        while let Some(&t) = self.timestamps.front() {
            if t < cutoff {
                self.timestamps.pop_front();
            } else {
                break;
            }
        }
        self.timestamps.push_back(now);
    }

    /// Remove all timestamps older than `now - duration_secs`.
    /// Returns true when at least one entry was evicted, so callers can mark
    /// the state dirty only when something actually changed.
    pub fn clean_expired(&mut self, now: i64, duration_secs: i64) -> bool {
        let cutoff = now - duration_secs;
        let mut removed = false;
        while let Some(&t) = self.timestamps.front() {
            if t < cutoff {
                self.timestamps.pop_front();
                removed = true;
            } else {
                break;
            }
        }
        removed
    }

    /// Number of entries in the buffer (may include stale entries between records).
    pub fn len(&self) -> u32 {
        self.timestamps.len() as u32
    }

    /// Earliest timestamp in the buffer (for display purposes).
    pub fn window_start(&self) -> i64 {
        self.timestamps.front().copied().unwrap_or(0)
    }
}

/// Limits fetched from Model config
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct UsageLimits {
    pub max_per_5hrs: u32,
    pub max_per_day: u32,
    pub max_per_month: u32,
}

impl UsageLimits {
    /// Used for models that no longer exist (or have never had limits).
    pub const UNLIMITED: UsageLimits = UsageLimits {
        max_per_5hrs: u32::MAX,
        max_per_day: u32::MAX,
        max_per_month: u32::MAX,
    };
}

/// Tracker for a single (model_id, key_id) pair
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelKeyTracker {
    pub key_id: String,
    pub model_id: String,
    pub platform_id: String,
    pub five_hour: UsageWindow,
    pub day: UsageWindow,
    pub month: UsageWindow,
    pub consecutive_429: u32,
    pub consecutive_500: u32,
    pub last_429_time: i64,
    pub last_500_time: i64,
    pub disabled_until: Option<i64>,
    pub disabled_reason: Option<String>,
}

impl ModelKeyTracker {
    pub fn new(key_id: String, model_id: String, platform_id: String) -> Self {
        Self {
            key_id,
            model_id,
            platform_id,
            five_hour: UsageWindow::new(),
            day: UsageWindow::new(),
            month: UsageWindow::new(),
            consecutive_429: 0,
            consecutive_500: 0,
            last_429_time: 0,
            last_500_time: 0,
            disabled_until: None,
            disabled_reason: None,
        }
    }

    /// Get the limits for this model from the model config
    pub fn get_limits(&self) -> Result<UsageLimits, String> {
        let models = super::model_manager::list_models(&self.platform_id)?;
        if let Some(model) = models.iter().find(|m| m.id == self.model_id) {
            Ok(UsageLimits {
                max_per_5hrs: model.per_5hour,
                max_per_day: model.per_day,
                max_per_month: model.per_month,
            })
        } else {
            // Model deleted - return no limits
            Ok(UsageLimits {
                max_per_5hrs: u32::MAX,
                max_per_day: u32::MAX,
                max_per_month: u32::MAX,
            })
        }
    }

    /// Record a successful API call — sliding-window timestamps.
    /// Rolling 5-hour window = 5 * 3600 seconds
    const FIVE_HOUR_SECS: i64 = 5 * 3600;
    /// Rolling 1-day window = 24 * 3600 seconds
    const DAY_SECS: i64 = 86400;
    /// Rolling 31-day window (covers all calendar months including those with 31 days)
    const MONTH_SECS: i64 = 31 * 86400;  // 2,678,400

    pub fn record_call(&mut self) {
        let now = chrono::Utc::now().timestamp();
        self.five_hour.record(now, Self::FIVE_HOUR_SECS);
        self.day.record(now, Self::DAY_SECS);
        self.month.record(now, Self::MONTH_SECS);
    }

    /// Get which windows are exceeded (based on model limits).
    /// Uses len() without cleaning — stale entries gradually decay on
    /// subsequent record_calls, so this is conservative.
    /// NOTE: A limit of 0 means "unlimited" (matching frontend's ∞ display).
    pub fn get_exceeded_windows(&self) -> Vec<String> {
        let limits = self.get_limits().unwrap_or(UsageLimits::UNLIMITED);
        self.exceeded_windows_with(&limits)
    }

    /// Which windows are exceeded, given already-resolved limits (no disk I/O).
    fn exceeded_windows_with(&self, limits: &UsageLimits) -> Vec<String> {
        let mut exceeded = Vec::new();
        // limit == 0 means unlimited — skip the check (frontend shows as ∞).
        // `>=`, not `>`: the timestamp is pushed AFTER a call succeeds, so with
        // `len > max` a limit of N let N+1 calls through per window.
        if limits.max_per_5hrs > 0 && self.five_hour.len() >= limits.max_per_5hrs {
            exceeded.push("5hour".into());
        }
        if limits.max_per_day > 0 && self.day.len() >= limits.max_per_day {
            exceeded.push("day".into());
        }
        if limits.max_per_month > 0 && self.month.len() >= limits.max_per_month {
            exceeded.push("month".into());
        }
        exceeded
    }

    /// Check if ANY window is exceeded
    pub fn is_any_window_exceeded(&self) -> bool {
        !self.get_exceeded_windows().is_empty()
    }

    /// Record a 429 error
    /// Sets a short cooldown so the proxy does not immediately re-hit a
    /// rate-limited key. Transient rate limits (observed ~10s) recover within
    /// this window; the proxy's retry loop waits for the earliest cooldown to
    /// expire before retrying, instead of failing with "All keys exhausted".
    pub fn record_429(&mut self) {
        let now = chrono::Utc::now().timestamp();
        self.consecutive_429 += 1;
        self.last_429_time = now;
        // Brief cooldown (10s for the first 429, +5s per consecutive hit, capped
        // at 30s). This makes `is_available()` exclude the key briefly so the
        // proxy rotates to a fresh key instead of hammering a throttled one.
        let cooldown = std::cmp::min(30, 10 + 5 * (self.consecutive_429.saturating_sub(1))) as i64;
        self.disabled_until = Some(now + cooldown);
        self.disabled_reason = Some(format!("Rate limited (429 x{}) - cooldown {}s", self.consecutive_429, cooldown));
    }

    /// Record a 500 error
    pub fn record_500(&mut self) {
        let now = chrono::Utc::now().timestamp();
        self.consecutive_500 += 1;
        self.last_500_time = now;
        let backoff = std::cmp::min(60, 5 * self.consecutive_500) as i64;
        self.disabled_until = Some(now + backoff);
        self.disabled_reason = Some(format!("Server error (500 x{}) - retry after {}s", self.consecutive_500, backoff));
    }

    /// Check if this tracker is currently available
    pub fn is_available(&self) -> bool {
        let now = chrono::Utc::now().timestamp();
        if let Some(until) = self.disabled_until {
            if now < until {
                return false;
            }
        }
        !self.is_any_window_exceeded()
    }

    /// Same check against limits that were already resolved by the caller —
    /// no disk I/O. Used by `filter_available_keys`, which runs on every
    /// key-selection pass.
    pub fn is_available_with_limits(&self, limits: &UsageLimits) -> bool {
        let now = chrono::Utc::now().timestamp();
        if let Some(until) = self.disabled_until {
            if now < until {
                return false;
            }
        }
        self.exceeded_windows_with(limits).is_empty()
    }

    /// Record success (reset consecutive errors)
    pub fn record_success(&mut self) {
        self.consecutive_429 = 0;
        self.consecutive_500 = 0;
    }
}

/// Global quota window state
///
/// Note: the auto-switch flag is NOT stored here — it lives in `AppConfig`
/// (`gui_config.json`), which is what the proxy actually reads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuotaWindowState {
    pub trackers: Vec<ModelKeyTracker>,
}

impl QuotaWindowState {
    pub fn get_tracker_mut(&mut self, key_id: &str, model_id: &str) -> Option<&mut ModelKeyTracker> {
        self.trackers.iter_mut().find(|t| t.key_id == key_id && t.model_id == model_id)
    }

    pub fn ensure_tracker(&mut self, key_id: &str, model_id: &str, platform_id: &str) -> &mut ModelKeyTracker {
        if !self.trackers.iter().any(|t| t.key_id == key_id && t.model_id == model_id) {
            self.trackers.push(ModelKeyTracker::new(
                key_id.to_string(),
                model_id.to_string(),
                platform_id.to_string(),
            ));
        }
        self.get_tracker_mut(key_id, model_id).unwrap()
    }

    pub fn remove_key_trackers(&mut self, key_id: &str) {
        self.trackers.retain(|t| t.key_id != key_id);
    }

    pub fn remove_model_trackers(&mut self, model_id: &str) {
        self.trackers.retain(|t| t.model_id != model_id);
    }

    pub fn remove_platform_trackers(&mut self, platform_id: &str) {
        self.trackers.retain(|t| t.platform_id != platform_id);
    }
}

// ── Global state + dirty-flag debounced persistence ──

static QUOTA_STATE: Lazy<Mutex<QuotaWindowState>> = Lazy::new(|| {
    Mutex::new(load_quota_state().unwrap_or_default())
});

/// Dirty flag: state has changed since last save.
/// Set on every mutation, cleared after a successful save.
static QUOTA_DIRTY: AtomicBool = AtomicBool::new(false);

/// Last flush timestamp — avoid writing more often than every N seconds
/// even when the dirty flag is set.
static LAST_SAVE_TS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

fn mark_dirty() {
    QUOTA_DIRTY.store(true, Ordering::Relaxed);
}

fn should_flush() -> bool {
    if !QUOTA_DIRTY.load(Ordering::Relaxed) {
        return false;
    }
    let now = chrono::Utc::now().timestamp();
    let last = LAST_SAVE_TS.load(Ordering::Relaxed);
    now - last >= 30
}

fn clear_dirty() {
    QUOTA_DIRTY.store(false, Ordering::Relaxed);
    LAST_SAVE_TS.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
}

/// Attempt to persist state to disk, but only if dirty AND at least 30s
/// have passed since the last flush.  Returns true when a write actually
/// happened.
fn try_flush(state: &QuotaWindowState) -> bool {
    if !should_flush() {
        return false;
    }
    if save_quota_state_inner(state).is_ok() {
        clear_dirty();
        true
    } else {
        false
    }
}

/// Force a flush regardless of the debounce timer.  Used before reads
/// that need up-to-date on-disk state, or on explicit user request.
fn force_flush(state: &QuotaWindowState) {
    if save_quota_state_inner(state).is_ok() {
        clear_dirty();
    }
}

/// Flush pending quota state to disk if anything is dirty (used on app exit so
/// the last throttled seconds — up to 30s of usage/cooldowns — are not lost).
pub fn flush_to_disk() {
    if let Ok(state) = QUOTA_STATE.lock() {
        if QUOTA_DIRTY.load(Ordering::Relaxed) {
            force_flush(&state);
        }
    }
}

// ── Serialization helpers ──

fn load_quota_state() -> Result<QuotaWindowState, String> {
    let path = get_data_dir()?.join(QUOTA_WINDOW_FILE);
    if !path.exists() {
        return Ok(QuotaWindowState::default());
    }
    let content = fs::read_to_string(&path).map_err(|e| format!("read quota windows failed: {}", e))?;
    serde_json::from_str(&content).map_err(|e| format!("parse quota windows failed: {}", e))
}

fn save_quota_state_inner(state: &QuotaWindowState) -> Result<(), String> {
    let dir = get_data_dir()?;
    let path = dir.join(QUOTA_WINDOW_FILE);
    let content = serde_json::to_string_pretty(state).map_err(|e| format!("serialize quota windows failed: {}", e))?;
    // Atomic write: write to temp file first, then rename to avoid data corruption on crash
    let temp_path = dir.join(format!("{}.tmp", QUOTA_WINDOW_FILE));
    fs::write(&temp_path, &content).map_err(|e| format!("write quota windows temp failed: {}", e))?;
    fs::rename(&temp_path, &path).map_err(|e| format!("rename quota windows failed: {}", e))
}

fn get_data_dir() -> Result<PathBuf, String> {
    platform_manager::get_data_dir()
}

// ── Public API ──

pub fn record_api_call(key_id: &str, model_id: &str, platform_id: &str) -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    let tracker = state.ensure_tracker(key_id, model_id, platform_id);
    tracker.record_call();
    tracker.record_success();
    mark_dirty();
    // Best-effort flush: non-blocking write at most every 30s
    let _ = try_flush(&state);
    Ok(())
}

pub fn record_429_error(key_id: &str, model_id: &str, platform_id: &str) -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    let tracker = state.ensure_tracker(key_id, model_id, platform_id);
    tracker.record_429();
    mark_dirty();
    let _ = try_flush(&state);
    Ok(())
}

pub fn record_500_error(key_id: &str, model_id: &str, platform_id: &str) -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    let tracker = state.ensure_tracker(key_id, model_id, platform_id);
    tracker.record_500();
    mark_dirty();
    let _ = try_flush(&state);
    Ok(())
}

/// Filter candidate key_ids down to those whose (key_id, model_id) tracker is
/// currently available — i.e. not disabled (within backoff) and not over any
/// configured quota window (5h / day / month).
///
/// Keys with no tracker yet (never used on this model) are treated as available,
/// so freshly added keys remain selectable.
///
/// Fail-open on lock poisoning: if the quota state mutex is poisoned, return
/// the candidate list unchanged rather than blocking the proxy.
pub fn filter_available_keys(
    candidates: &[String],
    model_id: &str,
    _platform_id: &str,
) -> Vec<String> {
    let mut state = match QUOTA_STATE.lock() {
        Ok(s) => s,
        Err(_) => return candidates.to_vec(),
    };
    // Load the model limits ONCE for the whole filter. `is_available()` calls
    // `get_limits()`, which reads and re-parses models.json — it used to run
    // once per candidate key, inside the global quota lock.
    let limits_by_model: std::collections::HashMap<String, UsageLimits> =
        super::model_manager::all_models()
            .map(|models| {
                models
                    .into_iter()
                    .map(|m| {
                        (
                            m.id.clone(),
                            UsageLimits {
                                max_per_5hrs: m.per_5hour,
                                max_per_day: m.per_day,
                                max_per_month: m.per_month,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
    let now = chrono::Utc::now().timestamp();
    let mut evicted = false;
    let result: Vec<String> = candidates
        .iter()
        .filter(|key_id| {
            match state
                .trackers
                .iter_mut()
                .find(|t| t.key_id == **key_id && t.model_id == model_id)
            {
                None => true,
                Some(t) => {
                    // Refresh the in-memory view of expired timestamps so we
                    // don't reject a key whose window has just rolled over.
                    evicted |= t.five_hour.clean_expired(now, ModelKeyTracker::FIVE_HOUR_SECS);
                    evicted |= t.day.clean_expired(now, ModelKeyTracker::DAY_SECS);
                    evicted |= t.month.clean_expired(now, ModelKeyTracker::MONTH_SECS);
                    let limits = limits_by_model
                        .get(&t.model_id)
                        .copied()
                        .unwrap_or(UsageLimits::UNLIMITED);
                    t.is_available_with_limits(&limits)
                }
            }
        })
        .cloned()
        .collect();
    // Only mark dirty when an eviction actually happened. This runs on every
    // key-selection pass; an unconditional `mark_dirty()` rewrote the entire
    // quota_windows.json (pretty-printed) every 30s even when nothing changed.
    if evicted {
        mark_dirty();
    }
    result
}

/// Return the earliest `disabled_until` timestamp among `candidates` that is
/// still in the future (i.e. the soonest moment a currently-cooled-down key
/// becomes available again). Used by the proxy retry loop to decide how long to
/// wait when every candidate key is temporarily rate-limited (429 cooldown).
///
/// Returns `None` if no candidate has a pending cooldown (e.g. all keys are
/// permanently available, or there are simply no candidate keys at all).
pub fn earliest_cooldown_expiry(candidates: &[String], model_id: &str) -> Option<i64> {
    let state = match QUOTA_STATE.lock() {
        Ok(s) => s,
        Err(_) => return None,
    };
    let now = chrono::Utc::now().timestamp();
    candidates
        .iter()
        .filter_map(|key_id| {
            state
                .trackers
                .iter()
                .find(|t| t.key_id == *key_id && t.model_id == model_id)
                .and_then(|t| t.disabled_until)
                .filter(|until| *until > now)
        })
        .min()
}

fn build_window_json(window: &UsageWindow, max: u32) -> serde_json::Value {
    serde_json::json!({
        "count": window.len(),
        "max": max,
        "window_start": window.window_start(),
    })
}

pub fn get_all_window_status() -> Result<Vec<serde_json::Value>, String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    // Clean all windows before returning for accurate display
    let now = chrono::Utc::now().timestamp();
    for t in &mut state.trackers {
        t.five_hour.clean_expired(now, ModelKeyTracker::FIVE_HOUR_SECS);
        t.day.clean_expired(now, ModelKeyTracker::DAY_SECS);
        t.month.clean_expired(now, ModelKeyTracker::MONTH_SECS);
    }
    let statuses: Vec<serde_json::Value> = state.trackers.iter().map(|t| {
        let limits = t.get_limits().ok().unwrap_or(UsageLimits {
            max_per_5hrs: 0, max_per_day: 0, max_per_month: 0,
        });
        serde_json::json!({
            "key_id": t.key_id,
            "model_id": t.model_id,
            "platform_id": t.platform_id,
            "five_hour": build_window_json(&t.five_hour, limits.max_per_5hrs),
            "day": build_window_json(&t.day, limits.max_per_day),
            "month": build_window_json(&t.month, limits.max_per_month),
            "consecutive_429": t.consecutive_429,
            "consecutive_500": t.consecutive_500,
            "disabled_until": t.disabled_until,
            "disabled_reason": t.disabled_reason,
            "is_available": t.is_available(),
        })
    }).collect();
    // Flush after clean if dirty
    if QUOTA_DIRTY.load(Ordering::Relaxed) {
        force_flush(&state);
    }
    Ok(statuses)
}

pub fn get_key_usage(key_id: &str, model_id: &str) -> Result<serde_json::Value, String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    if let Some(t) = state.trackers.iter_mut().find(|t| t.key_id == key_id && t.model_id == model_id) {
        let now = chrono::Utc::now().timestamp();
        t.five_hour.clean_expired(now, ModelKeyTracker::FIVE_HOUR_SECS);
        t.day.clean_expired(now, ModelKeyTracker::DAY_SECS);
        t.month.clean_expired(now, ModelKeyTracker::MONTH_SECS);
        let limits = t.get_limits().ok().unwrap_or(UsageLimits {
            max_per_5hrs: 0, max_per_day: 0, max_per_month: 0,
        });
        Ok(serde_json::json!({
            "key_id": t.key_id,
            "model_id": t.model_id,
            "key_name": t.key_id,
            "disabled": !t.is_available(),
            "disabled_reason": t.disabled_reason,
            "five_hour": build_window_json(&t.five_hour, limits.max_per_5hrs),
            "day": build_window_json(&t.day, limits.max_per_day),
            "month": build_window_json(&t.month, limits.max_per_month),
            "is_available": t.is_available(),
        }))
    } else {
        Ok(serde_json::json!({
            "key_id": key_id,
            "model_id": model_id,
            "key_name": "",
            "disabled": false,
            "disabled_reason": null,
            "five_hour": { "count": 0, "max": 0, "window_start": 0 },
            "day": { "count": 0, "max": 0, "window_start": 0 },
            "month": { "count": 0, "max": 0, "window_start": 0 },
            "is_available": true,
        }))
    }
}

/// Get all usage for a specific model across all keys
pub fn get_model_usage(model_id: &str) -> Result<Vec<serde_json::Value>, String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    // Clean all trackers for fresh count
    let now = chrono::Utc::now().timestamp();
    for t in &mut state.trackers.iter_mut().filter(|t| t.model_id == model_id) {
        t.five_hour.clean_expired(now, ModelKeyTracker::FIVE_HOUR_SECS);
        t.day.clean_expired(now, ModelKeyTracker::DAY_SECS);
        t.month.clean_expired(now, ModelKeyTracker::MONTH_SECS);
    }
    let usages: Vec<serde_json::Value> = state.trackers.iter()
        .filter(|t| t.model_id == model_id)
        .map(|t| {
            let limits = t.get_limits().ok().unwrap_or(UsageLimits {
                max_per_5hrs: 0, max_per_day: 0, max_per_month: 0,
            });
            serde_json::json!({
                "key_id": t.key_id,
                "model_id": t.model_id,
                "key_name": t.key_id,
                "disabled": !t.is_available(),
                "disabled_reason": t.disabled_reason,
                "five_hour": build_window_json(&t.five_hour, limits.max_per_5hrs),
                "day": build_window_json(&t.day, limits.max_per_day),
                "month": build_window_json(&t.month, limits.max_per_month),
                "is_available": t.is_available(),
            })
        })
        .collect();
    Ok(usages)
}

pub fn remove_key_tracker(key_id: &str) -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    state.remove_key_trackers(key_id);
    mark_dirty();
    force_flush(&state);
    Ok(())
}

pub fn remove_model_trackers(model_id: &str) -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    state.remove_model_trackers(model_id);
    mark_dirty();
    force_flush(&state);
    Ok(())
}

pub fn remove_platform_trackers(platform_id: &str) -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    state.remove_platform_trackers(platform_id);
    mark_dirty();
    force_flush(&state);
    Ok(())
}

/// Re-enable trackers whose backoff period has expired.
pub fn clean_expired_disabled() -> Result<Vec<String>, String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    let mut reenabled = Vec::new();
    for tracker in state.trackers.iter_mut() {
        if let Some(until) = tracker.disabled_until {
            if now >= until {
                tracker.disabled_until = None;
                tracker.disabled_reason = None;
                reenabled.push(tracker.key_id.clone());
            }
        }
    }
    if !reenabled.is_empty() {
        mark_dirty();
        force_flush(&state);
    } else if QUOTA_DIRTY.load(Ordering::Relaxed) {
        // Still flush if there are pending dirty changes
        force_flush(&state);
    }
    Ok(reenabled)
}

/// Clean expired window entries in all trackers (called periodically by scheduler).
pub fn clean_expired_windows() -> Result<(), String> {
    let mut state = QUOTA_STATE.lock().map_err(|e| e.to_string())?;
    let now = chrono::Utc::now().timestamp();
    for t in &mut state.trackers {
        t.five_hour.clean_expired(now, ModelKeyTracker::FIVE_HOUR_SECS);
        t.day.clean_expired(now, ModelKeyTracker::DAY_SECS);
        t.month.clean_expired(now, ModelKeyTracker::MONTH_SECS);
    }
    // Flush dirty state if enough time has passed
    if QUOTA_DIRTY.load(Ordering::Relaxed) {
        force_flush(&state);
    }
    Ok(())
}

pub fn initialize() {
    let state = load_quota_state().unwrap_or_default();
    if let Ok(mut s) = QUOTA_STATE.lock() {
        *s = state;
    }
}
