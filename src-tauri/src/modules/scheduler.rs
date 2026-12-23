use tokio::time::{self, Duration};
use tracing::{info, warn};

/// Start the background scheduler for periodic cleanup
pub fn start_scheduler() {
    tauri::async_runtime::spawn(async {
        let mut timer = time::interval(Duration::from_secs(5));
        loop {
            timer.tick().await;
            let _ = tokio::task::spawn_blocking(super::token_stats::flush).await;
        }
    });
    tauri::async_runtime::spawn(async move {
        info!("Scheduler started. Cleaning expired data every 30 seconds...");

        // Run every 30 seconds
        let mut interval = time::interval(Duration::from_secs(30));

        loop {
            interval.tick().await;

            // 1. Clean expired sliding-window entries + flush dirty state to disk
            let _ = crate::modules::quota_window::clean_expired_windows();

            // 2. Clean expired disabled keys in quota window
            match crate::modules::quota_window::clean_expired_disabled() {
                Ok(reenabled) => {
                    if !reenabled.is_empty() {
                        // Only the quota window holds the 429/500 cooldown
                        // (disabled_until). The keystore status is the user's
                        // deliberate switch: re-enabling keys there used to
                        // flip a key the user had disabled by hand back to
                        // Active as soon as any cooldown on it expired.
                        info!("Cleared expired backoff on {} key(s)", reenabled.len());
                    }
                }
                Err(e) => {
                    warn!("Scheduler cleanup failed: {}", e);
                }
            }
        }
    });
}
