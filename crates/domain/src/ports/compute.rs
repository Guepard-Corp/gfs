use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum ComputeError {
    #[error("instance not found: '{0}'")]
    NotFound(String),

    #[error("instance already exists: '{0}'")]
    AlreadyExists(String),

    #[error("instance is not running: '{0}'")]
    NotRunning(String),

    #[error("instance is already running: '{0}'")]
    AlreadyRunning(String),

    #[error("instance is already paused: '{0}'")]
    AlreadyPaused(String),

    #[error("instance is not paused: '{0}'")]
    NotPaused(String),

    #[error("invalid resource spec: {0}")]
    InvalidResourceSpec(String),

    /// The runtime does not support cgroup freezing (e.g. rootless Podman on
    /// cgroup v1).  Callers that cannot tolerate torn reads must refuse the
    /// operation: a file-level snapshot of an unfrozen database can capture
    /// partially-written pages and half-applied WAL records, and is NOT
    /// crash-consistent.  `CHECKPOINT` alone does not make such a snapshot
    /// safe — it only flushes up to a point in time; subsequent writes between
    /// the CHECKPOINT and the snapshot read are not ordered with respect to the
    /// per-file tar export.
    #[error("pause not supported by runtime: {0}")]
    PauseUnsupported(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("cannot mount {path} to Docker container: {reason}\n\n{suggestion}")]
    DockerMountFailed {
        path: PathBuf,
        reason: String,
        suggestion: String,
    },

    #[error("internal error: {0}")]
    Internal(String),

    #[error("{0}")]
    NotAvailable(String),
}

impl ComputeError {
    pub fn docker_mount_failed(path: PathBuf, reason: String) -> Self {
        let suggestion = format!(
            "Solutions:\n\
             1. Use workspace directory: --output-dir .gfs/exports\n\
             2. Configure Docker file sharing for: {}\n\
             3. Use relative paths within repository",
            path.display()
        );
        Self::DockerMountFailed {
            path,
            reason,
            suggestion,
        }
    }
}

pub type Result<T> = std::result::Result<T, ComputeError>;

pub fn validate_instance_file_target(destination_dir: &Path, file_name: &str) -> Result<()> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let dir = destination_dir.to_str().unwrap_or_default();
    let is_dir_valid = dir.starts_with('/')
        && dir.chars().all(|c| is_plain(c) || c == '/')
        && dir.split('/').all(|component| component != "..");
    if !is_dir_valid {
        return Err(ComputeError::Internal(format!(
            "put_file: refused destination directory '{}'",
            destination_dir.display()
        )));
    }
    let is_name_valid =
        !file_name.is_empty() && !file_name.starts_with('.') && file_name.chars().all(is_plain);
    if !is_name_valid {
        return Err(ComputeError::Internal(format!(
            "put_file: refused file name '{file_name}'"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Supporting types
// ---------------------------------------------------------------------------

/// Unique identifier for a managed compute instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceId(pub String);

impl std::fmt::Display for InstanceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Runtime state of a compute instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    Starting,
    Running,
    Paused,
    Stopping,
    Stopped,
    Restarting,
    Failed,
    Unknown,
}

impl InstanceState {
    /// Returns the status string (snake_case) for this state.
    pub fn as_status_str(&self) -> &'static str {
        match self {
            InstanceState::Starting => "starting",
            InstanceState::Running => "running",
            InstanceState::Paused => "paused",
            InstanceState::Stopping => "stopping",
            InstanceState::Stopped => "stopped",
            InstanceState::Restarting => "restarting",
            InstanceState::Failed => "failed",
            InstanceState::Unknown => "unknown",
        }
    }
}

/// Live status of a compute instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub id: InstanceId,
    pub state: InstanceState,
    pub pid: Option<u32>,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub exit_code: Option<i32>,
}

/// Host, port and env for building a database connection string.
/// Used by the status use case with [`crate::ports::database_provider::DatabaseProvider::connection_string`].
#[derive(Debug, Clone, Default)]
pub struct InstanceConnectionInfo {
    pub host: String,
    pub port: u16,
    pub env: Vec<(String, String)>,
}

/// Output captured from running a command in a compute instance.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Capabilities supported by a compute runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeCapabilities {
    pub supports_stream_snapshot: bool,
    pub supports_exec_as_root: bool,
    /// `true` when `pause()` does not freeze the database. The database keeps
    /// taking writes during a commit, so the commit captures the volume first
    /// and reads the schema after. Defaults to `false`: the schema is read, then
    /// the database is frozen and captured.
    pub db_live_during_snapshot: bool,
}

