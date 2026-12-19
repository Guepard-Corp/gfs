use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::errors::RepoError;
use crate::model::layout::{CONFIG_FILE, GFS_DIR};
use crate::ports::compute::{ComputeResources, EnvVar};
use crate::utils::credential_env::{is_database_name_env, is_password_env};

/// Whether a runtime provider string names a Kubernetes-family backend.
///
/// One place, because the spelling set had drifted: `cmd_init`, `cmd_clone`,
/// `compute_support`, the MCP tool surface and `restore_is_not_filesystem_based`
/// all accepted `kubernetes | k8s | k3s`, while both fsck sites accepted only
/// the first two. A repository configured as `k3s` therefore had its snapshots
/// looked for on the local filesystem, where a cluster-backed repository has
/// none, and every commit read as dangling -- corruption invented out of a
/// spelling.
///
/// It is also what `commit`, `checkout`, `query` and `destroy` ask, and those
/// four asked it as `eq_ignore_ascii_case("kubernetes")` -- accepting ONE
/// spelling where every other site accepted three. A `k8s`-configured repository
/// was therefore not Kubernetes to `checkout`, which would reach for filesystem
/// operations on a cluster-backed repository, nor to `destroy`, which would leave
/// its cluster objects behind. They call this now.
///
/// Every caller that asks this as a predicate now calls this. Three still
/// dispatch on the same set as `match` arms -- `cmd_init`'s compute selection,
/// `compute_support`, and `restore_is_not_filesystem_based` -- because a match
/// arm selects a value rather than answering yes or no. They accept all three
/// spellings already, so a fourth backend means editing those three by hand and
/// nothing else.
pub fn is_kubernetes_provider(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "kubernetes" | "k8s" | "k3s"
    )
}

/// Returns the user's home directory ($HOME on Unix, %USERPROFILE% on Windows).
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UserConfig {
    pub name: Option<String>,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvironmentConfig {
    pub database_provider: String,
    pub database_version: String,
    #[serde(default)]
    pub database_port: Option<u16>,
    /// Console-provided deployment label (`deployment_request.label_name`).
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// Runtime backend (e.g. `"docker"`, `"kubernetes"`, `"guepard"`).
    pub runtime_provider: String,
    pub runtime_version: String,
    pub container_name: String,
}

/// Console-mediated remote target (no local k3s API).
impl fmt::Display for RuntimeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "RuntimeConfig(provider: {}, version: {}, container: {})",
            self.runtime_provider, self.runtime_version, self.container_name
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StorageConfig {
    #[serde(default)]
    pub compression: Option<String>,
    #[serde(default)]
    pub enable_reflink: bool,
    /// ZFS record size for the native adapter's datasets (e.g. "16K", "128K").
    /// Unset means a per-database-provider default — see [`zfs_recordsize_for`].
    #[serde(default)]
    pub recordsize: Option<String>,
}

impl fmt::Display for StorageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "StorageConfig(compression: {:?}, reflink: {}, recordsize: {:?})",
            self.compression, self.enable_reflink, self.recordsize
        )
    }
}

