//! Docker adapter for the [`Compute`] port.
//!
//! Implements lifecycle management of Docker containers via the Bollard async
//! client, which connects to the local Docker daemon over the Unix socket (or
//! named pipe on Windows) by default.
//!
//! # Limitations
//!
//! * Log timestamps are taken from the Docker log frame header (when
//!   `timestamps=true`); otherwise the current UTC time is used as a fallback.
//! * On Windows, host bind paths are normalized (extended `\\?\` prefixes are
//!   stripped) so Docker’s bind parser does not mis-handle `host:container` specs.

mod error;

use std::io::ErrorKind;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt};
use gfs_domain::ports::compute::{
    Compute, ComputeCapabilities, ComputeDefinition, ComputeError, ComputeResources, ExecOutput,
    InstanceConnectionInfo, InstanceId, InstanceState, InstanceStatus, LogEntry, LogStream,
    LogsOptions, Result, RuntimeDescriptor, StartOptions,
};
use gfs_domain::utils::pg_hba::{
    LOCAL_LOGIN_RULES, REMOTE_LOGIN_RULE, SEALED_HBA_DIR, SEALED_HBA_FILE, SEALED_HBA_PATH,
    hba_file_content,
};
use gfs_domain::utils::pgpass::{
    MANAGEMENT_PGPASS_DIR, MANAGEMENT_PGPASS_FILE, MANAGEMENT_PGPASS_PATH, PGPASSFILE_ENV,
    POSTGRES_PASSWORD_ENV, pgpass_line,
};
use tracing::instrument;

use crate::error::{classify, classify_with_mount_path};

/// Reject tar paths that could escape `dest` (`..`, absolute components, etc.).
fn tar_stripped_path_is_safe(stripped: &Path) -> bool {
    if stripped.as_os_str().is_empty() {
        return false;
    }
    for c in stripped.components() {
        match c {
            std::path::Component::Normal(_) | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return false,
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return false,
        }
    }
    true
}

/// Validate a symlink target: must be non-empty, relative, and contain no `..` or root components.
fn tar_link_target_is_safe(target: &Path) -> bool {
    !target.as_os_str().is_empty()
        && !target.is_absolute()
        && target.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

const RUN_AS_ENV: &str = "GFS_RUN_AS";
const MANAGED_LABEL: &str = "gfs.managed";
const REPO_LABEL: &str = "gfs.repo";
const RUN_AS_IMAGE_LABEL: &str = "run.guepard.gfs.run_as";
const ROOT_USER: &str = "0:0";

#[derive(Debug, PartialEq, Eq)]
struct ContainerIdentity {
    start_user: Option<String>,
    run_as: Option<String>,
}

fn container_identity(user: Option<String>, image_drops_to_run_as: bool) -> ContainerIdentity {
    match user {
        Some(run_as) if image_drops_to_run_as && !is_root_user(&run_as) => ContainerIdentity {
            start_user: Some(ROOT_USER.to_string()),
            run_as: Some(run_as),
        },
        start_user => ContainerIdentity {
            start_user,
            run_as: None,
        },
    }
}

fn run_as_from_env(env: &[String]) -> Option<String> {
    env.iter()
        .find_map(|entry| entry.strip_prefix(RUN_AS_ENV)?.strip_prefix('='))
        .filter(|run_as| !run_as.is_empty())
        .map(str::to_string)
}

/// Host path string suitable for Docker bind mounts. Verbatim Windows paths
/// (`\\?\...`) break Docker’s `host:container` parsing; map them to normal paths.
fn host_path_for_docker_bind(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        let s = s.as_ref();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{}", rest);
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return rest.to_string();
        }
        s.to_string()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

fn resolve_host_bind_path(path: &Path) -> Result<std::path::PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(ComputeError::Io)?
            .join(path)
    };

    Ok(absolute.canonicalize().unwrap_or(absolute))
}

/// Container memory limit in bytes for a definition's declared resources, or
/// `None` when it declares none. Mirrors the k8s adapter's
/// `resource_requirements_for`: memory is a hard limit (the container cannot
/// exceed it, so an OOM stays contained), while CPU is left unbounded -- Docker
/// has no request/floor concept and k8s leaves CPU burstable. A zero in either
/// dimension is "no declaration", not a 0-byte limit.
fn memory_limit_bytes(resources: Option<ComputeResources>) -> Option<i64> {
    let declared = resources?;
    if declared.cpu_millicores == 0 || declared.memory_mb == 0 {
        return None;
    }
    Some(i64::from(declared.memory_mb) * 1024 * 1024)
}

/// Host alias every container gets, mapped to the Docker host.
///
/// Docker Desktop provides `host.docker.internal` implicitly. colima and
/// podman-machine do not -- inside a colima container no host alias resolves at
/// all, only the gateway address -- so anything reaching back to a service on
/// the host fails there with `could not translate host name`. A clone seeded
/// from a host-local source is exactly that case.
///
/// `host-gateway` is resolved by the daemon to whatever the host is on that
/// engine, so requesting it explicitly costs nothing where the alias already
/// exists and supplies it where it does not.
const HOST_ALIAS: &str = "host.docker.internal:host-gateway";

/// Subdirectory of the bind-mounted data dir used as PGDATA when the bind-mount
/// root is presented to the container as root-owned.
///
/// On `podman-machine` and on colima (macOS), the host data dir reaches the container through
/// a virtiofs bind mount whose *mount point* is presented to the container as
/// root-owned (`0:0`) and cannot be `chmod`'d by the unprivileged uid the
/// database runs as. `initdb` (and the stock postgres entrypoint) require PGDATA
/// to be `0700`, so pointing PGDATA at the mount root fails with
/// `could not change permissions of directory ... Operation not permitted`.
///
/// A directory the container *creates inside* the mount is owned by the
/// container uid and IS `chmod`-able, so we redirect PGDATA one level down into
/// this subdirectory. The host still snapshots/restores the whole bind-mounted
/// dir (now containing `<subdir>/`), so the copy-on-write commit model is
/// unchanged — the data simply lives one directory deeper on both sides.
const POSTGRES_BIND_PGDATA_SUBDIR: &str = "pgdata";

/// Compute the effective PGDATA value for a single env var, redirecting it into
/// [`POSTGRES_BIND_PGDATA_SUBDIR`] only when all of the following hold:
///
/// * the bind-mount root is presented to the container as root-owned
///   (`root_owned_bind_root`) -- true for podman-machine and colima, both of
///   which reach the host over virtiofs; false for Docker Desktop, whose file
///   sharing presents the mount as the requesting container's uid,
/// * the container has a host bind mount (`has_bind`),
/// * the var is `PGDATA`, and
/// * `PGDATA` currently points exactly at the bind-mount root (`data_dir`).
///
/// Returns `Some(new_pgdata)` when the redirect applies, else `None` (leave the
/// value untouched). Non-`PGDATA` vars always return `None`.
/// The user a container should run as, or `None` for the image default.
///
/// A bind root presented as root-owned (podman-machine, colima's `virtiofs`)
/// cannot be written by an unprivileged host uid, so pinning the container to
/// one makes the image's own initialisation fail before the database exists.
/// Running as the image default lets the entrypoint create and chown the data
/// directory as root and then drop privileges itself, which is what the
/// Kubernetes path already relies on.
///
/// `root` is kept: it can always write the mount, and callers ask for it
/// deliberately for repair tasks. Everything is kept when there is no bind
/// mount, or when the mount root is chownable.
fn container_user(
    root_owned_bind_root: bool,
    has_bind: bool,
    requested: Option<&str>,
) -> Option<String> {
    let requested = requested?;
    if !has_bind || !root_owned_bind_root || is_root_user(requested) {
        return Some(requested.to_owned());
    }
    None
}

fn with_declared_group(requested: Option<&str>, declared_group: Option<i64>) -> Option<String> {
    let requested = requested?;
    match declared_group {
        Some(group) if !is_root_user(requested) => {
            let uid = requested.split(':').next().unwrap_or(requested);
            Some(format!("{uid}:{group}"))
        }
        _ => Some(requested.to_owned()),
    }
}

/// Whether a docker `--user` value names uid 0, in `uid`, `uid:gid` or `root` form.
fn is_root_user(user: &str) -> bool {
    let uid = user.split(':').next().unwrap_or(user).trim();
    uid == "0" || uid.eq_ignore_ascii_case("root")
}

const INSTANCE_RUN_DIR: &str = "gfs-run";
const PGPASS_HOST_DIR: &str = "pg";
const HBA_HOST_DIR: &str = "hba";

fn image_to_pull(definition: &ComputeDefinition) -> String {
    definition
        .profile
        .published_image
        .as_ref()
        .and_then(|published| published.reference_for(&definition.image))
        .unwrap_or_else(|| definition.image.clone())
}

struct ImagePullFailure {
    local: String,
    image: String,
    source: bollard::errors::Error,
}

impl std::fmt::Display for ImagePullFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed to pull image '{}': {}",
            self.image, self.source
        )?;
        if self.image != self.local {
            write!(
                formatter,
                " (no local image '{}' either; build it to use your own)",
                self.local
            )?;
        }
        Ok(())
    }
}

fn is_postgres_image(image: &str) -> bool {
    image.to_ascii_lowercase().contains("postgres")
}

fn management_password(env: &[gfs_domain::ports::compute::EnvVar]) -> Option<&str> {
    env.iter()
        .find(|var| var.name == POSTGRES_PASSWORD_ENV)
        .and_then(|var| var.default.as_deref())
}

fn instance_run_dir(host_data_dir: Option<&Path>) -> Result<PathBuf> {
    let host_data_dir = host_data_dir.ok_or_else(|| {
        ComputeError::Internal(
            "a PostgreSQL database needs a host data directory: its management password file \
             is kept beside it"
                .to_string(),
        )
    })?;
    let data_dir = resolve_host_bind_path(host_data_dir)?;
    data_dir
        .parent()
        .map(|workspace| workspace.join(INSTANCE_RUN_DIR))
        .ok_or_else(|| {
            ComputeError::Internal(
                "the host data directory has no parent to hold the management password file"
                    .to_string(),
            )
        })
}

fn refuse_linked_run_files(run_dir: &Path) -> Result<()> {
    let hba_dir = run_dir.join(HBA_HOST_DIR);
    for path in [
        run_dir.to_path_buf(),
        run_dir.join(PGPASS_HOST_DIR),
        hba_dir.join(SEALED_HBA_FILE),
        hba_dir,
    ] {
        if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
            return Err(ComputeError::NotAvailable(format!(
                "'{}' is a symbolic link; refusing to write or mount what it points to",
                path.display()
            )));
        }
    }
    Ok(())
}

fn repo_holding_workspace(data_dir: &Path) -> Option<PathBuf> {
    data_dir
        .ancestors()
        .find(|dir| dir.ends_with(".gfs/workspaces"))
        .and_then(|workspaces| workspaces.parent()?.parent())
        .map(Path::to_path_buf)
}

fn is_host_data_mount(mount: &bollard::models::MountPoint) -> bool {
    let is_engine_volume = mount.typ == Some(bollard::models::MountPointTypeEnum::VOLUME);
    let holds_run_files = mount.source.as_deref().is_some_and(|source| {
        Path::new(source)
            .components()
            .any(|part| part.as_os_str() == INSTANCE_RUN_DIR)
    });
    !is_engine_volume && !holds_run_files
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn replace_owner_read_only_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let staging = path.with_extension("staging");
    match std::fs::remove_file(&staging) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o400);
    }
    let mut file = options.open(&staging)?;
    file.write_all(content)?;
    file.sync_all()?;
    std::fs::rename(&staging, path)
}