/// Human-readable description of the connected container runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeDescriptor {
    pub provider: String,
    pub version: String,
}

/// Options controlling how an instance is started.
#[derive(Debug, Default)]
pub struct StartOptions {
    /// Environment variables injected into the instance.
    pub env: Vec<(String, String)>,

    /// Whether to wait until the instance reaches `Running` before returning.
    pub wait: bool,

    /// CPU and memory to enforce on the instance from this start on. `None`
    /// leaves whatever it already has.
    ///
    /// An instance built before its database declared any keeps running
    /// unconstrained until something rebuilds it; this lets the next start apply
    /// the declaration instead of waiting for a rebuild that may never come.
    pub resources: Option<ComputeResources>,
}

/// Options controlling how logs are streamed or fetched.
#[derive(Debug)]
pub struct LogsOptions {
    /// Maximum number of lines to return (most recent). `None` means all.
    pub tail: Option<usize>,

    /// Only return log entries after this timestamp.
    pub since: Option<chrono::DateTime<chrono::Utc>>,

    /// Include stdout (`true` by default).
    pub stdout: bool,

    /// Include stderr (`true` by default).
    pub stderr: bool,
}

impl Default for LogsOptions {
    fn default() -> Self {
        Self {
            tail: None,
            since: None,
            stdout: true,
            stderr: true,
        }
    }
}

/// A single log entry emitted by a compute instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub stream: LogStream,
    pub message: String,
}

/// Which output stream a log entry originated from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
}

/// Environment variable with an optional default. If `default` is `None`, a value
/// must be supplied at provision/start time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVar {
    pub name: String,
    pub default: Option<String>,
}

/// How much CPU and memory a container is owed, in the units an adapter applies.
///
/// The two dimensions are deliberately asymmetric:
///
/// - **Memory is a floor *and* a ceiling.** The container is guaranteed
///   `memory_mb` and cannot exceed it, so an out-of-memory event stays
///   contained to the database that caused it instead of pressuring its
///   neighbours on the same node.
/// - **CPU is a floor only.** The scheduler reserves `cpu_millicores` but
///   imposes no ceiling, so a database may burst into otherwise-idle node
///   capacity rather than being throttled while the node sits idle.
///
/// This is not the strongest scheduling class available — that would need a CPU
/// ceiling too, and a hard quota on latency-sensitive query work costs more
/// than it protects. It does lift a managed database out of the weakest class.
///
/// Millicores, not a clock speed. A caller that reasons in MHz resolves that
/// against the node's own reported clock before declaring; what reaches an
/// adapter is already in runtime units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputeResources {
    /// CPU floor in millicores, where 1000 is one core. Requested, never capped.
    pub cpu_millicores: u32,

    /// Memory floor and ceiling, in **mebibytes** (1 MiB = 1024 KiB).
    ///
    /// Named `_mb` to match the wire field, but the unit is binary: an adapter
    /// emitting a Kubernetes quantity must write `Mi`, not `M`, or every limit
    /// lands ~4.9% under what was promised.
    pub memory_mb: u32,
}