/// ZFS record size for the native adapter's datasets.
///
/// An explicit `[storage].recordsize` wins. Otherwise the default follows the
/// database provider (measured on-box, 30M rows, lz4): DuckDB rewrites whole row
/// groups on update, so ZFS recordsize does not change its update amplification
/// (~identical at 16K/64K/128K) and the larger 128K gives steadier, faster scan
/// reads; Postgres rewrites 8K pages, where 16K saves update space. Any other
/// provider keeps the Postgres-shaped 16K default.
pub fn zfs_recordsize_for(cfg: &GfsConfig) -> String {
    if let Some(rs) = cfg
        .storage
        .as_ref()
        .and_then(|s| s.recordsize.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return rs.to_string();
    }
    let provider = cfg
        .environment
        .as_ref()
        .map(|e| e.database_provider.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match provider.as_str() {
        // Columnar/analytical engines scan faster at 128K with no space
        // penalty under lz4 (measured: DuckDB and ClickHouse both).
        "duckdb-server" | "clickhouse" => "128K",
        _ => "16K",
    }
    .to_string()
}

/// Provider-agnostic tuning of the database container.
///
/// `params` is an open map of logical setting names to values (e.g.
/// `max_connections = "200"`, `shared_buffers = "256MB"`). It is intentionally
/// not validated here: each database provider renders these into its own
/// container CLI syntax at provision time (PostgreSQL `-c name=value`, MySQL
/// `--name=value`, …) via `DatabaseProvider::render_param_overrides`. Keys must
/// therefore be valid settings for the configured provider.
///
/// A `BTreeMap` keeps the rendered argument order deterministic.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComputeConfig {
    #[serde(default)]
    pub params: std::collections::BTreeMap<String, String>,

    /// The resource spec this database was provisioned with.
    ///
    /// Recorded here, beside the container tuning parameters, because a
    /// declaration that applies only at first provision is not a guarantee:
    /// every path that rebuilds the container reads it back. Keeping it with
    /// the repository — rather than in a separate store, or re-fetched from the
    /// whoever declared it — means it survives that source being unreachable and
    /// inherits the clone semantics the repository already defines.
    #[serde(default)]
    pub resources: Option<ComputeResources>,

    /// The discovery labels this database was stamped with at init.
    ///
    /// Recorded for the same reason as `resources`: a checkout rebuilds the
    /// container from the provider's bare definition, so anything applied only
    /// at first provision is lost on the first branch switch. Most of these
    /// could be recomputed, but two cannot — `gfs.role` distinguishes a clone
    /// from a source, and `gfs.remote` names where a clone came from. Both are
    /// known only to the caller that created the repository.
    #[serde(default)]
    pub labels: std::collections::BTreeMap<String, String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<crate::ports::instance_extension::InstanceExtension>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GfsConfig {
    pub mount_point: Option<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub user: Option<UserConfig>,
    #[serde(default)]
    pub environment: Option<EnvironmentConfig>,
    #[serde(default)]
    pub runtime: Option<RuntimeConfig>,
    #[serde(default)]
    pub storage: Option<StorageConfig>,
    #[serde(default)]
    pub compute: Option<ComputeConfig>,
    /// How long `gfs branch -d` keeps a deleted branch restorable, in days.
    /// Absent means the built-in default (see `DEFAULT_DELETED_RETENTION_DAYS`).
    #[serde(default)]
    pub deleted_branch_retention_days: Option<u64>,
}

/// Default window during which a deleted branch can be restored by name.
/// Thirty days matches the restore window Neon and lakeFS settled on.
pub const DEFAULT_DELETED_RETENTION_DAYS: u64 = 30;

impl GfsConfig {
    pub fn load(repo_path: &Path) -> Result<Self, RepoError> {
        let config_path = repo_path.join(GFS_DIR).join(CONFIG_FILE);
        // A missing config is the ordinary "this is not a repository" case and
        // deserves to say so. Letting `?` convert it made every one of them
        // read "IO error while searching for repository: No such file or
        // directory" — which names a file the caller never mentioned, is
        // identical whether the directory exists or not, and describes a search
        // this function does not perform. Other IO errors (a permission
        // problem, a bad symlink) still surface as themselves.
        let content = match std::fs::read_to_string(&config_path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(RepoError::NotARepository(repo_path.to_path_buf()));
            }
            Err(e) => return Err(RepoError::from(e)),
        };
        let config =
            toml::from_str(&content).map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
        Ok(config)
    }

    pub fn save(&self, repo_path: &Path) -> Result<(), RepoError> {
        let config_path = repo_path.join(GFS_DIR).join(CONFIG_FILE);
        let content =
            toml::to_string_pretty(self).map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
        crate::repo_utils::atomic_write::write_atomic(&config_path, &content, None)?;
        Ok(())
    }

    /// Container parameter overrides (`[compute.params]`), or an empty map when
    /// none are configured. Suitable to pass straight to
    /// `DatabaseProvider::definition_with_overrides`.
    pub fn compute_params(&self) -> std::collections::BTreeMap<String, String> {
        self.compute
            .as_ref()
            .map(|c| c.params.clone())
            .unwrap_or_default()
    }

    /// Load `compute_params` for `repo_path`, tolerating a missing/invalid
    /// config (returns an empty map). Convenience for provisioning sites that
    /// only need the overrides.
    pub fn load_compute_params(repo_path: &Path) -> std::collections::BTreeMap<String, String> {
        Self::load(repo_path)
            .map(|c| c.compute_params())
            .unwrap_or_default()
    }

    /// The resource spec recorded for this repository, if one was.
    ///
    /// `None` means nothing was declared — a database provisioned before
    /// enforcement existed, or one deployed without a profile. A rebuild must
    /// then attach no constraints, exactly as it did before.
    pub fn compute_resources(&self) -> Option<ComputeResources> {
        self.compute.as_ref().and_then(|c| c.resources)
    }

    /// The discovery labels recorded for this repository, empty when none were.
    pub fn compute_labels(&self) -> std::collections::BTreeMap<String, String> {
        self.compute
            .as_ref()
            .map(|c| c.labels.clone())
            .unwrap_or_default()
    }

    /// Record the resource spec for this repository so every later rebuild can
    /// re-apply it.
    ///
    /// Writes through the whole config rather than patching the file, so the
    /// record cannot drift from the rest of it. Called once, at provision.
    ///
    /// # Errors
    ///
    /// [`RepoError`] if the config cannot be read back or written.
    pub fn record_compute_resources(
        repo_path: &Path,
        resources: Option<ComputeResources>,
    ) -> Result<(), RepoError> {
        let mut config = Self::load(repo_path)?;
        config
            .compute
            .get_or_insert_with(ComputeConfig::default)
            .resources = resources;
        config.save(repo_path)
    }

    /// Record the engine settings (`[compute.params]`) a database was
    /// provisioned with, so every rebuild re-applies them.
    pub fn record_compute_params(
        repo_path: &Path,
        params: std::collections::BTreeMap<String, String>,
    ) -> Result<(), RepoError> {
        let mut config = Self::load(repo_path)?;
        config
            .compute
            .get_or_insert_with(ComputeConfig::default)
            .params = params;
        config.save(repo_path)
    }

    /// Record the discovery labels this repository was stamped with, so a
    /// rebuild can re-apply them. Without this the checkout re-application has
    /// nothing to read and the labels are still lost on the first branch switch.
    pub fn record_compute_labels(
        repo_path: &Path,
        labels: std::collections::BTreeMap<String, String>,
    ) -> Result<(), RepoError> {
        let mut config = Self::load(repo_path)?;
        config
            .compute
            .get_or_insert_with(ComputeConfig::default)
            .labels = labels;
        config.save(repo_path)
    }

    pub fn compute_extension(&self) -> Option<crate::ports::instance_extension::InstanceExtension> {
        self.compute.as_ref().and_then(|c| c.extension.clone())
    }

    pub fn record_compute_extension(
        repo_path: &Path,
        extension: Option<crate::ports::instance_extension::InstanceExtension>,
    ) -> Result<(), RepoError> {
        let mut config = Self::load(repo_path)?;
        config
            .compute
            .get_or_insert_with(ComputeConfig::default)
            .extension = extension;
        config.save(repo_path)
    }

    pub fn compute_image(&self) -> Option<String> {
        self.compute.as_ref().and_then(|c| c.image.clone())
    }

    pub fn record_compute_image(repo_path: &Path, image: Option<String>) -> Result<(), RepoError> {
        let mut config = Self::load(repo_path)?;
        config
            .compute
            .get_or_insert_with(ComputeConfig::default)
            .image = image;
        config.save(repo_path)
    }

    pub fn instance_image(&self, provider_image: &str) -> String {
        if let Some(image) = self.compute_image() {
            return image;
        }
        match self
            .environment
            .as_ref()
            .map(|environment| environment.database_version.as_str())
            .filter(|version| !version.is_empty())
        {
            Some(version) => {
                let base = provider_image.split(':').next().unwrap_or(provider_image);
                format!("{base}:{version}")
            }
            None => provider_image.to_string(),
        }
    }
}