fn write_management_password_file(run_dir: &Path, password: Option<&str>) -> Result<PathBuf> {
    let password_dir = run_dir.join(PGPASS_HOST_DIR);
    create_private_dir(&password_dir).map_err(ComputeError::Io)?;
    let line = password.and_then(pgpass_line).unwrap_or_default();
    replace_owner_read_only_file(&password_dir.join(MANAGEMENT_PGPASS_FILE), line.as_bytes())
        .map_err(ComputeError::Io)?;
    Ok(password_dir)
}

fn make_readable_by_the_server_user(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn write_sealed_hba_file(run_dir: &Path) -> Result<PathBuf> {
    let hba_dir = run_dir.join(HBA_HOST_DIR);
    let hba_file = hba_dir.join(SEALED_HBA_FILE);
    let rules = [&LOCAL_LOGIN_RULES[..], &[REMOTE_LOGIN_RULE]].concat();
    std::fs::create_dir_all(&hba_dir)
        .and_then(|()| make_readable_by_the_server_user(&hba_dir, 0o755))
        .and_then(|()| std::fs::write(&hba_file, hba_file_content(&rules)))
        .and_then(|()| make_readable_by_the_server_user(&hba_file, 0o644))
        .map_err(ComputeError::Io)?;
    Ok(hba_dir)
}

fn pgdata_redirect(
    root_owned_bind_root: bool,
    has_bind: bool,
    name: &str,
    value: &str,
    container_data_dir: &str,
) -> Option<String> {
    if root_owned_bind_root
        && has_bind
        && name == "PGDATA"
        && !value.is_empty()
        && value.trim_end_matches('/') == container_data_dir.trim_end_matches('/')
    {
        Some(format!(
            "{}/{}",
            value.trim_end_matches('/'),
            POSTGRES_BIND_PGDATA_SUBDIR
        ))
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// DockerCompute
// ---------------------------------------------------------------------------

/// Compute adapter backed by a local Docker daemon via [`bollard`].
#[derive(Debug, Clone)]
pub struct DockerCompute {
    docker: bollard::Docker,
    /// Optional platform override (e.g. `"linux/amd64"`) for pulling/creating
    /// containers — lets an amd64-only image run on arm64 under emulation.
    platform: Option<String>,
}

fn is_gfs_container(
    name: &str,
    labels: Option<&std::collections::HashMap<String, String>>,
) -> bool {
    // Containers made before gfs set labels are known by the name it gave them.
    name.trim_start_matches('/').starts_with("gfs-")
        || labels.is_some_and(|labels| labels.contains_key(MANAGED_LABEL))
}

fn new_container_name(prefix: &str) -> String {
    let created_at = chrono::Utc::now().timestamp_millis();
    let random = &uuid::Uuid::new_v4().simple().to_string()[..8];
    format!("{prefix}-{created_at}-{random}")
}

impl DockerCompute {
    async fn refuse_unmanaged(&self, id: &InstanceId) -> Result<()> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        let labels = info.config.as_ref().and_then(|c| c.labels.as_ref());
        if is_gfs_container(info.name.as_deref().unwrap_or_default(), labels) {
            return Ok(());
        }
        Err(ComputeError::NotAvailable(format!(
            "the container '{id}' was not created by gfs; refusing to change it"
        )))
    }

    /// Set a platform override (e.g. `"linux/amd64"`) applied when pulling and
    /// creating containers. Useful for images lacking a native-arch manifest.
    pub fn with_platform(mut self, platform: Option<String>) -> Self {
        self.platform = platform;
        self
    }

    /// Connect to the local Docker daemon using platform defaults
    /// (`/var/run/docker.sock` on Unix, named pipe on Windows).
    ///
    /// Returns an error if the socket cannot be opened (e.g. Docker is not
    /// running or the socket path has wrong permissions).
    pub fn new() -> std::result::Result<Self, ComputeError> {
        match bollard::Docker::connect_with_local_defaults() {
            Ok(docker) => Ok(Self {
                docker,
                platform: None,
            }),
            Err(default_err) => {
                #[cfg(unix)]
                if let Some(socket_path) = Self::podman_socket_path() {
                    let socket = socket_path.to_string_lossy();

                    if let Ok(docker) = bollard::Docker::connect_with_unix(
                        socket.as_ref(),
                        120,
                        bollard::API_DEFAULT_VERSION,
                    ) {
                        return Ok(Self {
                            docker,
                            platform: None,
                        });
                    }

                    let socket_uri = format!("unix://{}", socket);
                    if let Ok(docker) = bollard::Docker::connect_with_unix(
                        &socket_uri,
                        120,
                        bollard::API_DEFAULT_VERSION,
                    ) {
                        return Ok(Self {
                            docker,
                            platform: None,
                        });
                    }
                }

                tracing::debug!("Docker connect error: {default_err}");
                Err(ComputeError::NotAvailable(Self::format_connection_error(
                    &default_err,
                )))
            }
        }
    }

    /// Convert a bollard connection error into a user-friendly error message.
    /// Detects common connection failure scenarios and provides actionable hints.
    pub fn format_connection_error(err: &bollard::errors::Error) -> String {
        let err_str = err.to_string();
        let err_lower = err_str.to_ascii_lowercase();

        let is_connection_error = err_lower.contains("connect")
            || err_lower.contains("connection refused")
            || err_lower.contains("connection reset")
            || err_lower.contains("no such file")
            || err_lower.contains("socket not found")
            || err_lower.contains("permission denied")
            || err_lower.contains("hyper legacy client");

        if !is_connection_error {
            return format!("Docker connection error: {}", err_str);
        }

        let is_permission_error =
            err_lower.contains("permission denied") || err_lower.contains("access denied");

        let is_socket_missing = err_lower.contains("no such file")
            || err_lower.contains("socket not found")
            || err_lower.contains("cannot connect");

        #[cfg(unix)]
        let hints = if is_permission_error {
            vec![
                "Docker/Podman daemon is running but current user lacks permissions",
                "Add your user to the docker group: sudo usermod -aG docker $USER",
                "Or run with sudo (not recommended for security)",
                "For Podman rootless: ensure podman socket is accessible",
            ]
        } else if is_socket_missing {
            vec![
                "Docker/Podman daemon is not running",
                "Start Docker: sudo systemctl start docker (or start Docker Desktop)",
                "Start Podman: systemctl --user start podman.socket (for rootless)",
                "Verify: docker ps or podman ps",
            ]
        } else {
            vec![
                "Docker/Podman daemon is not accessible",
                "Check if Docker/Podman service is running",
                "Verify socket permissions: ls -l /var/run/docker.sock",
                "For Podman rootless: check XDG_RUNTIME_DIR/podman/podman.sock",
            ]
        };

        #[cfg(windows)]
        let hints = vec![
            "Docker Desktop is not running",
            "Start Docker Desktop from the Start menu",
            "Verify Docker is running: docker ps",
        ];

        format!(
            "GFS was not able to connect to Docker/Podman.\n\n\
            Check the following:\n{}\n\n\
            Original error: {}",
            hints
                .iter()
                .map(|h| format!("- {}", h))
                .collect::<Vec<_>>()
                .join("\n"),
            err_str
        )
    }

    #[cfg(unix)]
    fn podman_socket_path() -> Option<std::path::PathBuf> {
        let from_xdg = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .map(|dir| dir.join("podman").join("podman.sock"));

        if let Some(path) = from_xdg
            && path.exists()
        {
            return Some(path);
        }

        if let Some(uid) = std::env::var_os("UID") {
            let path = std::path::PathBuf::from(format!(
                "/run/user/{}/podman/podman.sock",
                uid.to_string_lossy()
            ));
            if path.exists() {
                return Some(path);
            }
        }

        None
    }

    async fn bind_mount_spec(&self, host_path: &str, container_path: &str) -> String {
        Self::format_bind_spec(self.is_podman_engine().await, host_path, container_path)
    }

    /// Build the `host:container[:opts]` bind spec. Podman commonly requires
    /// SELinux relabeling and uid/gid remapping for bind mounts, so we append
    /// `:Z,U` there. Kept Podman-specific so Docker behavior stays unchanged.
    fn format_bind_spec(is_podman: bool, host_path: &str, container_path: &str) -> String {
        if is_podman {
            format!("{}:{}:Z,U", host_path, container_path)
        } else {
            format!("{}:{}", host_path, container_path)
        }
    }

    fn format_read_only_bind_spec(
        is_podman: bool,
        host_path: &str,
        container_path: &str,
    ) -> String {
        if is_podman {
            format!("{}:{}:ro,Z,U", host_path, container_path)
        } else {
            format!("{}:{}:ro", host_path, container_path)
        }
    }

    /// Whether this engine presents a host bind mount to the container as
    /// root-owned, so the database's unprivileged uid cannot `chmod` the mount
    /// root.
    ///
    /// True for podman-machine and for colima: both reach the macOS host over
    /// virtiofs, which maps host-owned files to `0:0` inside the guest. Docker
    /// Desktop's file sharing presents the mount as the requesting container's
    /// uid, so it needs no redirect and gets none.
    ///
    /// Detected rather than configured, because the symptom -- `initdb: could
    /// not change permissions of directory ... Operation not permitted` --
    /// names neither the engine nor the cause.
    async fn has_root_owned_bind_root(&self, is_podman: bool) -> bool {
        is_podman || self.is_colima_engine().await
    }

    /// Colima identifies itself by the VM's name in `docker info`; its version
    /// string is a stock Docker one, so the Podman check cannot see it.
    async fn is_colima_engine(&self) -> bool {
        let Ok(info) = self.docker.info().await else {
            return false;
        };
        info.name
            .as_deref()
            .map(|n| n.eq_ignore_ascii_case("colima"))
            .unwrap_or(false)
    }

    async fn is_podman_engine(&self) -> bool {
        let Ok(version) = self.docker.version().await else {
            return false;
        };

        if version
            .version
            .as_deref()
            .map(|v| v.to_ascii_lowercase().contains("podman"))
            .unwrap_or(false)
        {
            return true;
        }

        version
            .components
            .unwrap_or_default()
            .iter()
            .any(|component| component.name.to_ascii_lowercase().contains("podman"))
    }

    async fn describe_runtime_impl(&self) -> Result<RuntimeDescriptor> {
        let version = self.docker.version().await.map_err(|e| classify("", e))?;

        let is_podman = version
            .version
            .as_deref()
            .map(|v| v.to_ascii_lowercase().contains("podman"))
            .unwrap_or(false)
            || version
                .components
                .as_ref()
                .into_iter()
                .flat_map(|components| components.iter())
                .any(|component| component.name.to_ascii_lowercase().contains("podman"));

        Ok(RuntimeDescriptor {
            provider: if is_podman { "podman" } else { "docker" }.to_string(),
            version: version.version.unwrap_or_else(|| {
                if is_podman {
                    "unknown".to_string()
                } else {
                    "24".to_string()
                }
            }),
        })
    }

    fn is_container_running(info: &bollard::models::ContainerInspectResponse) -> bool {
        if info.state.as_ref().and_then(|s| s.running).unwrap_or(false) {
            return true;
        }

        info.state
            .as_ref()
            .and_then(|s| s.status.as_ref())
            .map(|s| format!("{s:?}").to_ascii_lowercase().contains("running"))
            .unwrap_or(false)
    }

    async fn wait_for_stable_start(&self, id: &InstanceId) -> Result<InstanceStatus> {
        let mut last = self.status(id).await?;
        for _ in 0..5 {
            match last.state {
                InstanceState::Stopped | InstanceState::Failed => {
                    return Err(ComputeError::Internal(format!(
                        "container '{}' exited during startup (exit {:?})",
                        id.0, last.exit_code
                    )));
                }
                _ => {}
            }

            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            last = self.status(id).await?;
        }

        match last.state {
            InstanceState::Stopped | InstanceState::Failed => Err(ComputeError::Internal(format!(
                "container '{}' exited during startup (exit {:?})",
                id.0, last.exit_code
            ))),
            _ => {
                self.wait_for_ready_ports(id).await;
                Ok(last)
            }
        }
    }

    /// Confirm the container's data directory and its bind source are the same
    /// directory, and fail loudly when they are not.
    ///
    /// A container VM shares only part of the host filesystem: colima shares
    /// `$HOME`, not `/tmp` or the macOS per-user temp directory. A bind mount
    /// whose source lies outside that set is not refused -- the path is created
    /// inside the VM instead, so the database writes there, the host directory
    /// stays empty, and nothing reports a problem. The container is healthy and
    /// accepts connections; only the workspace gfs snapshots is empty.
    ///
    /// Divergence is read rather than predicted: if the container has written
    /// files the host cannot see, the two are not the same directory. An empty
    /// container directory proves nothing either way and is left alone.
    async fn verify_bind_mount_is_shared(&self, id: &InstanceId) -> Result<()> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        let Some((source, destination)) = info
            .mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|m| is_host_data_mount(m))
            .find_map(|m| match (m.source.as_deref(), m.destination.as_deref()) {
                (Some(source), Some(destination)) if !source.is_empty() => {
                    Some((source.to_owned(), destination.to_owned()))
                }
                _ => None,
            })
        else {
            return Ok(());
        };

        let inside = self
            .run_exec_command(id, &format!("ls -A {destination} | wc -l"), None, None)
            .await
            .ok()
            .and_then(|out| out.stdout.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if inside == 0 {
            return Ok(());
        }

        let on_host = std::fs::read_dir(&source)
            .map(|entries| entries.count())
            .unwrap_or(0);
        if on_host > 0 {
            return Ok(());
        }

        Err(ComputeError::Internal(format!(
            "the container wrote {inside} entries to '{destination}' but the host \
directory it is mounted from is empty: '{source}' is not shared with the \
container runtime's virtual machine, so the database's files never reach this \
machine and a commit would capture nothing. Move the repository inside a shared \
directory (the home directory is shared by default), or add this path to the \
runtime's mounts."
        )))
    }

    async fn wait_for_ready_ports(&self, id: &InstanceId) {
        let Ok(info) = self.docker.inspect_container(&id.0, None).await else {
            return;
        };

        let host_ports: Vec<u16> = info
            .network_settings
            .as_ref()
            .and_then(|settings| settings.ports.as_ref())
            .into_iter()
            .flat_map(|ports| ports.values())
            .flatten()
            .flatten()
            .filter_map(|binding| binding.host_port.as_deref())
            .filter_map(|port| port.parse::<u16>().ok())
            .collect();

        if host_ports.is_empty() {
            return;
        }

        for _ in 0..40 {
            let mut all_ready = true;

            for port in &host_ports {
                let ipv4_ready = tokio::net::TcpStream::connect(("127.0.0.1", *port))
                    .await
                    .is_ok();
                let ipv6_ready = tokio::net::TcpStream::connect(("::1", *port)).await.is_ok();

                if !ipv4_ready && !ipv6_ready {
                    all_ready = false;
                    break;
                }
            }

            if all_ready {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                return;
            }

            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Compute implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl Compute for DockerCompute {
    #[instrument(skip(self, definition))]
    async fn provision(&self, definition: &ComputeDefinition) -> Result<InstanceId> {
        use std::collections::HashMap;

        if definition.profile.extension.is_some() {
            return Err(ComputeError::NotAvailable(
                "an instance extension needs the kubernetes runtime".into(),
            ));
        }

        let image = self.resolve_image(definition).await.map_err(|failure| {
            ComputeError::Internal(format!(
                "{failure}{}",
                if self.platform.is_none() {
                    " (if the image lacks a manifest for your architecture, retry with --platform linux/amd64)"
                } else {
                    ""
                }
            ))
        })?;

        let image_name = image.to_ascii_lowercase();
        let prefix = if let Some(prefix) = definition.profile.name_prefix.as_deref() {
            prefix
        } else if image_name.contains("mysql") {
            "gfs-mysql"
        } else if image_name.contains("clickhouse") {
            "gfs-clickhouse"
        } else {
            "gfs-postgres"
        };
        let name = match definition.profile.instance_name.clone() {
            Some(name) => name,
            None => new_container_name(prefix),
        };
        // Detect Podman once: it drives both the PGDATA redirect below and the
        // bind-mount options. Docker paths are entirely unaffected.
        // Two different questions: podman needs its own bind syntax, while the
        // PGDATA redirect turns on how the mount root's ownership is presented.
        let is_podman = self.is_podman_engine().await;
        let root_owned_bind_root = self.has_root_owned_bind_root(is_podman).await;
        // Only podman-machine needs PGDATA moved into a subdirectory. Colima does
        // not: once the container is not pinned to an unprivileged uid, the image
        // entrypoint chowns the mount root itself and initialises the database
        // there, which keeps the workspace -- and therefore every snapshot taken
        // from it -- the same shape on every runtime.
        let needs_pgdata_redirect = is_podman;
        let has_bind = definition.host_data_dir.is_some();
        let container_data_dir = definition.data_dir.to_string_lossy().into_owned();

        let mut env: Vec<String> = definition
            .env
            .iter()
            .map(|e| {
                let value = e.default.as_deref().unwrap_or("");
                // On podman-machine (macOS) the bind-mount root cannot be
                // chmod'd by the DB uid, so PGDATA must live in a container-
                // created subdirectory. See `podman_pgdata_redirect`.
                match pgdata_redirect(
                    needs_pgdata_redirect,
                    has_bind,
                    &e.name,
                    value,
                    &container_data_dir,
                ) {
                    Some(redirected) => format!("{}={}", e.name, redirected),
                    None => format!("{}={}", e.name, value),
                }
            })
            .collect();

        let mut port_bindings = HashMap::new();
        for p in &definition.ports {
            let key = format!("{}/tcp", p.compute_port);
            let host_port = p
                .host_port
                .map(|port| port.to_string())
                .unwrap_or_else(|| "0".to_string());
            let binding = bollard::service::PortBinding {
                host_ip: Some(String::new()),
                host_port: Some(host_port),
            };
            port_bindings.insert(key, Some(vec![binding]));
        }

        let mut args = definition.args.clone();
        let mut binds = Vec::new();
        if let Some(ref host_data) = definition.host_data_dir {
            let host_path = host_path_for_docker_bind(&resolve_host_bind_path(host_data)?);
            binds.push(Self::format_bind_spec(
                is_podman,
                &host_path,
                &container_data_dir,
            ));
        }
        if is_postgres_image(&image) {
            let run_dir = instance_run_dir(definition.host_data_dir.as_deref())?;
            refuse_linked_run_files(&run_dir)?;
            let password_dir =
                write_management_password_file(&run_dir, management_password(&definition.env))?;
            binds.push(Self::format_read_only_bind_spec(
                is_podman,
                &host_path_for_docker_bind(&password_dir),
                MANAGEMENT_PGPASS_DIR,
            ));
            env.push(format!("{PGPASSFILE_ENV}={MANAGEMENT_PGPASS_PATH}"));
            let hba_dir = write_sealed_hba_file(&run_dir)?;
            binds.push(Self::format_bind_spec(
                is_podman,
                &host_path_for_docker_bind(&hba_dir),
                SEALED_HBA_DIR,
            ));
            args.push("-c".to_string());
            args.push(format!("hba_file={SEALED_HBA_PATH}"));
        }

        let host_config = bollard::service::HostConfig {
            binds: if binds.is_empty() { None } else { Some(binds) },
            port_bindings: Some(port_bindings),
            extra_hosts: Some(vec![HOST_ALIAS.to_string()]),
            memory: memory_limit_bytes(definition.resources),
            // No swap, as under a Kubernetes limit. Left unset, Docker lets the
            // container swap as much again, so the limit would not bind.
            memory_swap: memory_limit_bytes(definition.resources),
            ..Default::default()
        };

        let identity = container_identity(
            container_user(
                root_owned_bind_root,
                has_bind,
                with_declared_group(
                    definition.user.as_deref(),
                    definition.profile.host_user_group,
                )
                .as_deref(),
            ),
            self.image_drops_to_run_as(&image).await,
        );
        let env: Vec<String> = env
            .into_iter()
            .chain(
                identity
                    .run_as
                    .iter()
                    .map(|run_as| format!("{RUN_AS_ENV}={run_as}")),
            )
            .collect();

        let config = bollard::models::ContainerCreateBody {
            image: Some(image.clone()),
            env: Some(env),
            exposed_ports: Some(
                definition
                    .ports
                    .iter()
                    .map(|p| format!("{}/tcp", p.compute_port))
                    .collect(),
            ),
            host_config: Some(host_config),
            user: identity.start_user,
            cmd: if args.is_empty() { None } else { Some(args) },
            labels: Some(
                std::iter::once((MANAGED_LABEL.to_string(), "true".to_string()))
                    .chain(definition.labels.clone())
                    .collect(),
            ),
            ..Default::default()
        };

        let mut create_builder =
            bollard::query_parameters::CreateContainerOptionsBuilder::default().name(&name);
        if let Some(p) = self.platform.as_deref() {
            create_builder = create_builder.platform(p);
        }
        let options = create_builder.build();

        let mount_path = definition.host_data_dir.clone();
        let _create = self
            .docker
            .create_container(Some(options), config)
            .await
            .map_err(|e| classify_with_mount_path(&name, e, mount_path))?;

        // Store the container name in config (not the ID) so that after restart/recreate
        // the same name can be used to look up the container; Docker assigns a new ID on recreate.
        Ok(InstanceId(name))
    }

    #[instrument(skip(self, _options))]
    async fn start(&self, id: &InstanceId, _options: StartOptions) -> Result<InstanceStatus> {
        self.docker
            .start_container(
                &id.0,
                None::<bollard::query_parameters::StartContainerOptions>,
            )
            .await
            .map_err(|e| classify(&id.0, e))?;
        let status = self.wait_for_stable_start(id).await?;
        self.verify_bind_mount_is_shared(id).await?;
        Ok(status)
    }

    #[instrument(skip(self))]
    async fn stop(&self, id: &InstanceId) -> Result<InstanceStatus> {
        self.refuse_unmanaged(id).await?;
        self.docker
            .stop_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        self.wait_until_not_running(id).await?;
        self.status(id).await
    }

    #[instrument(skip(self))]
    async fn restart(&self, id: &InstanceId) -> Result<InstanceStatus> {
        self.refuse_unmanaged(id).await?;
        self.docker
            .restart_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        let status = self.wait_for_stable_start(id).await?;
        self.verify_bind_mount_is_shared(id).await?;
        Ok(status)
    }

    #[instrument(skip(self))]
    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;

        let state = info.state.as_ref();

        let docker_state_str = state
            .and_then(|s| s.status.as_ref())
            .map(|s| format!("{s:?}").to_ascii_lowercase());

        let instance_state = match docker_state_str.as_deref() {
            Some(s) if s.contains("running") => InstanceState::Running,
            Some(s) if s.contains("paused") => InstanceState::Paused,
            Some(s) if s.contains("restarting") => InstanceState::Restarting,
            Some(s) if s.contains("exited") || s.contains("stopped") => InstanceState::Stopped,
            Some(s) if s.contains("dead") => InstanceState::Failed,
            Some(s) if s.contains("created") => InstanceState::Starting,
            Some(s) if s.contains("removing") => InstanceState::Stopping,
            _ => InstanceState::Unknown,
        };

        let pid = state
            .and_then(|s| s.pid)
            .and_then(|p| if p > 0 { Some(p as u32) } else { None });

        let started_at = state
            .and_then(|s| s.started_at.as_deref())
            .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.with_timezone(&chrono::Utc));

        let exit_code = state.and_then(|s| s.exit_code).map(|c| c as i32);

        // Return the actual container ID from Docker so the UI shows the current ID
        // (config stores the container name for stable lookup across restarts).
        let display_id = info.id.as_deref().unwrap_or(&id.0).to_string();

        Ok(InstanceStatus {
            id: InstanceId(display_id),
            state: instance_state,
            pid,
            started_at,
            exit_code,
        })
    }

    #[instrument(skip(self, id, compute_port))]
    async fn get_connection_info(
        &self,
        id: &InstanceId,
        compute_port: u16,
    ) -> Result<InstanceConnectionInfo> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;

        let port_key = format!("{}/tcp", compute_port);
        let host_port = info
            .network_settings
            .as_ref()
            .and_then(|n| n.ports.as_ref())
            .and_then(|p| p.get(&port_key))
            .and_then(|b| b.as_ref())
            .and_then(|v| v.first())
            .and_then(|b| b.host_port.as_ref())
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(compute_port);

        let env = info
            .config
            .as_ref()
            .and_then(|c| c.env.as_ref())
            .map(|e| {
                e.iter()
                    .filter_map(|s| {
                        let (k, v) = s.split_once('=')?;
                        Some((k.to_string(), v.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(InstanceConnectionInfo {
            host: "127.0.0.1".to_string(),
            port: host_port,
            env,
        })
    }

    #[instrument(skip(self, commands))]
    async fn prepare_for_snapshot(&self, id: &InstanceId, commands: &[String]) -> Result<()> {
        for cmd in commands {
            if cmd.trim().is_empty() {
                continue;
            }
            let out = self.run_exec_command(id, cmd, Some("0:0"), None).await?;
            if out.exit_code != 0 {
                return Err(ComputeError::Internal(format!(
                    "prepare_for_snapshot command failed (exit {}): {}\nstderr: {}",
                    out.exit_code,
                    cmd,
                    out.stderr.trim()
                )));
            }
        }

        if self.is_podman_engine().await
            && let Some(data_mount) = self.get_instance_data_mount_container_path(id).await?
        {
            // Rootless Podman can map container-owned data files to subordinate UIDs
            // on the host. Ensure they are host-readable before filesystem snapshot.
            let escaped = data_mount.replace('\'', "'\"'\"'");
            let chmod_cmd = format!("chmod -R a+rX '{}'", escaped);
            let out = self
                .run_exec_command(id, &chmod_cmd, Some("0:0"), None)
                .await?;
            if out.exit_code != 0 {
                return Err(ComputeError::Internal(format!(
                    "prepare_for_snapshot chmod failed (exit {}): {}\nstderr: {}",
                    out.exit_code,
                    chmod_cmd,
                    out.stderr.trim()
                )));
            }
        }

        Ok(())
    }

    async fn describe_runtime(&self) -> Result<RuntimeDescriptor> {
        self.describe_runtime_impl().await
    }

    async fn capabilities(&self) -> Result<ComputeCapabilities> {
        Ok(ComputeCapabilities {
            supports_stream_snapshot: true,
            supports_exec_as_root: true,
            // Docker `pause()` freezes the container/database, so schema
            // extraction must run strictly before the snapshot.
            db_live_during_snapshot: false,
        })
    }

    async fn exec(&self, id: &InstanceId, command: &str, user: Option<&str>) -> Result<ExecOutput> {
        self.run_exec_command(id, command, user, None).await
    }

    #[instrument(skip(self, command, stdin))]
    async fn exec_with_stdin(
        &self,
        id: &InstanceId,
        command: &str,
        stdin: &[u8],
        user: Option<&str>,
    ) -> Result<ExecOutput> {
        self.run_exec_command(id, command, user, Some(stdin)).await
    }

    #[instrument(skip(self))]
    async fn read_deploy_credentials(&self, id: &InstanceId) -> Result<Vec<(String, String)>> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        let env = info
            .config
            .and_then(|c| c.env)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|s| {
                s.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        Ok(env)
    }

    #[instrument(skip(self))]
    async fn logs(&self, id: &InstanceId, options: LogsOptions) -> Result<Vec<LogEntry>> {
        let since_secs = options.since.map(|dt| dt.timestamp() as i32).unwrap_or(0);

        let tail = options
            .tail
            .map(|n| n.to_string())
            .unwrap_or_else(|| "all".to_string());

        let bollard_opts = bollard::query_parameters::LogsOptionsBuilder::default()
            .stdout(options.stdout)
            .stderr(options.stderr)
            .since(since_secs)
            .tail(&tail)
            .timestamps(true)
            .build();

        let mut stream = self.docker.logs(&id.0, Some(bollard_opts));
        let mut entries = Vec::new();

        while let Some(item) = stream.next().await {
            let output = item.map_err(|e| classify(&id.0, e))?;

            let (stream_type, bytes) = match output {
                bollard::container::LogOutput::StdOut { message } => (LogStream::Stdout, message),
                bollard::container::LogOutput::StdErr { message } => (LogStream::Stderr, message),
                bollard::container::LogOutput::Console { message } => (LogStream::Stdout, message),
                bollard::container::LogOutput::StdIn { .. } => continue,
            };

            let raw = String::from_utf8_lossy(&bytes);

            // Docker prepends an RFC 3339 timestamp followed by a space when
            // `timestamps=true` is set. Split it off to populate LogEntry.
            let parts: Vec<&str> = raw.splitn(2, ' ').collect();
            let (timestamp, message) = if parts.len() == 2 {
                let ts = chrono::DateTime::parse_from_rfc3339(parts[0])
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .unwrap_or_else(|_| chrono::Utc::now());
                (ts, parts[1].to_owned())
            } else {
                (chrono::Utc::now(), raw.into_owned())
            };

            entries.push(LogEntry {
                timestamp,
                stream: stream_type,
                message,
            });
        }

        Ok(entries)
    }

    #[instrument(skip(self))]
    async fn pause(&self, id: &InstanceId) -> Result<InstanceStatus> {
        self.refuse_unmanaged(id).await?;
        self.docker
            .pause_container(&id.0)
            .await
            .map_err(|e| classify(&id.0, e))?;
        self.status(id).await
    }

    #[instrument(skip(self))]
    async fn unpause(&self, id: &InstanceId) -> Result<InstanceStatus> {
        self.docker
            .unpause_container(&id.0)
            .await
            .map_err(|e| classify(&id.0, e))?;
        self.status(id).await
    }

    async fn repos_using_instance(&self, id: &InstanceId) -> Result<Vec<PathBuf>> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        let labelled = info
            .config
            .and_then(|config| config.labels)
            .and_then(|mut labels| labels.remove(REPO_LABEL))
            .map(PathBuf::from);
        let mounted = info
            .mounts
            .into_iter()
            .flatten()
            .filter_map(|mount| mount.source)
            .filter_map(|source| repo_holding_workspace(Path::new(&source)));
        Ok(labelled.into_iter().chain(mounted).collect())
    }

    async fn get_instance_data_mount_host_path(
        &self,
        id: &InstanceId,
        compute_data_path: &str,
    ) -> Result<Option<std::path::PathBuf>> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;

        let binds = info
            .host_config
            .as_ref()
            .and_then(|h| h.binds.as_ref())
            .into_iter()
            .flatten();

        let container_path_normalized = compute_data_path.trim_end_matches('/');
        for bind in binds {
            let parts: Vec<&str> = bind.splitn(3, ':').collect();
            if parts.len() >= 2 {
                let host = parts[0];
                let container = parts[1].trim_end_matches('/');
                if container == container_path_normalized {
                    return Ok(Some(std::path::PathBuf::from(host)));
                }
            }
        }
        Ok(None)
    }

    async fn is_published_on(
        &self,
        id: &InstanceId,
        compute_port: u16,
        host_port: u16,
    ) -> Result<bool> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        // A stopped container has no published ports, only the bindings it was created with.
        let bindings = info
            .host_config
            .and_then(|host| host.port_bindings)
            .and_then(|mut ports| ports.remove(&format!("{compute_port}/tcp")))
            .flatten()
            .unwrap_or_default();
        Ok(bindings
            .iter()
            .any(|binding| binding.host_port.as_deref() == Some(&host_port.to_string())))
    }

    async fn remove_instance(&self, id: &InstanceId) -> Result<()> {
        self.refuse_unmanaged(id).await?;
        let _ = self.docker.stop_container(&id.0, None).await;
        let _ = self.wait_until_not_running(id).await;
        self.docker
            .remove_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Task execution (sidecar / ephemeral instances)
    // -----------------------------------------------------------------------

    #[instrument(skip(self))]
    async fn get_task_connection_info(
        &self,
        id: &InstanceId,
        compute_port: u16,
    ) -> Result<InstanceConnectionInfo> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;

        if !Self::is_container_running(&info) {
            return Err(ComputeError::NotRunning(id.0.clone()));
        }

        // Get the container IP on its first available network.
        let ip = info
            .network_settings
            .as_ref()
            .and_then(|n| n.networks.as_ref())
            .and_then(|nets| nets.values().next())
            .and_then(|net| net.ip_address.as_ref())
            .filter(|ip| !ip.is_empty())
            .cloned()
            .ok_or_else(|| {
                ComputeError::Internal(format!(
                    "instance has no task-reachable network IP: '{}'",
                    id.0
                ))
            })?;

        // Reuse the env extraction logic from get_connection_info.
        let env = info
            .config
            .as_ref()
            .and_then(|c| c.env.as_ref())
            .map(|e| {
                e.iter()
                    .filter_map(|s| {
                        let (k, v) = s.split_once('=')?;
                        Some((k.to_string(), v.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok(InstanceConnectionInfo {
            host: ip,
            port: compute_port,
            env,
        })
    }

    #[instrument(skip(self, definition, command))]
    async fn run_task(
        &self,
        definition: &ComputeDefinition,
        command: &str,
        linked_to: Option<&InstanceId>,
    ) -> Result<ExecOutput> {
        let image = self
            .resolve_image(definition)
            .await
            .map_err(|failure| classify(&failure.image, failure.source))?;

        // 2. Resolve the network of the linked instance so the task can reach it.
        let linked_network = if let Some(target) = linked_to {
            let info = self
                .docker
                .inspect_container(&target.0, None)
                .await
                .map_err(|e| classify(&target.0, e))?;
            if !Self::is_container_running(&info) {
                return Err(ComputeError::NotRunning(target.0.clone()));
            }

            let network = info
                .network_settings
                .as_ref()
                .and_then(|n| n.networks.as_ref())
                .and_then(|nets| nets.keys().next().cloned())
                .ok_or_else(|| {
                    ComputeError::Internal(format!(
                        "instance has no network for task linking: '{}'",
                        target.0
                    ))
                })?;

            Some(network)
        } else {
            None
        };

        // 3. Build environment variables.
        let env: Vec<String> = definition
            .env
            .iter()
            .map(|e| {
                let value = e.default.as_deref().unwrap_or("");
                format!("{}={}", e.name, value)
            })
            .collect();

        // 4. Bind mounts for data exchange.
        let task_root_owned_bind_root = self
            .has_root_owned_bind_root(self.is_podman_engine().await)
            .await;
        let mut binds = Vec::new();
        if let Some(ref host_data) = definition.host_data_dir {
            let host_path = host_path_for_docker_bind(&resolve_host_bind_path(host_data)?);
            let container_path = definition.data_dir.to_string_lossy();
            binds.push(self.bind_mount_spec(&host_path, &container_path).await);
        }

        let host_config = bollard::service::HostConfig {
            binds: if binds.is_empty() { None } else { Some(binds) },
            extra_hosts: Some(vec![HOST_ALIAS.to_string()]),
            ..Default::default()
        };

        // 5. Create the task container with entrypoint overridden to sh -c.
        let task_name = new_container_name("gfs-task");

        let config = bollard::models::ContainerCreateBody {
            image: Some(image.clone()),
            env: Some(env),
            host_config: Some(host_config),
            entrypoint: Some(vec!["sh".into(), "-c".into()]),
            cmd: Some(vec![command.to_string()]),
            // Honour the user override from the definition (e.g. "0:0" for
            // root-level repair tasks); an unprivileged uid is dropped where the
            // bind root is root-owned, for the reason in `container_user`.
            user: container_user(
                task_root_owned_bind_root,
                definition.host_data_dir.is_some(),
                definition.user.as_deref(),
            ),
            ..Default::default()
        };

        let create_opts = bollard::query_parameters::CreateContainerOptionsBuilder::default()
            .name(&task_name)
            .build();

        let mount_path = definition.host_data_dir.clone();
        self.docker
            .create_container(Some(create_opts), config)
            .await
            .map_err(|e| classify_with_mount_path(&task_name, e, mount_path))?;

        // 6. Connect to the linked instance's network if needed.
        if let Some(network) = &linked_network {
            let connect_opts = bollard::models::NetworkConnectRequest {
                container: task_name.clone(),
                ..Default::default()
            };
            self.docker
                .connect_network(network, connect_opts)
                .await
                .map_err(|e| classify(&task_name, e))?;
        }

        // 7. Start the container, wait for exit, capture output, clean up.
        //    On any failure after start, we still try to remove the container.
        let result = async {
            self.docker
                .start_container(
                    &task_name,
                    None::<bollard::query_parameters::StartContainerOptions>,
                )
                .await
                .map_err(|e| classify(&task_name, e))?;

            // Wait for the container to finish.
            let task_id = InstanceId(task_name.clone());
            self.wait_until_not_running(&task_id).await?;

            // Capture stdout/stderr from logs.
            let log_opts = bollard::query_parameters::LogsOptionsBuilder::default()
                .stdout(true)
                .stderr(true)
                .build();

            let mut stream = self.docker.logs(&task_name, Some(log_opts));
            let mut stdout = String::new();
            let mut stderr = String::new();

            while let Some(item) = stream.next().await {
                let output = item.map_err(|e| classify(&task_name, e))?;
                match output {
                    bollard::container::LogOutput::StdOut { message } => {
                        stdout.push_str(&String::from_utf8_lossy(&message));
                    }
                    bollard::container::LogOutput::StdErr { message } => {
                        stderr.push_str(&String::from_utf8_lossy(&message));
                    }
                    _ => {}
                }
            }

            // Get exit code.
            let info = self
                .docker
                .inspect_container(&task_name, None)
                .await
                .map_err(|e| classify(&task_name, e))?;

            let exit_code = info.state.as_ref().and_then(|s| s.exit_code).unwrap_or(-1) as i32;

            Ok(ExecOutput {
                exit_code,
                stdout,
                stderr,
            })
        }
        .await;

        // 8. Always remove the task container (best effort).
        let _ = self.docker.remove_container(&task_name, None).await;

        result
    }

    /// Stream a container's data directory out through `docker cp` and extract
    /// it into `dest`. Used as the permission-denied fallback when the host
    /// user cannot read files inside a bind-mounted container data dir.
    ///
    /// # Equivalence vs host-path snapshots
    ///
    /// On restore, a snapshot produced by this function must be
    /// indistinguishable from one produced by `storage.snapshot` (the host-path
    /// `cp --reflink=auto -a`). Three properties are worth spelling out:
    ///
    /// * **Directory modes.** This function chmods created directories to `0755`
    ///   during extraction; the host path preserves whatever mode cp `-a` copied.
    ///   Both converge because `FileStorage::snapshot` / `finalize_snapshot`
    ///   runs `chmod -R u+rX,u-w,go-rwx` on the final tree, normalizing every
    ///   directory to `0500` regardless of the starting mode.
    /// * **Ownership.** This function extracts files as the host user running
    ///   gfs. The host path preserves the container UID (e.g. `postgres:999`).
    ///   The two diverge on disk in the snapshot, but `pre_start_repair_data_dir`
    ///   in the checkout use case chowns the restored workspace to the target
    ///   UID on every container start, so restored DB state is equivalent.
    /// * **Hard-link topology.** Both paths preserve hard links (`cp -a` honors
    ///   them; tar archives encode hard-link entries, which we recreate via
    ///   `std::fs::hard_link`). Divergence can only occur if the hard-link
    ///   target hasn't been extracted yet (treated as a hard error — see the
    ///   `InvalidData` branch below) or if `hard_link` fails with EXDEV — which
    ///   is effectively unreachable because `src` and `dest_path` both live
    ///   under `dest`. A `warn!` fires if the EXDEV branch ever runs.
    ///
    /// Mode/permission clamps on individual file entries are intentionally
    /// suppressed via `set_preserve_permissions(false)` because tar headers
    /// from Docker may contain UID-specific modes the host user cannot stat;
    /// the final mode is established by `finalize_snapshot`.
    #[instrument(skip(self))]
    async fn stream_snapshot(
        &self,
        id: &InstanceId,
        container_path: &str,
        dest: &Path,
    ) -> Result<()> {
        let opts = bollard::query_parameters::DownloadFromContainerOptionsBuilder::default()
            .path(container_path)
            .build();

        let dest = dest.to_path_buf();

        // std::io::pipe() gives a synchronous (reader, writer) pair backed by
        // an OS pipe — no heap allocation of the full archive.
        // The writer end is fed from the async bollard stream; the reader end
        // is consumed by `tar::Archive` inside a blocking thread.  Both sides
        // run concurrently so back-pressure is handled by the OS pipe buffer.
        let (pipe_reader, mut pipe_writer) = std::io::pipe().map_err(ComputeError::Io)?;

        // Spawn the blocking unpack side first so the reader is already
        // consuming when the writer starts filling the pipe.
        let unpack = tokio::task::spawn_blocking(move || -> std::io::Result<usize> {
            use std::io;
            #[cfg(unix)]
            use std::os::unix::fs::PermissionsExt;

            fn chmod_best_effort(path: &std::path::Path, mode: u32) {
                #[cfg(unix)]
                {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
                }
                #[cfg(not(unix))]
                {
                    let _ = mode;
                    let _ = path;
                }
            }

            fn repair_tree_for_removal(path: &std::path::Path) {
                #[cfg(unix)]
                {
                    if let Ok(md) = std::fs::symlink_metadata(path) {
                        if md.is_dir() {
                            chmod_best_effort(path, 0o700);
                            if let Ok(rd) = std::fs::read_dir(path) {
                                for e in rd.flatten() {
                                    repair_tree_for_removal(&e.path());
                                }
                            }
                        } else {
                            chmod_best_effort(path, 0o600);
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                }
            }

            // If a partial snapshot dir exists (from a failed host-side `cp` or a prior
            // interrupted stream_snapshot run), repair any 000-mode dirs that would block
            // traversal, then remove the whole tree so the fresh tar stream unpacks cleanly.
            if dest.exists() {
                repair_tree_for_removal(&dest);
                let _ = std::fs::remove_dir_all(&dest);
            }
            std::fs::create_dir_all(&dest)?;
            chmod_best_effort(&dest, 0o755);

            let mut archive = tar::Archive::new(pipe_reader);
            archive.set_preserve_permissions(false);
            let mut files = 0usize;
            for entry in archive.entries()? {
                let mut entry = entry?;
                let ty = entry.header().entry_type();

                // Compute path components for all entry types.
                let raw_path = entry.path()?.into_owned();
                // Strip the leading directory component Docker always adds.
                let stripped: PathBuf = raw_path.components().skip(1).collect();
                if stripped.as_os_str().is_empty() {
                    continue;
                }
                if !tar_stripped_path_is_safe(&stripped) {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!("refusing unsafe tar path: {}", stripped.display()),
                    ));
                }
                let dest_path = dest.join(&stripped);

                if ty.is_symlink() {
                    let raw_target = entry
                        .header()
                        .link_name()?
                        .ok_or_else(|| {
                            io::Error::new(
                                ErrorKind::InvalidData,
                                format!(
                                    "stream_snapshot: symlink '{}' has no link target",
                                    stripped.display()
                                ),
                            )
                        })?
                        .into_owned();

                    if !tar_link_target_is_safe(&raw_target) {
                        // Absolute or parent-escaping targets are legitimate in some DB setups
                        // (e.g. PostgreSQL external tablespaces: pg_tblspc/<oid> → /mnt/...).
                        // Capture the symlink as-is so the directory structure is preserved,
                        // but warn that the target itself is not included in this snapshot.
                        tracing::warn!(
                            symlink = %stripped.display(),
                            target = %raw_target.display(),
                            "stream_snapshot: symlink points outside container data dir; \
                             capturing dangling link (target is not snapshotted)"
                        );
                    }
                    if let Some(parent) = dest_path.parent() {
                        std::fs::create_dir_all(parent)?;
                        chmod_best_effort(parent, 0o755);
                    }
                    #[cfg(unix)]
                    {
                        std::os::unix::fs::symlink(&raw_target, &dest_path)?;
                        continue;
                    }
                    #[cfg(not(unix))]
                    return Err(io::Error::new(
                        ErrorKind::Unsupported,
                        "stream_snapshot: symlinks not supported on this platform",
                    ));
                }

                if ty.is_hard_link() {
                    let raw_link = entry
                        .header()
                        .link_name()?
                        .ok_or_else(|| {
                            io::Error::new(
                                ErrorKind::InvalidData,
                                format!(
                                    "stream_snapshot: hard link '{}' has no source",
                                    stripped.display()
                                ),
                            )
                        })?
                        .into_owned();
                    let link_stripped: PathBuf = raw_link.components().skip(1).collect();
                    if !tar_stripped_path_is_safe(&link_stripped) {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            format!(
                                "stream_snapshot: hard link '{}' points to unsafe path",
                                stripped.display()
                            ),
                        ));
                    }
                    let src = dest.join(&link_stripped);
                    if !src.exists() {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            format!(
                                "stream_snapshot: hard link '{}' references '{}' which has \
                                 not yet been extracted — tar stream is out of order or the \
                                 archive is incomplete. This can happen with certain Docker \
                                 versions that emit links before their source; retrying the \
                                 commit or upgrading Docker typically resolves it",
                                stripped.display(),
                                link_stripped.display()
                            ),
                        ));
                    }
                    if let Some(parent) = dest_path.parent() {
                        std::fs::create_dir_all(parent)?;
                        chmod_best_effort(parent, 0o755);
                    }
                    match std::fs::hard_link(&src, &dest_path) {
                        Ok(()) => {}
                        Err(e) if e.kind() != ErrorKind::PermissionDenied => {
                            // Cross-device link (EXDEV), unsupported filesystem, etc.:
                            // fall back to a regular copy so the snapshot still succeeds.
                            //
                            // This branch should be effectively unreachable: `src` and
                            // `dest_path` are both below `dest` (the snapshot root), so
                            // they share a filesystem. If this fires, the operator has
                            // pointed `.gfs/snapshots/` at a path that crosses a mount
                            // boundary — which breaks the hard-link topology guarantee
                            // vs the host-snapshot path. Surfacing at `warn!` makes the
                            // rare event observable in production logs.
                            tracing::warn!(
                                source = %src.display(),
                                dest = %dest_path.display(),
                                error = %e,
                                "stream_snapshot: hard_link failed — falling back to copy; \
                                 snapshot's hard-link topology will differ from the source \
                                 (possible if .gfs/snapshots/ spans a mount boundary)"
                            );
                            std::fs::copy(&src, &dest_path)?;
                        }
                        Err(e) => return Err(e),
                    }
                    files += 1;
                    continue;
                }

                // Positive allow-list: at this point we've already handled symlinks and
                // hard links. Anything remaining must be a directory or a regular file
                // (`is_file()` covers both `Regular` and `Continuous`). Block, char, fifo,
                // and any future exotic type would otherwise fall through to
                // `entry.unpack()` and could create device nodes on the host — a container
                // compromise vector. Reject them explicitly.
                if !ty.is_dir() && !ty.is_file() {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        format!(
                            "stream_snapshot: refusing to extract unexpected tar entry \
                             type {:?} for '{}'; database workspaces must contain only \
                             regular files, directories, symlinks, and hard links",
                            ty,
                            stripped.display()
                        ),
                    ));
                }

                if ty.is_dir() {
                    std::fs::create_dir_all(&dest_path)?;
                    chmod_best_effort(&dest_path, 0o755);
                } else {
                    if let Some(parent) = dest_path.parent() {
                        std::fs::create_dir_all(parent)?;
                        chmod_best_effort(parent, 0o755);
                    }
                    entry.unpack(&dest_path)?;
                    files += 1;
                }
            }
            Ok(files)
        });

        // Drive the bollard stream into the pipe writer on the async side.
        let container_name = id.0.clone();
        let mut stream = self.docker.download_from_container(&id.0, Some(opts));
        let write_result: Result<()> = async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| classify(&container_name, e))?;
                pipe_writer.write_all(&chunk).map_err(ComputeError::Io)?;
            }
            Ok(())
        }
        .await;

        // Drop writer so the reader sees EOF and the unpack task can finish.
        drop(pipe_writer);

        let files = unpack
            .await
            .map_err(|e| ComputeError::Internal(format!("tar unpack task panicked: {e}")))?
            .map_err(ComputeError::Io)?;

        // Surface any stream error after the unpack has drained.
        // Also guard against an empty archive — zero files means Docker returned
        // an empty (or header-only) tar, which would commit an empty snapshot and
        // cause the database to reinitialize on the next checkout (data loss).
        if files == 0 {
            return Err(ComputeError::Internal(format!(
                "stream_snapshot: container '{container_path}' produced an empty archive \
                 (0 regular files extracted); refusing to commit empty snapshot",
                container_path = container_path,
            )));
        }
        //
        // When `tar::Archive` reaches the end-of-archive markers it may stop reading
        // even if the Docker stream still has trailing padding bytes. That closes the
        // read end of the pipe and can produce a BrokenPipe on the writer.
        // This is harmless as long as extraction completed successfully.
        if let Err(e) = write_result {
            match &e {
                ComputeError::Io(ioe) if ioe.kind() == std::io::ErrorKind::BrokenPipe => {}
                _ => return Err(e),
            }
        }

        tracing::info!(
            container = %id.0,
            container_path,
            files,
            "stream_snapshot: unpacked tar archive from container"
        );
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

impl DockerCompute {
    // A registry pull of a locally built image with no upstream can block ~30s on
    // auth before failing, so the local image is looked up before any pull.
    async fn resolve_image(
        &self,
        definition: &ComputeDefinition,
    ) -> std::result::Result<String, ImagePullFailure> {
        if self.docker.inspect_image(&definition.image).await.is_ok() {
            return Ok(definition.image.clone());
        }
        let image = image_to_pull(definition);
        if image != definition.image && self.docker.inspect_image(&image).await.is_ok() {
            return Ok(image);
        }
        let mut pull_options =
            bollard::query_parameters::CreateImageOptionsBuilder::default().from_image(&image);
        if let Some(platform) = self.platform.as_deref() {
            pull_options = pull_options.platform(platform);
        }
        match self
            .docker
            .create_image(Some(pull_options.build()), None, None)
            .try_collect::<Vec<_>>()
            .await
        {
            Ok(_) => Ok(image),
            Err(_) if self.docker.inspect_image(&image).await.is_ok() => Ok(image),
            Err(source) => Err(ImagePullFailure {
                local: definition.image.clone(),
                image,
                source,
            }),
        }
    }

    async fn image_drops_to_run_as(&self, image: &str) -> bool {
        self.docker
            .inspect_image(image)
            .await
            .ok()
            .and_then(|inspected| inspected.config)
            .and_then(|config| config.labels)
            .is_some_and(|labels| labels.contains_key(RUN_AS_IMAGE_LABEL))
    }

    async fn run_as_user(&self, id: &InstanceId) -> Option<String> {
        let inspected = self.docker.inspect_container(&id.0, None).await.ok()?;
        run_as_from_env(&inspected.config?.env?)
    }

    async fn run_exec_command(
        &self,
        id: &InstanceId,
        cmd: &str,
        user: Option<&str>,
        stdin: Option<&[u8]>,
    ) -> Result<ExecOutput> {
        // Per-stream capture ceiling. Sized to hold large schema-extraction output
        // (metadata JSON + `pg_dump` DDL for big databases, run via `exec` during
        // commit), not just the tiny CHECKPOINT/probe output this was originally
        // written for. Output beyond this is truncated with a marker rather than
        // buffered unbounded.
        const MAX_CAPTURE_BYTES: usize = 64 * 1024 * 1024;

        let user = match user {
            Some(explicit) => Some(explicit.to_string()),
            None => self.run_as_user(id).await,
        };
        let opts = bollard::exec::CreateExecOptions {
            cmd: Some(vec!["sh".into(), "-c".into(), cmd.to_string()]),
            attach_stdin: Some(stdin.is_some()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            user,
            ..Default::default()
        };
        let exec = self
            .docker
            .create_exec(&id.0, opts)
            .await
            .map_err(|e| classify(&id.0, e))?;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut stdout_truncated = false;
        let mut stderr_truncated = false;
        match self
            .docker
            .start_exec(&exec.id, None::<bollard::exec::StartExecOptions>)
            .await
            .map_err(|e| classify(&id.0, e))?
        {
            bollard::exec::StartExecResults::Attached { output, mut input } => {
                if let Some(bytes) = stdin {
                    use tokio::io::AsyncWriteExt;
                    input.write_all(bytes).await.map_err(ComputeError::Io)?;
                    input.shutdown().await.map_err(ComputeError::Io)?;
                }
                let mut output = output;
                while let Some(item) = output.next().await {
                    let f = item.map_err(|e| classify(&id.0, e))?;
                    match f {
                        bollard::container::LogOutput::StdOut { message }
                        | bollard::container::LogOutput::Console { message } => {
                            if stdout.len() < MAX_CAPTURE_BYTES {
                                let remaining = MAX_CAPTURE_BYTES - stdout.len();
                                stdout.extend_from_slice(&message[..message.len().min(remaining)]);
                            } else {
                                stdout_truncated = true;
                            }
                        }
                        bollard::container::LogOutput::StdErr { message } => {
                            if stderr.len() < MAX_CAPTURE_BYTES {
                                let remaining = MAX_CAPTURE_BYTES - stderr.len();
                                stderr.extend_from_slice(&message[..message.len().min(remaining)]);
                            } else {
                                stderr_truncated = true;
                            }
                        }
                        bollard::container::LogOutput::StdIn { .. } => {}
                    }
                }
            }
            bollard::exec::StartExecResults::Detached => {}
        }

        let inspect = self
            .docker
            .inspect_exec(&exec.id)
            .await
            .map_err(|e| classify(&id.0, e))?;

        let mut stdout_s = String::from_utf8_lossy(&stdout).into_owned();
        let mut stderr_s = String::from_utf8_lossy(&stderr).into_owned();
        if stdout_truncated {
            stdout_s.push_str("\n<stdout truncated>\n");
        }
        if stderr_truncated {
            stderr_s.push_str("\n<stderr truncated>\n");
        }

        Ok(ExecOutput {
            exit_code: inspect
                .exit_code
                .and_then(|c| i32::try_from(c).ok())
                .unwrap_or(-1),
            stdout: stdout_s,
            stderr: stderr_s,
        })
    }

    async fn get_instance_data_mount_container_path(
        &self,
        id: &InstanceId,
    ) -> Result<Option<String>> {
        let info = self
            .docker
            .inspect_container(&id.0, None)
            .await
            .map_err(|e| classify(&id.0, e))?;

        let binds = info
            .host_config
            .as_ref()
            .and_then(|h| h.binds.as_ref())
            .into_iter()
            .flatten();

        for bind in binds {
            let parts: Vec<&str> = bind.splitn(3, ':').collect();
            if parts.len() >= 2 {
                return Ok(Some(parts[1].trim_end_matches('/').to_string()));
            }
        }

        Ok(None)
    }

    /// Wait until the container has reached a not-running state (e.g. exited).
    /// Use after stop_container so the snapshot or remove happens only once the container is fully stopped.
    async fn wait_until_not_running(&self, id: &InstanceId) -> Result<()> {
        let wait_opts = bollard::query_parameters::WaitContainerOptionsBuilder::default()
            .condition("not-running")
            .build();
        let mut stream = self.docker.wait_container(&id.0, Some(wait_opts));
        if let Some(item) = stream.next().await
            && let Err(e) = item
        {
            use bollard::errors::Error as BollardError;
            // DockerContainerWaitError means the container exited (possibly with non-zero code).
            // Treat as success so run_task can capture logs and exit code for the caller.
            if matches!(e, BollardError::DockerContainerWaitError { .. }) {
                return Ok(());
            }
            let msg = format!("Docker container wait error: {e:?}");
            return Err(ComputeError::Internal(msg));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tar_safety_tests {
    use super::tar_link_target_is_safe;
    use std::path::Path;

    #[test]
    fn relative_target_is_safe() {
        assert!(tar_link_target_is_safe(Path::new("pg_wal")));
        assert!(tar_link_target_is_safe(Path::new("./sub/dir")));
    }

    #[test]
    fn empty_target_is_unsafe() {
        assert!(!tar_link_target_is_safe(Path::new("")));
    }

    #[test]
    fn absolute_target_is_unsafe() {
        assert!(!tar_link_target_is_safe(Path::new("/tmp/external-wal")));
    }

    #[test]
    fn parent_dir_component_is_unsafe() {
        assert!(!tar_link_target_is_safe(Path::new("../escape")));
        assert!(!tar_link_target_is_safe(Path::new("a/../../b")));
    }
}

#[cfg(test)]
mod container_identity_tests {
    use super::{ContainerIdentity, container_identity, run_as_from_env};

    #[test]
    fn an_unprivileged_user_starts_as_root_and_is_handed_over_when_the_image_drops_to_it() {
        assert_eq!(
            container_identity(Some("501:20".to_string()), true),
            ContainerIdentity {
                start_user: Some("0:0".to_string()),
                run_as: Some("501:20".to_string()),
            }
        );
    }

    #[test]
    fn the_user_is_kept_when_the_image_does_not_drop_to_it() {
        assert_eq!(
            container_identity(Some("501:20".to_string()), false),
            ContainerIdentity {
                start_user: Some("501:20".to_string()),
                run_as: None,
            }
        );
    }

    #[test]
    fn root_and_the_image_default_user_are_kept() {
        for user in [Some("0:0".to_string()), Some("root".to_string()), None] {
            assert_eq!(
                container_identity(user.clone(), true),
                ContainerIdentity {
                    start_user: user,
                    run_as: None,
                }
            );
        }
    }

    #[test]
    fn run_as_is_read_from_the_container_environment() {
        let env = |entries: &[&str]| entries.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        assert_eq!(
            run_as_from_env(&env(&["PGDATA=/data", "GFS_RUN_AS=501:20"])),
            Some("501:20".to_string())
        );
        assert_eq!(run_as_from_env(&env(&["GFS_RUN_AS="])), None);
        assert_eq!(
            run_as_from_env(&env(&["GFS_RUN_AS_OTHER=1", "PGDATA=/data"])),
            None
        );
    }
}

#[cfg(test)]
mod container_user_tests {
    use super::{container_user, is_root_user, with_declared_group};

    #[test]
    fn the_host_uid_runs_with_the_group_the_provider_declares() {
        assert_eq!(
            with_declared_group(Some("501:20"), Some(0)),
            Some("501:0".to_owned())
        );
        assert_eq!(
            with_declared_group(Some("501"), Some(0)),
            Some("501:0".to_owned())
        );
    }

    #[test]
    fn without_a_declared_group_or_for_root_the_requested_user_stands() {
        assert_eq!(
            with_declared_group(Some("501:20"), None),
            Some("501:20".to_owned())
        );
        assert_eq!(
            with_declared_group(Some("0:0"), Some(1000)),
            Some("0:0".to_owned())
        );
        assert_eq!(with_declared_group(None, Some(0)), None);
    }

    const HOST_UID: Option<&str> = Some("501:20");

    #[test]
    fn an_unprivileged_uid_is_dropped_on_a_root_owned_bind_root() {
        // Colima/podman-machine: the host uid cannot create the data directory,
        // so the image default must run instead.
        assert_eq!(container_user(true, true, HOST_UID), None);
    }

    #[test]
    fn root_is_kept_on_a_root_owned_bind_root() {
        // Repair tasks ask for root deliberately, and root can write the mount.
        assert_eq!(
            container_user(true, true, Some("0:0")),
            Some("0:0".to_owned())
        );
        assert_eq!(
            container_user(true, true, Some("root")),
            Some("root".to_owned())
        );
    }

    #[test]
    fn an_unprivileged_uid_is_kept_where_the_mount_root_is_chownable() {
        // Docker Desktop and Linux: pinning the host uid is correct there, and
        // is what keeps workspace files readable during a snapshot.
        assert_eq!(
            container_user(false, true, HOST_UID),
            Some("501:20".to_owned())
        );
    }

    #[test]
    fn without_a_bind_mount_the_requested_user_stands() {
        assert_eq!(
            container_user(true, false, HOST_UID),
            Some("501:20".to_owned())
        );
    }

    #[test]
    fn no_request_means_the_image_default() {
        assert_eq!(container_user(true, true, None), None);
        assert_eq!(container_user(false, false, None), None);
    }

    #[test]
    fn root_is_recognised_in_each_form_it_is_written() {
        assert!(is_root_user("0"));
        assert!(is_root_user("0:0"));
        assert!(is_root_user("root"));
        assert!(!is_root_user("501"));
        assert!(!is_root_user("501:20"));
        assert!(!is_root_user("rootless"));
    }
}

#[cfg(test)]
mod pgdata_redirect_tests {
    use super::{POSTGRES_BIND_PGDATA_SUBDIR, pgdata_redirect};

    const DATA_DIR: &str = "/var/lib/postgresql/data";

    #[test]
    fn redirects_pgdata_on_podman_with_bind() {
        let got = pgdata_redirect(true, true, "PGDATA", DATA_DIR, DATA_DIR);
        assert_eq!(
            got,
            Some(format!("{DATA_DIR}/{POSTGRES_BIND_PGDATA_SUBDIR}"))
        );
    }

    #[test]
    fn trailing_slash_on_pgdata_is_normalized() {
        let got = pgdata_redirect(true, true, "PGDATA", "/var/lib/postgresql/data/", DATA_DIR);
        assert_eq!(
            got,
            Some(format!("{DATA_DIR}/{POSTGRES_BIND_PGDATA_SUBDIR}"))
        );
    }

    /// Docker Desktop presents the mount as the requesting container's uid, so
    /// the database can chmod the mount root itself and needs no redirect.
    #[test]
    fn no_redirect_when_the_mount_root_is_chownable() {
        assert_eq!(
            pgdata_redirect(false, true, "PGDATA", DATA_DIR, DATA_DIR),
            None
        );
    }

    /// colima reaches the host over virtiofs exactly as podman-machine does, so
    /// it needs the same redirect. Before this was recognised, `gfs init
    /// --database-provider postgres` failed on colima with `initdb: could not
    /// change permissions of directory ... Operation not permitted`.
    #[test]
    fn redirects_pgdata_on_colima_with_bind() {
        let got = pgdata_redirect(true, true, "PGDATA", DATA_DIR, DATA_DIR);
        assert_eq!(
            got,
            Some(format!("{DATA_DIR}/{POSTGRES_BIND_PGDATA_SUBDIR}"))
        );
    }

    /// Without a host bind there is no virtiofs mount root to be blocked by,
    /// so the redirect must not fire even on an affected engine.
    #[test]
    fn no_redirect_without_a_bind_even_on_an_affected_engine() {
        assert_eq!(
            pgdata_redirect(true, false, "PGDATA", DATA_DIR, DATA_DIR),
            None
        );
    }

    #[test]
    fn no_redirect_without_bind_mount() {
        assert_eq!(
            pgdata_redirect(true, false, "PGDATA", DATA_DIR, DATA_DIR),
            None
        );
    }

    #[test]
    fn no_redirect_for_non_pgdata_var() {
        assert_eq!(
            pgdata_redirect(true, true, "POSTGRES_PASSWORD", "secret", DATA_DIR),
            None
        );
    }

    #[test]
    fn no_redirect_when_pgdata_is_not_mount_root() {
        // Already a custom sub-path: leave it alone rather than double-nesting.
        assert_eq!(
            pgdata_redirect(true, true, "PGDATA", "/some/other/dir", DATA_DIR),
            None
        );
    }

    #[test]
    fn no_redirect_for_empty_value() {
        assert_eq!(pgdata_redirect(true, true, "PGDATA", "", DATA_DIR), None);
    }
}

#[cfg(test)]
mod host_path_tests {
    use super::{DockerCompute, host_path_for_docker_bind, resolve_host_bind_path};
    use std::path::Path;

    #[test]
    #[cfg(windows)]
    fn strips_verbatim_drive_prefix() {
        assert_eq!(
            host_path_for_docker_bind(Path::new(r"\\?\C:\Users\test")),
            r"C:\Users\test"
        );
    }

    #[test]
    #[cfg(windows)]
    fn strips_verbatim_unc_prefix() {
        assert_eq!(
            host_path_for_docker_bind(Path::new(r"\\?\UNC\server\share\dir")),
            r"\\server\share\dir"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn passthrough_non_windows() {
        assert_eq!(
            host_path_for_docker_bind(Path::new("/tmp/foo/bar")),
            "/tmp/foo/bar"
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn resolves_relative_bind_paths_to_absolute() {
        let current = std::env::current_dir().expect("current dir");
        let resolved = resolve_host_bind_path(Path::new("target")).expect("resolve relative path");
        assert_eq!(resolved, current.join("target"));
    }

    #[test]
    fn format_connection_error_connection_refused() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "connection refused".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("GFS was not able to connect to Docker/Podman"));
        assert!(formatted.contains("Check the following"));
        assert!(formatted.contains("connection refused"));
    }

    #[test]
    fn format_connection_error_permission_denied() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 403,
            message: "permission denied".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("GFS was not able to connect to Docker/Podman"));
        #[cfg(unix)]
        {
            assert!(formatted.contains("permission denied"));
            assert!(formatted.contains("docker group"));
        }
    }

    #[test]
    fn format_connection_error_socket_missing() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            message: "no such file or directory".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("GFS was not able to connect to Docker/Podman"));
        #[cfg(unix)]
        {
            assert!(formatted.contains("not running"));
            assert!(formatted.contains("systemctl"));
        }
    }

    #[test]
    fn format_connection_error_bollard_socket_not_found() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "Socket not found: /var/run/docker.sock".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("GFS was not able to connect to Docker/Podman"));
        #[cfg(unix)]
        {
            assert!(formatted.contains("not running"));
            assert!(formatted.contains("systemctl"));
        }
    }

    #[test]
    fn format_connection_error_hyper_legacy_client() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "Error in the hyper legacy client: client error (Connect)".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("GFS was not able to connect to Docker/Podman"));
        assert!(formatted.contains("hyper legacy client"));
    }

    #[test]
    fn format_connection_error_generic_error() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "some other error".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("Docker connection error"));
        assert!(formatted.contains("some other error"));
    }

    #[test]
    fn format_connection_error_includes_original_error() {
        let err = bollard::errors::Error::DockerResponseServerError {
            status_code: 500,
            message: "connection refused".to_string(),
        };
        let formatted = DockerCompute::format_connection_error(&err);
        assert!(formatted.contains("Original error"));
        assert!(formatted.contains("connection refused"));
    }
}

