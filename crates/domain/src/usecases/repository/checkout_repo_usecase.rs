//! Use case for switching the active branch or commit (checkout).
//!
//! Orchestrates [`Repository`], [`Compute`], and [`DatabaseProviderRegistry`]:
//! stops the repo's compute instance (if any), runs checkout, then starts or
//! recreates the instance with a mount on the new branch/commit data dir.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;

use super::startup_probes::wait_until_healthy;
use crate::model::config::RuntimeConfig;
use crate::ports::compute::{
    Compute, ComputeDefinition, ComputeError, InstanceId, InstanceState, RuntimeDescriptor,
};
use crate::ports::database_provider::{
    ConnectionParams, DatabaseProviderRegistry, ProviderError, SnapshotGuard,
};
use crate::ports::repository::{Repository, RepositoryError};
use crate::repo_utils::repo_layout;
use crate::repo_utils::repo_lock::{LockError, RepoLock};
#[cfg(unix)]
use crate::utils::current_user;
use crate::utils::data_dir;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum CheckoutRepoError {
    #[error("{0}")]
    Repository(#[from] RepositoryError),

    #[error("compute: {0}")]
    Compute(#[from] ComputeError),

    #[error(
        "the workspace has uncommitted changes that checkout would overwrite ({0}). \
         Commit them first, or pass --force to discard them"
    )]
    WorkspaceDirty(String),

    /// The commit records a file list, but it cannot be read, so whether the
    /// workspace holds uncommitted work is unknown. Not reported as clean.
    #[error(
        "cannot tell whether the workspace has uncommitted changes: {0}. \
         Pass --force to check out anyway, discarding anything uncommitted"
    )]
    WorkspaceUnverifiable(String),

    #[error("{0}")]
    Busy(String),

    #[error(
        "port {0} is already in use, so the database was left as it is. Free the port, or choose \
         another one with `gfs compute config db.port <port>`"
    )]
    PortInUse(u16),

    #[error(
        "the workspace '{0}' holds no data, so a rebuilt instance would start as a new, \
         empty database. Restore a commit into it with `gfs checkout --force <branch>`"
    )]
    WorkspaceEmpty(String),
}

/// How long a checkout waits for a running commit before giving up.
///
/// Long enough for a snapshot of a realistic database, short enough that a
/// daemon is not parked indefinitely by a commit that has wedged.
pub const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

// ---------------------------------------------------------------------------
// Use case
// ---------------------------------------------------------------------------

/// Run the provider's snapshot preparation in the repository's database, if
/// it is running, ignoring failure.
///
/// Used before the database is stopped, as well as before a comparison: what
/// the preparation writes into the data directory (MySQL's catalog record) is
/// what a later checkout needs to compare that workspace once its server has
/// started again.
pub async fn prepare_running_database<R: DatabaseProviderRegistry + ?Sized>(
    compute: &dyn Compute,
    registry: &R,
    path: &Path,
) {
    let Ok(Some(environment)) = repo_layout::get_environment_config(path) else {
        return;
    };
    let Ok(Some(runtime)) = repo_layout::get_runtime_config(path) else {
        return;
    };
    let Some(provider) = registry.get(&environment.database_provider) else {
        return;
    };
    let Ok(container) = provider.require_container() else {
        return;
    };
    let instance_id = InstanceId(runtime.container_name.clone());
    if !matches!(
        compute.status(&instance_id).await,
        Ok(status) if status.state == InstanceState::Running
    ) {
        return;
    }
    let Ok(conn_info) = compute
        .get_task_connection_info(&instance_id, container.default_port())
        .await
    else {
        return;
    };
    let params = ConnectionParams {
        host: conn_info.host,
        port: conn_info.port,
        env: conn_info.env,
    };
    if let Ok(commands) = container.prepare_for_snapshot(&params)
        && let Err(e) = compute.prepare_for_snapshot(&instance_id, &commands).await
    {
        tracing::debug!(
            error = %e,
            "could not prepare the database; its data directory is used as it stands"
        );
    }
}

/// Use case for checking out a branch or commit.
///
/// When the repo has a compute container configured, stops it before checkout
/// and starts (or recreates with the new workspace mount) after checkout.
/// Resolves the revision, runs checkout, and returns the full commit hash.
pub struct CheckoutRepoUseCase<R: DatabaseProviderRegistry> {
    repository: Arc<dyn Repository>,
    compute: Arc<dyn Compute>,
    registry: Arc<R>,
    /// Discard uncommitted work instead of refusing. Off by default.
    force: bool,
}

impl<R: DatabaseProviderRegistry> CheckoutRepoUseCase<R> {
    pub fn new(
        repository: Arc<dyn Repository>,
        compute: Arc<dyn Compute>,
        registry: Arc<R>,
    ) -> Self {
        Self {
            repository,
            compute,
            registry,
            force: false,
        }
    }