impl ComputeResources {
    /// Builds a declaration, rejecting a zero in either dimension.
    ///
    /// # Errors
    ///
    /// [`ComputeError::InvalidResourceSpec`] when either figure is zero. A zero
    /// CPU request is not a smaller reservation but an absent one, and a zero
    /// memory ceiling is a container that cannot start.
    ///
    /// This is a convenience for code that *builds* a declaration, not a
    /// security boundary: `Deserialize` constructs the struct field-by-field
    /// and never calls this. An adapter must therefore still treat a zero as
    /// "no declaration" rather than emitting `0m` into a pod spec.
    pub fn try_new(cpu_millicores: u32, memory_mb: u32) -> Result<Self> {
        if cpu_millicores == 0 {
            return Err(ComputeError::InvalidResourceSpec(
                "cpu_millicores must be greater than zero".into(),
            ));
        }
        if memory_mb == 0 {
            return Err(ComputeError::InvalidResourceSpec(
                "memory_mb must be greater than zero".into(),
            ));
        }
        Ok(Self {
            cpu_millicores,
            memory_mb,
        })
    }
}

/// What a runtime's scheduler has, and what is already spoken for.
///
/// Reported in the units the scheduler itself packs in: millicores and MiB, and
/// **allocatable** rather than total, because a kubelet reserves a slice for
/// itself and the OS that no pod can ever have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodeAllocation {
    pub allocatable_cpu_millicores: u32,
    pub allocatable_memory_mb: u32,
    /// Sum of the *requests* of everything already placed here — requests, not
    /// usage, because that is what the scheduler packs against.
    pub committed_cpu_millicores: u32,
    pub committed_memory_mb: u32,
}

/// Definition of a compute instance: image, directories, env (with optional defaults), and ports.
/// Used by [`Compute::provision`] to create and configure an instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComputeDefinition {
    /// Container/image identifier (e.g. Docker image name:tag).
    pub image: String,

    /// Environment variables to inject. Each has an optional default; missing defaults must be supplied at runtime.
    pub env: Vec<EnvVar>,

    /// Port mappings (mandatory). At least one port must be specified.
    pub ports: Vec<PortMapping>,

    /// Directory for instance data inside the container (mandatory).
    pub data_dir: PathBuf,

    /// Host path to bind-mount onto `data_dir`; if `Some`, enables persistent storage.
    pub host_data_dir: Option<PathBuf>,

    /// Optional "uid:gid" to run the container as (e.g. host user for bind mounts).
    /// When set, files created in host_data_dir are owned by this user on the host.
    pub user: Option<String>,

    /// Directory for instance logs (optional).
    pub logs_dir: Option<PathBuf>,

    /// Directory for instance configuration (optional).
    pub conf_dir: Option<PathBuf>,

    /// Optional command arguments passed to the container (e.g. PostgreSQL `-c key=value`).
    /// Populated from the database provider's `default_args()` when provisioning.
    pub args: Vec<String>,

    /// Optional metadata labels attached to the runtime instance (e.g. Docker
    /// container labels). Useful for observability enrichment — an external
    /// collector can discover containers and map these onto resource attributes.
    /// Empty by default; the runtime should attach nothing when this is empty.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,

    /// How much CPU and memory the instance is owed, if anything was declared.
    ///
    /// `None` means no declaration, and a runtime should then attach no
    /// resource constraints at all rather than inventing a default — which is
    /// also what a definition serialised before this field existed
    /// deserialises to.
    #[serde(default)]
    pub resources: Option<ComputeResources>,
}

/// A single port mapping (host port optional; container port required).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    /// Port inside the container.
    pub compute_port: u16,
    /// Port on the host; if `None`, the runtime may choose a free port.
    pub host_port: Option<u16>,
}

// ---------------------------------------------------------------------------
// Port
// ---------------------------------------------------------------------------

/// Port that abstracts lifecycle management of a compute instance (container,
/// VM, process, …).
#[async_trait]
pub trait Compute: Send + Sync {
    /// Create and configure an instance from a definition. Returns the new instance id.
    async fn provision(&self, definition: &ComputeDefinition) -> Result<InstanceId>;

