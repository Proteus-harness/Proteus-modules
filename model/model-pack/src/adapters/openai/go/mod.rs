//! Native OpenCode Go model discovery and account metadata.
mod catalog;
mod credentials;
mod quota;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use catalog::Models;
use futures_util::StreamExt;
use proteus_contracts::{
    contracts::{ModelCatalog, ModelQuotaSnapshot},
    model_standard::ModelCapabilities,
};
use reqwest::{Client, RequestBuilder};
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;

// Project rows as they arrive, without collecting the wire array. Consumers
// cannot stop early: malformed trailing rows must still be rejected.
fn read_rows<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    source: D,
    visit: impl FnMut(T),
) -> Result<(), D::Error> {
    use std::marker::PhantomData;

    struct Rows<T, F>(F, PhantomData<fn(T)>);

    impl<'de, T: serde::Deserialize<'de>, F: FnMut(T)> serde::de::Visitor<'de> for Rows<T, F> {
        type Value = ();

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a sequence")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut rows: A) -> Result<(), A::Error> {
            let Rows(mut visit, _) = self;
            while let Some(row) = rows.next_element()? {
                visit(row);
            }
            Ok(())
        }
    }

    source.deserialize_seq(Rows(visit, PhantomData))
}

const MODELS: &str = "https://opencode.ai/inference/go/v1/models";
const USAGE: &str = "https://opencode.ai/inference/go/v1/usage";
const BUDGETS: &str = "https://opencode.ai/console/api/policies/current-budgets";
const CATALOG_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Go {
    models: RwLock<Models>,
    catalog_snapshot: Option<PathBuf>,
    refresh_after: Mutex<Option<Instant>>,
    quota: Mutex<Option<(Instant, [u8; 32], ModelQuotaSnapshot)>>,
}

impl Go {
    pub(crate) fn new() -> Result<Arc<Self>> {
        Self::with_snapshot(catalog_snapshot_path())
    }

    fn with_snapshot(catalog_snapshot: Option<PathBuf>) -> Result<Arc<Self>> {
        let models = match catalog_snapshot.as_deref().and_then(read_catalog_snapshot) {
            Some(models) => models,
            None => Models::parse(include_bytes!("catalog-seed.json"))?,
        };
        Ok(Arc::new(Self {
            models: RwLock::new(models),
            catalog_snapshot,
            refresh_after: Mutex::new(None),
            quota: Mutex::new(None),
        }))
    }
    pub(super) fn key(&self, config: &Value) -> Result<String> {
        credentials::key(config)
    }
    #[cfg(test)]
    fn contains(&self, id: &str) -> bool {
        self.models.read().unwrap().get(id).is_some()
    }
    fn model_property<T>(&self, id: &str, property: fn(&catalog::Entry) -> T) -> Option<T> {
        if let Some(value) = self.models.read().unwrap().get(id).map(property) {
            return Some(value);
        }
        // Another catalog worker may have published a snapshot since startup.
        // Return the property from the exact generation we install, not a
        // second lookup after a concurrent refresh could replace it.
        let models = read_catalog_snapshot(self.catalog_snapshot.as_deref()?)?;
        let value = property(models.get(id)?);
        *self.models.write().unwrap() = models;
        Some(value)
    }

    pub(super) fn capabilities(&self, id: &str) -> Result<ModelCapabilities> {
        self.model_property(id, catalog::Entry::descriptor)
            .context("unknown OpenCode Go chat model; refresh the model catalog")
    }
    pub(super) fn filter_sampling(&self, id: &str, body: &mut Value) -> Result<()> {
        let (temperature, top_p) = self
            .model_property(id, catalog::Entry::sampling)
            .context("unknown OpenCode Go chat model")?;
        let object = body.as_object_mut().unwrap();
        if !temperature {
            object.remove("temperature");
        }
        if !top_p {
            object.remove("top_p");
        }
        Ok(())
    }
    pub(crate) async fn catalog(&self, http: &Client) -> ModelCatalog {
        // Materialize the selected generation after releasing both locks.
        Arc::unwrap_or_clone(self.catalog_from(http, MODELS).await)
    }