    /// Overwrite a workspace that has uncommitted changes rather than refusing.
    ///
    /// A builder rather than a `run` parameter on purpose: `run`'s signature is
    /// part of this crate's public surface and the data-plane calls it directly,
    /// so adding an argument would break a caller that has no opinion about
    /// forcing.
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }

    /// The uncommitted changes this checkout would overwrite, as a short
    /// description.
    ///
    /// Asks about the TARGET workspace, not the one being left, because that is
    /// the directory the restore rebuilds. Getting this backwards is a live
    /// hazard rather than a nicety: checking the workspace you leave both
    /// refuses switches that would overwrite nothing — each branch has its own
    /// directory, so leaving a dirty branch destroys nothing — and, worse, lets
    /// you walk away from dirty work on one branch and come back to it from a
    /// clean one, at which point the restore deletes it with no refusal at all.
    ///
    /// The baseline is the file list recorded on the commit being checked out,
    /// which is the right one for that directory: committing on a branch
    /// snapshots its workspace, so the two agree immediately afterwards and
    /// everything written since is uncommitted.
    ///
    /// `None` whenever the question cannot be answered — an unresolvable
    /// revision (a branch about to be created), no commits yet, or a commit
    /// that predates file lists. Checkout then proceeds and reports its own
    /// error, rather than refusing on a fact this does not have.
    ///
    /// A commit that does record a file list which then cannot be read is
    /// different: the list is damaged, and proceeding would overwrite whatever
    /// the workspace holds unchecked. That refuses, as `WorkspaceUnverifiable`.
    async fn uncommitted_changes(
        &self,
        path: &Path,
        revision: &str,
    ) -> std::result::Result<Option<String>, CheckoutRepoError> {
        let Ok((commit_hash, workspace)) = repo_layout::checkout_target(path, revision) else {
            return Ok(None);
        };
        if commit_hash == "0" {
            return Ok(None);
        }
        let Ok(commit) = repo_layout::get_commit_from_hash(path, &commit_hash) else {
            return Ok(None);
        };
        let baseline = match repo_layout::get_file_entries_for_commit(path, &commit) {
            Ok(Some(baseline)) => baseline,
            Ok(None) => return Ok(None),
            // A recorded list that cannot be read is no evidence of "clean";
            // refuse unless there is no workspace that could hold any work.
            Err(_) if matches!(workspace.try_exists(), Ok(false)) => return Ok(None),
            Err(e) => {
                return Err(CheckoutRepoError::WorkspaceUnverifiable(format!(
                    "the file list of commit {} cannot be read ({e})",
                    repo_layout::format_commit_hash(&commit_hash, false)
                )));
            }
        };
        // The provider says which files it maintains for itself; an unknown or
        // absent one yields nothing, which keeps the conservative behaviour.
        let provider = match repo_layout::get_environment_config(path) {
            Ok(Some(env)) => self.registry.get(&env.database_provider),
            _ => None,
        };
        let engine_owned: Vec<&str> = provider
            .as_ref()
            .map(|provider| provider.engine_owned_paths().to_vec())
            .unwrap_or_default();

        let mut changed = repo_layout::workspace_changes(&workspace, &baseline, &engine_owned)
            .map_err(|e| CheckoutRepoError::Repository(RepositoryError::Internal(e.to_string())))?;
        // A file can differ from its commit with nobody having written to the
        // database: PostgreSQL marks a row's inserting transaction as committed
        // the first time it reads the row, and writes that page back later. A
        // SELECT after a commit was enough to make the next checkout refuse.
        // The provider compares such a file against the commit's own copy.
        if let Some(provider) = &provider
            && let Ok(snapshot) = repo_layout::stored_snapshot_path(path, &commit.snapshot_hash)
        {
            changed.retain(|file| {
                !provider.holds_same_data(file, &snapshot.join(file), &workspace.join(file))
            });
        }
        if changed.is_empty() {
            return Ok(None);
        }
        let shown: Vec<&str> = changed.iter().take(3).map(String::as_str).collect();
        Ok(Some(if changed.len() > shown.len() {
            format!(
                "{} and {} more",
                shown.join(", "),
                changed.len() - shown.len()
            )
        } else {
            shown.join(", ")
        }))
    }

    /// Ask the engine to write its committed work to disk, ignoring failure.
    ///
    /// See the call site for why this precedes the dirty comparison and why it
    /// does not fail the checkout.
    async fn flush_before_comparing(&self, path: &Path) {
        prepare_running_database(self.compute.as_ref(), self.registry.as_ref(), path).await;
    }

    /// Check out `revision` (branch name or full 64-char commit hash) at `path`.
    /// When `create_branch` is `Some(name)`, creates a new branch at `revision`
    /// (or current HEAD if `revision` is empty) then checks out that branch.
    /// Returns the full commit hash on success for display (e.g. short hash).
    pub async fn run(
        &self,
        path: PathBuf,
        revision: String,
        create_branch: Option<String>,
    ) -> std::result::Result<String, CheckoutRepoError> {
        // Refuse before anything is touched. Checkout restores the workspace
        // from a snapshot, so work that was never committed is overwritten and
        // unrecoverable. Neither silent option is acceptable: discarding loses
        // data the user cannot get back, and preserving it across a switch
        // leaves state that no command in GFS displays.
        let revision = revision.trim().to_string();

        // Serialised against commit. A commit reads HEAD's commit as its parent
        // BEFORE the snapshot and reads HEAD's branch AFTER it, so a checkout
        // landing in between makes the commit advance the branch it moved TO,
        // with a parent from the branch it moved FROM — and that branch's
        // previous tip becomes unreachable from any ref. Reproduced four times
        // out of four; see repo_utils::repo_lock.
        //
        // Waits rather than fails: the commit is the long operation, and a user
        // switching branches during one wants the switch, not an error.
        //
        // Held first so the dirty-workspace check below reads a repo that no
        // concurrent commit can be mutating; the guard drops on any early
        // return, releasing the lock.
        // Flush once, before the comparison below, so that work the engine has
        // committed but not yet written back to its data files is on disk where
        // the comparison can see it. The write-ahead log is on the ignore list,
        // so a comparison made without flushing would miss a committed row that
        // lives only there.
        //
        // Once, and not from inside the comparison, because a checkpoint writes
        // the control file and catalog pages itself: a second one reports its own
        // writes as the user's. That is how a workspace found clean came back
        // dirty a moment later.
        //
        // Best effort: a stopped database has already flushed on shutdown, and
        // one that cannot be reached is not writing either.
        //
        // Also when nothing is compared (a new branch, --force): the database
        // is stopped below, and the preparation is also what lets a later
        // checkout compare the workspace left here. MySQL records its catalog
        // in it, without which that workspace reads as changed once its
        // server has started.
        self.flush_before_comparing(&path).await;

        let _repo_lock = RepoLock::acquire_waiting(&path, LOCK_WAIT).map_err(|e| match e {
            // "another operation", not "a commit": a second checkout holds this
            // same lock, so the blocker is not always a commit.
            LockError::Busy(_) => CheckoutRepoError::Busy(format!(
                "another operation has held this repository's lock for over {} seconds; \
                 starting a checkout now could interleave with it and lose a commit, so it \
                 is not started. Retry once that operation finishes",
                LOCK_WAIT.as_secs()
            )),
            LockError::Io(e) => CheckoutRepoError::Repository(RepositoryError::Io(e)),
        })?;

        // Refuse before anything is touched. The restore rebuilds the target
        // workspace, so work that was never committed THERE is overwritten and
        // unrecoverable. Neither silent option is acceptable: discarding loses
        // data the user cannot get back, and keeping a stale directory means
        // `Switched to X` does not give you X.
        //
        // Skipped when a branch is being created, since its workspace does not
        // exist yet and there is nothing to lose.
        if !self.force
            && create_branch.is_none()
            && let Some(changed) = self.uncommitted_changes(&path, &revision).await?
        {
            return Err(CheckoutRepoError::WorkspaceDirty(changed));
        }

        // Validate the target ref BEFORE stopping compute — a bad revision must
        // not leave the database offline (mirrors the k8s checkout path).
        match &create_branch {
            Some(branch_name) if branch_name.trim().is_empty() => {
                return Err(CheckoutRepoError::Repository(
                    RepositoryError::RevisionNotFound("(empty branch name)".to_string()),
                ));
            }
            Some(branch_name) => {
                // Here as well as in `create_branch`, because that runs after the
                // compute is stopped: refused only there, a bad name would leave
                // the database offline.
                crate::repo_utils::branch_name::validate_branch_name(branch_name.trim()).map_err(
                    |e| {
                        CheckoutRepoError::Repository(RepositoryError::InvalidBranchName(
                            e.to_string(),
                        ))
                    },
                )?;
                let start_rev = if revision.is_empty() {
                    "HEAD"
                } else {
                    revision.as_str()
                };
                if self.repository.rev_parse(&path, start_rev).await? == "0" {
                    return Err(CheckoutRepoError::Repository(RepositoryError::Internal(
                        "cannot create branch: start revision has no commits".to_string(),
                    )));
                }
            }
            None => {
                if revision.is_empty() {
                    return Err(CheckoutRepoError::Repository(
                        RepositoryError::RevisionNotFound("(empty)".to_string()),
                    ));
                }
                self.repository.rev_parse(&path, &revision).await?;
            }
        }

        let container_id = self
            .repository
            .get_runtime_config(&path)
            .await
            .ok()
            .flatten()
            .and_then(|r| {
                let name = r.container_name.trim();
                if name.is_empty() {
                    None
                } else {
                    Some(InstanceId(name.to_string()))
                }
            });

        if let Some(ref id) = container_id {
            match self.compute.stop(id).await {
                Ok(_) | Err(ComputeError::NotFound(_)) => {}
                Err(e) => return Err(CheckoutRepoError::Compute(e)),
            }
        }

        // A container-backed database is stopped just above, before the
        // workspace changes underneath it. GFS cannot stop an embedded one —
        // the writer is the user's own application — so the most it can do is
        // refuse to move the workspace out from under a live writer, and hold
        // the database still while the restore happens. Without this, checkout
        // silently redirected GFS to a new directory while the application kept
        // writing the abandoned one, and the next commit recorded an empty
        // database as a success.
        let _local_guard = self.quiesce_embedded(&path).await?;

        let commit_hash = self.do_checkout(&path, &revision, create_branch).await?;

        if let Some(ref id) = container_id {
            self.ensure_compute_started_after_checkout(&path, id)
                .await?;
        }

        Ok(commit_hash)
    }

    /// Put the repository's database instance back on its current workspace:
    /// started if it still exists, rebuilt from the recorded configuration if it
    /// was lost. The data is used as it stands; nothing is restored.
    pub async fn reprovision(
        &self,
        path: &Path,
    ) -> std::result::Result<InstanceId, CheckoutRepoError> {
        let _repo_lock = lock_for_rebuild(path)?;
        let lost = self.recorded_instance(path).await?;

        // The engine would initialise an empty directory as a new, blank database.
        let workspace = self.repository.get_active_workspace_data_dir(path).await?;
        let has_data = std::fs::read_dir(&workspace).is_ok_and(|mut dir| dir.next().is_some());
        if !has_data {
            return Err(CheckoutRepoError::WorkspaceEmpty(
                workspace.display().to_string(),
            ));
        }

        self.ensure_compute_started_after_checkout(path, &lost)
            .await?;
        self.recorded_instance(path).await
    }

    pub async fn rebuild_on_recorded_port(
        &self,
        path: &Path,
    ) -> std::result::Result<Option<InstanceId>, CheckoutRepoError> {
        if self.port_to_apply(path).await?.is_none() {
            return Ok(None);
        }
        prepare_running_database(self.compute.as_ref(), self.registry.as_ref(), path).await;
        let _repo_lock = lock_for_rebuild(path)?;
        let Some(port) = self.port_to_apply(path).await? else {
            return Ok(None);
        };
        refuse_port_in_use(port)?;
        let outdated = self.recorded_instance(path).await?;
        self.compute.stop(&outdated).await?;
        self.compute.remove_instance(&outdated).await?;
        self.ensure_compute_started_after_checkout(path, &outdated)
            .await?;
        self.recorded_instance(path).await.map(Some)
    }

    async fn port_to_apply(
        &self,
        path: &Path,
    ) -> std::result::Result<Option<u16>, CheckoutRepoError> {
        let Some(environment) = self.repository.get_environment_config(path).await? else {
            return Ok(None);
        };
        let Some(port) = environment.database_port else {
            return Ok(None);
        };
        let Some(provider) = self.registry.get(&environment.database_provider) else {
            return Ok(None);
        };
        let Ok(container) = provider.require_container() else {
            return Ok(None);
        };
        let instance = self.recorded_instance(path).await?;
        let applied = self
            .compute
            .is_published_on(&instance, container.default_port(), port)
            .await?;
        Ok((!applied).then_some(port))
    }

    async fn recorded_instance(
        &self,
        path: &Path,
    ) -> std::result::Result<InstanceId, CheckoutRepoError> {
        self.repository
            .get_runtime_config(path)
            .await?
            .map(|runtime| runtime.container_name.trim().to_string())
            .filter(|name| !name.is_empty())
            .map(InstanceId)
            .ok_or_else(|| {
                CheckoutRepoError::Compute(ComputeError::NotAvailable(
                    "this repository records no database instance".into(),
                ))
            })
    }

    /// Hold an embedded database still across a checkout, or refuse.
    ///
    /// Only genuine contention is refused. A database that cannot be opened at
    /// all is not a reason to block a checkout — restoring a snapshot over it is
    /// a reasonable way to recover from exactly that.
    async fn quiesce_embedded(
        &self,
        path: &Path,
    ) -> Result<Option<Box<dyn SnapshotGuard>>, CheckoutRepoError> {
        let Ok(Some(environment)) = self.repository.get_environment_config(path).await else {
            return Ok(None);
        };
        let Some(provider) = self.registry.get(&environment.database_provider) else {
            return Ok(None);
        };
        let Some(engine) = provider.local_engine() else {
            return Ok(None);
        };
        let Ok(params) = repo_layout::local_connection_params(path) else {
            return Ok(None);
        };

        match engine.prepare_for_snapshot(&params) {
            Ok(guard) => Ok(guard),
            Err(ProviderError::Busy(e)) => Err(CheckoutRepoError::Repository(
                RepositoryError::Internal(format!(
                    "{e}. Refusing to switch: the workspace directory changes on checkout, \
                     and an application still writing the current database would keep \
                     writing a directory GFS no longer tracks — its work would not be \
                     committed. Stop the process using the database and retry"
                )),
            )),
            // Unopenable for some other reason: checkout replaces the workspace
            // anyway, so let it proceed rather than trapping the user.
            Err(_) => Ok(None),
        }
    }

    async fn do_checkout(
        &self,
        path: &Path,
        revision: &str,
        create_branch: Option<String>,
    ) -> std::result::Result<String, CheckoutRepoError> {
        if let Some(ref branch_name) = create_branch {
            let branch_name = branch_name.trim().to_string();
            if branch_name.is_empty() {
                return Err(CheckoutRepoError::Repository(
                    RepositoryError::RevisionNotFound("(empty branch name)".to_string()),
                ));
            }
            let start_rev = if revision.is_empty() {
                "HEAD".to_string()
            } else {
                revision.to_string()
            };
            let commit_hash = self.repository.rev_parse(path, &start_rev).await?;
            if commit_hash == "0" {
                return Err(CheckoutRepoError::Repository(RepositoryError::Internal(
                    "cannot create branch: start revision has no commits".to_string(),
                )));
            }
            self.repository
                .create_branch(path, &branch_name, &commit_hash)
                .await?;
            self.repository.checkout(path, &branch_name).await?;
            let out_hash = self.repository.get_current_commit_id(path).await?;
            return Ok(out_hash);
        }

        if revision.is_empty() {
            return Err(CheckoutRepoError::Repository(
                RepositoryError::RevisionNotFound("(empty)".to_string()),
            ));
        }

        self.repository.checkout(path, revision).await?;
        let commit_hash = self.repository.get_current_commit_id(path).await?;
        Ok(commit_hash)
    }

    /// Start the instance or recreate it with the current workspace data dir if the bind differs.
    async fn ensure_compute_started_after_checkout(
        &self,
        path: &Path,
        instance_id: &InstanceId,
    ) -> std::result::Result<(), CheckoutRepoError> {
        let active = self.repository.get_active_workspace_data_dir(path).await?;
        let active_str = active.to_string_lossy().into_owned();
        tracing::info!(
            "ensure_compute_started_after_checkout: active_workspace={:?}",
            active
        );

        let environment = match self.repository.get_environment_config(path).await? {
            Some(e) if !e.database_provider.is_empty() => e,
            _ => return Ok(()),
        };

        let provider = match self.registry.get(environment.database_provider.as_str()) {
            Some(p) => p,
            None => return Ok(()),
        };

        let params = crate::model::config::GfsConfig::load_compute_params(path);
        let container = provider
            .require_container()
            .map_err(|e| CheckoutRepoError::Compute(ComputeError::Internal(e.to_string())))?;
        let mut definition = container.definition_with_overrides(&params);
        let recorded = crate::model::config::GfsConfig::load(path).ok();
        // Re-apply the recorded resource profile on checkout re-provision, mirroring
        // the k8s adapter (compute-kubernetes/checkout.rs): the repository is the
        // authoritative copy, so a Docker rebuild from the provider default does not
        // silently drop the limits. compute-docker turns this into HostConfig.memory.
        definition.resources = recorded.as_ref().and_then(|c| c.compute_resources());
        container.fit_to_resources(&mut definition);
        definition.profile.extension = recorded
            .as_ref()
            .and_then(|config| config.compute_extension());
        definition.labels = recorded
            .as_ref()
            .map(|config| config.compute_labels())
            .unwrap_or_default();
        if environment.database_port.is_some() {
            for mapping in &mut definition.ports {
                if mapping.compute_port == container.default_port() {
                    mapping.host_port = environment.database_port;
                }
            }
        }
        if let Some(image) = recorded.and_then(|config| config.compute_image()) {
            definition.image = image;
        } else if !environment.database_version.is_empty() {
            let base = definition
                .image
                .split(':')
                .next()
                .unwrap_or(definition.image.as_str());
            definition.image = format!("{}:{}", base, environment.database_version);
        }
        // Re-apply the credentials the data was initialized with, so the recreated
        // container's startup probe connects as the right role (custom-cred repos
        // otherwise probe as the provider default and fail to come up).
        let creds = crate::model::config::RepoCredentials::load(path);
        creds.apply_to_env(&mut definition.env);
        data_dir::prepare_for_database_provider(provider.name(), &active).map_err(|e| {
            ComputeError::Internal(format!(
                "failed to prepare data dir '{}': {e}",
                active.display()
            ))
        })?;
        definition.host_data_dir = Some(active.clone());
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
        let compute_data_path = definition.data_dir.to_string_lossy().into_owned();
        let repair_target = repair_owner(definition.user.as_deref(), container.data_dir_owner());
        let startup_probes = container.container_startup_probes();
        let probe_attempts = container.container_startup_probe_attempts();

        let current_bind = self
            .compute
            .get_instance_data_mount_host_path(instance_id, &compute_data_path)
            .await
            .ok()
            .flatten()
            .map(|p| p.to_string_lossy().into_owned());

        tracing::info!(
            "ensure_compute_started_after_checkout: current_bind={:?}, paths_differ={}",
            current_bind,
            paths_differ(&active_str, current_bind.as_deref().unwrap_or(""))
        );

        let repair_marker = repo_layout::repair_marker_path(std::path::Path::new(&active_str));
        let repair_needed = repair_marker.as_ref().map(|m| m.exists()).unwrap_or(false);

        if !paths_differ(&active_str, current_bind.as_deref().unwrap_or("")) {
            tracing::info!("ensure_compute_started_after_checkout: starting existing container");
            if repair_needed {
                self.pre_start_repair_data_dir(
                    &definition,
                    &compute_data_path,
                    repair_target.as_deref(),
                    repair_marker.as_deref(),
                )
                .await;
            }
            match self.compute.start(instance_id, Default::default()).await {
                Ok(_) => {
                    self.repair_data_dir_permissions_in_container(
                        instance_id,
                        &compute_data_path,
                        repair_target.as_deref(),
                    )
                    .await;
                    wait_until_healthy(&*self.compute, instance_id, startup_probes, probe_attempts)
                        .await
                        .map_err(CheckoutRepoError::Compute)?;
                    return Ok(());
                }
                Err(ComputeError::NotFound(_)) => {
                    tracing::info!(
                        "ensure_compute_started_after_checkout: container not found, recreating"
                    );
                }
                Err(e) => return Err(CheckoutRepoError::Compute(e)),
            }
        }

        tracing::info!(
            "ensure_compute_started_after_checkout: removing old container and creating new one"
        );
        match self.compute.remove_instance(instance_id).await {
            Ok(()) | Err(ComputeError::NotFound(_)) => {}
            Err(e) => return Err(CheckoutRepoError::Compute(e)),
        }
        let new_id = self.compute.provision(&definition).await?;
        // Recorded before the start, so a start that fails leaves no unnamed instance.
        let runtime = self
            .compute
            .describe_runtime()
            .await
            .unwrap_or_else(|_| RuntimeDescriptor {
                provider: "docker".to_string(),
                version: "24".to_string(),
            });
        self.repository
            .update_runtime_config(
                path,
                RuntimeConfig {
                    runtime_provider: runtime.provider,
                    runtime_version: runtime.version,
                    container_name: new_id.0.clone(),
                },
            )
            .await?;
        // Repair ownership/mode only when a filesystem snapshot was just copied
        // into this workspace (the `.needs-repair` marker). A read-only snapshot
        // restore leaves the tree 0400/0500, which the DB process can't write, so
        // an ephemeral-container `chown -R … && chmod -R 0700` is required first. A
        // plain branch-switch to an existing, already-writable workspace sets no
        // marker and needs no repair — skipping it avoids a slow recursive metadata
        // pass over the bind mount. The pre-start pass (run as root before the DB
        // starts) is authoritative, so the previous redundant in-container repeat
        // is dropped.
        if repair_needed {
            self.pre_start_repair_data_dir(
                &definition,
                &compute_data_path,
                repair_target.as_deref(),
                repair_marker.as_deref(),
            )
            .await;
        }
        let _ = self.compute.start(&new_id, Default::default()).await?;
        wait_until_healthy(&*self.compute, &new_id, startup_probes, probe_attempts)
            .await
            .map_err(CheckoutRepoError::Compute)?;
        Ok(())
    }

    /// Best-effort pre-start permission repair via an ephemeral container.
    ///
    /// Spins up a throwaway container (same image + data-dir bind, running as root)
    /// to `chown` + `chmod` the data directory _before_ the real container starts.
    /// This is necessary when a prior `stream_snapshot` commit left files owned by the
    /// host user rather than the database process user (e.g. `postgres:postgres`).
    ///
    /// Runs as root (`0:0`) so the operation succeeds regardless of current ownership.
    /// Best-effort: logs and continues on failure so checkout is not blocked.
    async fn pre_start_repair_data_dir(
        &self,
        definition: &ComputeDefinition,
        container_data_path: &str,
        chown_target: Option<&str>,
        marker: Option<&std::path::Path>,
    ) {
        let Some(target) = chown_target.filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let escaped = container_data_path.replace('\'', "'\"'\"'");
        let cmd = format!("chown -R {target} '{escaped}' && chmod -R 0700 '{escaped}'");

        let mut repair_def = definition.clone();
        repair_def.user = Some("0:0".to_string());

        tracing::info!(
            data_dir = container_data_path,
            chown_target = target,
            "pre_start_repair_data_dir: running pre-start chown via ephemeral container"
        );

        match self.compute.run_task(&repair_def, &cmd, None).await {
            Ok(_) => {
                if let Some(m) = marker {
                    let _ = std::fs::remove_file(m);
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    data_dir = container_data_path,
                    "pre_start_repair_data_dir: repair task failed; container may fail to start"
                );
            }
        }
    }

    /// Best-effort: ensure the DB process user can read/write its data dir.
    ///
    /// This is critical when snapshots were created via `stream_snapshot` because tar extraction
    /// intentionally does not preserve container ownership/mode bits.
    async fn repair_data_dir_permissions_in_container(
        &self,
        instance_id: &InstanceId,
        container_data_path: &str,
        chown_target: Option<&str>,
    ) {
        let Some(target) = chown_target.filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let escaped = container_data_path.replace('\'', "'\"'\"'");
        let cmd = format!("chown -R {target} '{escaped}' && chmod -R 0700 '{escaped}'");
        let caps = self.compute.capabilities().await.ok();
        let can_root = caps.map(|c| c.supports_exec_as_root).unwrap_or(false);
        if !can_root {
            tracing::warn!(
                instance = %instance_id,
                data_dir = container_data_path,
                "compute runtime cannot exec as root; cannot repair workspace permissions inside container"
            );
            return;
        }

        if let Err(e) = self.compute.exec(instance_id, &cmd, Some("0:0")).await {
            tracing::warn!(
                error = %e,
                instance = %instance_id,
                data_dir = container_data_path,
                "failed to repair workspace permissions inside container; continuing"
            );
        }
    }
}