/// Database credentials the repo was initialized with, persisted to a small
/// `.gfs/credentials.toml` sidecar so container recreation (checkout) re-applies
/// the same user/password/db. Without it, a recreated container's startup probe
/// connects as the default role and fails for custom-credential repos. Kept out
/// of `EnvironmentConfig` to avoid churning its many construction sites.
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct RepoCredentials {
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

impl RepoCredentials {
    fn path(repo_path: &Path) -> PathBuf {
        repo_path.join(GFS_DIR).join("credentials.toml")
    }

    /// Restrict the credentials sidecar to the owner (0600). It holds the
    /// management role's password in cleartext, so it must never be world- or
    /// group-readable. A no-op when the mode is already 0600.
    #[cfg(unix)]
    fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.is_symlink() {
            return Ok(());
        }
        let mut perms = metadata.permissions();
        if perms.mode() & 0o777 != 0o600 {
            perms.set_mode(0o600);
            std::fs::set_permissions(path, perms)?;
        }
        Ok(())
    }

    /// Load persisted credentials, tolerating a missing/invalid file.
    pub fn load(repo_path: &Path) -> Self {
        let path = Self::path(repo_path);
        // Self-heal the mode: a sidecar written before 0600 was enforced lands
        // at the default umask (0644, world-readable). Tighten it whenever gfs
        // reads the repo (e.g. at checkout), so existing repos converge to 0600
        // without needing a re-save.
        #[cfg(unix)]
        if path.exists() {
            let _ = Self::restrict_to_owner(&path);
        }
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, repo_path: &Path) -> Result<(), RepoError> {
        let content =
            toml::to_string_pretty(self).map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
        let path = Self::path(repo_path);
        // Owner-only on the TEMP file, not after the rename: a rename carries
        // the temp file's mode, so fixing it afterwards leaves a window in which
        // the credentials are world-readable.
        crate::repo_utils::atomic_write::write_atomic(&path, &content, Some(0o600))?;
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.user.is_none() && self.password.is_none() && self.name.is_none()
    }

    pub fn apply_to_env(&self, env: &mut [EnvVar]) {
        for variable in env.iter_mut() {
            let value = if is_password_env(&variable.name) {
                &self.password
            } else if is_database_name_env(&variable.name) {
                &self.name
            } else if variable.name.contains("USER") {
                &self.user
            } else {
                continue;
            };
            if let Some(value) = value {
                variable.default = Some(value.clone());
            }
        }
    }
}