    /// What the scheduler still has free where this runtime places instances.
    ///
    /// `None` means the runtime has no scheduler to be refused by — Docker
    /// places a container on the machine it is told to, and an over-large
    /// request fails at start rather than sitting unscheduled. Callers should
    /// treat `None` as "not applicable" and skip the check, not as "no room".
    ///
    /// # Errors
    ///
    /// The runtime's own error if the query fails. A caller that cannot read
    /// headroom should say so rather than assume there is room.
    async fn node_allocation(&self) -> Result<Option<NodeAllocation>> {
        Ok(None)
    }

    /// Start the instance identified by `id`.
    async fn start(&self, id: &InstanceId, options: StartOptions) -> Result<InstanceStatus>;

    /// Gracefully stop the instance identified by `id`.
    async fn stop(&self, id: &InstanceId) -> Result<InstanceStatus>;

    /// Stop then start the instance identified by `id`.
    async fn restart(&self, id: &InstanceId) -> Result<InstanceStatus>;

    /// Return the current runtime status of the instance.
    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus>;

    /// An opaque marker that changes whenever the instance is started, stopped
    /// or rebuilt, whoever does it. Two equal readings mean the instance stayed
    /// in the same run (or the same stop) in between. `None` when the runtime
    /// cannot tell, which callers must read as "may have changed".
    async fn instance_epoch(&self, id: &InstanceId) -> Result<Option<String>> {
        let _ = id;
        Ok(None)
    }

    /// Watch for instance state changes, delivering `(InstanceId, InstanceState)`
    /// the moment a runtime transition is observed (e.g. a pod becoming ready)
    /// rather than on the next poll tick.
    ///
    /// Returns `Some(receiver)` for runtimes with a native change feed (e.g. the
    /// Kubernetes API watch); the caller consumes it as the primary signal and
    /// keeps a slow status poll only as a reconnect backstop. Returns `None` for
    /// runtimes with no watch (e.g. Docker), where the caller must poll `status`.
    /// The default implementation returns `None`.
    async fn watch_status(
        &self,
    ) -> Result<Option<tokio::sync::mpsc::Receiver<(InstanceId, InstanceState)>>> {
        Ok(None)
    }

    /// Return host port and env for the given container port, for building a connection string.
    /// The adapter inspects the instance (e.g. Docker port bindings and container env).
    async fn get_connection_info(
        &self,
        id: &InstanceId,
        compute_port: u16,
    ) -> Result<InstanceConnectionInfo>;

    /// Run the given pre-snapshot commands inside the instance (e.g. database CHECKPOINT).
    /// Commands are executed in order; typically provided by the database provider.
    async fn prepare_for_snapshot(&self, id: &InstanceId, commands: &[String]) -> Result<()>;

    /// Return runtime capabilities (used by domain-level invariants).
    async fn capabilities(&self) -> Result<ComputeCapabilities> {
        Ok(ComputeCapabilities {
            supports_stream_snapshot: false,
            supports_exec_as_root: false,
            db_live_during_snapshot: false,
        })
    }

    /// Execute a shell command inside the running instance.
    ///
    /// If `user` is `Some`, the runtime attempts to execute as that user (e.g. `"0:0"`).
    /// Implementations may return an error if user switching is not supported.
    async fn exec(
        &self,
        _id: &InstanceId,
        _command: &str,
        _user: Option<&str>,
    ) -> Result<ExecOutput> {
        Err(ComputeError::Internal(
            "exec not supported by this compute runtime".into(),
        ))
    }

