use std::path::PathBuf;
use std::sync::Arc;

use thiserror::Error;

use crate::utils::credential_env;
#[cfg(unix)]
use crate::utils::current_user;
use crate::utils::data_dir;
use crate::utils::database_file::ClosedDatabaseFile;

use super::startup_probes::wait_until_healthy;
use crate::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig, is_kubernetes_provider};
use crate::ports::compute::{
    Compute, ComputeDefinition, ComputeError, ComputeResources, InstanceId, InstanceState,
    RuntimeDescriptor, StartOptions, VolumeSeed,
};
use crate::ports::database_provider::{DatabaseFile, DatabaseProviderRegistry};
use crate::ports::repository::{Repository, RepositoryError};
use crate::repo_utils::repo_layout;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum InitRepoError {
    #[error("repository error: {0}")]
    Repository(#[from] RepositoryError),

    #[error("compute error: {0}")]
    Compute(#[from] ComputeError),

    #[error("unknown database provider: '{0}'")]
    UnknownDatabaseProvider(String),

    #[error("database_version is required when database_provider is set")]
    DatabaseVersionRequired,

    #[error(
        "{provider} needs at least {minimum} MiB of memory to run under a memory limit; {declared} MiB was declared"
    )]
    BelowMinimumMemory {
        provider: String,
        declared: u32,
        minimum: u32,
    },

    #[error("'{version}' is not a supported {provider} version. Supported: {supported}")]
    UnsupportedDatabaseVersion {
        provider: String,
        version: String,
        supported: String,
    },

    #[error("the {provider} database never started accepting connections: {source}")]
    NotReady {
        provider: String,
        source: ComputeError,
    },

    #[error("cannot start from '{}': {reason}", path.display())]
    SourceFile { path: PathBuf, reason: String },

    #[error("{cause}\n{leftover}")]
    LeftBehind {
        cause: Box<InitRepoError>,
        leftover: String,
    },
}

/// Optional initial database credentials applied to the provisioned container's env.
#[derive(Default, Clone)]
pub struct DatabaseCredentials {
    pub user: Option<String>,
    pub password: Option<String>,
    pub name: Option<String>,
}

impl std::fmt::Debug for DatabaseCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DatabaseCredentials")
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("name", &self.name)
            .finish()
    }
}

fn needs_generated_password(definition: &ComputeDefinition) -> bool {
    definition.env.iter().any(|variable| {
        credential_env::is_password_env(&variable.name) && variable.default.is_none()
    })
}

// ---------------------------------------------------------------------------
// Use case
// ---------------------------------------------------------------------------

/// Use case for initialising a repository and optionally provisioning a database.
///
/// `R` is generic over [`DatabaseProviderRegistry`] because that trait is not
/// dyn-compatible (its `register` method uses `impl Into<String>`).
/// What the host can see at a workspace path. `Unreadable` is deliberately not
/// folded into `Empty`: a directory we cannot read says nothing about whether the
/// container's writes reach it.
enum HostSide {
    HasEntries,
    Empty,
    Unreadable,
}

fn host_side(path: &std::path::Path) -> HostSide {
    match std::fs::read_dir(path) {
        Ok(mut entries) => match entries.next() {
            Some(_) => HostSide::HasEntries,
            None => HostSide::Empty,
        },
        Err(_) => HostSide::Unreadable,
    }
}

pub struct InitRepositoryUseCase<R: DatabaseProviderRegistry> {
    repository: Arc<dyn Repository>,
    compute: Option<Arc<dyn Compute>>,
    registry: Arc<R>,
}

/// The extras a provision carries beyond the database's own identity.
///
/// Grouped rather than passed positionally: `run` already took ten arguments,
/// and each one added made the next easier to pass in the wrong slot.
#[derive(Debug, Clone, Default)]
pub struct ProvisionSpec {
    /// Metadata labels for the runtime instance. Merged after the GFS-owned
    /// discovery labels, so a caller can override `gfs.role`.
    pub labels: std::collections::BTreeMap<String, String>,
    /// What the selected performance profile promised, already resolved to
    /// runtime units. Recorded with the repository so every rebuild re-applies
    /// it instead of re-deriving it.
    pub resources: Option<ComputeResources>,
    /// Size of the data volume in bytes; `None` keeps the runtime's default.
    pub volume_bytes: Option<u64>,
    /// Engine settings in effect from first boot (e.g. `max_connections`),
    /// merged over any `[compute.params]` and recorded there, so every rebuild
    /// re-applies them.
    pub params: std::collections::BTreeMap<String, String>,
    pub instance_name: Option<String>,
    pub extension: Option<crate::ports::instance_extension::InstanceExtension>,
    /// Data the database starts with; `None` starts it empty.
    pub seed: Option<DataSeed>,
}

/// A snapshot taken in another repository, in place before the first start.
#[derive(Debug, Clone)]
pub enum DataSeed {
    Workspace(std::path::PathBuf),
    Volume(VolumeSeed),
    File(std::path::PathBuf),
}

const SEED_MARKER: &str = ".gfs-seeded";

impl<R: DatabaseProviderRegistry> InitRepositoryUseCase<R> {
    pub fn new(
        repository: Arc<dyn Repository>,
        compute: Option<Arc<dyn Compute>>,
        registry: Arc<R>,
    ) -> Self {
        Self {
            repository,
            compute,
            registry,
        }
    }