impl fmt::Debug for RepoCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RepoCredentials")
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("name", &self.name)
            .finish()
    }
}

fn default_telemetry() -> bool {
    true
}

/// Global GFS settings stored in `~/.gfs/config.toml`.
///
/// Provides system-wide defaults for user identity (name, email) that apply
/// to every repository, similar to `~/.gitconfig`.
#[derive(Debug, Serialize, Deserialize)]
pub struct GlobalSettings {
    #[serde(default)]
    pub user: Option<UserConfig>,
    #[serde(default = "default_telemetry")]
    pub telemetry: bool,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            user: None,
            telemetry: true,
        }
    }
}

impl GlobalSettings {
    /// Path to the global config file: `$HOME/.gfs/config.toml`.
    pub fn path() -> Option<PathBuf> {
        home_dir().map(|h| h.join(".gfs").join("config.toml"))
    }

    /// Load global settings from `~/.gfs/config.toml`.
    /// Returns `None` if the file does not exist or cannot be parsed.
    pub fn load() -> Option<Self> {
        let path = Self::path()?;
        let content = std::fs::read_to_string(path).ok()?;
        toml::from_str(&content).ok()
    }

    /// Save global settings to `~/.gfs/config.toml`, creating `~/.gfs/` if needed.
    pub fn save(&self) -> Result<(), RepoError> {
        let path = Self::path()
            .ok_or_else(|| RepoError::InvalidConfig("cannot determine home directory".into()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content =
            toml::to_string_pretty(self).map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
        crate::repo_utils::atomic_write::write_atomic(&path, &content, None)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    use crate::model::layout::GFS_DIR;

    static HOME_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn config_load_and_save() {
        let dir = tempfile::tempdir().unwrap();
        let gfs_dir = dir.path().join(GFS_DIR);
        std::fs::create_dir_all(&gfs_dir).unwrap();

        let config = GfsConfig {
            mount_point: Some("/mnt".into()),
            version: "1".into(),
            description: "test".into(),
            user: Some(UserConfig {
                name: Some("Alice".into()),
                email: Some("alice@example.com".into()),
            }),
            environment: Some(EnvironmentConfig {
                database_provider: "postgres".into(),
                database_version: "17".into(),
                database_port: Some(5432),
                display_name: Some("my-db".into()),
            }),
            runtime: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "c1".into(),
            }),
            storage: Some(StorageConfig {
                compression: Some("zstd".into()),
                enable_reflink: true,
                recordsize: Some("128K".into()),
            }),
            compute: None,
            deleted_branch_retention_days: None,
        };
        config.save(dir.path()).unwrap();

        let loaded = GfsConfig::load(dir.path()).unwrap();
        assert_eq!(loaded.mount_point, config.mount_point);
        assert_eq!(loaded.version, config.version);
        assert_eq!(
            loaded.environment.as_ref().unwrap().database_provider,
            "postgres"
        );
        assert_eq!(
            loaded.environment.as_ref().unwrap().database_port,
            Some(5432)
        );
        assert_eq!(
            loaded.environment.as_ref().unwrap().display_name.as_deref(),
            Some("my-db")
        );
        assert_eq!(loaded.runtime.as_ref().unwrap().container_name, "c1");
        assert_eq!(
            loaded.storage.as_ref().unwrap().compression,
            Some("zstd".into())
        );
        assert!(loaded.storage.as_ref().unwrap().enable_reflink);
        assert_eq!(
            loaded.storage.as_ref().unwrap().recordsize.as_deref(),
            Some("128K")
        );
    }

    fn config_with(provider: Option<&str>, recordsize: Option<&str>) -> GfsConfig {
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: provider.map(|p| EnvironmentConfig {
                database_provider: p.to_string(),
                database_version: "1".into(),
                database_port: None,
                display_name: None,
            }),
            runtime: None,
            storage: recordsize.map(|rs| StorageConfig {
                compression: None,
                enable_reflink: false,
                recordsize: Some(rs.to_string()),
            }),
            compute: None,
            deleted_branch_retention_days: None,
        }
    }

