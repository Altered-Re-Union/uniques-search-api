use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use object_store::path::Path as ObjectPath;
use object_store::ObjectStore;
use sha2::{Digest, Sha256};
use tokio::time::MissedTickBehavior;

use crate::config::{IndexSourceKind, Settings};
use crate::http::state::AppState;
use crate::index::loader::object_store::IndexVersionSidecar;
use crate::index::loader::{
    load_artist_credits_file, load_family_catalog, load_nonunique_index, TarZstIndexStorage,
};

pub const NONUNIQUE_VERSION_OBJECT: &str = "nonunique_version.json";
pub const NONUNIQUE_ARCHIVE_OBJECT: &str = "nonunique.tar.zst";

const HTTP_TIMEOUT_SECS: u64 = 60;

#[derive(Clone)]
pub enum NonUniqueOverlaySource {
    Disk {
        dir: PathBuf,
    },
    Http {
        base_url: String,
    },
    ObjectStore {
        store: Arc<dyn ObjectStore>,
        prefix: ObjectPath,
        source_url: String,
    },
}

impl NonUniqueOverlaySource {
    pub fn from_settings(settings: &Settings) -> Result<Option<Self>> {
        if let Some(dir) = settings
            .index
            .nonunique
            .dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(Self::Disk {
                dir: PathBuf::from(dir),
            }));
        }

        if let Some(url) = settings
            .index
            .nonunique
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(Self::from_url(url)?));
        }

        match settings.index.source {
            IndexSourceKind::Http => {
                let full_url = settings.http_index_url()?;
                let base_url = sibling_base_url(full_url);
                Ok(Some(Self::Http { base_url }))
            }
            IndexSourceKind::ObjectStore => {
                let url = settings.object_store_url()?;
                Ok(Some(Self::from_object_store_url(url)?))
            }
            IndexSourceKind::Disk | IndexSourceKind::Archive => Ok(None),
        }
    }

    fn from_url(url: &str) -> Result<Self> {
        if url.starts_with("http://") || url.starts_with("https://") {
            let trimmed = url.trim_end_matches('/');
            let base = if trimmed.ends_with(".tar.zst") || trimmed.ends_with(".json") {
                sibling_base_url(trimmed)
            } else {
                trimmed.to_string()
            };
            Ok(Self::Http { base_url: base })
        } else {
            Self::from_object_store_url(url)
        }
    }

    fn from_object_store_url(url: &str) -> Result<Self> {
        let parsed = url::Url::parse(url).with_context(|| format!("parse nonunique url {url}"))?;
        let (store, prefix) = object_store::parse_url(&parsed)
            .with_context(|| format!("parse nonunique object store url {url}"))?;
        Ok(Self::ObjectStore {
            store: Arc::from(store),
            prefix,
            source_url: url.to_string(),
        })
    }

    fn label(&self) -> String {
        match self {
            Self::Disk { dir } => dir.join(NONUNIQUE_ARCHIVE_OBJECT).display().to_string(),
            Self::Http { base_url } => format!("{base_url}/{NONUNIQUE_ARCHIVE_OBJECT}"),
            Self::ObjectStore { source_url, .. } => {
                format!("{}/{}", source_url.trim_end_matches('/'), NONUNIQUE_ARCHIVE_OBJECT)
            }
        }
    }

    fn fetch_version_sync(&self) -> Result<Option<IndexVersionSidecar>> {
        match self {
            Self::Disk { dir } => {
                let path = dir.join(NONUNIQUE_VERSION_OBJECT);
                if !path.is_file() {
                    return Ok(None);
                }
                let bytes = fs::read(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                let sidecar: IndexVersionSidecar = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", path.display()))?;
                Ok(Some(sidecar))
            }
            Self::Http { base_url } => {
                let url = format!("{base_url}/{NONUNIQUE_VERSION_OBJECT}");
                let client = http_client()?;
                let resp = client
                    .get(&url)
                    .send()
                    .with_context(|| format!("fetch {url}"))?;
                if resp.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                let resp = resp
                    .error_for_status()
                    .with_context(|| format!("fetch {url}"))?;
                let bytes = resp.bytes().with_context(|| format!("read {url}"))?;
                let sidecar: IndexVersionSidecar =
                    serde_json::from_slice(&bytes).with_context(|| format!("parse {url}"))?;
                Ok(Some(sidecar))
            }
            Self::ObjectStore { store, prefix, .. } => {
                let store = Arc::clone(store);
                let path = prefix.child(NONUNIQUE_VERSION_OBJECT);
                block_on(async move {
                    match store.get(&path).await {
                        Ok(result) => {
                            let bytes = result
                                .bytes()
                                .await
                                .context("read nonunique_version.json body")?;
                            let sidecar: IndexVersionSidecar = serde_json::from_slice(&bytes)
                                .context("parse nonunique_version.json")?;
                            Ok(Some(sidecar))
                        }
                        Err(object_store::Error::NotFound { .. }) => Ok(None),
                        Err(err) => Err(err.into()),
                    }
                })
            }
        }
    }

    fn fetch_archive_bytes_sync(&self, sidecar: &IndexVersionSidecar) -> Result<Vec<u8>> {
        let archive_name = safe_archive_name(&sidecar.archive_object);
        let bytes = match self {
            Self::Disk { dir } => {
                let path = dir.join(archive_name);
                fs::read(&path).with_context(|| format!("read {}", path.display()))?
            }
            Self::Http { base_url } => {
                let url = format!("{base_url}/{archive_name}");
                let client = http_client()?;
                let resp = client
                    .get(&url)
                    .send()
                    .with_context(|| format!("fetch {url}"))?
                    .error_for_status()
                    .with_context(|| format!("fetch {url}"))?;
                resp.bytes()
                    .with_context(|| format!("read {url}"))?
                    .to_vec()
            }
            Self::ObjectStore { store, prefix, .. } => {
                let store = Arc::clone(store);
                let path = prefix.child(archive_name);
                block_on(async move {
                    let result = store
                        .get(&path)
                        .await
                        .with_context(|| format!("get {path}"))?;
                    Ok::<Vec<u8>, anyhow::Error>(
                        result.bytes().await.context("read archive body")?.to_vec(),
                    )
                })?
            }
        };

        if let Some(expected) = sidecar.sha256.as_deref() {
            verify_sha256(&bytes, expected)?;
        }

        Ok(bytes)
    }
}

