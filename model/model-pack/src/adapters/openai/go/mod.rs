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
    http: Client,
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
            http: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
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
        let lookup = || self.models.read().unwrap().get(id).map(property);
        // A separate catalog worker can publish a snapshot after this worker
        // starts. Neither describe nor request encoding should require the other.
        lookup().or_else(|| self.load_snapshot_for_model(id).then(lookup).flatten())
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
    pub(crate) async fn catalog(&self) -> Result<ModelCatalog> {
        self.catalog_from(MODELS).await
    }

    fn load_snapshot_for_model(&self, model: &str) -> bool {
        let Some(models) = self
            .catalog_snapshot
            .as_deref()
            .and_then(read_catalog_snapshot)
        else {
            return false;
        };
        if models.get(model).is_none() {
            return false;
        }
        *self.models.write().unwrap() = models;
        true
    }

    async fn catalog_from(&self, url: &str) -> Result<ModelCatalog> {
        let mut refresh_after = self.refresh_after.lock().await;
        Ok(match self.refresh_if_due(url, &mut refresh_after).await {
            Some(catalog) => catalog,
            None => self.models.read().unwrap().catalog(),
        })
    }

    // A newly fetched list still needs a validated public projection. At a
    // warm/backoff hit, only a caller actually requesting the list needs it.
    async fn refresh_if_due(
        &self,
        url: &str,
        refresh_after: &mut Option<Instant>,
    ) -> Option<ModelCatalog> {
        if refresh_after.is_some_and(|deadline| Instant::now() < deadline) {
            return None;
        }
        let fresh = bytes(
            self.http.get(url).timeout(Duration::from_secs(3)),
            CATALOG_MAX_BYTES,
        )
        .await
        .and_then(|raw| {
            Models::parse_with_catalog(&raw).map(|(models, catalog)| (raw, models, catalog))
        });
        if let Ok((raw, models, catalog)) = fresh {
            *self.models.write().unwrap() = models;
            *refresh_after = Some(Instant::now() + Duration::from_secs(300));
            if let Some(path) = self.catalog_snapshot.clone() {
                let _ =
                    tokio::task::spawn_blocking(move || write_catalog_snapshot(&path, &raw)).await;
            }
            return Some(catalog);
        }
        // Keep the last valid list or the packaged offline snapshot. Retry in 15 seconds.
        *refresh_after = Some(Instant::now() + Duration::from_secs(15));
        None
    }
    pub(super) async fn quota(&self, config: &Value) -> Result<ModelQuotaSnapshot> {
        self.quota_from(config, USAGE, BUDGETS).await
    }

    async fn quota_from(
        &self,
        config: &Value,
        usage_url: &str,
        budgets_url: &str,
    ) -> Result<ModelQuotaSnapshot> {
        let key = self.key(config)?;
        let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
        let fingerprint: [u8; 32] = digest.as_ref().try_into().unwrap();
        let mut cache = self.quota.lock().await;
        if let Some((at, hash, value)) = &*cache
            && *hash == fingerprint
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(value.clone());
        }
        let get = |url, seconds| {
            bytes(
                self.http
                    .get(url)
                    .bearer_auth(&key)
                    .timeout(Duration::from_secs(seconds)),
                1_048_576,
            )
        };
        let (usage, budgets) = tokio::join!(get(usage_url, 15), get(budgets_url, 5));
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut snapshot = quota::usage(&usage?, now)?;
        match budgets.and_then(|b| quota::budgets(&b)) {
            Ok(values) => snapshot.buckets.extend(values),
            Err(error) => snapshot.notices.push(format!(
                "Не удалось получить денежные бюджеты OpenCode. {error}"
            )),
        }
        snapshot.validate().map_err(anyhow::Error::msg)?;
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
    let mut data = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(CATALOG_MAX_BYTES as u64 + 1)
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