#[cfg(test)]
mod management_password_file_tests {
    use std::path::Path;

    use gfs_domain::ports::compute::{ComputeError, EnvVar};

    use super::{
        DockerCompute, instance_run_dir, is_host_data_mount, is_postgres_image,
        management_password, write_management_password_file, write_sealed_hba_file,
    };

    fn env_var(name: &str, value: Option<&str>) -> EnvVar {
        EnvVar {
            name: name.to_string(),
            default: value.map(str::to_string),
        }
    }

    #[test]
    fn the_run_directory_sits_beside_the_data_directory_not_inside_it() {
        let workspace = tempfile::tempdir().unwrap();
        let data_dir = workspace.path().join("data");
        std::fs::create_dir(&data_dir).unwrap();

        let run_dir = instance_run_dir(Some(&data_dir)).unwrap();

        assert_eq!(
            run_dir,
            workspace.path().canonicalize().unwrap().join("gfs-run")
        );
        assert!(!run_dir.starts_with(data_dir.canonicalize().unwrap()));
    }

    #[test]
    fn a_postgres_database_without_a_host_data_directory_is_refused() {
        let error = instance_run_dir(None).unwrap_err();

        assert!(matches!(error, ComputeError::Internal(_)));
    }

    #[test]
    fn the_password_file_holds_the_escaped_password() {
        let run_dir = tempfile::tempdir().unwrap();

        let password_dir = write_management_password_file(run_dir.path(), Some(r"a:b\c")).unwrap();

        assert_eq!(password_dir, run_dir.path().join("pg"));
        assert_eq!(
            std::fs::read_to_string(password_dir.join("pgpass")).unwrap(),
            "*:*:*:*:a\\:b\\\\c\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_password_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let run_dir = tempfile::tempdir().unwrap();

        let password_dir = write_management_password_file(run_dir.path(), Some("pw")).unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&password_dir.join("pgpass")), 0o400);
        assert_eq!(mode(&password_dir), 0o700);
    }

    #[test]
    fn a_new_password_replaces_the_read_only_file() {
        let run_dir = tempfile::tempdir().unwrap();
        write_management_password_file(run_dir.path(), Some("first")).unwrap();

        let password_dir = write_management_password_file(run_dir.path(), Some("second")).unwrap();

        assert_eq!(
            std::fs::read_to_string(password_dir.join("pgpass")).unwrap(),
            "*:*:*:*:second\n"
        );
        assert_eq!(std::fs::read_dir(&password_dir).unwrap().count(), 1);
    }

    #[test]
    fn a_database_without_a_password_gets_an_empty_file() {
        let run_dir = tempfile::tempdir().unwrap();

        let password_dir = write_management_password_file(run_dir.path(), None).unwrap();

        assert_eq!(
            std::fs::read_to_string(password_dir.join("pgpass")).unwrap(),
            ""
        );
    }

    #[test]
    fn the_sealed_hba_file_asks_every_login_for_a_scram_password() {
        let run_dir = tempfile::tempdir().unwrap();

        let hba_dir = write_sealed_hba_file(run_dir.path()).unwrap();

        assert_eq!(hba_dir, run_dir.path().join("hba"));
        let rendered = std::fs::read_to_string(hba_dir.join("pg_hba.conf")).unwrap();
        assert_eq!(
            rendered,
            "local all all scram-sha-256\n\
             host all all 127.0.0.1/32 scram-sha-256\n\
             host all all ::1/128 scram-sha-256\n\
             host all all all scram-sha-256\n"
        );
        assert!(!rendered.contains("trust"));
    }

    #[test]
    fn a_new_container_starts_from_the_sealed_rules_again() {
        let run_dir = tempfile::tempdir().unwrap();
        let hba_dir = write_sealed_hba_file(run_dir.path()).unwrap();
        std::fs::write(hba_dir.join("pg_hba.conf"), "host all all all trust\n").unwrap();

        write_sealed_hba_file(run_dir.path()).unwrap();

        let rendered = std::fs::read_to_string(hba_dir.join("pg_hba.conf")).unwrap();
        assert!(!rendered.contains("trust"));
        assert_eq!(rendered.lines().count(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn the_sealed_hba_file_is_readable_by_the_server_user() {
        use std::os::unix::fs::PermissionsExt as _;

        let run_dir = tempfile::tempdir().unwrap();

        let hba_dir = write_sealed_hba_file(run_dir.path()).unwrap();

        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&hba_dir), 0o755);
        assert_eq!(mode(&hba_dir.join("pg_hba.conf")), 0o644);
    }

    #[test]
    fn the_management_password_is_the_postgres_password_of_the_definition() {
        let env = [
            env_var("POSTGRES_USER", Some("gfs_super")),
            env_var("POSTGRES_PASSWORD", Some("pw")),
        ];

        assert_eq!(management_password(&env), Some("pw"));
        assert_eq!(management_password(&env[..1]), None);
    }

    #[test]
    fn only_postgres_images_get_the_password_file() {
        assert!(is_postgres_image("gfs-postgres:17"));
        assert!(is_postgres_image("ghcr.io/guepard/GFS-Postgres:16"));
        assert!(!is_postgres_image("mysql:8"));
        assert!(!is_postgres_image("clickhouse/clickhouse-server:24"));
    }

    #[test]
    fn the_shared_mount_check_looks_at_the_data_bind_only() {
        let mount = |typ, source: &str| bollard::models::MountPoint {
            typ: Some(typ),
            source: Some(source.to_string()),
            ..Default::default()
        };
        let bind = bollard::models::MountPointTypeEnum::BIND;
        let volume = bollard::models::MountPointTypeEnum::VOLUME;

        assert!(is_host_data_mount(&mount(
            bind,
            "/repo/.gfs/workspaces/main/0/data"
        )));
        assert!(!is_host_data_mount(&mount(
            bind,
            "/repo/.gfs/workspaces/main/0/gfs-run/pg"
        )));
        assert!(!is_host_data_mount(&mount(
            bind,
            "/repo/.gfs/workspaces/main/0/gfs-run/hba"
        )));
        assert!(!is_host_data_mount(&mount(
            volume,
            "/var/lib/docker/volumes/abc/_data"
        )));
    }

    #[test]
    fn the_password_directory_is_bound_read_only() {
        assert_eq!(
            DockerCompute::format_read_only_bind_spec(false, "/host/pg", "/run/guepard/pg"),
            "/host/pg:/run/guepard/pg:ro"
        );
        assert_eq!(
            DockerCompute::format_read_only_bind_spec(true, "/host/pg", "/run/guepard/pg"),
            "/host/pg:/run/guepard/pg:ro,Z,U"
        );
    }
}