fn sibling_base_url(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => trimmed.to_string(),
    }
}

fn safe_archive_name(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        NONUNIQUE_ARCHIVE_OBJECT
    } else {
        trimmed
    }
}

fn http_client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .build()
        .context("build nonunique overlay http client")
}

fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<()> {
    let actual: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected_hex.trim().to_ascii_lowercase() {
        bail!("nonunique archive sha256 mismatch: expected {expected_hex}, got {actual}");
    }
    Ok(())
}

fn block_on<F, T>(fut: F) -> T
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        std::thread::spawn(move || handle.block_on(fut))
            .join()
            .expect("nonunique object-store helper thread panicked")
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime")
            .block_on(fut)
    }
}

/// Check `source` for a newer `nonunique_version.json` and atomically hot-swap the non-unique
/// index (plus families & artist credits) into `state` without touching the uniques index.
pub async fn reload_nonunique_once(
    state: &Arc<AppState>,
    settings: &Arc<Settings>,
    source: &NonUniqueOverlaySource,
) -> Result<Option<(u64, u64)>> {
    let current = state.current_nonunique_version();
    let src = source.clone();
    let sidecar = tokio::task::spawn_blocking(move || src.fetch_version_sync()).await??;
    let Some(sidecar) = sidecar else {
        return Ok(None);
    };
    if sidecar.version <= current {
        return Ok(None);
    }

    eprintln!(
        "nonunique hot-reload starting: version {current} -> {} ({})",
        sidecar.version,
        source.label()
    );
    let started = std::time::Instant::now();

    let src = source.clone();
    let version = sidecar.version;
    let (nonunique, families, artist_credits) = tokio::task::spawn_blocking(move || {
        let bytes = src.fetch_archive_bytes_sync(&sidecar)?;
        let storage = TarZstIndexStorage::from_bytes(&bytes, &src.label())?;
        let nonunique = load_nonunique_index(&storage)?
            .context("nonunique archive does not contain nonunique/ index files")?;
        let families = load_family_catalog(&storage)?;
        let artist_credits = load_artist_credits_file(&storage)?;
        anyhow::Ok((nonunique, families, artist_credits))
    })
    .await??;

    let result = state.commit_nonunique_if_newer(
        version,
        nonunique,
        (!families.is_empty()).then_some(families),
        artist_credits,
        settings,
    )?;

    if let Some((old_v, new_v)) = result {
        eprintln!(
            "nonunique hot-reloaded: version {old_v} -> {new_v} (loaded in {:.2}s)",
            started.elapsed().as_secs_f64()
        );
    }
    Ok(result)
}

pub fn spawn_nonunique_hot_reload(
    state: Arc<AppState>,
    settings: Arc<Settings>,
    source: NonUniqueOverlaySource,
    interval_secs: u64,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        interval.tick().await;

        loop {
            interval.tick().await;
            if let Err(e) = reload_nonunique_once(&state, &settings, &source).await {
                eprintln!("nonunique hot-reload tick failed: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sibling_base_url_strips_archive_filename() {
        assert_eq!(
            sibling_base_url("https://bucket.example/search/full_index.tar.zst"),
            "https://bucket.example/search"
        );
        assert_eq!(
            sibling_base_url("https://bucket.example/search/"),
            "https://bucket.example"
        );
    }

    #[test]
    fn disk_source_returns_none_when_version_file_absent() {
        let dir = PathBuf::from(std::env::temp_dir()).join("nonunique-missing-dir-test");
        let src = NonUniqueOverlaySource::Disk { dir };
        assert!(src.fetch_version_sync().unwrap().is_none());
    }

    #[test]
    fn safe_archive_name_rejects_path_traversal() {
        assert_eq!(safe_archive_name("nonunique.tar.zst"), "nonunique.tar.zst");
        assert_eq!(
            safe_archive_name("../secret.tar.zst"),
            NONUNIQUE_ARCHIVE_OBJECT
        );
        assert_eq!(
            safe_archive_name("sub/nonunique.tar.zst"),
            NONUNIQUE_ARCHIVE_OBJECT
        );
    }

    #[test]
    fn verify_sha256_accepts_matching_and_rejects_mismatch() {
        let data = b"hello altered";
        let digest: String = Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        verify_sha256(data, &digest).unwrap();
        assert!(verify_sha256(data, "0000").is_err());
    }

    #[test]
    fn disk_source_reads_valid_version_sidecar() {
        let dir = std::env::temp_dir().join(format!("nonunique_sidecar_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(NONUNIQUE_VERSION_OBJECT),
            r#"{"version":42,"archive_object":"nonunique.tar.zst"}"#,
        )
        .unwrap();

        let src = NonUniqueOverlaySource::Disk { dir: dir.clone() };
        let sidecar = src.fetch_version_sync().unwrap().expect("sidecar present");
        assert_eq!(sidecar.version, 42);
        assert_eq!(sidecar.archive_object, "nonunique.tar.zst");
        let _ = fs::remove_dir_all(&dir);
    }
}
