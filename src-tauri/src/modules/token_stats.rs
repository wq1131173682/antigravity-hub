use super::request_log::RequestRecord;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

const STATS_FILE: &str = "token_stats.json";
const HISTORY_LIMIT: usize = 5000;

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct TokenStats {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub request_count: u64,
    pub streaming_request_count: u64,
    pub first_request_at: i64,
    pub last_updated: i64,
}

impl TokenStats {
    fn add(&mut self, row: &RequestRecord, now: i64) {
        if self.request_count == 0 {
            self.first_request_at = now;
        }
        let input = row.input_tokens.unwrap_or_default();
        let output = row.output_tokens.unwrap_or_default();
        self.prompt_tokens = self.prompt_tokens.saturating_add(input);
        self.completion_tokens = self.completion_tokens.saturating_add(output);
        self.total_tokens = self.total_tokens.saturating_add(
            row.total_tokens.unwrap_or_else(|| input.saturating_add(output)),
        );
        self.streaming_request_count = self.streaming_request_count.saturating_add(row.streaming as u64);
        self.request_count = self.request_count.saturating_add(1);
        self.last_updated = now;
    }
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
struct TokenStatsStore {
    aggregate: TokenStats,
    per_platform: HashMap<String, TokenStats>,
    #[serde(default)]
    recent: VecDeque<RequestRecord>,
    #[serde(skip)]
    dirty: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct History {
    pub replace: bool,
    pub limit: usize,
    pub records: Vec<RequestRecord>,
    pub aggregate: TokenStats,
    pub per_platform: HashMap<String, TokenStats>,
}

impl TokenStatsStore {
    fn record(&mut self, row: RequestRecord) {
        let now = chrono::Utc::now().timestamp();
        self.aggregate.add(&row, now);
        self.per_platform.entry(row.platform_id.clone()).or_default().add(&row, now);
        self.recent.push_front(row);
        self.recent.truncate(HISTORY_LIMIT);
        self.dirty = true;
    }

    fn history(&self, after: Option<&str>) -> History {
        // A missing cursor means a reset or a client which fell behind the ring.
        let end = after.and_then(|id| self.recent.iter().position(|row| row.id == id));
        History {
            replace: end.is_none(),
            limit: HISTORY_LIMIT,
            records: self.recent.iter().take(end.unwrap_or(self.recent.len())).cloned().collect(),
            aggregate: self.aggregate.clone(),
            per_platform: self.per_platform.clone(),
        }
    }
}

static TOKEN_STATS: Lazy<Mutex<TokenStatsStore>> = Lazy::new(|| {
    let mut store = load_from_disk().unwrap_or_default();
    store.recent.truncate(HISTORY_LIMIT);
    Mutex::new(store)
});
static WRITER: Mutex<()> = Mutex::new(());

fn stats_file_path() -> Result<std::path::PathBuf, String> {
    super::platform_manager::get_data_dir().map(|dir| dir.join(STATS_FILE))
}

fn load_from_disk() -> Option<TokenStatsStore> {
    let bytes = std::fs::read(stats_file_path().ok()?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn record(row: RequestRecord) {
    TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner()).record(row);
}

pub fn history(after: Option<&str>) -> History {
    TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner()).history(after)
}

/// Only the background timer and shutdown path write snapshots. Serialize writers
/// with reset, but release the request lock before encoding or touching the disk.
pub fn flush() {
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let snapshot = {
        let mut store = TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner());
        if !store.dirty {
            return;
        }
        store.dirty = false;
        store.clone()
    };
    if let Err(err) = save_to_disk(&snapshot) {
        TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
        tracing::warn!("Failed to save token statistics: {err}");
    }
}

fn save_to_disk(store: &TokenStatsStore) -> Result<(), String> {
    let path = stats_file_path()?;
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(store).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(tmp, path).map_err(|e| e.to_string())
}

pub fn get_summary() -> TokenStats {
    TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner()).aggregate.clone()
}

pub fn get_platform_summary() -> HashMap<String, TokenStats> {
    TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner()).per_platform.clone()
}

pub fn reset() -> Result<(), String> {
    let _writer = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let mut store = TOKEN_STATS.lock().unwrap_or_else(|e| e.into_inner());
    match std::fs::remove_file(stats_file_path()?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
        _ => {}
    }
    *store = TokenStatsStore::default();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_stats_survive_eviction_and_cursor_resync() {
        let old = TokenStats { request_count: 31, ..Default::default() };
        let mut store: TokenStatsStore = serde_json::from_value(serde_json::json!({
            "aggregate": old, "per_platform": {"a": old}
        })).unwrap();
        for n in 0..=HISTORY_LIMIT {
            store.record(RequestRecord {
                id: n.to_string(), platform_id: "a".into(), total_tokens: Some(3),
                streaming: true, ..Default::default()
            });
        }
        let restored: TokenStatsStore = serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
        let full = restored.history(Some("0"));
        assert!(full.replace);
        assert_eq!(full.records.len(), HISTORY_LIMIT);
        assert_eq!(full.aggregate.request_count, HISTORY_LIMIT as u64 + 32);
        assert_eq!(full.per_platform["a"].total_tokens, (HISTORY_LIMIT as u64 + 1) * 3);
        let delta = restored.history(Some(&full.records[1].id));
        assert!(!delta.replace);
        assert_eq!(delta.records.len(), 1);
        assert_eq!(delta.records[0].id, full.records[0].id);
    }
}