    /// Node-local deploy-time credential env vars (`name → value`) for an
    /// instance — e.g. the admin password the database was provisioned with.
    ///
    /// Backend-specific: the docker runtime reads the container's env; the
    /// kubernetes runtime reads the per-instance credentials Secret. Callers
    /// (e.g. the tenet PII scan) use this instead of assuming a docker
    /// container exists, so it works under both compute backends.
    ///
    /// # Errors
    /// Returns [`ComputeError`] when the credentials cannot be read. The
    /// default is unsupported so backends that cannot resolve them fail loudly.
    async fn put_file(
        &self,
        _id: &InstanceId,
        _destination_dir: &Path,
        _file_name: &str,
        _content: &[u8],
    ) -> Result<()> {
        Err(ComputeError::Internal(
            "put_file not supported by this compute runtime".into(),
        ))
    }

    async fn read_deploy_credentials(&self, _id: &InstanceId) -> Result<Vec<(String, String)>> {
        Err(ComputeError::Internal(
            "read_deploy_credentials not supported by this compute runtime".into(),
        ))
    }

    /// Describe the connected container runtime (for example Docker or Podman).
    async fn describe_runtime(&self) -> Result<RuntimeDescriptor> {
        Ok(RuntimeDescriptor {
            provider: "docker".to_string(),
            version: "24".to_string(),
        })
    }

    /// Fetch log entries produced by the instance.
    async fn logs(&self, id: &InstanceId, options: LogsOptions) -> Result<Vec<LogEntry>>;

    /// Suspend the instance using the cgroups freezer (or equivalent).
    async fn pause(&self, id: &InstanceId) -> Result<InstanceStatus>;

    /// Resume a previously paused instance.
    async fn unpause(&self, id: &InstanceId) -> Result<InstanceStatus>;

    /// Return the host path bound to the given container data path (e.g. `/var/lib/postgresql/data`).
    /// Used to detect when the container is bound to a different branch's workspace than the current one.
    async fn get_instance_data_mount_host_path(
        &self,
        id: &InstanceId,
        compute_data_path: &str,
    ) -> Result<Option<std::path::PathBuf>>;

    /// Stop the instance if running, then remove it. Used when recreating a container with a new data bind.
    async fn remove_instance(&self, id: &InstanceId) -> Result<()>;

    /// The instances provisioned for the repository at `repo`, found by the
    /// `gfs.repo` mark every provision leaves on them. This is how a caller
    /// finds an instance whose id was never recorded: a provisioning cut off
    /// between creating the instance and writing the runtime config leaves one.
    /// A runtime that cannot search its instances reports none.
    async fn instances_for_repo(&self, _repo: &Path) -> Result<Vec<InstanceId>> {
        Ok(Vec::new())
    }

    /// Stream the contents of `container_path` from inside the running instance
    /// and unpack them into `dest` on the host.
    ///
    /// This is used during `gfs commit` as a permission-safe alternative to the
    /// host-side `cp` used by the storage adapter.  The Docker daemon reads the
    /// bind-mounted directory on behalf of the container process (which may be
    /// root or a different UID), so the host user's read permissions on those
    /// files do not matter.
    ///
    /// The default implementation returns an error; adapters that support this
    /// operation (e.g. [`DockerCompute`]) override it.
    async fn stream_snapshot(
        &self,
        _id: &InstanceId,
        _container_path: &str,
        _dest: &Path,
    ) -> Result<()> {
        Err(ComputeError::Internal(
            "stream_snapshot not supported by this compute runtime".into(),
        ))
    }

    // -----------------------------------------------------------------------
    // Task execution (sidecar / ephemeral instances)
    // -----------------------------------------------------------------------

    /// Return connection info for reaching this instance **from within a linked
    /// task** (see [`run_task`](Self::run_task)).
    ///
    /// In containerised runtimes this typically returns the instance hostname
    /// (container name / IP) and the *container* port (not the mapped host
    /// port). In process-based runtimes it returns `localhost` and the
    /// listening port.
    async fn get_task_connection_info(
        &self,
        id: &InstanceId,
        compute_port: u16,
    ) -> Result<InstanceConnectionInfo>;

