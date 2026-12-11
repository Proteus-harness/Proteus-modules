//! Shared read-through cache discipline for Codex catalog and quota metadata.
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub(super) type Cache<T> = tokio::sync::Mutex<Option<(Instant, T)>>;

pub(super) enum ExpiredEntry {
    RetainUntilReplacement,
    DropBeforeRefresh,
}

/// The timeout covers both the queue and the request. Only successful, verified
/// loads publish fresh data; a stale result must never mask a refresh failure.
pub(super) async fn get_or_refresh<T: Clone>(
    cache: &Cache<T>,
    ttl: Duration,
    expired: ExpiredEntry,
    timeout_message: &'static str,
    load: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut slot = cache.lock().await;
        if let Some((fetched, value)) = &*slot
            && fetched.elapsed() < ttl
        {
            return Ok(value.clone());
        }
        if matches!(expired, ExpiredEntry::DropBeforeRefresh) {
            *slot = None;
        }
        let value = load.await?;
        *slot = Some((Instant::now(), value.clone()));
        Ok(value)
    })
    .await
    .context(timeout_message)?
}