/// Who a restored workspace is handed to before the database starts.
///
/// The container runs as the host user, so a restore made by that user is
/// readable by the database. Except root: the image's entrypoint drops from
/// root to its own database user, and a workspace handed to root is then
/// unreadable. Measured on Linux with gfs run as root: checking out the
/// current branch left the files root:root 0700, and Postgres panicked on
/// "global/pg_control: Permission denied" (exit 133). Root gets the provider's
/// own data owner instead.
fn repair_owner(container_user: Option<&str>, data_dir_owner: Option<&str>) -> Option<String> {
    let is_root = |u: &str| u.split(':').next().map(str::trim) == Some("0");
    match container_user.filter(|u| !u.trim().is_empty()) {
        Some(user) if !is_root(user) => Some(user.to_string()),
        user => data_dir_owner
            .map(str::to_string)
            .or(user.map(str::to_string)),
    }
}

fn lock_for_rebuild(path: &Path) -> std::result::Result<RepoLock, CheckoutRepoError> {
    RepoLock::acquire_waiting(path, LOCK_WAIT).map_err(|e| match e {
        LockError::Busy(_) => CheckoutRepoError::Busy(format!(
            "another operation has held this repository's lock for over {} seconds; \
             retry once it finishes",
            LOCK_WAIT.as_secs()
        )),
        LockError::Io(e) => CheckoutRepoError::Repository(RepositoryError::Io(e)),
    })
}