#[cfg(test)]
mod container_name_tests {
    use std::collections::HashSet;

    use super::{is_gfs_container, new_container_name};

    #[test]
    fn containers_created_in_the_same_millisecond_have_different_names() {
        let names: HashSet<String> = (0..1000)
            .map(|_| new_container_name("gfs-clickhouse"))
            .collect();

        assert_eq!(names.len(), 1000);
    }

    #[test]
    fn a_generated_name_is_recognised_as_created_by_gfs() {
        let name = new_container_name("gfs-task");

        assert!(name.starts_with("gfs-task-"));
        assert!(is_gfs_container(&name, None));
    }
}

#[cfg(test)]
mod image_resolution_tests {
    use std::path::PathBuf;

    use gfs_domain::ports::compute::{ComputeDefinition, InstanceProfile, PublishedImage};

    use super::{ImagePullFailure, image_to_pull};

    fn definition_of(image: &str, published_image: Option<PublishedImage>) -> ComputeDefinition {
        ComputeDefinition {
            image: image.into(),
            env: vec![],
            ports: vec![],
            data_dir: PathBuf::from("/var/lib/postgresql/data"),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
            labels: Default::default(),
            resources: None,
            profile: InstanceProfile {
                published_image,
                ..Default::default()
            },
        }
    }