    /// Refuse an initialised repository whose workspace the container cannot see.
    ///
    /// The database starts and serves queries from its own view of the bind
    /// mount while the host side stays empty, so every later commit captures
    /// nothing. The commit path refuses that, but by then the user has a
    /// repository that can never commit and no idea why — this catches it at the
    /// one moment the fix is still cheap.
    ///
    /// Gated on the container's data directory actually being bound to THIS
    /// repository's workspace, which is what makes it safe on runtimes where the
    /// host never holds the data at all. Measured: on Kubernetes the host
    /// workspace is empty by design because the data lives in a PVC, and
    /// `get_instance_data_mount_host_path` returns `None` there — so the check
    /// does not run, rather than refusing every Kubernetes init.
    ///
    /// Every uncertainty leaves the repository alone. A check that fires when it
    /// cannot see would block working setups, which is worse than the silence it
    /// replaces.
    async fn refuse_a_workspace_the_container_cannot_see(
        &self,
        compute: &std::sync::Arc<dyn Compute>,
        id: &crate::ports::compute::InstanceId,
        container: &dyn crate::ports::database_provider::ContainerProvider,
        workspace_data_dir: &std::path::Path,
    ) -> Result<(), ComputeError> {
        let data_dir = container
            .definition()
            .data_dir
            .to_string_lossy()
            .into_owned();

        // Is the container's data directory bound to this workspace? `None` means
        // the runtime does not bind a host path at all (Kubernetes), so there is
        // no host view to compare and nothing to conclude.
        let bound = match compute
            .get_instance_data_mount_host_path(id, &data_dir)
            .await
        {
            Ok(Some(path)) => path,
            _ => return Ok(()),
        };
        // Compare resolved paths. The repository hands back the workspace exactly
        // as the caller expressed it, so `gfs init .` yields a RELATIVE
        // `./.gfs/workspaces/...` while the runtime reports an absolute bind
        // source — measured, and it made this check silently never match.
        // Canonicalising also settles the macOS `/tmp` -> `/private/tmp` symlink,
        // where the two spellings name one directory.
        let (Ok(bound), Ok(workspace)) = (
            std::fs::canonicalize(&bound),
            std::fs::canonicalize(workspace_data_dir),
        ) else {
            // A path that will not resolve cannot be compared, so say nothing.
            return Ok(());
        };
        if bound != workspace {
            // Bound somewhere else entirely; that is a different problem and not
            // one this check can speak to.
            return Ok(());
        }

        // `start` returns before the database has finished writing its data
        // directory, so a single look finds both sides empty and concludes
        // nothing. Measured: immediately after init the container held 24 entries
        // and the host held 0, yet a check taken at `start` saw 0 and 0.
        //
        // So watch both sides until they disagree. The host is checked first and
        // a non-empty host ends it immediately, which is the healthy case — a
        // shared mount shows the container's writes on the host as they happen,
        // so this adds no waiting to a working setup. Only a host that stays
        // empty while the container fills keeps the loop alive.
        let probe = format!("ls -A {data_dir} 2>/dev/null | head -1");
        let mut container_has_data = false;
        for _ in 0..120 {
            match host_side(workspace_data_dir) {
                // The host can see the container's work: nothing to report.
                HostSide::HasEntries | HostSide::Unreadable => return Ok(()),
                HostSide::Empty => {}
            }
            match compute.exec(id, &probe, None).await {
                Ok(out) if !out.stdout.trim().is_empty() => {
                    container_has_data = true;
                    break;
                }
                Ok(_) => {}
                // Cannot ask, so cannot distinguish.
                Err(_) => return Ok(()),
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        // Neither side ever showed data: an empty database is not this defect.
        if !container_has_data {
            return Ok(());
        }
        // Re-read the host once more, so a write that landed during the last
        // interval is not reported as invisible.
        match host_side(workspace_data_dir) {
            HostSide::HasEntries | HostSide::Unreadable => return Ok(()),
            HostSide::Empty => {}
        }

        Err(ComputeError::Internal(format!(
            "refusing to finish initialising this repository: the workspace is not \
             visible inside the container. The container wrote its data directory at \
             {data_dir} and the host sees nothing at {}. Every commit here would \
             capture 0 bytes and restore as an empty database. Create the repository \
             under a path your container runtime shares — on colima or Docker Desktop \
             that means your home directory rather than somewhere like /private/tmp — \
             and run `gfs init` again.",
            workspace.display(),
        )))
    }

    /// Initialise the repository and optionally provision a database.
    ///
    /// When `database_provider` is set, either `database_version` must be set and
    /// non-empty, or `image` must override the full container image (which pins
    /// its own version, e.g. `pgvector/pgvector:pg16`).
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        path: PathBuf,
        mount_point: Option<String>,
        database_provider: Option<String>,
        database_version: Option<String>,
        database_port: Option<u16>,
        credentials: DatabaseCredentials,
        display_name: Option<String>,
        image: Option<String>,
        provision: ProvisionSpec,
    ) -> std::result::Result<(), InitRepoError> {
        // Validate the provider and version HERE, not only in the caller.
        //
        // The CLI checks both before it builds a compute client, so a typo
        // reports the typo rather than a Docker failure — that is a better
        // error, not a different guarantee. This is the guarantee: every caller
        // of this use case reaches the write through here, and the MCP server
        // reached it without either check, accepting `sqlite 4` and writing it
        // to config.toml permanently while the CLI refused the same input.
        let mut source_file = None;
        if let Some(DataSeed::File(source)) = &provision.seed
            && database_provider.is_none()
        {
            return Err(InitRepoError::SourceFile {
                path: source.clone(),
                reason: "a database provider is required".into(),
            });
        }
        if let Some(name) = database_provider.as_deref() {
            let has_version = database_version.as_deref().is_some_and(|v| !v.is_empty());
            if !has_version && image.is_none() {
                return Err(InitRepoError::DatabaseVersionRequired);
            }
            let resolved = self
                .registry
                .list()
                .into_iter()
                .find(|n| n.eq_ignore_ascii_case(name))
                .and_then(|n| self.registry.get(&n))
                .ok_or_else(|| InitRepoError::UnknownDatabaseProvider(name.to_string()))?;

            if let Some(version) = database_version.as_deref() {
                let supported = resolved.supported_versions();
                if !supported.is_empty() && !supported.iter().any(|v| v == version) {
                    return Err(InitRepoError::UnsupportedDatabaseVersion {
                        provider: resolved.name().to_string(),
                        version: version.to_string(),
                        supported: supported.join(", "),
                    });
                }
            }

            let minimum = resolved.container().and_then(|c| c.minimum_memory_mb());
            if let (Some(declared), Some(minimum)) = (provision.resources, minimum)
                && declared.memory_mb < minimum
            {
                return Err(InitRepoError::BelowMinimumMemory {
                    provider: resolved.name().to_string(),
                    declared: declared.memory_mb,
                    minimum,
                });
            }

            if let Some(DataSeed::File(source)) = &provision.seed {
                let refuse = |reason| InitRepoError::SourceFile {
                    path: source.clone(),
                    reason,
                };
                let format = resolved
                    .container()
                    .and_then(|c| c.database_file())
                    .ok_or_else(|| {
                        refuse(format!(
                            "starting from a file is not supported by {}",
                            resolved.name()
                        ))
                    })?;
                source_file = Some(ClosedDatabaseFile::open(source, &format).map_err(refuse)?);
            }
        }

        self.repository.init(&path, mount_point).await?;

        if let Some(DataSeed::Workspace(snapshot_dir)) = &provision.seed
            && let Err(e) = self
                .repository
                .seed_head_workspace(&path, snapshot_dir)
                .await
        {
            return Err(self.roll_back(&path, None, e.into()).await);
        }

        let Some(provider) = database_provider else {
            return Ok(());
        };
        let pre_existing = match (provision.instance_name.as_deref(), self.compute.as_ref()) {
            (Some(name), Some(compute)) => {
                let id = InstanceId(name.to_string());
                match compute.status(&id).await {
                    Err(ComputeError::NotFound(_)) => None,
                    Ok(status) if status.state == crate::ports::compute::InstanceState::Unknown => {
                        match compute.instance_epoch(&id).await {
                            Ok(None) => None,
                            Ok(Some(_)) | Err(_) => Some(id),
                        }
                    }
                    Ok(_) | Err(_) => Some(id),
                }
            }
            _ => None,
        };
        if let (Some(id), Some(source)) = (&pre_existing, &source_file) {
            let refused = InitRepoError::SourceFile {
                path: source.path().to_path_buf(),
                reason: format!(
                    "the instance '{id}' may already exist, and the copy would replace its database"
                ),
            };
            return Err(self.roll_back(&path, None, refused).await);
        }
        let is_copy = source_file.is_some()
            || provision.labels.get("gfs.role").map(String::as_str) == Some("clone");
        let mut provisioned = None;
        let deployed = self
            .deploy_database(
                &path,
                provider,
                database_version,
                database_port,
                credentials,
                display_name,
                image,
                provision,
                source_file.as_ref(),
                &mut provisioned,
            )
            .await;
        match deployed {
            Ok(()) => Ok(()),
            Err(cause @ InitRepoError::Compute(ComputeError::StillStarting(_))) if !is_copy => {
                Err(InitRepoError::LeftBehind {
                    cause: Box::new(cause),
                    leftover: format!(
                        "the database is still starting, so it and its repository were kept: \
                         follow it with `gfs status`, or run `gfs destroy` in {} to give up",
                        path.display()
                    ),
                })
            }
            Err(cause) => {
                let created = provisioned.filter(|id| Some(id) != pre_existing.as_ref());
                Err(self.roll_back(&path, created, cause).await)
            }
        }
    }

    async fn roll_back(
        &self,
        repo_path: &std::path::Path,
        provisioned: Option<InstanceId>,
        cause: InitRepoError,
    ) -> InitRepoError {
        if let (Some(id), Some(compute)) = (provisioned, self.compute.as_ref())
            && let Err(e) = compute.remove_instance(&id).await
        {
            return InitRepoError::LeftBehind {
                cause: Box::new(cause),
                leftover: format!(
                    "the database instance '{id}' could not be removed ({e}); run `gfs destroy` \
                     in {} to remove it and the repository, then run `gfs init` again",
                    repo_path.display()
                ),
            };
        }
        match self.repository.discard(repo_path).await {
            Ok(()) => cause,
            Err(e) => InitRepoError::LeftBehind {
                cause: Box::new(cause),
                leftover: format!(
                    "the repository could not be removed ({e}); delete {} before running \
                     `gfs init` again",
                    repo_path.join(crate::model::layout::GFS_DIR).display()
                ),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn deploy_database(
        &self,
        repo_path: &std::path::Path,
        provider_name: String,
        database_version: Option<String>,
        database_port: Option<u16>,
        credentials: DatabaseCredentials,
        display_name: Option<String>,
        image: Option<String>,
        provision: ProvisionSpec,
        source_file: Option<&ClosedDatabaseFile>,
        provisioned: &mut Option<InstanceId>,
    ) -> std::result::Result<(), InitRepoError> {
        let list = self.registry.list();
        let matched_name = list
            .iter()
            .find(|n| n.eq_ignore_ascii_case(&provider_name))
            .cloned();

        let provider = matched_name
            .and_then(|name| self.registry.get(&name))
            .ok_or_else(|| {
                InitRepoError::UnknownDatabaseProvider(format!(
                    "'{}'; available: {}",
                    provider_name,
                    list.join(", ")
                ))
            })?;

        // An embedded provider has no container to provision, so nothing below
        // this point applies to it — not the image, not the port mapping, not
        // the container credentials or labels. Record the environment and stop.
        // Leaving `RuntimeConfig` absent is the signal the commit, checkout and
        // status paths already read as "no instance to manage".
        if !provider.requires_compute() {
            // The version is taken straight from the caller. Container providers
            // round-trip it through the image tag, which an embedded engine does
            // not have.
            let database_version = database_version
                .filter(|v| !v.is_empty())
                .ok_or(InitRepoError::DatabaseVersionRequired)?;

            let workspace_data_dir = self
                .repository
                .get_workspace_data_dir_for_head(repo_path)
                .await?;
            // The engine creates its own files on first write, but the directory
            // has to exist for that write to land.
            std::fs::create_dir_all(&workspace_data_dir).map_err(|e| {
                InitRepoError::Compute(ComputeError::Internal(format!(
                    "failed to create workspace data dir '{}': {e}",
                    workspace_data_dir.display()
                )))
            })?;

            self.repository
                .update_environment_config(
                    repo_path,
                    EnvironmentConfig {
                        database_provider: provider.name().to_string(),
                        database_version,
                        database_port,
                        display_name,
                    },
                )
                .await?;

            tracing::info!(
                provider = provider.name(),
                "database configured; no compute instance required"
            );
            return Ok(());
        }

        let container = provider
            .require_container()
            .map_err(|e| InitRepoError::Compute(ComputeError::Internal(e.to_string())))?;

        // Class-derived settings first, so explicit ones win.
        let mut params = provision
            .resources
            .map(|r| container.params_for_resources(&r))
            .unwrap_or_default();
        params.extend(GfsConfig::load_compute_params(repo_path));
        params.extend(provision.params.clone());
        if !params.is_empty() {
            // Best-effort like the resources record below: a database running
            // with the right settings beats a failed deploy.
            if let Err(e) = GfsConfig::record_compute_params(repo_path, params.clone()) {
                tracing::warn!(
                    error = %e,
                    "could not record the engine settings; rebuilds will not re-apply them"
                );
            }
        }
        let mut definition = container.definition_with_overrides(&params);
        let image_override = image.clone();
        match image {
            // Explicit image override pins its own version (e.g. an image that
            // bundles an extension the default image lacks, like pgvector).
            Some(img) => definition.image = img,
            None => {
                let version = database_version
                    .filter(|v| !v.is_empty())
                    .ok_or(InitRepoError::DatabaseVersionRequired)?;
                let base = definition
                    .image
                    .split(':')
                    .next()
                    .unwrap_or(&definition.image);
                definition.image = format!("{}:{}", base, version);
            }
        }

        if let Some(port) = database_port {
            for mapping in &mut definition.ports {
                if mapping.compute_port == container.default_port() {
                    mapping.host_port = Some(port);
                }
            }
        }

        // Persist the credentials so container recreation (checkout) can re-apply
        // them — a recreated container's startup probe must connect as the same
        // role the data was initialized with, or it fails for custom-cred repos.
        let repo_credentials = crate::model::config::RepoCredentials {
            user: credentials.user,
            password: match credentials.password {
                Some(password) => Some(password),
                None if needs_generated_password(&definition) => {
                    Some(credential_env::generate_password().map_err(|e| {
                        InitRepoError::Compute(ComputeError::Internal(format!(
                            "could not generate the database password: {e}"
                        )))
                    })?)
                }
                None => None,
            },
            name: credentials.name,
        };
        repo_credentials.apply_to_env(&mut definition.env);

        // GFS-owned labels so external tooling (e.g. the warming proxy) can
        // discover and classify this container straight from the Docker API,
        // without connecting to the database. Caller-supplied labels are merged
        // last and win: a plain `init` stays `gfs.role=source`, while `gfs clone`
        // passes `gfs.role=clone` + `gfs.remote=<host>`.
        let provider_version = container.version_from_image(&definition);

        let compute = self.compute.as_ref().ok_or_else(|| {
            InitRepoError::Compute(ComputeError::Internal(
                "database provisioning requires a compute runtime".into(),
            ))
        })?;

        let repo_label = repo_path
            .canonicalize()
            .unwrap_or_else(|_| repo_path.to_path_buf())
            .display()
            .to_string();
        let mut gfs_labels: std::collections::BTreeMap<String, String> = [
            ("gfs.managed", "true".to_string()),
            ("gfs.role", "source".to_string()),
            ("gfs.provider", provider_name.clone()),
            ("gfs.provider_version", provider_version.clone()),
            ("gfs.repo", repo_label),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        gfs_labels.extend(provision.labels);
        definition.labels = gfs_labels;
        definition.resources = provision.resources;
        definition.profile.volume_bytes = provision.volume_bytes;
        if let Some(extension) = &provision.extension {
            extension.validate(&definition.data_dir)?;
        }
        definition.profile.instance_name = provision.instance_name;
        definition.profile.extension = provision.extension.clone();
        container.fit_to_resources(&mut definition);

        // Record the spec with the repository before the container is built.
        // A declaration applied only at first provision is not a guarantee:
        // checkout, resume and autostart all rebuild from this record, and a
        // rebuild that re-derives instead of re-reading is how the promise gets
        // quietly dropped. Best-effort — a database running with the right
        // limits but an unwritten record beats a failed deploy, and the warning
        // says exactly what was lost.
        if let Err(e) = GfsConfig::record_compute_resources(repo_path, provision.resources) {
            tracing::warn!(
                error = %e,
                "could not record the resource spec; rebuilds will not re-apply it"
            );
        }
        // The discovery labels travel the same way and for the same reason:
        // `gfs.role` and `gfs.remote` exist only in the caller's head at init,
        // so if they are not written here a rebuild cannot recover them.
        if let Err(e) = GfsConfig::record_compute_labels(repo_path, definition.labels.clone()) {
            tracing::warn!(
                error = %e,
                "could not record the discovery labels; rebuilds will not re-apply them"
            );
        }
        if provision.extension.is_some() {
            GfsConfig::record_compute_extension(repo_path, provision.extension).map_err(|e| {
                InitRepoError::Compute(ComputeError::Internal(format!(
                    "could not record the instance extension: {e}"
                )))
            })?;
        }
        if image_override.is_some() {
            GfsConfig::record_compute_image(repo_path, image_override).map_err(|e| {
                InitRepoError::Compute(ComputeError::Internal(format!(
                    "could not record the database image: {e}"
                )))
            })?;
        }

        let workspace_data_dir = self
            .repository
            .get_workspace_data_dir_for_head(repo_path)
            .await?;
        data_dir::prepare_for_database_provider(provider.name(), &workspace_data_dir).map_err(
            |e| {
                ComputeError::Internal(format!(
                    "failed to prepare data dir '{}': {e}",
                    workspace_data_dir.display()
                ))
            },
        )?;
        definition.host_data_dir = Some(workspace_data_dir.clone());
        let source_file = source_file.zip(container.database_file());
        let data_is_on_the_host = match source_file {
            Some(_) => !is_kubernetes_provider(&compute.describe_runtime().await?.provider),
            None => true,
        };
        if let Some((source, format)) = source_file
            && data_is_on_the_host
        {
            std::fs::create_dir_all(&workspace_data_dir)
                .and_then(|()| source.copy_to(&workspace_data_dir.join(format.name)))
                .and_then(|()| std::fs::write(workspace_data_dir.join(SEED_MARKER), ""))
                .map_err(|e| InitRepoError::SourceFile {
                    path: source.path().to_path_buf(),
                    reason: format!("the copy failed: {e}"),
                })?;
        }

        #[cfg(unix)]
        {
            match current_user::current_user_uid_gid() {
                Some(uid_gid) => definition.user = Some(uid_gid),
                None => tracing::warn!(
                    "could not determine host uid:gid; container will run as its default user — \
                     workspace files may be unreadable by the host user during snapshot"
                ),
            }
        }

        let id = match &provision.seed {
            Some(DataSeed::Volume(volume)) => compute.provision_seeded(&definition, volume).await?,
            Some(DataSeed::Workspace(_) | DataSeed::File(_)) | None => {
                compute.provision(&definition).await?
            }
        };
        *provisioned = Some(id.clone());
        let runtime = compute
            .describe_runtime()
            .await
            .unwrap_or_else(|_| RuntimeDescriptor {
                provider: "docker".to_string(),
                version: "24".to_string(),
            });

        let environment = EnvironmentConfig {
            database_provider: provider_name,
            database_version: provider_version,
            database_port,
            display_name: display_name.filter(|n| !n.trim().is_empty()),
        };
        self.repository
            .update_environment_config(repo_path, environment)
            .await?;

        if !repo_credentials.is_empty() {
            repo_credentials.save(repo_path).map_err(|e| {
                InitRepoError::Compute(ComputeError::Internal(format!(
                    "could not record the database credentials: {e}"
                )))
            })?;
        }

        let runtime = RuntimeConfig {
            runtime_provider: runtime.provider,
            runtime_version: runtime.version,
            container_name: id.0.clone(),
        };
        let data_volume = is_kubernetes_provider(&runtime.runtime_provider)
            .then(|| format!("{}-data", runtime.container_name));
        self.repository
            .update_runtime_config(repo_path, runtime)
            .await?;
        if let Some(volume) = data_volume {
            repo_layout::update_project_mount_point(repo_path, volume)
                .map_err(|e| RepositoryError::Internal(e.to_string()))?;
        }

        // Started only once the repository names the instance. Provisioning has
        // already created it (on Kubernetes, a StatefulSet and its PVC), so a start
        // that fails before the runtime config is written leaves an instance no
        // record points at: a destroy then refuses with "no runtime config" and
        // nothing reclaims it. Seen live when a Kubernetes API timeout failed a
        // first start.
        compute.start(&id, StartOptions::default()).await?;
        // Started is not ready: the published port accepts before the database
        // does, and a query or commit right after init would find it starting up.
        let wait_until_ready = || async {
            wait_until_healthy(
                &**compute,
                &id,
                container.container_startup_probes(),
                container.container_startup_probe_attempts(),
            )
            .await
            .map_err(|source| InitRepoError::NotReady {
                provider: provider.name().to_string(),
                source,
            })
        };
        wait_until_ready().await?;

        if let Some((source, format)) = source_file {
            let data_dir = definition.data_dir.display().to_string();
            if data_is_on_the_host {
                refuse_a_database_started_without_the_copy(compute, &id, &data_dir).await?;
            } else {
                send_database_file(compute, &id, &data_dir, source, &format).await?;
                stop_completely(compute, &id).await?;
                compute.start(&id, StartOptions::default()).await?;
                wait_until_ready().await?;
            }
        }

        self.refuse_a_workspace_the_container_cannot_see(
            compute,
            &id,
            container,
            &workspace_data_dir,
        )
        .await?;

        tracing::info!("Database deployed; instance id: {}", id);
        Ok(())
    }
}

async fn refuse_a_database_started_without_the_copy(
    compute: &Arc<dyn Compute>,
    id: &InstanceId,
    data_dir: &str,
) -> Result<(), ComputeError> {
    let seen = compute
        .exec(id, &format!("rm {data_dir}/{SEED_MARKER}"), None)
        .await?;
    if seen.exit_code == 0 {
        return Ok(());
    }
    Err(ComputeError::Internal(
        "the database started without the copied file, because the container does not see the \
         repository's workspace; create the repository under a path your container runtime \
         shares, such as your home directory"
            .into(),
    ))
}

async fn stop_completely(compute: &Arc<dyn Compute>, id: &InstanceId) -> Result<(), ComputeError> {
    compute.stop(id).await?;
    for _ in 0..120 {
        if compute.status(id).await?.state == InstanceState::Stopped {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Err(ComputeError::Internal(format!(
        "the database instance '{id}' did not stop to load the copied file"
    )))
}

async fn send_database_file(
    compute: &Arc<dyn Compute>,
    id: &InstanceId,
    data_dir: &str,
    source: &ClosedDatabaseFile,
    format: &DatabaseFile,
) -> Result<(), ComputeError> {
    let size = std::fs::metadata(source.path())?.len();
    let target = format!("{data_dir}/{}", format.name);
    let partial = format!("{data_dir}/{SEED_MARKER}");
    let script = format!(
        "cat > {partial} && [ \"$(wc -c < {partial})\" -eq {size} ] && {} && \
         mv -f {partial} {target} && sync || {{ rm -f {partial}; exit 1; }}",
        format.flush_command
    );
    let sent = compute
        .exec_streaming(id, &script, Some(source.path()), None)
        .await?;
    if sent.exit_code == 0 {
        return Ok(());
    }
    Err(ComputeError::Internal(format!(
        "could not copy '{}' to the database's volume: {}",
        source.path().display(),
        sent.stderr.trim()
    )))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;

    use crate::adapters::gfs_repository::GfsRepository;
    use crate::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig};
    use crate::ports::compute::{
        Compute, ComputeDefinition, ComputeResources, InstanceId, InstanceState, InstanceStatus,
        StartOptions,
    };
    use crate::ports::database_provider::{
        ConnectionParams, ContainerProvider, DatabaseProvider, DatabaseProviderArg,
        DatabaseProviderRegistry, ProviderError, Result as RegistryResult, SIGTERM,
        SupportedFeature,
    };
    use crate::ports::repository::{Repository, RepositoryError};

    /// Records the config writes the use case makes, and can point the workspace
    /// at a real directory so paths the use case creates are writable.
    #[derive(Default)]
    struct MockRepository {
        data_dir: Option<PathBuf>,
        environment: std::sync::Mutex<Option<EnvironmentConfig>>,
        runtime: std::sync::Mutex<Option<RuntimeConfig>>,
    }

    #[async_trait]
    impl Repository for MockRepository {
        async fn init(
            &self,
            _: &std::path::Path,
            _: Option<String>,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn discard(&self, _: &std::path::Path) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn get_workspace_data_dir_for_head(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<PathBuf> {
            Ok(self
                .data_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("/workspace/data")))
        }
        async fn update_environment_config(
            &self,
            _: &std::path::Path,
            config: EnvironmentConfig,
        ) -> crate::ports::repository::Result<()> {
            *self.environment.lock().unwrap() = Some(config);
            Ok(())
        }
        async fn update_runtime_config(
            &self,
            _: &std::path::Path,
            config: RuntimeConfig,
        ) -> crate::ports::repository::Result<()> {
            *self.runtime.lock().unwrap() = Some(config);
            Ok(())
        }
        async fn clone_repo(
            &self,
            _: &str,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn commit(
            &self,
            _: &std::path::Path,
            _: crate::model::commit::NewCommit,
        ) -> crate::ports::repository::Result<String> {
            Ok(String::new())
        }
        async fn checkout(
            &self,
            _: &std::path::Path,
            _: &str,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn create_branch(
            &self,
            _: &std::path::Path,
            _: &str,
            _: &str,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn log(
            &self,
            _: &std::path::Path,
            _: crate::ports::repository::LogOptions,
        ) -> crate::ports::repository::Result<Vec<crate::model::commit::CommitWithRefs>> {
            Ok(vec![])
        }
        async fn rev_parse(
            &self,
            _: &std::path::Path,
            _: &str,
        ) -> crate::ports::repository::Result<String> {
            Ok(String::new())
        }
        async fn push(
            &self,
            _: &std::path::Path,
            _: crate::ports::repository::RemoteOptions,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn pull(
            &self,
            _: &std::path::Path,
            _: crate::ports::repository::RemoteOptions,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn fetch(
            &self,
            _: &std::path::Path,
            _: crate::ports::repository::RemoteOptions,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn get_current_branch(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<String> {
            Ok("main".into())
        }
        async fn get_current_commit_id(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<String> {
            Ok("0".into())
        }
        async fn get_runtime_config(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<Option<RuntimeConfig>> {
            Ok(None)
        }
        async fn get_mount_point(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<Option<String>> {
            Ok(None)
        }
        async fn get_environment_config(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<Option<EnvironmentConfig>> {
            Ok(None)
        }
        async fn get_user_config(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<Option<crate::model::config::UserConfig>> {
            Ok(None)
        }
        async fn ensure_snapshot_path(
            &self,
            _: &std::path::Path,
            _: &str,
        ) -> crate::ports::repository::Result<PathBuf> {
            Ok(PathBuf::from("/tmp/snap"))
        }
        async fn get_active_workspace_data_dir(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<PathBuf> {
            Ok(PathBuf::from("/workspace/data"))
        }
    }

    #[derive(Default)]
    struct MockCompute {
        /// Captures the labels of the last provisioned definition, so tests can
        /// assert that the use case threads them through to `provision`.
        provisioned_labels: std::sync::Mutex<Option<std::collections::BTreeMap<String, String>>>,
        provisioned_env: std::sync::Mutex<Vec<crate::ports::compute::EnvVar>>,
        provisioned_volume_bytes: std::sync::Mutex<Option<u64>>,
        /// Captures the args of the last provisioned definition.
        provisioned_args: std::sync::Mutex<Vec<String>>,
        provisioned_profile: std::sync::Mutex<Option<crate::ports::compute::InstanceProfile>>,
        /// What `get_instance_data_mount_host_path` reports. `None` is the shape
        /// Kubernetes has: no host path is bound at all.
        bound_host_path: Option<PathBuf>,
        /// What an `exec` probe of the container's data dir prints. `None` models a
        /// runtime without `exec`, which is the trait default.
        exec_stdout: Option<String>,
        /// Whether `start` fails, as a Kubernetes API timeout fails it.
        start_fails: bool,
        still_starting: bool,
        /// How many times the `ready` startup probe fails before it succeeds.
        probe_failures: u32,
        /// How many times the `ready` startup probe has run.
        probes_run: std::sync::atomic::AtomicU32,
        remove_fails: bool,
        removed: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Compute for MockCompute {
        async fn provision(
            &self,
            definition: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            *self.provisioned_labels.lock().unwrap() = Some(definition.labels.clone());
            *self.provisioned_volume_bytes.lock().unwrap() = definition.profile.volume_bytes;
            *self.provisioned_env.lock().unwrap() = definition.env.clone();
            *self.provisioned_args.lock().unwrap() = definition.args.clone();
            *self.provisioned_profile.lock().unwrap() = Some(definition.profile.clone());
            Ok(InstanceId("mock".into()))
        }
        async fn provision_seeded(
            &self,
            _: &ComputeDefinition,
            _: &VolumeSeed,
        ) -> crate::ports::compute::Result<InstanceId> {
            Ok(InstanceId("mock-seeded".into()))
        }
        async fn describe_runtime(&self) -> crate::ports::compute::Result<RuntimeDescriptor> {
            Ok(RuntimeDescriptor {
                provider: if self.still_starting {
                    "kubernetes"
                } else {
                    "docker"
                }
                .into(),
                version: "24".into(),
            })
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
            if self.still_starting {
                return Err(ComputeError::StillStarting("pulling the image".into()));
            }
            if self.start_fails {
                return Err(ComputeError::Internal("k8s pod list failed".into()));
            }
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn stop(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Stopped,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn restart(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn status(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn prepare_for_snapshot(
            &self,
            _: &InstanceId,
            _: &[String],
        ) -> crate::ports::compute::Result<()> {
            Ok(())
        }
        async fn logs(
            &self,
            _: &InstanceId,
            _: crate::ports::compute::LogsOptions,
        ) -> crate::ports::compute::Result<Vec<crate::ports::compute::LogEntry>> {
            Ok(vec![])
        }
        async fn pause(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Paused,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn unpause(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn get_connection_info(
            &self,
            _id: &InstanceId,
            port: u16,
        ) -> crate::ports::compute::Result<crate::ports::compute::InstanceConnectionInfo> {
            Ok(crate::ports::compute::InstanceConnectionInfo {
                host: "127.0.0.1".into(),
                port,
                env: vec![],
            })
        }
        async fn get_instance_data_mount_host_path(
            &self,
            _id: &InstanceId,
            _: &str,
        ) -> crate::ports::compute::Result<Option<PathBuf>> {
            Ok(self.bound_host_path.clone())
        }

        async fn exec(
            &self,
            _id: &InstanceId,
            command: &str,
            _user: Option<&str>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            if command == "ready" {
                let run = self
                    .probes_run
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(crate::ports::compute::ExecOutput {
                    exit_code: i32::from(run < self.probe_failures),
                    stdout: String::new(),
                    stderr: "the database system is starting up".into(),
                });
            }
            match self.exec_stdout.as_ref() {
                Some(out) => Ok(crate::ports::compute::ExecOutput {
                    exit_code: 0,
                    stdout: out.clone(),
                    stderr: String::new(),
                }),
                None => Err(ComputeError::Internal("exec not supported".into())),
            }
        }
        async fn remove_instance(&self, id: &InstanceId) -> crate::ports::compute::Result<()> {
            if self.remove_fails {
                return Err(ComputeError::Internal("k8s API timeout".into()));
            }
            self.removed.lock().unwrap().push(id.0.clone());
            Ok(())
        }
        async fn get_task_connection_info(
            &self,
            _id: &InstanceId,
            port: u16,
        ) -> crate::ports::compute::Result<crate::ports::compute::InstanceConnectionInfo> {
            Ok(crate::ports::compute::InstanceConnectionInfo {
                host: "172.17.0.2".into(),
                port,
                env: vec![],
            })
        }
        async fn run_task(
            &self,
            _: &ComputeDefinition,
            _: &str,
            _: Option<&InstanceId>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            Ok(crate::ports::compute::ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    /// `probes` are its startup probes; empty for every test but the readiness ones.
    struct MockProvider {
        probes: &'static [&'static str],
    }

    impl DatabaseProvider for MockProvider {
        fn name(&self) -> &str {
            "postgres"
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("postgres://localhost:5432".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["17".into()]
        }
        fn supported_features(&self) -> Vec<SupportedFeature> {
            vec![]
        }
        fn query_client_command(
            &self,
            _: &ConnectionParams,
            _: Option<&str>,
        ) -> std::result::Result<std::process::Command, ProviderError> {
            Ok(std::process::Command::new("true"))
        }

        fn container(&self) -> Option<&dyn ContainerProvider> {
            Some(self)
        }
    }

    impl ContainerProvider for MockProvider {
        fn database_file(&self) -> Option<DatabaseFile> {
            Some(DatabaseFile {
                engine: "TestDB",
                name: "db.test",
                magic_offset: 0,
                magic: b"MAGIC",
                log_suffix: ".wal",
                flush_command: "true",
            })
        }
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: "postgres:17".into(),
                env: vec![],
                ports: vec![],
                data_dir: PathBuf::from("/data"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
            }
        }
        fn default_port(&self) -> u16 {
            5432
        }
        fn default_args(&self) -> Vec<DatabaseProviderArg> {
            vec![]
        }
        fn render_param_overrides(
            &self,
            params: &std::collections::BTreeMap<String, String>,
        ) -> Vec<DatabaseProviderArg> {
            params
                .iter()
                .map(|(k, v)| DatabaseProviderArg {
                    name: "-c".into(),
                    value: format!("{k}={v}"),
                })
                .collect()
        }
        fn params_for_resources(
            &self,
            resources: &ComputeResources,
        ) -> std::collections::BTreeMap<String, String> {
            [(
                "max_connections".to_string(),
                (resources.memory_mb / 32).to_string(),
            )]
            .into()
        }
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
        fn container_startup_probes(&self) -> &'static [&'static str] {
            self.probes
        }
        fn minimum_memory_mb(&self) -> Option<u32> {
            Some(1024)
        }
    }

    /// Serves postgres with `probes` as its startup probes.
    struct MockRegistry {
        probes: &'static [&'static str],
    }

    impl DatabaseProviderRegistry for MockRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            if name.eq_ignore_ascii_case("postgres") {
                Some(Arc::new(MockProvider {
                    probes: self.probes,
                }))
            } else {
                None
            }
        }
        fn list(&self) -> Vec<String> {
            vec!["postgres".into()]
        }
        fn unregister(&self, _: &str) -> Option<Arc<dyn DatabaseProvider>> {
            None
        }
    }

    /// A provider with an in-process engine, to prove the use case never reaches
    /// for compute when one is configured.
    struct EmbeddedProvider;

    impl DatabaseProvider for EmbeddedProvider {
        fn name(&self) -> &str {
            "embedded"
        }
        fn local_engine(&self) -> Option<&dyn crate::ports::database_provider::LocalEngine> {
            Some(self)
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("embedded:///db".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["9".into()]
        }
        fn supported_features(&self) -> Vec<SupportedFeature> {
            vec![]
        }
        fn query_client_command(
            &self,
            _: &ConnectionParams,
            _: Option<&str>,
        ) -> std::result::Result<std::process::Command, ProviderError> {
            Ok(std::process::Command::new("true"))
        }
    }

    impl crate::ports::database_provider::LocalEngine for EmbeddedProvider {
        fn extract_schema(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok(String::new())
        }
        fn prepare_for_snapshot(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<
            Option<Box<dyn crate::ports::database_provider::SnapshotGuard>>,
            ProviderError,
        > {
            Ok(None)
        }
    }

    struct EmbeddedRegistry;

    impl DatabaseProviderRegistry for EmbeddedRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            name.eq_ignore_ascii_case("embedded")
                .then(|| Arc::new(EmbeddedProvider) as Arc<dyn DatabaseProvider>)
        }
        fn list(&self) -> Vec<String> {
            vec!["embedded".into()]
        }
        fn unregister(&self, _: &str) -> Option<Arc<dyn DatabaseProvider>> {
            None
        }
    }

    /// The whole point of an embedded provider: `init` succeeds with no compute
    /// runtime supplied at all, so a machine without Docker can still use it.
    /// A repository whose workspace the container cannot see can never commit:
    /// every snapshot copies an empty directory. Init is the only point where the
    /// remedy is cheap, so it refuses there.
    #[tokio::test]
    async fn init_refuses_a_workspace_the_container_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace/data");
        std::fs::create_dir_all(&workspace).unwrap();
        let repository = Arc::new(MockRepository {
            data_dir: Some(workspace.clone()),
            ..Default::default()
        });
        // Bound to THIS workspace, container reports data, host side empty — the
        // three facts that together mean the two are not one directory.
        // The runtime reports an ABSOLUTE bind source while the repository hands
        // back the workspace as the caller expressed it. Production hits the
        // relative form via `gfs init .`, and an equality check on the raw strings
        // silently never matched — so the mock reports absolute here deliberately.
        let compute: Arc<dyn Compute> = Arc::new(MockCompute {
            bound_host_path: Some(std::fs::canonicalize(&workspace).unwrap()),
            exec_stdout: Some("PG_VERSION\n".into()),
            ..Default::default()
        });

        let usecase = InitRepositoryUseCase::new(
            repository.clone(),
            Some(compute),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;

        let Err(e) = result else {
            panic!("init must refuse a workspace the container cannot see");
        };
        let msg = e.to_string();
        assert!(
            msg.contains("not visible inside the container"),
            "the refusal must name the cause; got: {msg}"
        );
        assert!(
            msg.contains("capture 0 bytes"),
            "it must say why that matters for commits; got: {msg}"
        );
    }

    /// The shape Kubernetes has: no host path is bound at all, because the data
    /// lives in a PVC and the host workspace is empty by design — measured on a
    /// live cluster. Checking the host side there would refuse every init, so an
    /// unbound data mount must leave init alone.
    #[tokio::test]
    async fn init_does_not_refuse_when_no_host_path_is_bound() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace/data");
        std::fs::create_dir_all(&workspace).unwrap();
        let repository = Arc::new(MockRepository {
            data_dir: Some(workspace.clone()),
            ..Default::default()
        });
        let compute: Arc<dyn Compute> = Arc::new(MockCompute {
            bound_host_path: None,
            exec_stdout: Some("PG_VERSION\n".into()),
            ..Default::default()
        });

        let usecase = InitRepositoryUseCase::new(
            repository.clone(),
            Some(compute),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;

        assert!(
            result.is_ok(),
            "an unbound data mount says nothing about the host side: {result:?}"
        );
    }

    #[tokio::test]
    async fn init_with_an_embedded_provider_needs_no_compute() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace/data");
        let repository = Arc::new(MockRepository {
            data_dir: Some(workspace.clone()),
            ..Default::default()
        });

        let usecase = InitRepositoryUseCase::new(
            repository.clone(),
            // No compute at all. A provider that needed one would fail here.
            None,
            Arc::new(EmbeddedRegistry),
        );
        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("embedded".into()),
                Some("9".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await
            .expect("init must not require a compute runtime for an embedded provider");

        let environment = repository.environment.lock().unwrap().clone();
        let environment = environment.expect("environment config must be written");
        assert_eq!(environment.database_provider, "embedded");
        assert_eq!(
            environment.database_version, "9",
            "the version must survive the image retag and be read back out of it"
        );

        assert!(
            repository.runtime.lock().unwrap().is_none(),
            "RuntimeConfig must stay absent: its absence is what tells commit, \
             checkout and status there is no instance to manage"
        );
        assert!(
            workspace.exists(),
            "the workspace data directory must be created so the first write lands"
        );
    }

    /// The container path must be unaffected: a provider without a local engine
    /// still refuses to deploy when no compute runtime is available.
    #[tokio::test]
    async fn init_without_compute_still_fails_for_a_container_provider() {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            None,
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        let err = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await
            .expect_err("postgres needs a container runtime");
        assert!(
            matches!(err, InitRepoError::Compute(_)),
            "expected a compute error, got: {err}"
        );
    }

    #[tokio::test]
    async fn a_declaration_below_the_engine_minimum_is_refused() {
        let repository = Arc::new(MockRepository::default());
        let usecase =
            InitRepositoryUseCase::new(repository, None, Arc::new(MockRegistry { probes: &[] }));
        let dir = tempfile::tempdir().unwrap();
        let declare = |mb| ProvisionSpec {
            resources: Some(ComputeResources::try_new(250, mb).unwrap()),
            ..Default::default()
        };
        let run = |spec| {
            usecase.run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                spec,
            )
        };

        let err = run(declare(512))
            .await
            .expect_err("512 MiB is below the floor");
        assert!(
            matches!(
                err,
                InitRepoError::BelowMinimumMemory {
                    declared: 512,
                    minimum: 1024,
                    ..
                }
            ),
            "got: {err}"
        );
        // At the floor the check passes; this mock has no compute, so init stops there.
        let err = run(declare(1024)).await.expect_err("no compute");
        assert!(matches!(err, InitRepoError::Compute(_)), "got: {err}");
    }

    #[tokio::test]
    async fn init_without_database_provider() {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            None,
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                None,
                None,
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;
        assert!(result.is_ok());
    }

    async fn init_against(compute: Arc<MockCompute>) -> Result<(), InitRepoError> {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(compute),
            Arc::new(MockRegistry { probes: &["ready"] }),
        );
        let dir = tempfile::tempdir().unwrap();
        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await
            .map(|_| ())
    }

    /// A started container is not a ready database: a commit straight after init
    /// found Postgres "starting up" when init returned on the container starting.
    #[tokio::test]
    async fn init_returns_only_once_the_database_answers() {
        let compute = Arc::new(MockCompute {
            probe_failures: 3,
            ..Default::default()
        });
        init_against(compute.clone()).await.expect("init");
        assert_eq!(
            compute.probes_run.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "init must probe until the probe succeeds"
        );
    }

    #[tokio::test]
    async fn init_fails_when_the_database_never_answers() {
        let compute = Arc::new(MockCompute {
            probe_failures: u32::MAX,
            ..Default::default()
        });
        let err = init_against(compute)
            .await
            .expect_err("init must not succeed");
        assert!(
            err.to_string()
                .contains("the postgres database never started")
                && err.to_string().contains("startup probe failed"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn init_with_database_provider() {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn a_failed_start_whose_instance_cannot_be_removed_leaves_the_instance_recorded() {
        let repository = Arc::new(MockRepository::default());
        let usecase = InitRepositoryUseCase::new(
            repository.clone(),
            Some(Arc::new(MockCompute {
                start_fails: true,
                remove_fails: true,
                ..Default::default()
            })),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();

        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                ProvisionSpec::default(),
            )
            .await;

        assert!(result.is_err(), "the failed start is still an error");
        let recorded = repository.runtime.lock().unwrap().clone();
        assert_eq!(
            recorded.map(|runtime| runtime.container_name),
            Some("mock".to_string()),
            "the provisioned instance is not recorded"
        );
    }

    #[tokio::test]
    async fn a_volume_seed_is_provisioned_from_the_snapshot_and_rolled_back_when_the_start_fails() {
        for start_fails in [false, true] {
            let repository = Arc::new(MockRepository::default());
            let compute = Arc::new(MockCompute {
                start_fails,
                ..Default::default()
            });
            let usecase = InitRepositoryUseCase::new(
                repository.clone(),
                Some(compute.clone()),
                Arc::new(MockRegistry { probes: &[] }),
            );
            let dir = tempfile::tempdir().unwrap();

            let result = usecase
                .run(
                    dir.path().to_path_buf(),
                    None,
                    Some("postgres".into()),
                    Some("17".into()),
                    None,
                    DatabaseCredentials::default(),
                    None,
                    None,
                    ProvisionSpec {
                        seed: Some(DataSeed::Volume(VolumeSeed {
                            source_instance: "source".into(),
                            snapshot_hash: "abc".into(),
                        })),
                        ..Default::default()
                    },
                )
                .await;

            assert_eq!(result.is_err(), start_fails);
            let recorded = repository.runtime.lock().unwrap().clone();
            assert_eq!(
                recorded.map(|runtime| runtime.container_name),
                Some("mock-seeded".to_string())
            );
            let removed = compute.removed.lock().unwrap().clone();
            assert_eq!(removed.is_empty(), !start_fails, "removed: {removed:?}");
        }
    }

    #[tokio::test]
    async fn a_workspace_that_cannot_be_seeded_leaves_no_repository() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("copy");
        std::fs::create_dir(&target).unwrap();
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );

        let result = usecase
            .run(
                target.clone(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                ProvisionSpec {
                    seed: Some(DataSeed::Workspace(dir.path().join("missing-snapshot"))),
                    ..Default::default()
                },
            )
            .await;

        assert!(result.is_err());
        assert!(!target.join(".gfs").exists());
    }

    #[tokio::test]
    async fn init_threads_the_volume_size_to_provisioned_definition() {
        for declared in [None, Some(20u64 << 30)] {
            let compute = Arc::new(MockCompute::default());
            let usecase = InitRepositoryUseCase::new(
                Arc::new(MockRepository::default()),
                Some(compute.clone()),
                Arc::new(MockRegistry { probes: &[] }),
            );
            let dir = tempfile::tempdir().unwrap();
            usecase
                .run(
                    dir.path().to_path_buf(),
                    None,
                    Some("postgres".into()),
                    Some("17".into()),
                    None,
                    DatabaseCredentials::default(),
                    None,
                    None,
                    ProvisionSpec {
                        volume_bytes: declared,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            assert_eq!(*compute.provisioned_volume_bytes.lock().unwrap(), declared);
        }
    }

    #[tokio::test]
    async fn init_threads_labels_to_provisioned_definition() {
        let compute = Arc::new(MockCompute::default());
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();

        let mut labels = std::collections::BTreeMap::new();
        labels.insert("guepard.org_id".to_string(), "org-1".to_string());
        labels.insert("guepard.database_id".to_string(), "db-9".to_string());

        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                ProvisionSpec {
                    labels: labels.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let provisioned = compute.provisioned_labels.lock().unwrap().clone().unwrap();
        // Caller-supplied labels are threaded through to provision().
        assert_eq!(
            provisioned.get("guepard.org_id").map(String::as_str),
            Some("org-1")
        );
        assert_eq!(
            provisioned.get("guepard.database_id").map(String::as_str),
            Some("db-9")
        );
        // GFS-owned discovery labels are added automatically.
        assert_eq!(
            provisioned.get("gfs.managed").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            provisioned.get("gfs.role").map(String::as_str),
            Some("source")
        );
        assert_eq!(
            provisioned.get("gfs.provider").map(String::as_str),
            Some("postgres")
        );
        assert_eq!(
            provisioned.get("gfs.provider_version").map(String::as_str),
            Some("17")
        );
        assert!(provisioned.contains_key("gfs.repo"));
    }

    #[tokio::test]
    async fn provision_params_apply_from_first_boot_and_are_recorded() {
        let compute = Arc::new(MockCompute::default());
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        crate::repo_utils::repo_layout::init_repo_layout(dir.path(), None).unwrap();

        let params: std::collections::BTreeMap<String, String> =
            [("max_connections".to_string(), "60".to_string())].into();
        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                ProvisionSpec {
                    params,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let args = compute.provisioned_args.lock().unwrap().clone();
        assert!(
            args.windows(2).any(|w| w == ["-c", "max_connections=60"]),
            "first boot must carry the setting: {args:?}"
        );
        assert_eq!(
            GfsConfig::load_compute_params(dir.path())
                .get("max_connections")
                .map(String::as_str),
            Some("60"),
            "a rebuild reads [compute.params], so the setting must be recorded there"
        );
    }

    async fn first_boot_args(provision: ProvisionSpec) -> (Vec<String>, Option<String>) {
        let compute = Arc::new(MockCompute::default());
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        crate::repo_utils::repo_layout::init_repo_layout(dir.path(), None).unwrap();
        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                provision,
            )
            .await
            .unwrap();
        let args = compute.provisioned_args.lock().unwrap().clone();
        let recorded = GfsConfig::load_compute_params(dir.path())
            .get("max_connections")
            .cloned();
        (args, recorded)
    }

    #[tokio::test]
    async fn the_class_sets_the_ceiling_and_an_explicit_param_overrides_it() {
        let small = Some(ComputeResources::try_new(250, 1024).unwrap());

        let (args, recorded) = first_boot_args(ProvisionSpec {
            resources: small,
            ..Default::default()
        })
        .await;
        assert!(
            args.windows(2).any(|w| w == ["-c", "max_connections=32"]),
            "{args:?}"
        );
        assert_eq!(recorded.as_deref(), Some("32"));

        let (args, recorded) = first_boot_args(ProvisionSpec {
            resources: small,
            params: [("max_connections".to_string(), "60".to_string())].into(),
            ..Default::default()
        })
        .await;
        assert!(!args.iter().any(|a| a == "max_connections=32"), "{args:?}");
        assert_eq!(recorded.as_deref(), Some("60"));
    }

    #[tokio::test]
    async fn caller_labels_override_default_role() {
        let compute = Arc::new(MockCompute::default());
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();

        // A clone passes role=clone + remote=<host>; these must win over the
        // default gfs.role=source.
        let mut labels = std::collections::BTreeMap::new();
        labels.insert("gfs.role".to_string(), "clone".to_string());
        labels.insert("gfs.remote".to_string(), "db.example.com:5432".to_string());

        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                ProvisionSpec {
                    labels,
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let provisioned = compute.provisioned_labels.lock().unwrap().clone().unwrap();
        assert_eq!(
            provisioned.get("gfs.role").map(String::as_str),
            Some("clone")
        );
        assert_eq!(
            provisioned.get("gfs.remote").map(String::as_str),
            Some("db.example.com:5432")
        );
        assert_eq!(
            provisioned.get("gfs.managed").map(String::as_str),
            Some("true")
        );
    }

    #[tokio::test]
    async fn init_database_version_required() {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                None,
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;
        assert!(matches!(
            result,
            Err(InitRepoError::DatabaseVersionRequired)
        ));
    }

    #[tokio::test]
    async fn init_unknown_database_provider() {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(MockRepository::default()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("mysql".into()),
                Some("8".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;
        assert!(matches!(
            result,
            Err(InitRepoError::UnknownDatabaseProvider(_))
        ));
    }

    async fn init_postgres_17(
        usecase: &InitRepositoryUseCase<MockRegistry>,
        path: &std::path::Path,
    ) -> Result<(), InitRepoError> {
        usecase
            .run(
                path.to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await
    }

    #[tokio::test]
    async fn a_failed_init_leaves_no_repository_behind_so_the_retry_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let failing = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute {
                start_fails: true,
                ..Default::default()
            })),
            Arc::new(MockRegistry { probes: &[] }),
        );

        init_postgres_17(&failing, dir.path())
            .await
            .expect_err("the start fails");

        assert!(
            !dir.path().join(".gfs").exists(),
            "the half-made repository must be rolled back"
        );
        let retry = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );
        init_postgres_17(&retry, dir.path())
            .await
            .expect("the retry must not find a repository already initialized");
    }

    #[tokio::test]
    async fn a_failed_init_removes_the_instance_it_provisioned() {
        let dir = tempfile::tempdir().unwrap();
        let compute = Arc::new(MockCompute {
            start_fails: true,
            ..Default::default()
        });
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );

        init_postgres_17(&usecase, dir.path())
            .await
            .expect_err("the start fails");

        assert_eq!(*compute.removed.lock().unwrap(), ["mock"]);
    }

    #[tokio::test]
    async fn a_database_still_starting_is_kept_with_its_repository() {
        let dir = tempfile::tempdir().unwrap();
        let compute = Arc::new(MockCompute {
            still_starting: true,
            ..Default::default()
        });
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );

        let error = init_postgres_17(&usecase, dir.path())
            .await
            .expect_err("the database is not ready");

        assert!(compute.removed.lock().unwrap().is_empty());
        assert!(dir.path().join(".gfs").exists());
        assert!(error.to_string().contains("gfs status"), "{error}");
        assert_eq!(
            GfsConfig::load(dir.path()).unwrap().mount_point.as_deref(),
            Some("mock-data"),
            "commits made once the database is up need its data volume"
        );
    }

    #[tokio::test]
    async fn a_clone_still_starting_is_removed_because_its_data_was_never_copied() {
        let dir = tempfile::tempdir().unwrap();
        let compute = Arc::new(MockCompute {
            still_starting: true,
            ..Default::default()
        });
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let provision = ProvisionSpec {
            labels: [("gfs.role".to_string(), "clone".to_string())].into(),
            ..Default::default()
        };

        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                provision,
            )
            .await
            .expect_err("the database is not ready");

        assert_eq!(*compute.removed.lock().unwrap(), ["mock"]);
        assert!(!dir.path().join(".gfs").exists());
    }

    async fn init_from_file(
        repo: &std::path::Path,
        source: &std::path::Path,
        compute: Arc<MockCompute>,
    ) -> std::result::Result<(), InitRepoError> {
        init_instance_from_file(repo, source, compute, None).await
    }

    async fn init_instance_from_file(
        repo: &std::path::Path,
        source: &std::path::Path,
        compute: Arc<MockCompute>,
        instance_name: Option<String>,
    ) -> std::result::Result<(), InitRepoError> {
        InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(compute),
            Arc::new(MockRegistry { probes: &[] }),
        )
        .run(
            repo.to_path_buf(),
            None,
            Some("postgres".into()),
            Some("17".into()),
            None,
            DatabaseCredentials::default(),
            None,
            None,
            ProvisionSpec {
                seed: Some(DataSeed::File(source.to_path_buf())),
                instance_name,
                ..Default::default()
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_database_file_is_copied_into_the_workspace_and_left_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mine.test");
        std::fs::write(&source, "MAGIC data").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let compute = Arc::new(MockCompute {
            exec_stdout: Some(String::new()),
            ..Default::default()
        });

        init_from_file(&repo, &source, compute).await.unwrap();

        let workspace = repo_layout::get_workspace_data_dir_for_head(&repo).unwrap();
        let copy = std::fs::read_to_string(workspace.join("db.test")).unwrap();
        assert_eq!(copy, "MAGIC data");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "MAGIC data");
    }

    #[tokio::test]
    async fn a_file_of_another_kind_is_refused_before_anything_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("notes.txt");
        std::fs::write(&source, "just some text").unwrap();
        let compute = Arc::new(MockCompute::default());

        let refused = init_from_file(dir.path(), &source, compute.clone())
            .await
            .unwrap_err();

        assert!(refused.to_string().contains("not a TestDB database"));
        assert!(compute.provisioned_labels.lock().unwrap().is_none());
        assert!(!dir.path().join(".gfs").exists());
    }

    #[tokio::test]
    async fn a_database_that_never_loaded_the_copied_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mine.test");
        std::fs::write(&source, "MAGIC data").unwrap();

        for compute in [
            MockCompute {
                still_starting: true,
                ..Default::default()
            },
            MockCompute::default(),
        ] {
            let compute = Arc::new(compute);
            init_from_file(dir.path(), &source, compute.clone())
                .await
                .unwrap_err();

            assert_eq!(*compute.removed.lock().unwrap(), ["mock"]);
            assert!(!dir.path().join(".gfs").exists());
            assert_eq!(std::fs::read_to_string(&source).unwrap(), "MAGIC data");
        }
    }

    #[tokio::test]
    async fn a_file_never_replaces_the_database_of_an_instance_that_already_existed() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mine.test");
        std::fs::write(&source, "MAGIC data").unwrap();
        let compute = Arc::new(MockCompute::default());

        let refused =
            init_instance_from_file(dir.path(), &source, compute.clone(), Some("mock".into()))
                .await
                .unwrap_err();

        assert!(
            refused.to_string().contains("may already exist"),
            "{refused}"
        );
        assert!(compute.provisioned_labels.lock().unwrap().is_none());
        assert!(compute.removed.lock().unwrap().is_empty());
        assert!(!dir.path().join(".gfs").exists());
    }

    #[tokio::test]
    async fn a_failed_init_never_removes_an_instance_that_already_existed() {
        let dir = tempfile::tempdir().unwrap();
        let compute = Arc::new(MockCompute {
            start_fails: true,
            ..Default::default()
        });
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(compute.clone()),
            Arc::new(MockRegistry { probes: &[] }),
        );

        usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                Some("17".into()),
                None,
                DatabaseCredentials::default(),
                None,
                None,
                ProvisionSpec {
                    instance_name: Some("mock".into()),
                    ..Default::default()
                },
            )
            .await
            .expect_err("the start fails");

        assert!(compute.removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_instance_that_cannot_be_removed_keeps_the_repository_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute {
                start_fails: true,
                remove_fails: true,
                ..Default::default()
            })),
            Arc::new(MockRegistry { probes: &[] }),
        );

        let error = init_postgres_17(&usecase, dir.path())
            .await
            .expect_err("the start fails");

        assert!(dir.path().join(".gfs").exists());
        assert!(error.to_string().contains("gfs destroy"), "{error}");
    }

    #[tokio::test]
    async fn a_missing_version_is_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );

        let result = usecase
            .run(
                dir.path().to_path_buf(),
                None,
                Some("postgres".into()),
                None,
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;

        assert!(
            matches!(result, Err(InitRepoError::DatabaseVersionRequired)),
            "{result:?}"
        );
        assert!(!dir.path().join(".gfs").exists());
    }

    #[tokio::test]
    async fn a_second_init_that_fails_never_removes_the_existing_repository() {
        let dir = tempfile::tempdir().unwrap();
        let working = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );
        init_postgres_17(&working, dir.path()).await.unwrap();
        let failing = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute {
                start_fails: true,
                ..Default::default()
            })),
            Arc::new(MockRegistry { probes: &[] }),
        );

        init_postgres_17(&failing, dir.path())
            .await
            .expect_err("the repository is already initialized");

        assert!(dir.path().join(".gfs/config.toml").exists());
    }

    #[tokio::test]
    async fn init_fails_when_repository_already_initialized() {
        let usecase = InitRepositoryUseCase::new(
            Arc::new(GfsRepository::new()),
            Some(Arc::new(MockCompute::default())),
            Arc::new(MockRegistry { probes: &[] }),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();

        // First init succeeds
        let first = usecase
            .run(
                path.clone(),
                None,
                None,
                None,
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;
        assert!(first.is_ok(), "first init should succeed: {:?}", first);

        // Second init fails with AlreadyInitialized
        let second = usecase
            .run(
                path,
                None,
                None,
                None,
                None,
                DatabaseCredentials::default(),
                None,
                None,
                Default::default(),
            )
            .await;
        assert!(
            matches!(
                second,
                Err(InitRepoError::Repository(
                    RepositoryError::AlreadyInitialized(_)
                ))
            ),
            "second init should fail with AlreadyInitialized: {:?}",
            second
        );
    }

    struct PasswordlessProvider;

    impl DatabaseProvider for PasswordlessProvider {
        fn name(&self) -> &str {
            "passwordless"
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("passwordless://localhost".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["1".into()]
        }
        fn supported_features(&self) -> Vec<SupportedFeature> {
            vec![]
        }
        fn query_client_command(
            &self,
            _: &ConnectionParams,
            _: Option<&str>,
        ) -> std::result::Result<std::process::Command, ProviderError> {
            Ok(std::process::Command::new("true"))
        }
        fn container(&self) -> Option<&dyn ContainerProvider> {
            Some(self)
        }
    }

    impl ContainerProvider for PasswordlessProvider {
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                env: vec![
                    crate::ports::compute::EnvVar {
                        name: "ENGINE_ROOT_USERNAME".into(),
                        default: Some("root".into()),
                    },
                    crate::ports::compute::EnvVar {
                        name: "ENGINE_ROOT_PASSWORD".into(),
                        default: None,
                    },
                ],
                image: "engine:1".into(),
                ..MockProvider { probes: &[] }.definition()
            }
        }
        fn default_port(&self) -> u16 {
            7000
        }
        fn default_args(&self) -> Vec<DatabaseProviderArg> {
            vec![]
        }
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
    }

    struct PasswordlessRegistry;

    impl DatabaseProviderRegistry for PasswordlessRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            match name {
                "passwordless" => Some(Arc::new(PasswordlessProvider)),
                "postgres" => Some(Arc::new(MockProvider { probes: &[] })),
                _ => None,
            }
        }
        fn list(&self) -> Vec<String> {
            vec!["passwordless".into(), "postgres".into()]
        }
        fn unregister(&self, _: &str) -> Option<Arc<dyn DatabaseProvider>> {
            None
        }
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLogs {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    // With a single registered dispatcher, tracing computes a callsite's interest from the default
    // of whichever thread hits it first: a concurrent test with no subscriber caches "never".
    fn keep_every_callsite_enabled_across_threads() {
        static GLOBAL_REGISTRY: std::sync::Once = std::sync::Once::new();
        GLOBAL_REGISTRY.call_once(|| {
            let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());
        });
    }

    fn prepared_repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("workspace/data")).unwrap();
        std::fs::create_dir_all(dir.path().join(".gfs")).unwrap();
        dir
    }

    fn configured_repository() -> tempfile::TempDir {
        let dir = prepared_repository();
        GfsConfig {
            mount_point: None,
            version: "1".into(),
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
        dir
    }

    async fn init_with(
        provider: &str,
        version: &str,
        credentials: DatabaseCredentials,
    ) -> (tempfile::TempDir, Arc<MockCompute>) {
        let dir = prepared_repository();
        let compute = init_in(dir.path(), provider, version, credentials, None).await;
        (dir, compute)
    }

    async fn init_in(
        repo: &std::path::Path,
        provider: &str,
        version: &str,
        credentials: DatabaseCredentials,
        image: Option<&str>,
    ) -> Arc<MockCompute> {
        let (compute, initialized) = provision_in(
            repo,
            provider,
            version,
            credentials,
            image,
            Default::default(),
        )
        .await;
        initialized.expect("init succeeds");
        compute
    }

    async fn provision_in(
        repo: &std::path::Path,
        provider: &str,
        version: &str,
        credentials: DatabaseCredentials,
        image: Option<&str>,
        provision: ProvisionSpec,
    ) -> (Arc<MockCompute>, std::result::Result<(), InitRepoError>) {
        let repository = Arc::new(MockRepository {
            data_dir: Some(repo.join("workspace/data")),
            ..Default::default()
        });
        let compute = Arc::new(MockCompute::default());
        let usecase = InitRepositoryUseCase::new(
            repository,
            Some(compute.clone() as Arc<dyn Compute>),
            Arc::new(PasswordlessRegistry),
        );
        let initialized = usecase
            .run(
                repo.to_path_buf(),
                None,
                Some(provider.into()),
                Some(version.into()),
                None,
                credentials,
                None,
                image.map(str::to_string),
                provision,
            )
            .await;
        (compute, initialized)
    }

    fn provisioned_value(compute: &MockCompute, name: &str) -> Option<String> {
        compute
            .provisioned_env
            .lock()
            .unwrap()
            .iter()
            .find(|variable| variable.name == name)
            .and_then(|variable| variable.default.clone())
    }

    #[tokio::test]
    async fn a_provider_without_a_default_password_gets_a_generated_one_that_survives_recreation() {
        let (dir, compute) = init_with("passwordless", "1", DatabaseCredentials::default()).await;

        let password = provisioned_value(&compute, "ENGINE_ROOT_PASSWORD")
            .expect("the password variable is set");
        assert_eq!(password.len(), 32);
        assert!(password.chars().all(|c| c.is_ascii_hexdigit()));
        let persisted = crate::model::config::RepoCredentials::load(dir.path());
        assert_eq!(persisted.password.as_deref(), Some(password.as_str()));
    }

    #[tokio::test]
    async fn two_repositories_never_share_a_generated_password() {
        let (_first_dir, first) =
            init_with("passwordless", "1", DatabaseCredentials::default()).await;
        let (_second_dir, second) =
            init_with("passwordless", "1", DatabaseCredentials::default()).await;

        assert_ne!(
            provisioned_value(&first, "ENGINE_ROOT_PASSWORD"),
            provisioned_value(&second, "ENGINE_ROOT_PASSWORD")
        );
    }

    #[tokio::test]
    async fn a_password_the_caller_gives_is_used_instead_of_a_generated_one() {
        let credentials = DatabaseCredentials {
            password: Some("chosen-by-caller".into()),
            ..Default::default()
        };

        let (_dir, compute) = init_with("passwordless", "1", credentials).await;

        assert_eq!(
            provisioned_value(&compute, "ENGINE_ROOT_PASSWORD").as_deref(),
            Some("chosen-by-caller")
        );
    }

    #[tokio::test]
    async fn a_provider_that_declares_no_password_variable_gets_none() {
        let (dir, compute) = init_with("postgres", "17", DatabaseCredentials::default()).await;

        assert!(compute.provisioned_env.lock().unwrap().is_empty());
        assert!(
            crate::model::config::RepoCredentials::load(dir.path())
                .password
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_image_the_caller_gives_is_recorded_for_every_later_rebuild() {
        let mirrored = "ghcr.io/guepard-corp/engine:1@sha256:41e8195b2791692695e1dc9bd21cd51d0a3af05fff8ace9304a5c1acf94f1ae1";

        let dir = configured_repository();

        let compute = init_in(
            dir.path(),
            "passwordless",
            "1",
            DatabaseCredentials::default(),
            Some(mirrored),
        )
        .await;

        let config = GfsConfig::load(dir.path()).unwrap();
        assert_eq!(config.compute_image().as_deref(), Some(mirrored));
        let labels = compute.provisioned_labels.lock().unwrap().clone().unwrap();
        assert_eq!(
            labels.get("gfs.provider_version").map(String::as_str),
            Some("1")
        );
    }

    fn tls_extension() -> crate::ports::instance_extension::InstanceExtension {
        use crate::ports::instance_extension::{InstanceExtension, SecretFile, SecretMount};
        InstanceExtension {
            secret: SecretMount {
                volume_name: "guepard-replica-tls".into(),
                secret_name: "guepard-replica-tls-0123".into(),
                mount_path: "/etc/guepard-replica-tls".into(),
                files: vec![SecretFile {
                    key: "tls.crt".into(),
                    mode: 0o444,
                }],
                env: Default::default(),
            },
            init_step: None,
        }
    }

    #[tokio::test]
    async fn an_extension_and_a_chosen_name_reach_the_first_provision_and_the_extension_is_recorded()
     {
        let dir = configured_repository();

        let (compute, initialized) = provision_in(
            dir.path(),
            "passwordless",
            "1",
            DatabaseCredentials::default(),
            None,
            ProvisionSpec {
                instance_name: Some("gfs-pg-chosen".into()),
                extension: Some(tls_extension()),
                ..Default::default()
            },
        )
        .await;

        initialized.unwrap();
        let profile = compute.provisioned_profile.lock().unwrap().clone().unwrap();
        assert_eq!(profile.instance_name.as_deref(), Some("gfs-pg-chosen"));
        assert_eq!(profile.extension, Some(tls_extension()));
        assert_eq!(
            GfsConfig::load(dir.path()).unwrap().compute_extension(),
            Some(tls_extension())
        );
    }

    #[tokio::test]
    async fn an_invalid_extension_provisions_nothing() {
        let dir = configured_repository();
        let mut reaching_data = tls_extension();
        reaching_data.secret.mount_path = "/".into();

        let (compute, initialized) = provision_in(
            dir.path(),
            "passwordless",
            "1",
            DatabaseCredentials::default(),
            None,
            ProvisionSpec {
                extension: Some(reaching_data),
                ..Default::default()
            },
        )
        .await;

        assert!(initialized.is_err());
        assert!(compute.provisioned_profile.lock().unwrap().is_none());
        assert_eq!(
            GfsConfig::load(dir.path()).unwrap().compute_extension(),
            None
        );
    }

    #[tokio::test]
    async fn the_provider_image_is_not_recorded_so_a_version_change_still_applies() {
        let dir = configured_repository();

        init_in(
            dir.path(),
            "passwordless",
            "1",
            DatabaseCredentials::default(),
            None,
        )
        .await;

        assert_eq!(GfsConfig::load(dir.path()).unwrap().compute_image(), None);
    }

    #[tokio::test]
    async fn the_generated_password_never_reaches_the_logs() {
        keep_every_callsite_enabled_across_threads();
        let logs = CapturedLogs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let (_dir, compute) = init_with("passwordless", "1", DatabaseCredentials::default()).await;

        let password = provisioned_value(&compute, "ENGINE_ROOT_PASSWORD").unwrap();
        let text = logs.text();
        assert!(!text.is_empty(), "the init path logs something");
        assert!(!text.contains(&password));
    }
}