    #[test]
    fn zfs_recordsize_defaults_per_provider() {
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("duckdb-server"), None)),
            "128K"
        );
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("duckdb-server"), None)),
            "128K"
        );
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("clickhouse"), None)),
            "128K"
        );
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("postgres"), None)),
            "16K"
        );
        // Unknown / unset provider keeps the Postgres-shaped default.
        assert_eq!(zfs_recordsize_for(&config_with(Some("mysql"), None)), "16K");
        assert_eq!(zfs_recordsize_for(&config_with(None, None)), "16K");
    }

    #[test]
    fn zfs_recordsize_explicit_override_wins_over_provider_default() {
        // Override beats both the duckdb and postgres defaults.
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("duckdb-server"), Some("16K"))),
            "16K"
        );
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("postgres"), Some("1M"))),
            "1M"
        );
        // Blank/whitespace override is ignored (falls back to the default).
        assert_eq!(
            zfs_recordsize_for(&config_with(Some("duckdb-server"), Some("  "))),
            "128K"
        );
    }

    #[test]
    fn config_load_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let result = GfsConfig::load(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn config_load_invalid_toml() {
        let dir = tempfile::tempdir().unwrap();
        let gfs_dir = dir.path().join(GFS_DIR);
        std::fs::create_dir_all(&gfs_dir).unwrap();
        std::fs::write(gfs_dir.join(CONFIG_FILE), "invalid toml [[[").unwrap();
        let result = GfsConfig::load(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn user_config_default() {
        let uc = UserConfig::default();
        assert!(uc.name.is_none());
        assert!(uc.email.is_none());
    }

    #[test]
    fn compute_params_roundtrip_and_accessor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let mut params = std::collections::BTreeMap::new();
        params.insert("max_connections".to_string(), "200".to_string());
        params.insert("shared_buffers".to_string(), "256MB".to_string());
        let config = GfsConfig {
            mount_point: None,
            version: "1".into(),
            description: "test".into(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: Some(ComputeConfig {
                params,
                resources: None,
                labels: Default::default(),
                extension: None,
                image: None,
            }),
            deleted_branch_retention_days: None,
        };
        config.save(dir.path()).unwrap();

        let loaded = GfsConfig::load(dir.path()).unwrap();
        let p = loaded.compute_params();
        assert_eq!(p.get("max_connections").map(String::as_str), Some("200"));
        assert_eq!(p.get("shared_buffers").map(String::as_str), Some("256MB"));
    }

    #[test]
    fn compute_params_defaults_to_empty_when_absent() {
        assert!(
            GfsConfig {
                mount_point: None,
                version: String::new(),
                description: String::new(),
                user: None,
                environment: None,
                runtime: None,
                storage: None,
                compute: None,
                deleted_branch_retention_days: None,
            }
            .compute_params()
            .is_empty()
        );
    }

    #[test]
    fn config_save_error_no_parent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = GfsConfig {
            mount_point: None,
            version: "1".into(),
            description: "test".into(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        };
        // Pass path where .gfs does not exist; save writes to repo_path/.gfs/config.toml
        let result = config.save(dir.path());
        assert!(result.is_err());
    }

    #[test]
    fn global_settings_load_save_roundtrip() {
        let _home_guard = HOME_TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let home_path = dir.path().to_string_lossy().to_string();
        unsafe { std::env::set_var("HOME", &home_path) };

        let settings = GlobalSettings {
            user: Some(UserConfig {
                name: Some("Bob".into()),
                email: Some("bob@example.com".into()),
            }),
            telemetry: true,
        };
        settings.save().unwrap();

        let loaded = GlobalSettings::load().unwrap();
        assert_eq!(loaded.user.as_ref().unwrap().name.as_deref(), Some("Bob"));
        assert_eq!(
            loaded.user.as_ref().unwrap().email.as_deref(),
            Some("bob@example.com")
        );
    }

    #[test]
    fn global_settings_load_missing_returns_none() {
        let _home_guard = HOME_TEST_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let home_path = dir.path().to_string_lossy().to_string();
        unsafe { std::env::set_var("HOME", &home_path) };
        assert!(GlobalSettings::load().is_none());
    }

    #[test]
    fn global_settings_telemetry_default_true() {
        let s = GlobalSettings::default();
        assert!(s.telemetry, "telemetry should default to true");
    }

    #[test]
    fn global_settings_telemetry_serde_default() {
        // When the field is absent from TOML, it should default to true.
        let s: GlobalSettings = toml::from_str("").unwrap();
        assert!(s.telemetry);
        let s2: GlobalSettings = toml::from_str("telemetry = false").unwrap();
        assert!(!s2.telemetry);
    }

    #[test]
    fn runtime_config_display() {
        let r = RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: "abc123".into(),
        };
        let s = r.to_string();
        assert!(s.contains("docker"));
        assert!(s.contains("24"));
        assert!(s.contains("abc123"));
    }

    #[cfg(unix)]
    #[test]
    fn repo_credentials_saved_at_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let creds = RepoCredentials {
            user: Some("gfs_super".into()),
            password: Some("s3cr3t".into()),
            name: Some("postgres".into()),
        };
        creds.save(dir.path()).unwrap();
        let path = dir.path().join(GFS_DIR).join("credentials.toml");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credentials.toml must be 0600, got {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn repo_credentials_save_repins_0600_on_overwrite() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let creds = RepoCredentials {
            user: Some("gfs_super".into()),
            password: Some("first".into()),
            name: None,
        };
        creds.save(dir.path()).unwrap();
        let path = dir.path().join(GFS_DIR).join("credentials.toml");
        // Loosen the mode behind save's back, then an overwrite must re-pin 0600.
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).unwrap();
        creds.save(dir.path()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "overwrite must re-pin 0600, got {mode:o}");
    }

    #[cfg(unix)]
    #[test]
    fn repo_credentials_load_self_heals_world_readable_sidecar() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let creds = RepoCredentials {
            user: Some("gfs_super".into()),
            password: Some("s3cr3t".into()),
            name: Some("postgres".into()),
        };
        creds.save(dir.path()).unwrap();
        let path = dir.path().join(GFS_DIR).join("credentials.toml");
        // Simulate a legacy sidecar written before 0600 was enforced.
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&path, perms).unwrap();
        // Loading must tighten it back to 0600 and still parse correctly.
        let loaded = RepoCredentials::load(dir.path());
        assert_eq!(loaded.password.as_deref(), Some("s3cr3t"));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "load must self-heal a 0644 sidecar, got {mode:o}"
        );
    }
    #[test]
    fn recorded_discovery_labels_survive_a_reload() {
        // The checkout re-application reads this back. If the write side is
        // missing the read side is inert, so the round trip is the test.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();

        let labels = std::collections::BTreeMap::from([
            ("gfs.managed".to_string(), "true".to_string()),
            ("gfs.role".to_string(), "clone".to_string()),
            ("gfs.remote".to_string(), "src.example:5432".to_string()),
        ]);
        GfsConfig::record_compute_labels(dir.path(), labels.clone()).unwrap();

        let reloaded = GfsConfig::load(dir.path()).unwrap();
        assert_eq!(reloaded.compute_labels(), labels);
    }

    #[test]
    fn recording_labels_leaves_the_resource_spec_alone() {
        // The two live in the same table; writing one must not drop the other.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();

        let spec = ComputeResources {
            cpu_millicores: 625,
            memory_mb: 2048,
        };
        GfsConfig::record_compute_resources(dir.path(), Some(spec)).unwrap();
        GfsConfig::record_compute_labels(
            dir.path(),
            std::collections::BTreeMap::from([("gfs.role".to_string(), "source".to_string())]),
        )
        .unwrap();

        let reloaded = GfsConfig::load(dir.path()).unwrap();
        assert_eq!(reloaded.compute_resources(), Some(spec));
        assert_eq!(
            reloaded
                .compute_labels()
                .get("gfs.role")
                .map(String::as_str),
            Some("source")
        );
    }

    #[test]
    fn a_recorded_resource_spec_survives_a_reload() {
        // The repository holds the authoritative copy, so a rebuild
        // re-reads rather than re-derives.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();

        GfsConfig::record_compute_resources(
            dir.path(),
            Some(ComputeResources {
                cpu_millicores: 625,
                memory_mb: 1024,
            }),
        )
        .unwrap();

        let reloaded = GfsConfig::load(dir.path()).unwrap();
        let recorded = reloaded.compute_resources().expect("spec was not recorded");
        assert_eq!(recorded.cpu_millicores, 625);
        assert_eq!(recorded.memory_mb, 1024);
    }

    #[test]
    fn recording_a_spec_leaves_the_tuning_parameters_alone() {
        // The two live in the same table. Writing one must not drop the other —
        // that would trade one dropped-on-rebuild defect for another.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let mut params = std::collections::BTreeMap::new();
        params.insert("max_connections".to_string(), "200".to_string());
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: Some(ComputeConfig {
                params,
                resources: None,
                labels: Default::default(),
                extension: None,
                image: None,
            }),
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();

        GfsConfig::record_compute_resources(
            dir.path(),
            Some(ComputeResources {
                cpu_millicores: 625,
                memory_mb: 1024,
            }),
        )
        .unwrap();

        let reloaded = GfsConfig::load(dir.path()).unwrap();
        assert_eq!(
            reloaded
                .compute_params()
                .get("max_connections")
                .map(String::as_str),
            Some("200")
        );
        assert!(reloaded.compute_resources().is_some());
    }

    #[test]
    fn a_config_written_before_this_field_existed_reads_as_no_spec() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        std::fs::write(
            dir.path().join(GFS_DIR).join(CONFIG_FILE),
            "version = \"0.4.0\"\ndescription = \"\"\n\n[compute.params]\nmax_connections = \"200\"\n",
        )
        .unwrap();

        let config = GfsConfig::load(dir.path()).expect("old config rejected");

        assert!(config.compute_resources().is_none());
        assert_eq!(config.compute_params().len(), 1);
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;

    fn repository_with(version: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        GfsConfig {
            mount_point: None,
            version: "1".into(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: "mongodb".into(),
                database_version: version.into(),
                database_port: None,
                display_name: None,
            }),
            runtime: None,
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();
        dir
    }

    #[test]
    fn the_recorded_image_survives_a_reload_and_wins_over_the_provider_default() {
        let dir = repository_with("7.0");
        let mirrored = "ghcr.io/guepard-corp/mongodb:7.0@sha256:41e8195b2791692695e1dc9bd21cd51d0a3af05fff8ace9304a5c1acf94f1ae1";

        GfsConfig::record_compute_image(dir.path(), Some(mirrored.into())).unwrap();

        let reloaded = GfsConfig::load(dir.path()).unwrap();
        assert_eq!(reloaded.compute_image().as_deref(), Some(mirrored));
        assert_eq!(reloaded.instance_image("mongo:7.0"), mirrored);
    }

    #[test]
    fn without_a_recorded_image_the_provider_image_takes_the_configured_version() {
        let dir = repository_with("6.0");

        let config = GfsConfig::load(dir.path()).unwrap();

        assert_eq!(config.compute_image(), None);
        assert_eq!(config.instance_image("mongo:7.0"), "mongo:6.0");
    }

    #[test]
    fn without_a_version_the_provider_image_is_kept() {
        let dir = repository_with("");

        let config = GfsConfig::load(dir.path()).unwrap();

        assert_eq!(config.instance_image("mongo:7.0"), "mongo:7.0");
    }

    #[test]
    fn a_config_without_an_image_writes_no_image_key() {
        let dir = repository_with("7.0");
        GfsConfig::record_compute_labels(dir.path(), Default::default()).unwrap();

        let written = std::fs::read_to_string(dir.path().join(GFS_DIR).join(CONFIG_FILE)).unwrap();

        assert!(!written.contains("image"), "{written}");
    }
}

#[cfg(test)]
mod provider_tests {
    use super::is_kubernetes_provider;

    /// The set that had drifted. `k3s` is the one both fsck sites were missing,
    /// and its absence made a cluster-backed repository look corrupt.
    #[test]
    fn every_spelling_the_rest_of_the_cli_accepts_is_accepted_here() {
        for p in ["kubernetes", "k8s", "k3s", "KUBERNETES", " k3s ", "K8s"] {
            assert!(is_kubernetes_provider(p), "{p:?} should be Kubernetes");
        }
    }

    #[test]
    fn a_filesystem_runtime_is_not_mistaken_for_a_cluster() {
        for p in [
            "",
            "docker",
            "apfs",
            "zfs",
            "btrfs",
            "kube",
            "k3",
            "kubernetes2",
        ] {
            assert!(!is_kubernetes_provider(p), "{p:?} should not be Kubernetes");
        }
    }
}