    fn gfs_postgres_on_ghcr() -> Option<PublishedImage> {
        Some(PublishedImage {
            local_repository: "gfs-postgres".into(),
            registry_repository: "ghcr.io/guepard-corp/gfs-postgres".into(),
            tag_suffix: "-0.7.3".into(),
        })
    }

    #[test]
    fn a_host_without_the_local_image_pulls_the_published_one() {
        assert_eq!(
            image_to_pull(&definition_of("gfs-postgres:13", gfs_postgres_on_ghcr())),
            "ghcr.io/guepard-corp/gfs-postgres:13-0.7.3"
        );
    }

    #[test]
    fn an_image_with_no_published_counterpart_is_pulled_as_named() {
        assert_eq!(
            image_to_pull(&definition_of(
                "pgvector/pgvector:pg17",
                gfs_postgres_on_ghcr()
            )),
            "pgvector/pgvector:pg17"
        );
        assert_eq!(
            image_to_pull(&definition_of("mongo:7.0", None)),
            "mongo:7.0"
        );
    }

    #[test]
    fn a_failed_pull_of_the_published_image_names_the_local_image_it_stood_in_for() {
        let failure = ImagePullFailure {
            local: "gfs-postgres:17".into(),
            image: "ghcr.io/guepard-corp/gfs-postgres:17-0.7.3".into(),
            source: bollard::errors::Error::DockerResponseServerError {
                status_code: 401,
                message: "unauthorized".into(),
            },
        };

        let message = failure.to_string();

        assert!(
            message.contains("'ghcr.io/guepard-corp/gfs-postgres:17-0.7.3'"),
            "{message}"
        );
        assert!(message.contains("'gfs-postgres:17'"), "{message}");
    }
}