fn refuse_port_in_use(port: u16) -> std::result::Result<(), CheckoutRepoError> {
    match std::net::TcpListener::bind(("0.0.0.0", port)) {
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            Err(CheckoutRepoError::PortInUse(port))
        }
        _ => Ok(()),
    }
}

fn paths_differ(active: &str, current_bind: &str) -> bool {
    let a = std::path::Path::new(active);
    let b = std::path::Path::new(current_bind);
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a != b,
        _ => active != current_bind,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::compute::ComputeCapabilities;

    #[test]
    fn a_restore_is_handed_to_the_host_user_unless_that_user_is_root() {
        let pg = Some("postgres:postgres");
        assert_eq!(
            repair_owner(Some("1000:1000"), pg).as_deref(),
            Some("1000:1000")
        );
        assert_eq!(
            repair_owner(Some("0:0"), pg).as_deref(),
            Some("postgres:postgres")
        );
        assert_eq!(
            repair_owner(Some("0"), pg).as_deref(),
            Some("postgres:postgres")
        );
        assert_eq!(repair_owner(None, pg).as_deref(), Some("postgres:postgres"));
        assert_eq!(
            repair_owner(Some(" "), pg).as_deref(),
            Some("postgres:postgres")
        );
        // A provider without its own owner keeps the old behaviour.
        assert_eq!(repair_owner(Some("0:0"), None).as_deref(), Some("0:0"));
    }

    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;

    use crate::model::config::{EnvironmentConfig, RuntimeConfig};
    use crate::ports::compute::{
        Compute, ComputeDefinition, InstanceId, InstanceState, InstanceStatus, StartOptions,
    };
    use crate::ports::database_provider::{
        ConnectionParams, ContainerProvider, DatabaseProvider, DatabaseProviderArg,
        DatabaseProviderRegistry, ProviderError, Result as RegistryResult, SIGTERM,
        SupportedFeature,
    };
    use crate::ports::repository::Repository;

    struct MockRepository {
        current_commit: String,
        runtime_config: Option<RuntimeConfig>,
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
        async fn get_workspace_data_dir_for_head(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<PathBuf> {
            Ok(PathBuf::from("/workspace/data"))
        }
        async fn update_environment_config(
            &self,
            _: &std::path::Path,
            _: EnvironmentConfig,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn update_runtime_config(
            &self,
            _: &std::path::Path,
            _: RuntimeConfig,
        ) -> crate::ports::repository::Result<()> {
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
            rev: &str,
        ) -> crate::ports::repository::Result<String> {
            if rev == "0" {
                return Err(crate::ports::repository::RepositoryError::Internal(
                    "cannot create branch: start revision has no commits".into(),
                ));
            }
            Ok(self.current_commit.clone())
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
            Ok(self.current_commit.clone())
        }
        async fn get_runtime_config(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<Option<RuntimeConfig>> {
            Ok(self.runtime_config.clone())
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

    struct MockCompute;

    #[async_trait]
    impl Compute for MockCompute {
        async fn provision(
            &self,
            _: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            Ok(InstanceId("mock".into()))
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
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
            Ok(None)
        }
        async fn remove_instance(&self, _id: &InstanceId) -> crate::ports::compute::Result<()> {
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

    struct MockProvider;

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
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: "postgres:17".into(),
                env: vec![],
                ports: vec![crate::ports::compute::PortMapping {
                    compute_port: 5432,
                    host_port: None,
                }],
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
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
    }

    struct MockRegistry;

    impl DatabaseProviderRegistry for MockRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            if name.eq_ignore_ascii_case("postgres") {
                Some(Arc::new(MockProvider))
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

    /// A repository with one real commit on `main` whose file list is recorded,
    /// and a populated `main` workspace. Returns the commit's object path.
    async fn repo_with_a_recorded_file_list(repo: &Path) -> PathBuf {
        use crate::adapters::gfs_repository::GfsRepository;
        use crate::model::commit::NewCommit;
        repo_layout::init_repo_layout(repo, None).unwrap();
        let snap = "ab".to_string() + &"c".repeat(62);
        let snap_dir = repo_layout::ensure_snapshot_path(repo, &snap).unwrap();
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::write(snap_dir.join("data.txt"), "committed\n").unwrap();
        let new_commit = NewCommit::new(
            "first".into(),
            "t".into(),
            None,
            "t".into(),
            None,
            snap,
            None,
        );
        let hash = GfsRepository::new().commit(repo, new_commit).await.unwrap();
        let (_, workspace) = repo_layout::checkout_target(repo, "main").unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("data.txt"), "uncommitted\n").unwrap();
        let (dir, file) = hash.split_at(2);
        repo.join(".gfs/objects").join(dir).join(file)
    }

    fn real_repo_usecase() -> CheckoutRepoUseCase<MockRegistry> {
        CheckoutRepoUseCase::new(
            Arc::new(crate::adapters::gfs_repository::GfsRepository::new()),
            Arc::new(MockCompute),
            Arc::new(MockRegistry),
        )
    }

    /// A recorded file list that cannot be read used to read as "clean", so
    /// checkout overwrote the workspace without asking. Both ways it happens on
    /// disk: the list's object is missing, or it is there and does not decode.
    #[tokio::test]
    async fn an_unreadable_file_list_refuses_checkout_instead_of_reading_as_clean() {
        for damage in ["missing", "undecodable"] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().canonicalize().unwrap();
            let object = repo_with_a_recorded_file_list(&repo).await;
            let mut commit: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&object).unwrap()).unwrap();
            let files_ref = commit["files_ref"].as_str().unwrap().to_string();
            if damage == "missing" {
                commit["files_ref"] = serde_json::Value::from("f".repeat(64));
                std::fs::write(&object, serde_json::to_vec(&commit).unwrap()).unwrap();
            } else {
                let (dir, file) = files_ref.split_at(2);
                std::fs::write(repo.join(".gfs/objects").join(dir).join(file), b"\xff\xff")
                    .unwrap();
            }

            match real_repo_usecase()
                .run(repo.clone(), "main".into(), None)
                .await
            {
                Err(CheckoutRepoError::WorkspaceUnverifiable(msg)) => {
                    assert!(msg.contains("cannot be read"), "{damage}: {msg}")
                }
                other => panic!("{damage}: expected a refusal, got {other:?}"),
            }
            let forced = real_repo_usecase()
                .with_force(true)
                .run(repo.clone(), "main".into(), None)
                .await;
            assert!(
                forced.is_ok(),
                "{damage}: --force must go through, got {forced:?}"
            );

            // No workspace, nothing to lose: not refused.
            let (_, workspace) = repo_layout::checkout_target(&repo, "main").unwrap();
            std::fs::remove_dir_all(&workspace).unwrap();
            let r = real_repo_usecase()
                .run(repo.clone(), "main".into(), None)
                .await;
            assert!(
                !matches!(r, Err(CheckoutRepoError::WorkspaceUnverifiable(_))),
                "{damage}: refused with no workspace to protect: {r:?}"
            );
        }
    }

    #[tokio::test]
    async fn checkout_revision() {
        let repo = MockRepository {
            current_commit: "abc123".into(),
            runtime_config: None,
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockCompute),
            Arc::new(MockRegistry),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), "abc123");
    }

    #[tokio::test]
    async fn checkout_empty_revision() {
        let repo = MockRepository {
            current_commit: "abc123".into(),
            runtime_config: None,
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockCompute),
            Arc::new(MockRegistry),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase.run(dir.path().to_path_buf(), "".into(), None).await;
        assert!(matches!(result, Err(CheckoutRepoError::Repository(_))));
    }

    #[tokio::test]
    async fn checkout_create_branch_empty_name() {
        let repo = MockRepository {
            current_commit: "abc123".into(),
            runtime_config: None,
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockCompute),
            Arc::new(MockRegistry),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), Some("".into()))
            .await;
        assert!(matches!(result, Err(CheckoutRepoError::Repository(_))));
    }

    /// A compute that fails the test if it is ever touched. Only the methods the
    /// trait leaves without a default are written out.
    struct ComputeMustNotBeTouched;

    #[async_trait]
    impl Compute for ComputeMustNotBeTouched {
        async fn provision(
            &self,
            _: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            unimplemented!("provision")
        }
        async fn start(
            &self,
            _: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
            unimplemented!("start")
        }
        async fn stop(&self, _: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            panic!("compute stopped before the branch name was checked")
        }
        async fn restart(&self, _: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            unimplemented!("restart")
        }
        async fn status(&self, _: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            unimplemented!("status")
        }
        async fn prepare_for_snapshot(
            &self,
            _: &InstanceId,
            _: &[String],
        ) -> crate::ports::compute::Result<()> {
            unimplemented!("prepare_for_snapshot")
        }
        async fn logs(
            &self,
            _: &InstanceId,
            _: crate::ports::compute::LogsOptions,
        ) -> crate::ports::compute::Result<Vec<crate::ports::compute::LogEntry>> {
            unimplemented!("logs")
        }
        async fn pause(&self, _: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            unimplemented!("pause")
        }
        async fn unpause(&self, _: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            unimplemented!("unpause")
        }
        async fn get_connection_info(
            &self,
            _: &InstanceId,
            _: u16,
        ) -> crate::ports::compute::Result<crate::ports::compute::InstanceConnectionInfo> {
            unimplemented!("get_connection_info")
        }
        async fn get_instance_data_mount_host_path(
            &self,
            _: &InstanceId,
            _: &str,
        ) -> crate::ports::compute::Result<Option<PathBuf>> {
            unimplemented!("get_instance_data_mount_host_path")
        }
        async fn remove_instance(&self, _: &InstanceId) -> crate::ports::compute::Result<()> {
            unimplemented!("remove_instance")
        }
        async fn get_task_connection_info(
            &self,
            _: &InstanceId,
            _: u16,
        ) -> crate::ports::compute::Result<crate::ports::compute::InstanceConnectionInfo> {
            unimplemented!("get_task_connection_info")
        }
        async fn run_task(
            &self,
            _: &ComputeDefinition,
            _: &str,
            _: Option<&InstanceId>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            unimplemented!("run_task")
        }
    }

    /// The MCP checkout tool and the data plane's local checkout call `run`
    /// directly, without the CLI's check. A refused name must be refused here,
    /// and before the compute is stopped, so a bad request never takes the
    /// database offline. `MockRepository::create_branch` accepts anything, so
    /// the refusal can only come from `run` itself.
    #[tokio::test]
    async fn checkout_create_branch_refuses_reserved_names_before_stopping_compute() {
        for name in [
            "detached",
            "Detached",
            "detached/x",
            "x.lock",
            "-x",
            ".hidden",
            "a b",
            "a//b",
        ] {
            let usecase = CheckoutRepoUseCase::new(
                Arc::new(MockRepository {
                    current_commit: "abc123".into(),
                    runtime_config: Some(RuntimeConfig {
                        runtime_provider: "docker".into(),
                        runtime_version: "24".into(),
                        container_name: "container-1".into(),
                    }),
                }),
                Arc::new(ComputeMustNotBeTouched),
                Arc::new(MockRegistry),
            );
            let dir = tempfile::tempdir().unwrap();
            let result = usecase
                .run(dir.path().to_path_buf(), "main".into(), Some(name.into()))
                .await;
            assert!(
                matches!(
                    result,
                    Err(CheckoutRepoError::Repository(
                        RepositoryError::InvalidBranchName(_)
                    ))
                ),
                "{name:?} should be refused as an invalid branch name, got {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn checkout_with_container_stops_and_start() {
        let repo = MockRepository {
            current_commit: "abc123".into(),
            runtime_config: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "container-1".into(),
            }),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockCompute),
            Arc::new(MockRegistry),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(result.is_ok());
    }

    /// Simulates a container that was manually removed from Docker:
    /// `stop`, `remove_instance`, and `get_instance_data_mount_host_path` all
    /// return `NotFound`; `provision` and `start` succeed (new container).
    #[derive(Default)]
    struct MockComputeRemoved {
        provisioned_image: std::sync::Mutex<Option<String>>,
        provisioned: std::sync::Mutex<Option<ComputeDefinition>>,
        refuses_to_start: bool,
        published_on: Option<u16>,
        removed: std::sync::Mutex<bool>,
    }

    #[async_trait]
    impl Compute for MockComputeRemoved {
        async fn provision(
            &self,
            definition: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            *self.provisioned_image.lock().unwrap() = Some(definition.image.clone());
            *self.provisioned.lock().unwrap() = Some(definition.clone());
            Ok(InstanceId("new-container".into()))
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
            if self.refuses_to_start {
                return Err(ComputeError::Internal("port already in use".into()));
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
            if self.published_on.is_some() {
                return self.status(id).await;
            }
            Err(ComputeError::NotFound("container-1".into()))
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
            Err(ComputeError::NotFound("container-1".into()))
        }
        async fn remove_instance(&self, _id: &InstanceId) -> crate::ports::compute::Result<()> {
            if self.published_on.is_some() {
                *self.removed.lock().unwrap() = true;
                return Ok(());
            }
            Err(ComputeError::NotFound("container-1".into()))
        }
        async fn is_published_on(
            &self,
            _: &InstanceId,
            _: u16,
            host_port: u16,
        ) -> crate::ports::compute::Result<bool> {
            self.published_on
                .map(|port| port == host_port)
                .ok_or_else(|| ComputeError::NotFound("container-1".into()))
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

    /// Repository variant that exposes a database environment config so the
    /// `ensure_compute_started_after_checkout` recreate path is exercised.
    struct MockRepositoryWithEnv {
        current_commit: String,
    }

    #[async_trait]
    impl Repository for MockRepositoryWithEnv {
        async fn init(
            &self,
            _: &std::path::Path,
            _: Option<String>,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn get_workspace_data_dir_for_head(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<PathBuf> {
            Ok(PathBuf::from("/workspace/data"))
        }
        async fn update_environment_config(
            &self,
            _: &std::path::Path,
            _: EnvironmentConfig,
        ) -> crate::ports::repository::Result<()> {
            Ok(())
        }
        async fn update_runtime_config(
            &self,
            _: &std::path::Path,
            _: RuntimeConfig,
        ) -> crate::ports::repository::Result<()> {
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
            Ok(self.current_commit.clone())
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
            Ok(self.current_commit.clone())
        }
        async fn get_runtime_config(
            &self,
            _: &std::path::Path,
        ) -> crate::ports::repository::Result<Option<RuntimeConfig>> {
            Ok(Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "container-1".into(),
            }))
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
            Ok(Some(EnvironmentConfig {
                database_provider: "postgres".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }))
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

    /// When the container has been manually removed from Docker (stop returns NotFound)
    /// and there is no database environment configured, checkout must still succeed.
    #[tokio::test]
    async fn checkout_succeeds_when_container_removed_no_env() {
        let repo = MockRepository {
            current_commit: "abc123".into(),
            runtime_config: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "container-1".into(),
            }),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockComputeRemoved::default()),
            Arc::new(MockRegistry),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(
            result.is_ok(),
            "checkout should succeed even when container was removed: {result:?}"
        );
    }

    /// When the container has been manually removed from Docker and a database
    /// environment is configured, checkout must succeed and GFS must recreate
    /// the compute (provision + start) using the current workspace data dir.
    #[tokio::test]
    async fn checkout_recreates_compute_when_container_removed() {
        let repo = MockRepositoryWithEnv {
            current_commit: "abc123".into(),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockComputeRemoved::default()),
            Arc::new(MockRegistry),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(
            result.is_ok(),
            "checkout should recreate compute when container was removed: {result:?}"
        );
    }

    #[tokio::test]
    async fn a_recreated_instance_keeps_the_image_the_repository_was_created_with() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".gfs")).unwrap();
        let mirrored = "ghcr.io/guepard-corp/postgres:17@sha256:41e8195b2791692695e1dc9bd21cd51d0a3af05fff8ace9304a5c1acf94f1ae1";
        crate::model::config::GfsConfig {
            mount_point: None,
            version: "1".into(),
            description: String::new(),
            user: None,
            environment: None,
            runtime: None,
            storage: None,
            compute: Some(crate::model::config::ComputeConfig {
                image: Some(mirrored.into()),
                ..Default::default()
            }),
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();
        let compute = Arc::new(MockComputeRemoved::default());
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(MockRepositoryWithEnv {
                current_commit: "abc123".into(),
            }),
            compute.clone(),
            Arc::new(MockRegistry),
        );

        usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await
            .expect("checkout recreates the instance");

        assert_eq!(
            compute.provisioned_image.lock().unwrap().as_deref(),
            Some(mirrored)
        );
    }

    fn repository_whose_instance_is_lost(workspace_file: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join(".gfs/workspaces/main/0/data");
        std::fs::create_dir_all(&workspace).unwrap();
        if let Some(name) = workspace_file {
            std::fs::write(workspace.join(name), "kept").unwrap();
        }
        repo_layout::set_active_workspace_data_dir(dir.path(), &workspace).unwrap();
        crate::model::config::GfsConfig {
            mount_point: None,
            version: "1".into(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: "postgres".into(),
                database_version: "16".into(),
                database_port: Some(55432),
                display_name: None,
            }),
            runtime: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "lost".into(),
            }),
            storage: None,
            compute: Some(crate::model::config::ComputeConfig {
                labels: [("team".to_string(), "data".to_string())].into(),
                ..Default::default()
            }),
            deleted_branch_retention_days: None,
        }
        .save(dir.path())
        .unwrap();
        dir
    }

    fn reprovisioning(compute: Arc<MockComputeRemoved>) -> CheckoutRepoUseCase<MockRegistry> {
        CheckoutRepoUseCase::new(
            Arc::new(crate::adapters::gfs_repository::GfsRepository::new()),
            compute,
            Arc::new(MockRegistry),
        )
    }

    fn recorded_container(repo: &Path) -> String {
        crate::model::config::GfsConfig::load(repo)
            .unwrap()
            .runtime
            .unwrap()
            .container_name
    }

    #[tokio::test]
    async fn a_lost_instance_is_rebuilt_on_the_current_workspace_with_its_recorded_settings() {
        let repo = repository_whose_instance_is_lost(Some("rows"));
        let compute = Arc::new(MockComputeRemoved::default());

        let id = reprovisioning(compute.clone())
            .reprovision(repo.path())
            .await
            .expect("the instance is rebuilt");

        assert_eq!(id.0, "new-container");
        assert_eq!(recorded_container(repo.path()), "new-container");
        let definition = compute.provisioned.lock().unwrap().clone().unwrap();
        let workspace = repo.path().join(".gfs/workspaces/main/0/data");
        assert_eq!(definition.host_data_dir.as_deref(), Some(&*workspace));
        assert_eq!(definition.image, "postgres:16");
        assert_eq!(definition.ports[0].host_port, Some(55432));
        assert_eq!(
            definition.labels.get("team").map(String::as_str),
            Some("data")
        );
        assert_eq!(
            std::fs::read_to_string(workspace.join("rows")).unwrap(),
            "kept"
        );
    }

    #[tokio::test]
    async fn an_empty_workspace_is_refused_rather_than_started_as_a_blank_database() {
        let repo = repository_whose_instance_is_lost(None);
        let compute = Arc::new(MockComputeRemoved::default());

        let error = reprovisioning(compute.clone())
            .reprovision(repo.path())
            .await
            .unwrap_err();

        assert!(
            matches!(error, CheckoutRepoError::WorkspaceEmpty(_)),
            "{error}"
        );
        assert!(compute.provisioned.lock().unwrap().is_none());
        assert_eq!(recorded_container(repo.path()), "lost");
    }

    fn published_on(port: u16) -> Arc<MockComputeRemoved> {
        Arc::new(MockComputeRemoved {
            published_on: Some(port),
            ..Default::default()
        })
    }

    fn record_port(repo: &Path, port: Option<u16>) {
        let mut config = crate::model::config::GfsConfig::load(repo).unwrap();
        config.environment.as_mut().unwrap().database_port = port;
        config.save(repo).unwrap();
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind(("0.0.0.0", 0))
            .and_then(|listener| listener.local_addr())
            .unwrap()
            .port()
    }

    #[tokio::test]
    async fn a_newly_recorded_port_rebuilds_the_instance_on_the_same_data() {
        let repo = repository_whose_instance_is_lost(Some("rows"));
        let port = free_port();
        record_port(repo.path(), Some(port));
        let compute = published_on(1);

        let rebuilt = reprovisioning(compute.clone())
            .rebuild_on_recorded_port(repo.path())
            .await
            .unwrap();

        assert_eq!(rebuilt.unwrap().0, "new-container");
        assert!(*compute.removed.lock().unwrap());
        let definition = compute.provisioned.lock().unwrap().clone().unwrap();
        let workspace = repo.path().join(".gfs/workspaces/main/0/data");
        assert_eq!(definition.ports[0].host_port, Some(port));
        assert_eq!(definition.host_data_dir.as_deref(), Some(&*workspace));
        assert!(workspace.join("rows").exists());
    }

    #[tokio::test]
    async fn an_instance_already_on_its_recorded_port_or_without_one_is_not_rebuilt() {
        for (recorded, published) in [(Some(55432), 55432), (None, 40000)] {
            let repo = repository_whose_instance_is_lost(Some("rows"));
            record_port(repo.path(), recorded);
            let compute = published_on(published);

            let rebuilt = reprovisioning(compute.clone())
                .rebuild_on_recorded_port(repo.path())
                .await
                .unwrap();

            assert!(rebuilt.is_none());
            assert!(!*compute.removed.lock().unwrap());
        }
    }

    #[tokio::test]
    async fn a_port_in_use_is_refused_while_the_instance_still_exists() {
        let repo = repository_whose_instance_is_lost(Some("rows"));
        let holder = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = holder.local_addr().unwrap().port();
        record_port(repo.path(), Some(port));
        let compute = published_on(1);

        let error = reprovisioning(compute.clone())
            .rebuild_on_recorded_port(repo.path())
            .await
            .unwrap_err();

        assert!(matches!(error, CheckoutRepoError::PortInUse(p) if p == port));
        assert!(!*compute.removed.lock().unwrap());
        assert_eq!(recorded_container(repo.path()), "lost");
    }

    #[tokio::test]
    async fn a_rebuilt_instance_that_fails_to_start_is_still_the_recorded_one() {
        let repo = repository_whose_instance_is_lost(Some("rows"));
        let compute = Arc::new(MockComputeRemoved {
            refuses_to_start: true,
            ..Default::default()
        });

        reprovisioning(compute)
            .reprovision(repo.path())
            .await
            .unwrap_err();

        assert_eq!(recorded_container(repo.path()), "new-container");
    }

    // -----------------------------------------------------------------------
    // Probe retry tests
    // -----------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Compute mock whose `exec` fails `exec_fail_count` times before succeeding.
    struct MockComputeWithProbeFailures {
        exec_fail_remaining: AtomicUsize,
    }

    #[async_trait]
    impl Compute for MockComputeWithProbeFailures {
        async fn capabilities(&self) -> crate::ports::compute::Result<ComputeCapabilities> {
            Ok(ComputeCapabilities {
                supports_stream_snapshot: false,
                supports_exec_as_root: true,
                db_live_during_snapshot: false,
            })
        }
        async fn exec(
            &self,
            _id: &InstanceId,
            _command: &str,
            _user: Option<&str>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            let remaining = self.exec_fail_remaining.load(Ordering::SeqCst);
            if remaining > 0 {
                self.exec_fail_remaining.fetch_sub(1, Ordering::SeqCst);
                return Ok(crate::ports::compute::ExecOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "not ready yet".into(),
                });
            }
            Ok(crate::ports::compute::ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn provision(
            &self,
            _: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            Ok(InstanceId("mock-probe".into()))
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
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
            Ok(None)
        }
        async fn remove_instance(&self, _id: &InstanceId) -> crate::ports::compute::Result<()> {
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

    /// Provider that exposes one startup probe so `wait_until_healthy` is exercised.
    struct MockProviderWithProbe {
        probe_attempts: u32,
    }

    impl DatabaseProvider for MockProviderWithProbe {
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

    impl ContainerProvider for MockProviderWithProbe {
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
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
        fn container_startup_probes(&self) -> &'static [&'static str] {
            &["pg_isready -U postgres"]
        }
        fn container_startup_probe_attempts(&self) -> u32 {
            self.probe_attempts
        }
    }

    struct MockRegistryWithProbeProvider {
        probe_attempts: u32,
    }

    impl DatabaseProviderRegistry for MockRegistryWithProbeProvider {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            if name.eq_ignore_ascii_case("postgres") {
                Some(Arc::new(MockProviderWithProbe {
                    probe_attempts: self.probe_attempts,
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

    /// Probe fails 3 times then succeeds on the 4th attempt — checkout must return Ok.
    #[tokio::test]
    async fn checkout_probe_succeeds_after_retries() {
        let repo = MockRepositoryWithEnv {
            current_commit: "abc123".into(),
        };
        let compute = MockComputeWithProbeFailures {
            exec_fail_remaining: AtomicUsize::new(3),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(compute),
            Arc::new(MockRegistryWithProbeProvider {
                probe_attempts: 120,
            }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(
            result.is_ok(),
            "probe should succeed after 3 retries: {result:?}"
        );
    }

    /// Probe fails more times than the retry budget (20 > 15) — checkout must return Err.
    #[tokio::test]
    async fn checkout_probe_fails_after_exhausting_retries() {
        let repo = MockRepositoryWithEnv {
            current_commit: "abc123".into(),
        };
        let compute = MockComputeWithProbeFailures {
            exec_fail_remaining: AtomicUsize::new(20),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(compute),
            Arc::new(MockRegistryWithProbeProvider {
                probe_attempts: 120,
            }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(
            matches!(result, Err(CheckoutRepoError::Compute(_))),
            "probe should fail after exhausting retries: {result:?}"
        );
    }

    #[tokio::test]
    async fn checkout_gives_up_after_the_probe_attempts_the_provider_declares() {
        let compute = MockComputeWithProbeFailures {
            exec_fail_remaining: AtomicUsize::new(3),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(MockRepositoryWithEnv {
                current_commit: "abc123".into(),
            }),
            Arc::new(compute),
            Arc::new(MockRegistryWithProbeProvider { probe_attempts: 2 }),
        );
        let dir = tempfile::tempdir().unwrap();

        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;

        let Err(CheckoutRepoError::Compute(error)) = result else {
            panic!("two attempts cannot outlast three failures: {result:?}");
        };
        assert!(error.to_string().contains("after 2 attempts"), "{error}");
    }

    // -----------------------------------------------------------------------
    // Probes as default container user when exec-as-root unavailable
    // -----------------------------------------------------------------------

    /// A compute mock with `supports_exec_as_root = false` that succeeds immediately.
    struct MockComputeNoRootSuccess;

    #[async_trait]
    impl Compute for MockComputeNoRootSuccess {
        async fn capabilities(&self) -> crate::ports::compute::Result<ComputeCapabilities> {
            Ok(ComputeCapabilities {
                supports_stream_snapshot: false,
                supports_exec_as_root: false,
                db_live_during_snapshot: false,
            })
        }
        async fn exec(
            &self,
            _id: &InstanceId,
            _command: &str,
            _user: Option<&str>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            Ok(crate::ports::compute::ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn provision(
            &self,
            _: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            Ok(InstanceId("mock-no-root".into()))
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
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
            Ok(None)
        }
        async fn remove_instance(&self, _id: &InstanceId) -> crate::ports::compute::Result<()> {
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

    /// A compute mock with `supports_exec_as_root = false` that always fails exec.
    struct MockComputeNoRootFail;

    #[async_trait]
    impl Compute for MockComputeNoRootFail {
        async fn capabilities(&self) -> crate::ports::compute::Result<ComputeCapabilities> {
            Ok(ComputeCapabilities {
                supports_stream_snapshot: false,
                supports_exec_as_root: false,
                db_live_during_snapshot: false,
            })
        }
        async fn exec(
            &self,
            _id: &InstanceId,
            _command: &str,
            _user: Option<&str>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            Ok(crate::ports::compute::ExecOutput {
                exit_code: 1,
                stdout: String::new(),
                stderr: "db not ready".into(),
            })
        }
        async fn provision(
            &self,
            _: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            Ok(InstanceId("mock-no-root-fail".into()))
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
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
            Ok(None)
        }
        async fn remove_instance(&self, _id: &InstanceId) -> crate::ports::compute::Result<()> {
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

    /// When `supports_exec_as_root = false`, probes still run (as default container
    /// user) and checkout succeeds when the probe returns exit_code 0.
    #[tokio::test]
    async fn checkout_probe_runs_as_default_user_when_no_root_exec() {
        let repo = MockRepositoryWithEnv {
            current_commit: "abc123".into(),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockComputeNoRootSuccess),
            Arc::new(MockRegistryWithProbeProvider {
                probe_attempts: 120,
            }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(
            result.is_ok(),
            "probes should succeed as default user when exec-as-root is unavailable: {result:?}"
        );
    }

    /// When `supports_exec_as_root = false`, a failing probe must still cause
    /// checkout to return `Err` — health is not silently skipped.
    #[tokio::test]
    async fn checkout_probe_fails_as_default_user() {
        let repo = MockRepositoryWithEnv {
            current_commit: "abc123".into(),
        };
        let usecase = CheckoutRepoUseCase::new(
            Arc::new(repo),
            Arc::new(MockComputeNoRootFail),
            Arc::new(MockRegistryWithProbeProvider {
                probe_attempts: 120,
            }),
        );
        let dir = tempfile::tempdir().unwrap();
        let result = usecase
            .run(dir.path().to_path_buf(), "main".into(), None)
            .await;
        assert!(
            matches!(result, Err(CheckoutRepoError::Compute(_))),
            "failing probe as default user should surface an error: {result:?}"
        );
    }
}