    /// Run an ephemeral compute instance to completion.
    ///
    /// The runtime creates a temporary instance from `definition`, executes
    /// `command` (as a shell command, e.g. via `sh -c`), captures stdout /
    /// stderr, and removes the instance once it exits.
    ///
    /// If `linked_to` is `Some`, the runtime ensures network connectivity
    /// between the task and the linked instance (e.g. same Docker network,
    /// same host, etc.).
    ///
    /// `definition.host_data_dir` / `definition.data_dir` are used for
    /// volume-mounting files into / out of the task (e.g. an export dump or
    /// import source).
    async fn run_task(
        &self,
        definition: &ComputeDefinition,
        command: &str,
        linked_to: Option<&InstanceId>,
    ) -> Result<ExecOutput>;
}

pub(crate) fn missing_runtime_error() -> ComputeError {
    ComputeError::Internal("repository has no configured compute runtime".to_string())
}

/// The compute backend for a repository that has no container runtime.
///
/// An embedded provider such as SQLite is a file the CLI opens in-process, so
/// there is no daemon to reach and nothing to construct a client for. Building
/// a real `Compute` for such a repository fails at construction — before the
/// command can decide it did not need one — which is how every tool in a
/// process ends up unusable because one of them might have wanted Docker.
///
/// This stands in instead. Constructing it always succeeds; every call reports
/// that the repository has no runtime, at the point where a runtime is actually
/// required. Callers that never touch compute are unaffected.
#[derive(Debug, Default)]
pub struct NoopCompute;

#[async_trait]
impl Compute for NoopCompute {
    async fn provision(&self, _definition: &ComputeDefinition) -> Result<InstanceId> {
        Err(missing_runtime_error())
    }

    async fn start(&self, _id: &InstanceId, _options: StartOptions) -> Result<InstanceStatus> {
        Err(missing_runtime_error())
    }

    async fn stop(&self, _id: &InstanceId) -> Result<InstanceStatus> {
        Err(missing_runtime_error())
    }

    async fn restart(&self, _id: &InstanceId) -> Result<InstanceStatus> {
        Err(missing_runtime_error())
    }

    async fn status(&self, _id: &InstanceId) -> Result<InstanceStatus> {
        Err(missing_runtime_error())
    }

    async fn get_connection_info(
        &self,
        _id: &InstanceId,
        _compute_port: u16,
    ) -> Result<InstanceConnectionInfo> {
        Err(missing_runtime_error())
    }

    async fn prepare_for_snapshot(&self, _id: &InstanceId, _commands: &[String]) -> Result<()> {
        Err(missing_runtime_error())
    }

    async fn logs(&self, _id: &InstanceId, _options: LogsOptions) -> Result<Vec<LogEntry>> {
        Err(missing_runtime_error())
    }

    async fn pause(&self, _id: &InstanceId) -> Result<InstanceStatus> {
        Err(missing_runtime_error())
    }

    async fn unpause(&self, _id: &InstanceId) -> Result<InstanceStatus> {
        Err(missing_runtime_error())
    }

    async fn get_instance_data_mount_host_path(
        &self,
        _id: &InstanceId,
        _compute_data_path: &str,
    ) -> Result<Option<std::path::PathBuf>> {
        Err(missing_runtime_error())
    }

    async fn remove_instance(&self, _id: &InstanceId) -> Result<()> {
        Err(missing_runtime_error())
    }

    async fn get_task_connection_info(
        &self,
        _id: &InstanceId,
        _compute_port: u16,
    ) -> Result<InstanceConnectionInfo> {
        Err(missing_runtime_error())
    }