    async fn catalog_from(&self, http: &Client, url: &str) -> Arc<ModelCatalog> {
        let mut refresh_after = self.refresh_after.lock().await;
        let cached = || self.models.read().unwrap().catalog();
        if refresh_after.is_some_and(|deadline| Instant::now() < deadline) {
            return cached();
        }
        let fresh = bytes(
            http.get(url).timeout(Duration::from_secs(3)),
            CATALOG_MAX_BYTES,
        )
        .await
        .and_then(|raw| Models::parse(&raw).map(|models| (raw, models)));
        let Ok((raw, models)) = fresh else {
            // Keep the last valid list or the packaged seed and retry in 15 seconds.
            *refresh_after = Some(Instant::now() + Duration::from_secs(15));
            return cached();
        };
        // A peer snapshot can replace our models while we write this generation.
        let catalog = models.catalog();
        *self.models.write().unwrap() = models;
        *refresh_after = Some(Instant::now() + Duration::from_secs(300));
        if let Some(path) = self.catalog_snapshot.clone() {
            let _ = tokio::task::spawn_blocking(move || write_catalog_snapshot(&path, &raw)).await;
        }
        catalog
    }

    pub(super) async fn quota(&self, http: &Client, config: &Value) -> Result<ModelQuotaSnapshot> {
        self.quota_from(http, config, USAGE, BUDGETS).await
    }

    async fn quota_from(
        &self,
        http: &Client,
        config: &Value,
        usage_url: &str,
        budgets_url: &str,
    ) -> Result<ModelQuotaSnapshot> {
        let key = self.key(config)?;
        let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
        let fingerprint: [u8; 32] = digest.as_ref().try_into().unwrap();
        let mut cache = self.quota.lock().await;
        // Expired quotas cannot be reused on failure. Keep a fresh entry
        // for its original account if a different account's refresh fails.
        cache.take_if(|(at, _, _)| at.elapsed() >= Duration::from_secs(30));
        if let Some((_, hash, value)) = &*cache
            && *hash == fingerprint
        {
            return Ok(value.clone());
        }
        let get = |url, seconds| {
            bytes(
                http.get(url)
                    .bearer_auth(&key)
                    .timeout(Duration::from_secs(seconds)),
                1_048_576,
            )
        };
        let (usage, budgets) = tokio::join!(get(usage_url, 15), get(budgets_url, 5));
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let snapshot = quota::snapshot(usage, budgets, now)?;
        *cache = Some((Instant::now(), fingerprint, snapshot.clone()));
        Ok(snapshot)
    }
}

fn catalog_snapshot_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(cache.join("proteus/opencode-go-catalog-v1.json"))
}

fn read_catalog_snapshot(path: &Path) -> Option<Models> {
    let file = std::fs::File::open(path).ok()?;
    // Length is only a reservation hint. Keep the extra byte and check the actual read.
    let capacity = file
        .metadata()
        .map_or(0, |m| m.len().min(CATALOG_MAX_BYTES as u64) as usize + 1);
    let mut data = Vec::with_capacity(capacity);
    file.take(CATALOG_MAX_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() > CATALOG_MAX_BYTES {
        return None;
    }
    Models::parse(&data).ok()
}

fn write_catalog_snapshot(path: &Path, data: &[u8]) -> Result<()> {
    let directory = path
        .parent()
        .context("OpenCode Go catalog snapshot has no directory")?;
    std::fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    temporary.write_all(data)?;
    temporary.persist(path)?;
    Ok(())
}
async fn bytes(request: RequestBuilder, limit: usize) -> Result<Vec<u8>> {
    let response = request.send().await.map_err(|e| e.without_url())?;
    ensure!(
        response.status().is_success(),
        "OpenCode metadata returned HTTP {}",
        response.status().as_u16()
    );
    let mut raw = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|e| e.without_url())?;
        ensure!(
            chunk.len() <= limit - raw.len(),
            "OpenCode metadata exceeds size limit"
        );
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}