#[cfg(test)]
mod memory_limit_tests {
    use super::memory_limit_bytes;
    use gfs_domain::ports::compute::ComputeResources;

    #[test]
    fn the_repository_of_a_container_is_the_one_its_workspace_lies_in() {
        use crate::repo_holding_workspace;
        use std::path::{Path, PathBuf};
        assert_eq!(
            repo_holding_workspace(Path::new("/r/shop/.gfs/workspaces/team/x/0/data")),
            Some(PathBuf::from("/r/shop"))
        );
        assert_eq!(repo_holding_workspace(Path::new("/var/lib/db")), None);
    }

    #[cfg(unix)]
    #[test]
    fn links_in_place_of_the_files_kept_beside_the_workspace_are_refused() {
        let outside = tempfile::tempdir().unwrap();
        for linked in ["gfs-run", "gfs-run/hba", "gfs-run/pg"] {
            let workspace = tempfile::tempdir().unwrap();
            let link = workspace.path().join(linked);
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            let run_dir = workspace.path().join("gfs-run");
            crate::refuse_linked_run_files(&run_dir).unwrap();
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            assert!(
                crate::refuse_linked_run_files(&run_dir).is_err(),
                "{linked}"
            );
        }
    }

    #[test]
    fn only_a_container_gfs_made_may_be_stopped_or_removed() {
        use crate::{MANAGED_LABEL, is_gfs_container};
        use std::collections::HashMap;
        let managed = HashMap::from([(MANAGED_LABEL.to_string(), "true".to_string())]);
        let other = HashMap::from([("app".to_string(), "shop".to_string())]);
        assert!(is_gfs_container("/orders", Some(&managed)));
        assert!(is_gfs_container("/gfs-postgres-1797671720547", None));
        assert!(!is_gfs_container("/production-db", Some(&other)));
        assert!(!is_gfs_container("/production-db", None));
    }

    #[test]
    fn declared_resources_become_a_byte_limit() {
        assert_eq!(
            memory_limit_bytes(Some(ComputeResources {
                cpu_millicores: 500,
                memory_mb: 1024
            })),
            Some(1024 * 1024 * 1024)
        );
    }

    #[test]
    fn no_declaration_is_no_limit() {
        assert_eq!(memory_limit_bytes(None), None);
    }

    #[test]
    fn a_zero_dimension_is_no_declaration() {
        assert_eq!(
            memory_limit_bytes(Some(ComputeResources {
                cpu_millicores: 0,
                memory_mb: 1024
            })),
            None
        );
        assert_eq!(
            memory_limit_bytes(Some(ComputeResources {
                cpu_millicores: 500,
                memory_mb: 0
            })),
            None
        );
    }
}