    async fn run_task(
        &self,
        _definition: &ComputeDefinition,
        _command: &str,
        _linked_to: Option<&InstanceId>,
    ) -> Result<ExecOutput> {
        Err(missing_runtime_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_state_as_status_str() {
        assert_eq!(InstanceState::Starting.as_status_str(), "starting");
        assert_eq!(InstanceState::Running.as_status_str(), "running");
        assert_eq!(InstanceState::Paused.as_status_str(), "paused");
        assert_eq!(InstanceState::Stopping.as_status_str(), "stopping");
        assert_eq!(InstanceState::Stopped.as_status_str(), "stopped");
        assert_eq!(InstanceState::Restarting.as_status_str(), "restarting");
        assert_eq!(InstanceState::Failed.as_status_str(), "failed");
        assert_eq!(InstanceState::Unknown.as_status_str(), "unknown");
    }

    #[test]
    fn instance_file_target_accepts_a_plain_name_in_an_absolute_directory() {
        let dir = Path::new("/var/lib/postgresql/data/.guepard_extensions");
        assert!(validate_instance_file_target(dir, "vector-0.8.7.tar.zst").is_ok());
        assert!(validate_instance_file_target(dir, "installed.json").is_ok());
    }

    #[test]
    fn instance_file_target_refuses_a_directory_that_is_relative_or_climbs_or_needs_quoting() {
        for dir in [
            "data",
            "",
            "/data/../etc",
            "/data/a b",
            "/data/$(id)",
            "/data/'x'",
        ] {
            let refused = validate_instance_file_target(Path::new(dir), "a.json");
            assert!(
                matches!(&refused, Err(ComputeError::Internal(m)) if m.contains("destination")),
                "{dir}"
            );
        }
    }

    #[test]
    fn instance_file_target_refuses_a_name_that_is_empty_hidden_nested_or_needs_quoting() {
        for name in ["", ".", "..", ".hidden", "a/b", "a b", "a;b", "a$b"] {
            let refused = validate_instance_file_target(Path::new("/data"), name);
            assert!(
                matches!(&refused, Err(ComputeError::Internal(m)) if m.contains("file name")),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn put_file_is_unsupported_unless_the_runtime_implements_it() {
        let refused = NoopCompute
            .put_file(&InstanceId("x".into()), Path::new("/data"), "a.json", b"{}")
            .await;
        assert!(matches!(&refused, Err(ComputeError::Internal(m)) if m.contains("not supported")));
    }

    #[test]
    fn instance_id_display() {
        let id = InstanceId("abc-123".into());
        assert_eq!(id.to_string(), "abc-123");
    }

    #[test]
    fn logs_options_default() {
        let opts = LogsOptions::default();
        assert!(opts.tail.is_none());
        assert!(opts.since.is_none());
        assert!(opts.stdout);
        assert!(opts.stderr);
    }

    #[test]
    fn compute_error_display() {
        assert_eq!(
            ComputeError::NotFound("x".into()).to_string(),
            "instance not found: 'x'"
        );
        assert_eq!(
            ComputeError::AlreadyExists("y".into()).to_string(),
            "instance already exists: 'y'"
        );
        assert_eq!(
            ComputeError::NotRunning("z".into()).to_string(),
            "instance is not running: 'z'"
        );
        assert_eq!(
            ComputeError::AlreadyRunning("a".into()).to_string(),
            "instance is already running: 'a'"
        );
        assert_eq!(
            ComputeError::AlreadyPaused("b".into()).to_string(),
            "instance is already paused: 'b'"
        );
        assert_eq!(
            ComputeError::NotPaused("c".into()).to_string(),
            "instance is not paused: 'c'"
        );
        assert_eq!(
            ComputeError::Internal("msg".into()).to_string(),
            "internal error: msg"
        );
        assert_eq!(
            ComputeError::NotAvailable("runtime unreachable".into()).to_string(),
            "runtime unreachable"
        );
    }

    #[test]
    fn compute_error_docker_mount_failed() {
        let path = PathBuf::from("/tmp/test");
        let err = ComputeError::docker_mount_failed(path.clone(), "invalid mount config".into());
        let err_str = err.to_string();
        assert!(err_str.contains("cannot mount"));
        assert!(err_str.contains("/tmp/test"));
        assert!(err_str.contains("invalid mount config"));
        assert!(err_str.contains("Solutions:"));
        assert!(err_str.contains("--output-dir .gfs/exports"));

        match err {
            ComputeError::DockerMountFailed {
                path: err_path,
                reason,
                suggestion,
            } => {
                assert_eq!(err_path, path);
                assert_eq!(reason, "invalid mount config");
                assert!(suggestion.contains("Solutions:"));
            }
            _ => panic!("Expected DockerMountFailed"),
        }
    }

    #[test]
    fn compute_resources_rejects_a_zero_cpu_floor() {
        // Zero is not "a small reservation"; it is no reservation, which is the
        // state this type exists to move databases out of.
        let err = ComputeResources::try_new(0, 512).unwrap_err();
        assert!(
            matches!(err, ComputeError::InvalidResourceSpec(ref m) if m.contains("cpu_millicores")),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn compute_resources_rejects_a_zero_memory_ceiling() {
        let err = ComputeResources::try_new(500, 0).unwrap_err();
        assert!(
            matches!(err, ComputeError::InvalidResourceSpec(ref m) if m.contains("memory_mb")),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn compute_resources_accepts_a_plausible_class() {
        let r = ComputeResources::try_new(500, 2048).expect("valid class rejected");
        assert_eq!(r.cpu_millicores, 500);
        assert_eq!(r.memory_mb, 2048);
    }

    #[test]
    fn compute_resources_round_trips_through_json() {
        let r = ComputeResources::try_new(1250, 4096).unwrap();
        let back: ComputeResources =
            serde_json::from_str(&serde_json::to_string(&r).unwrap()).expect("round trip failed");
        assert_eq!(back, r);
    }

    #[test]
    fn definition_without_a_resources_key_still_deserialises() {
        // The shape a definition had before this field existed: every persisted
        // definition and every in-flight payload from an older binary looks
        // like this, and must still parse.
        //
        // What actually keeps `resources` optional is its `Option`, not its
        // `#[serde(default)]` — serde already treats a missing `Option<T>` as
        // `None`, and this test still passes with that attribute deleted
        // (checked). The attribute is kept for symmetry with `labels`, where it
        // is load-bearing: delete *that* one and this test fails with
        // `missing field \`labels\`` (also checked). So this guards the
        // contract, not the annotation.
        let json = r#"{
            "image": "postgres:17",
            "env": [],
            "ports": [],
            "data_dir": "/var/lib/postgresql/data",
            "host_data_dir": null,
            "user": null,
            "logs_dir": null,
            "conf_dir": null,
            "args": []
        }"#;

        let def: ComputeDefinition = serde_json::from_str(json).expect("old definition rejected");

        assert!(def.resources.is_none());
        assert!(def.labels.is_empty());
        assert_eq!(def.image, "postgres:17");
    }

    #[test]
    fn definition_round_trips_with_a_declaration() {
        let json = serde_json::to_string(&ComputeDefinition {
            image: "postgres:17".into(),
            env: vec![],
            ports: vec![],
            data_dir: PathBuf::from("/var/lib/postgresql/data"),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
            labels: Default::default(),
            resources: Some(ComputeResources::try_new(625, 1024).unwrap()),
        })
        .unwrap();

        let back: ComputeDefinition = serde_json::from_str(&json).unwrap();

        let r = back.resources.expect("declaration lost in the round trip");
        assert_eq!(r.cpu_millicores, 625);
        assert_eq!(r.memory_mb, 1024);
    }

    #[test]
    fn deserialize_bypasses_the_constructor() {
        // Documented behaviour, pinned so nobody later mistakes `try_new` for a
        // validating boundary: a zero arrives intact off the wire, which is why
        // the adapter — not this type — decides what a zero means.
        let zeroed: ComputeResources =
            serde_json::from_str(r#"{"cpu_millicores":0,"memory_mb":0}"#).unwrap();
        assert_eq!(zeroed.cpu_millicores, 0);
        assert_eq!(zeroed.memory_mb, 0);
    }
}
