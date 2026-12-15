use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::path_norm::{canonical_root, repo_hash};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persisted metadata for a single registered repository in `registry.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoEntry {
    pub root_path: PathBuf,
    pub db_path: PathBuf,
    pub last_indexed_unix: u64,
    pub file_count: usize,
    pub custom_ignores: Vec<String>,
}

/// Public repository descriptor including its `repo_hash` key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegisteredRepo {
    pub repo_hash: String,
    pub root_path: PathBuf,
    pub db_path: PathBuf,
    pub last_indexed_unix: u64,
    pub file_count: usize,
    pub custom_ignores: Vec<String>,
}

impl RegisteredRepo {
    fn from_entry(repo_hash: String, entry: RepoEntry) -> Self {
        Self {
            repo_hash,
            root_path: entry.root_path,
            db_path: entry.db_path,
            last_indexed_unix: entry.last_indexed_unix,
            file_count: entry.file_count,
            custom_ignores: entry.custom_ignores,
        }
    }
}

impl From<RegisteredRepo> for RepoEntry {
    fn from(reg: RegisteredRepo) -> Self {
        Self {
            root_path: reg.root_path,
            db_path: reg.db_path,
            last_indexed_unix: reg.last_indexed_unix,
            file_count: reg.file_count,
            custom_ignores: reg.custom_ignores,
        }
    }
}

/// RAII guard for an `fs2` advisory lock on `registry.lock`.
/// Never unlinks the lock file on drop.
struct RegistryLockGuard {
    file: File,
}

impl RegistryLockGuard {
    fn acquire_exclusive(lock_path: &Path) -> Result<Self, FaggioError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock_exclusive()?;
        Ok(Self { file })
    }

    fn acquire_shared(lock_path: &Path) -> Result<Self, FaggioError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        file.lock_shared()?;
        Ok(Self { file })
    }
}

impl Drop for RegistryLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Manages repository metadata persistence under an injectable `base_dir`.
#[derive(Debug, Clone)]
pub struct CacheStore {
    base_dir: PathBuf,
}

impl CacheStore {
    /// Resolves the default system cache directory (`<cache_dir>/faggio/`),
    /// falling back to `~/.cache/faggio/`.
    pub fn default_system() -> Result<Self, FaggioError> {
        let base_dir = dirs::cache_dir()
            .map(|dir| dir.join("faggio"))
            .or_else(|| dirs::home_dir().map(|home| home.join(".cache").join("faggio")))
            .ok_or_else(|| {
                FaggioError::InvalidPath(
                    "unable to resolve system cache directory or home directory".to_string(),
                )
            })?;
        Ok(Self::with_base_dir(base_dir))
    }

    /// Creates a `CacheStore` backed by an explicit directory.
    /// Intended for isolated unit tests and library embedders.
    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    /// Returns the base directory used by this cache store.
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Returns the path to `registry.json`.
    pub fn registry_path(&self) -> PathBuf {
        self.base_dir.join("registry.json")
    }

    /// Returns the path to `registry.lock`.
    pub fn lock_path(&self) -> PathBuf {
        self.base_dir.join("registry.lock")
    }

    fn db_path_for_hash(&self, hash: &str) -> PathBuf {
        self.base_dir.join("repos").join(format!("{hash}.db"))
    }

    fn read_registry_map(&self) -> Result<BTreeMap<String, RepoEntry>, FaggioError> {
        let path = self.registry_path();
        match File::open(&path) {
            Ok(mut file) => {
                let mut contents = String::new();
                file.read_to_string(&mut contents)?;
                if contents.trim().is_empty() {
                    return Ok(BTreeMap::new());
                }
                let map: BTreeMap<String, RepoEntry> = serde_json::from_str(&contents)?;
                Ok(map)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(FaggioError::Io(err)),
        }
    }

    fn write_registry_atomic(&self, map: &BTreeMap<String, RepoEntry>) -> Result<(), FaggioError> {
        let payload = serde_json::to_vec_pretty(map)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.base_dir.join(format!(
            ".registry.json.tmp.{}.{}",
            std::process::id(),
            seq
        ));

        let write_result = (|| -> Result<(), FaggioError> {
            let mut tmp_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            tmp_file.write_all(&payload)?;
            tmp_file.sync_all()?;
            drop(tmp_file);
            std::fs::rename(&tmp_path, self.registry_path())?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }

        write_result
    }

    /// Registers a repository discovered from `start_path`, or returns its existing entry.
    pub fn register_or_get(&self, start_path: &Path) -> Result<RegisteredRepo, FaggioError> {
        let root = canonical_root(start_path)?;
        let hash = repo_hash(&root);

        std::fs::create_dir_all(&self.base_dir)?;
        let _lock = RegistryLockGuard::acquire_exclusive(&self.lock_path())?;

        let mut map = self.read_registry_map()?;
        if let Some(existing) = map.get(&hash).cloned() {
            return Ok(RegisteredRepo::from_entry(hash, existing));
        }

        let entry = RepoEntry {
            root_path: root,
            db_path: self.db_path_for_hash(&hash),
            last_indexed_unix: 0,
            file_count: 0,
            custom_ignores: Vec::new(),
        };
        map.insert(hash.clone(), entry.clone());
        self.write_registry_atomic(&map)?;

        Ok(RegisteredRepo::from_entry(hash, entry))
    }

    /// Updates `file_count`, `custom_ignores`, and `last_indexed_unix` for a registered repository.
    pub fn update_stats(
        &self,
        repo_hash: &str,
        file_count: usize,
        custom_ignores: &[String],
    ) -> Result<RegisteredRepo, FaggioError> {
        std::fs::create_dir_all(&self.base_dir)?;
        let _lock = RegistryLockGuard::acquire_exclusive(&self.lock_path())?;

        let mut map = self.read_registry_map()?;
        let entry = map
            .get_mut(repo_hash)
            .ok_or_else(|| FaggioError::RepoNotRegistered(repo_hash.to_string()))?;

        entry.file_count = file_count;
        entry.custom_ignores = normalize_ignores(custom_ignores);
        entry.last_indexed_unix = current_unix_seconds();

        let updated = entry.clone();
        self.write_registry_atomic(&map)?;

        Ok(RegisteredRepo::from_entry(repo_hash.to_string(), updated))
    }

    /// Lists all registered repositories sorted deterministically by `repo_hash`.
    pub fn list_repos(&self) -> Result<Vec<RegisteredRepo>, FaggioError> {
        if !self.base_dir.exists() {
            return Ok(Vec::new());
        }

        let _lock = RegistryLockGuard::acquire_shared(&self.lock_path())?;
        let map = self.read_registry_map()?;
        Ok(map
            .into_iter()
            .map(|(hash, entry)| RegisteredRepo::from_entry(hash, entry))
            .collect())
    }
}

pub(crate) fn normalize_ignores(ignores: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in ignores {
        let cleaned = raw.trim().replace('\\', "/");
        let cleaned = cleaned.trim_matches('/').to_string();
        if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
            out.push(cleaned);
        }
    }
    out
}

fn current_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
