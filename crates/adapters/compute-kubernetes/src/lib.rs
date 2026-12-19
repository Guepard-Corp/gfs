//! Kubernetes (k3s) adapter for the [`Compute`] port.
//!
//! This runtime manages a single Postgres workspace as Kubernetes resources:
//! - PVC for data
//! - StatefulSet (1 replica) mounting the PVC
//! - Service for connectivity (NodePort when `GFS_K8S_EXPOSE_NODEPORT` is enabled)
//!
//! Notes:
//! - `pause`/`unpause` are not supported (no cgroup freezer equivalent).
//! - `host_data_dir` in `ComputeDefinition` is ignored (docker-specific).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use chrono::Utc;
use gfs_domain::ports::compute::{
    Compute, ComputeCapabilities, ComputeDefinition, ComputeError, ComputeResources, ExecOutput,
    InstanceConnectionInfo, InstanceId, InstanceState, InstanceStatus, LogEntry, LogStream,
    LogsOptions, NodeAllocation, PortMapping, Result, RuntimeDescriptor, StartOptions, VolumeSeed,
};
use gfs_domain::ports::instance_extension::{InstanceExtension, is_dns_label};
use gfs_domain::utils::pg_hba::{LOCAL_LOGIN_RULES, SEALED_HBA_PATH};
use gfs_domain::utils::pgpass::{
    MANAGEMENT_PGPASS_DIR, MANAGEMENT_PGPASS_FILE, MANAGEMENT_PGPASS_PATH, PGPASSFILE_ENV,
    POSTGRES_PASSWORD_ENV, pgpass_line,
};
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{
    Container, EnvVarSource, Event, KeyToPath, PersistentVolumeClaim, PersistentVolumeClaimSpec,
    Pod, PodSecurityContext, PodSpec, PodTemplateSpec, Probe, ResourceRequirements, Secret,
    SecretKeySelector, SecretVolumeSource, Service, ServicePort, ServiceSpec, TCPSocketAction,
    Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, Time};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::api::{AttachParams, DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::{Api, Client};
use serde_json::json;

const DEFAULT_NAMESPACE: &str = "gfs";

/// Why an instance's pod cannot mount its data volume, as its mount failures tell.
#[derive(Debug, Clone, PartialEq)]
enum MountBlocker {
    /// The volume is gone for good.
    VolumeLost,
    /// The ZFS pool holding the volume is not imported on the node: the data may
    /// still be there, and the mount succeeds once the pool is back.
    PoolNotImported(String),
}

/// The pool in zfs's "cannot open '<pool>/<dataset>': dataset does not exist".
fn zfs_pool_of_missing_dataset(message: &str) -> Option<&str> {
    if !message.contains("dataset does not exist") {
        return None;
    }
    let (_, named) = message.rsplit_once("cannot open '")?;
    named
        .split(['/', '\''])
        .next()
        .filter(|pool| !pool.is_empty())
}

// CSI NodePublishVolume answers NotFound when the volume no longer exists on the
// driver. When the driver still has the volume but its ZFS dataset is gone, the
// OpenEBS ZFS driver answers Internal with zfs's own "dataset does not exist": it
// marks a volume ready only once the dataset exists, so a healthy volume never
// says that. zfs says the same for every dataset of a pool that is not imported,
// so that answer counts as lost only when the driver reports the pool imported on
// the node (`imported_pools`); with no report it is no verdict. Any other mount
// failure may still clear on its own.
fn mount_blocker(message: &str, imported_pools: Option<&[String]>) -> Option<MountBlocker> {
    if message.contains("code = NotFound") {
        return Some(MountBlocker::VolumeLost);
    }
    let pool = zfs_pool_of_missing_dataset(message)?;
    if imported_pools?.iter().any(|imported| imported == pool) {
        Some(MountBlocker::VolumeLost)
    } else {
        Some(MountBlocker::PoolNotImported(pool.to_string()))
    }
}

#[derive(Debug, Clone)]
struct PoolReport {
    imported: Vec<String>,
    updated_at: Option<Time>,
}

// A failure older than the pool report may describe a pool that was imported since.
fn mount_blocker_among(
    failures: &[(&str, Time)],
    report: Option<&PoolReport>,
) -> Option<MountBlocker> {
    let blockers: Vec<MountBlocker> = failures
        .iter()
        .filter_map(|(message, seen)| {
            let pools = report
                .filter(|r| r.updated_at.as_ref().is_none_or(|updated| seen > updated))
                .map(|r| r.imported.as_slice());
            mount_blocker(message, pools)
        })
        .collect();
    if blockers.contains(&MountBlocker::VolumeLost) {
        Some(MountBlocker::VolumeLost)
    } else {
        blockers.into_iter().next()
    }
}

fn pod_has_mounted_its_volumes(pod: &Pod) -> bool {
    pod.status.as_ref().is_some_and(|status| {
        status
            .init_container_statuses
            .iter()
            .chain(status.container_statuses.iter())
            .flatten()
            .filter_map(|c| c.state.as_ref())
            .any(|state| state.running.is_some() || state.terminated.is_some())
    })
}

fn pod_is_coming_up(pod: &Pod, events: &[Event]) -> bool {
    if pod.metadata.deletion_timestamp.is_some() || pod_container_broken(pod) {
        return false;
    }
    let is_running = pod.status.as_ref().is_some_and(|status| {
        status
            .init_container_statuses
            .iter()
            .chain(status.container_statuses.iter())
            .flatten()
            .any(|c| c.restart_count == 0 && c.state.as_ref().is_some_and(|s| s.running.is_some()))
    });
    let latest_pull = events
        .iter()
        .filter(|e| matches!(e.reason.as_deref(), Some("Pulling" | "Pulled" | "Failed")))
        .max_by_key(|e| e.last_timestamp.as_ref().map(|t| t.0));
    is_running || latest_pull.is_some_and(|e| e.reason.as_deref() == Some("Pulling"))
}

const READY_WINDOW: std::time::Duration = std::time::Duration::from_secs(120);
const START_CEILING: std::time::Duration = std::time::Duration::from_secs(900);

const DEFAULT_PVC_SIZE_GI: &str = "1";
/// How long a destroy waits for the OpenEBS ZFS driver to let go of a
/// database's volumes. Normally a few seconds: its snapshots drain, then the
/// volumes go. A volume still held at the deadline is logged and left.
const ZFS_RECLAIM_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);
/// A destroy whose snapshot and volume cleanup takes longer than this says so,
/// rather than looking hung.
const SLOW_SNAPSHOT_CLEANUP: std::time::Duration = std::time::Duration::from_secs(10);

fn k8s_storage_class() -> Option<String> {
    std::env::var("GFS_K8S_STORAGE_CLASS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The storage a new data PVC requests: the database's own size in bytes when
/// it declared one, else `GFS_K8S_PVC_SIZE_GI`.
fn pvc_size(volume_bytes: Option<u64>) -> String {
    volume_bytes.map_or_else(|| format!("{}Gi", k8s_pvc_size_gi()), |b| b.to_string())
}

fn k8s_pvc_size_gi() -> String {
    std::env::var("GFS_K8S_PVC_SIZE_GI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PVC_SIZE_GI.to_string())
}

/// Pin Postgres to a worker node (e.g. `worker-node-01` on Multipass; worker node hostname).
fn k8s_schedule_node_name() -> Option<String> {
    std::env::var("GFS_K8S_NODE_NAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn k8s_schedule_node_labels() -> Option<BTreeMap<String, String>> {
    std::env::var("GFS_K8S_NODE_SELECTOR")
        .ok()
        .and_then(|raw| parse_node_selector(&raw))
}

fn parse_node_selector(raw: &str) -> Option<BTreeMap<String, String>> {
    let labels: BTreeMap<String, String> = raw
        .split(',')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let key = key.trim();
            (!key.is_empty()).then(|| (key.to_string(), value.trim().to_string()))
        })
        .collect();
    (!labels.is_empty()).then_some(labels)
}

fn k8s_schedule_node_selector() -> Option<BTreeMap<String, String>> {
    schedule_node_selector(k8s_schedule_node_name(), k8s_schedule_node_labels())
}

fn schedule_node_selector(
    node_name: Option<String>,
    node_labels: Option<BTreeMap<String, String>>,
) -> Option<BTreeMap<String, String>> {
    node_name
        .map(|name| BTreeMap::from([("kubernetes.io/hostname".to_string(), name)]))
        .or(node_labels)
}

fn k8s_tls_secret() -> Option<String> {
    std::env::var("GFS_K8S_TLS_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn add_extension(
    extension: &InstanceExtension,
    image: &str,
    (volumes, mounts): (&mut Vec<Volume>, &mut Vec<VolumeMount>),
    env: &mut Vec<k8s_openapi::api::core::v1::EnvVar>,
    init_containers: &mut Vec<Container>,
) {
    let secret = &extension.secret;
    volumes.push(Volume {
        name: secret.volume_name.clone(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(secret.secret_name.clone()),
            optional: Some(true),
            default_mode: Some(0o400),
            items: Some(
                secret
                    .files
                    .iter()
                    .map(|file| KeyToPath {
                        key: file.key.clone(),
                        path: file.key.clone(),
                        mode: i32::try_from(file.mode).ok(),
                    })
                    .collect(),
            ),
        }),
        ..Default::default()
    });
    mounts.push(VolumeMount {
        name: secret.volume_name.clone(),
        mount_path: secret.mount_path.clone(),
        read_only: Some(true),
        ..Default::default()
    });
    env.extend(
        secret
            .env
            .iter()
            .map(|(name, value)| k8s_openapi::api::core::v1::EnvVar {
                name: name.clone(),
                value: Some(value.clone()),
                ..Default::default()
            }),
    );
    if let Some(step) = &extension.init_step {
        let step_mounts = step
            .volumes
            .iter()
            .filter_map(|name| mounts.iter().find(|mount| &mount.name == name))
            .map(|mount| VolumeMount {
                name: mount.name.clone(),
                mount_path: mount.mount_path.clone(),
                ..Default::default()
            })
            .collect();
        init_containers.push(Container {
            name: step.name.clone(),
            image: Some(image.to_string()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            command: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                step.command.clone(),
            ]),
            volume_mounts: Some(step_mounts),
            ..Default::default()
        });
    }
}

fn refuse_an_unservable_extension(
    def: &ComputeDefinition,
    statefulset: &StatefulSet,
) -> Result<()> {
    let Some(extension) = &def.profile.extension else {
        return Ok(());
    };
    extension.validate(&def.data_dir)?;
    let pod = statefulset
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref());
    let scratch_volumes: Vec<&str> = pod
        .and_then(|pod| pod.volumes.as_ref())
        .into_iter()
        .flatten()
        .filter(|volume| volume.empty_dir.is_some())
        .map(|volume| volume.name.as_str())
        .collect();
    let mount_paths: Vec<&str> = pod
        .into_iter()
        .flat_map(|pod| &pod.containers)
        .flat_map(|container| container.volume_mounts.iter().flatten())
        .filter(|mount| mount.name != extension.secret.volume_name)
        .map(|mount| mount.mount_path.as_str())
        .collect();
    if mount_paths.contains(&extension.secret.mount_path.as_str()) {
        return Err(ComputeError::Internal(format!(
            "invalid instance extension: mount path '{}' is taken",
            extension.secret.mount_path
        )));
    }
    for volume in extension.init_step.iter().flat_map(|step| &step.volumes) {
        if !scratch_volumes.contains(&volume.as_str()) {
            return Err(ComputeError::Internal(format!(
                "invalid instance extension: an init step mounts only scratch volumes, not '{volume}'"
            )));
        }
    }
    Ok(())
}

const TLS_VOLUME: &str = "gfs-tls";
const TLS_MOUNT_PATH: &str = "/etc/gfs-tls";

fn tls_secret_volume(secret_name: &str) -> (Volume, VolumeMount) {
    let item = |key: &str, mode: i32| KeyToPath {
        key: key.to_string(),
        path: key.to_string(),
        mode: Some(mode),
    };
    let volume = Volume {
        name: TLS_VOLUME.to_string(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(secret_name.to_string()),
            items: Some(vec![item("tls.crt", 0o444), item("tls.key", 0o400)]),
            default_mode: Some(0o400),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mount = VolumeMount {
        name: TLS_VOLUME.to_string(),
        mount_path: TLS_MOUNT_PATH.to_string(),
        read_only: Some(true),
        ..Default::default()
    };
    (volume, mount)
}

fn is_mysql_family(image: &str) -> bool {
    ["mysql", "maria", "percona"]
        .iter()
        .any(|family| image.contains(family))
}

const MYSQL_TLS_VOLUME: &str = "gfs-mysql-tls";
const MYSQL_TLS_DIR: &str = "/var/lib/gfs-tls";

/// mysqld drops to its own user, which cannot read the root-owned key the
/// secret mounts, so a root init container hands it a copy it owns. The copy
/// keeps the names and modes the Postgres entrypoint writes, so certificate
/// renewal can replace either engine's pair in place.
fn mysql_tls_copy_command() -> String {
    format!(
        "cp {TLS_MOUNT_PATH}/tls.crt {MYSQL_TLS_DIR}/server.crt \
         && cp {TLS_MOUNT_PATH}/tls.key {MYSQL_TLS_DIR}/server.key \
         && chmod 0644 {MYSQL_TLS_DIR}/server.crt && chmod 0600 {MYSQL_TLS_DIR}/server.key \
         && if [ \"$(id -u)\" = 0 ]; then chown mysql:mysql {MYSQL_TLS_DIR}/server.crt {MYSQL_TLS_DIR}/server.key; fi"
    )
}

const PGPASS_VOLUME: &str = "gfs-pgpass";

fn seal_hba_command() -> String {
    let rules: String = LOCAL_LOGIN_RULES
        .iter()
        .map(|rule| format!("{rule}\\n"))
        .collect();
    format!("printf '{rules}' > {SEALED_HBA_PATH}")
}

fn pgpass_secret_volume(instance: &str) -> (Volume, VolumeMount) {
    let volume = Volume {
        name: PGPASS_VOLUME.to_string(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(credentials_secret_name(instance)),
            items: Some(vec![KeyToPath {
                key: MANAGEMENT_PGPASS_FILE.to_string(),
                path: MANAGEMENT_PGPASS_FILE.to_string(),
                mode: Some(0o400),
            }]),
            default_mode: Some(0o400),
            optional: Some(true),
        }),
        ..Default::default()
    };
    let mount = VolumeMount {
        name: PGPASS_VOLUME.to_string(),
        mount_path: MANAGEMENT_PGPASS_DIR.to_string(),
        read_only: Some(true),
        ..Default::default()
    };
    (volume, mount)
}

/// When true (default), Postgres Services are NodePort so `get_connection_info`
/// can return a host:port reachable from outside the VPC (worker public IP/EIP).
fn k8s_expose_nodeport() -> bool {
    match std::env::var("GFS_K8S_EXPOSE_NODEPORT")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("0" | "false" | "no") => false,
        Some(_) => true,
        None => true,
    }
}

/// Per-instance NodePort override (via `GFS_INSTANCE_NODE_PORT`).
fn instance_expose_port() -> Option<i32> {
    std::env::var("GFS_INSTANCE_NODE_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .filter(|p| *p > 0)
}

/// Kubernetes NodePort must be in 30000–32767; hostPort on the pod may use any assigned port.
/// Pin a recorded NodePort onto the published mapping, and only that one.
///
/// A repository records ONE `database_port` — the endpoint its connection
/// string advertises — so it can only pin one mapping. Writing it onto every
/// mapping gave a multi-port provider the same NodePort twice, and the API
/// server rejects the whole Service: `spec.ports[1].nodePort: Invalid value:
/// 32306: provided port is already allocated`. Only clickhouse has two ports
/// (9000 native, 8123 HTTP), and only a repository that has a recorded port
/// reaches this, which is why a first deploy succeeded and a later branch
/// switch did not.
///
/// The published mapping is the first by convention: a provider lists its
/// `default_port()` first. Later mappings keep whatever they already carry.
fn pin_published_node_port(ports: &mut [PortMapping], node_port: Option<u16>) {
    let Some(port) = node_port.filter(|p| is_valid_k8s_node_port(i32::from(*p))) else {
        return;
    };
    if let Some(published) = ports.first_mut() {
        published.host_port = Some(port);
    }
}

/// The Service's published ports for a definition's port mappings.
///
/// `GFS_INSTANCE_NODE_PORT` names ONE port — the instance's published endpoint —
/// so it may pin at most one entry. Applying it to every mapping gave a
/// multi-port provider the same NodePort twice in one Service, and the API
/// server rejects the whole object: `spec.ports[1].nodePort: Invalid value:
/// 31151: provided port is already allocated`. Only clickhouse has two ports
/// (9000 native, 8123 HTTP), so only clickhouse could hit it, and only on a path
/// that sets the env var — which is why a deploy succeeded and a checkout did
/// not.
///
/// The first mapping is the published one by convention: a provider lists its
/// `default_port()` first. Later mappings keep an explicit `host_port` when they
/// carry one, and otherwise let Kubernetes allocate, which is what the deploy
/// path already did.
///
/// A free function so it is testable without a live `Client`.
pub const EXPOSURE_LABEL: &str = "gfs.guepard.run/exposure";
pub const INTERNAL_EXPOSURE: &str = "internal";

fn is_published(def: &ComputeDefinition) -> bool {
    k8s_expose_nodeport()
        && def.labels.get(EXPOSURE_LABEL).map(String::as_str) != Some(INTERNAL_EXPOSURE)
}

fn service_type_for(is_published: bool) -> &'static str {
    if is_published {
        "NodePort"
    } else {
        "ClusterIP"
    }
}

fn service_ports_for(ports: &[PortMapping], is_published: bool) -> Vec<ServicePort> {
    ports
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let mut sp = ServicePort {
                port: i32::from(p.compute_port),
                target_port: Some(
                    k8s_openapi::apimachinery::pkg::util::intstr::IntOrString::Int(i32::from(
                        p.compute_port,
                    )),
                ),
                name: Some(format!("p{}", p.compute_port)),
                ..Default::default()
            };
            if is_published {
                sp.node_port = if idx == 0 {
                    service_node_port_from_mapping(p)
                } else {
                    p.host_port
                        .map(i32::from)
                        .filter(|n| is_valid_k8s_node_port(*n))
                };
            }
            sp
        })
        .collect()
}

fn is_valid_k8s_node_port(port: i32) -> bool {
    (30000..=32767).contains(&port)
}

/// hostPort on the pod (console `deployment_request.port` or `GFS_INSTANCE_NODE_PORT`).
fn host_port_from_mapping(mapping: &PortMapping) -> Option<i32> {
    mapping
        .host_port
        .map(i32::from)
        .or_else(instance_expose_port)
}

/// NodePort on the Service — only when explicitly pinned and in 30000–32767.
/// Never use cluster-wide env vars (would collide across instances).
fn service_node_port_from_mapping(mapping: &PortMapping) -> Option<i32> {
    host_port_from_mapping(mapping).filter(|p| is_valid_k8s_node_port(*p))
}
const APP_LABEL_KEY: &str = "app.kubernetes.io/name";
const APP_LABEL_VALUE: &str = "gfs";
const REPO_MARK: &str = "gfs.repo";
const INSTANCE_LABEL_KEY: &str = "gfs.guepard.run/instance";

/// A pod is exec-able only when it is Running and its `Ready` condition is True.
fn pod_is_ready(pod: &Pod) -> bool {
    let running = pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running");
    let ready = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .map(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
        .unwrap_or(false);
    running && ready
}

/// Readiness probe argv for a Postgres instance.
///
/// Free function so the shape is testable: `statefulset_manifest` needs a live
/// client, so nothing pinned this, and that is how the defect below shipped.
///
/// `-U` is not optional. Without it libpq falls back to the OS user and the
/// container runs as root, so every probe logged `FATAL: role "root" does not
/// exist` -- once per period, per pod, for the life of the pod. Measured on the
/// dev cluster: 400 of the last 400 log lines, 5s apart, matching periodSeconds.
///
/// The probe never noticed, which is why it survived: `pg_isready` exits 0
/// either way, because a rejected login is still a response. It answers "did the
/// server reply", not "could I log in".
///
/// Hardcoding `-U postgres` does NOT fix it -- POSTGRES_USER is the image's
/// superuser and was `gfs_super` on the cluster, so that only swaps one FATAL for
/// another (verified). Reading the variable needs a shell, since an exec probe is
/// an argv vector with nothing to expand it.
///
/// `-d` is needed for the same reason and was missed on the first attempt: with a
/// user but no database, `pg_isready` defaults the database name TO the username,
/// so `-U gfs_super` alone produced `FATAL: database "gfs_super" does not exist`.
/// Both or neither. `query_in_instance_command` in the docker provider already
/// passed both -- that was the shape to copy.
///
/// Measured silent: over a 10s window the log carried 2 of these FATALs with no
/// manual probes, and the same 2 with ten of these commands run inside it.
fn postgres_readiness_command(port: i32) -> Vec<String> {
    vec![
        "sh".into(),
        "-c".into(),
        format!(
            "pg_isready -q -h 127.0.0.1 -p {port} \
             -U \"${{POSTGRES_USER:-postgres}}\" -d \"${{POSTGRES_DB:-postgres}}\""
        ),
    ]
}

fn pod_security_context_for(def: &ComputeDefinition) -> PodSecurityContext {
    match def.profile.run_as {
        Some(user) => PodSecurityContext {
            run_as_user: Some(user.uid),
            fs_group: Some(user.fs_group),
            ..Default::default()
        },
        None => PodSecurityContext {
            run_as_user: Some(0),
            ..Default::default()
        },
    }
}

/// Name of the engine container in every instance pod (see `statefulset_manifest`).
const DB_CONTAINER_NAME: &str = "db";

/// Container-`waiting` reasons that mean the container can never reach a serving
/// state on its own: a crash loop, or an image/config error that prevents it
/// from running at all. Deliberately NOT the normal startup reasons
/// (`ContainerCreating` / `PodInitializing`).
const BROKEN_WAITING_REASONS: &[&str] = &[
    "CrashLoopBackOff",
    "ImagePullBackOff",
    "ErrImagePull",
    "InvalidImageName",
    "CreateContainerConfigError",
    "CreateContainerError",
];

fn container_is_broken(status: &k8s_openapi::api::core::v1::ContainerStatus) -> bool {
    status
        .state
        .as_ref()
        .and_then(|st| st.waiting.as_ref())
        .and_then(|w| w.reason.as_deref())
        .map(|r| BROKEN_WAITING_REASONS.contains(&r))
        .unwrap_or(false)
}

/// True when the pod can never reach a serving state: the ENGINE (`db`) container
/// is in a broken waiting state, OR any **init** container is — a failed init
/// container (e.g. the seal-hba initContainer stuck in `ImagePullBackOff` because
/// the image tag is bad) blocks the pod forever while `db` merely sits in
/// `PodInitializing`. These map to Failed rather than
/// a perpetual Starting. The regular-container check is scoped to `db` by name so
/// a future crashing sidecar can never condemn a live engine; init containers are
/// all mandatory and sequential, so any broken one blocks the whole pod.
fn pod_container_broken(pod: &Pod) -> bool {
    let Some(status) = pod.status.as_ref() else {
        return false;
    };
    let init_broken = status
        .init_container_statuses
        .as_ref()
        .map(|cs| cs.iter().any(container_is_broken))
        .unwrap_or(false);
    let db_broken = status
        .container_statuses
        .as_ref()
        .map(|cs| {
            cs.iter()
                .filter(|c| c.name == DB_CONTAINER_NAME)
                .any(container_is_broken)
        })
        .unwrap_or(false);
    init_broken || db_broken
}

fn now_suffix() -> String {
    // short, dns-safe suffix
    format!("{}", Utc::now().timestamp_millis())
}

/// Extract the terminated exit code of a one-shot task pod's container.
///
/// Returns `None` when no container has reached a terminated state yet (the
/// caller then falls back to the pod phase). Task pods created by [`run_task`]
/// have exactly one container, so the first terminated container's code is
/// authoritative.
fn task_container_exit_code(pod: &Pod) -> Option<i32> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find_map(|cs| {
            cs.state
                .as_ref()
                .and_then(|state| state.terminated.as_ref())
                .map(|terminated| terminated.exit_code)
        })
}

/// `command` reading exactly `len` bytes of stdin, and all of them.
///
/// `head -c` ends the input after the file, whether or not the exec protocol
/// can close stdin. The trailing `cat` drains what the command left unread
/// when it stops early, an import failing on its first statement: otherwise
/// nothing reads the rest, the upload blocks for good, and the exec never
/// returns. Measured on k3s: a 40 MB import that failed at once hung until
/// the client's 295 s write timeout, and without that timeout indefinitely.
/// The command's own exit code is kept, and it runs in a subshell so an
/// `exit` of its own cannot skip the drain.
// Killed before its stdin closes: psql commits a cut upload it takes for complete.
fn stdin_bounded_command(command: &str, len: u64) -> String {
    let job = format!("GFS_STDIN_JOB={}", uuid::Uuid::new_v4().simple());
    format!(
        r#"{{
received=$(head -c {len} | tee /dev/fd/3 | wc -c)
if [ "$received" -ne {len} ]; then
echo "only $received of {len} input bytes arrived" >&2
for pass in 1 2 3 4 5 6 7 8 9 10; do
for process in /proc/[0-9]*; do
grep -qs {job} "$process/environ" && kill -9 "${{process#/proc/}}" 2>/dev/null
done
sleep 0.1
done
fi
}} 3>&1 | {{
(
export {job}
{command}
)
rc=$?
cat >/dev/null
exit $rc
}}"#
    )
}

// A postmaster running as PID 1 restarts the server when it reaps an orphan killed by a signal.
fn supervised_command(command: &str) -> String {
    format!(
        r#"gfs_job() {{
{command}
}}
exec 4>&1
rc=$(trap : HUP INT PIPE TERM; (gfs_job) >&4 4>&-; echo $? 2>/dev/null; exit 0)
exit "${{rc:-1}}""#
    )
}

/// Map a kube exec status-channel result to the command's real exit code.
///
/// kube reports a non-zero exit as `status = "Failure"` with an `ExitCode` cause
/// carrying the numeric code; `status = "Success"` means 0. A `Failure` without
/// an `ExitCode` cause is still a failure, so it maps to a conservative `1`. A
/// missing status is an error: the connection was lost, so the output may be cut.
/// Without this, `gfs query` can't tell a failed SQL statement from an empty
/// result — a hardcoded 0 would silently swallow the error.
fn exit_code_from_exec_status(
    status: Option<k8s_openapi::apimachinery::pkg::apis::meta::v1::Status>,
) -> Result<i32> {
    let Some(status) = status else {
        return Err(ComputeError::Internal(
            "the connection to the pod was lost before the command ended; its output is \
             incomplete and it may or may not have taken effect"
                .to_string(),
        ));
    };
    Ok(match status {
        s if s.status.as_deref() == Some("Success") => 0,
        s => s
            .details
            .as_ref()
            .and_then(|d| d.causes.as_ref())
            .and_then(|causes| {
                causes
                    .iter()
                    .find(|c| c.reason.as_deref() == Some("ExitCode"))
            })
            .and_then(|c| c.message.as_deref())
            .and_then(|m| m.parse::<i32>().ok())
            .unwrap_or(1),
    })
}

async fn fetch_task_pod_logs(pods: &kube::Api<Pod>, name: &str) -> String {
    // Requesting `previous=true` for a container that never restarted returns an
    // expected error ("previous terminated container not found"), so only the
    // last genuine fetch failure is surfaced — and only when no logs were read.
    let mut last_error = None;
    for previous in [false, true] {
        let lp = kube::api::LogParams {
            previous,
            ..Default::default()
        };
        match pods.logs(name, &lp).await {
            Ok(logs) if !logs.is_empty() => return logs,
            Ok(_) => {}
            Err(e) => last_error = Some(e),
        }
    }
    if let Some(e) = last_error {
        tracing::warn!("k8s task pod '{name}' log fetch failed: {e}");
    }
    String::new()
}

fn ensure_dns_label(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn chosen_or_generated_instance_name(def: &ComputeDefinition) -> Result<String> {
    match def.profile.instance_name.as_deref() {
        Some(name) if is_dns_label(name) => Ok(name.to_string()),
        Some(name) => Err(ComputeError::Internal(format!(
            "instance name '{name}' is not a DNS label"
        ))),
        None => Ok(ensure_dns_label(&instance_name_from_definition(def))),
    }
}

fn instance_name_from_definition(def: &ComputeDefinition) -> String {
    let image = def.image.to_ascii_lowercase();
    let prefix = if let Some(prefix) = def.profile.name_prefix.as_deref() {
        prefix
    } else if image.contains("postgres") {
        "gfs-pg"
    } else if image.contains("mysql") {
        "gfs-mysql"
    } else if image.contains("clickhouse") {
        "gfs-ch"
    } else {
        "gfs-db"
    };
    format!("{prefix}-{}", now_suffix())
}

fn labels_for(instance: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert(APP_LABEL_KEY.to_string(), APP_LABEL_VALUE.to_string());
    m.insert(INSTANCE_LABEL_KEY.to_string(), instance.to_string());
    m
}

async fn refuse_foreign<K>(api: Api<K>, kind: &str, name: &str) -> Result<()>
where
    K: kube::Resource + Clone + std::fmt::Debug + serde::de::DeserializeOwned,
{
    let existing = api
        .get_opt(name)
        .await
        .map_err(|e| ComputeError::Internal(format!("cannot read {kind} '{name}': {e}")))?;
    if existing.is_some_and(|object| !is_gfs_object(object.meta())) {
        return Err(ComputeError::NotAvailable(format!(
            "the {kind} '{name}' was not created by gfs; refusing to change it"
        )));
    }
    Ok(())
}

fn is_gfs_object(metadata: &ObjectMeta) -> bool {
    metadata.labels.as_ref().is_some_and(|labels| {
        labels.get(APP_LABEL_KEY).map(String::as_str) == Some(APP_LABEL_VALUE)
            || labels.contains_key(INSTANCE_LABEL_KEY)
    })
}

/// Container resource requirements from a declaration, or `None` when nothing
/// was declared.
///
/// Memory is emitted as both a request and a limit; CPU as a request only. The
/// asymmetry is deliberate: the container is guaranteed its memory and cannot
/// exceed it, so an out-of-memory event stays contained, while CPU has no
/// ceiling so a database may burst into idle node capacity instead of being
/// throttled beside an idle machine.
///
/// A zero in either dimension is treated as *no declaration*, not as `0m`.
/// `ComputeResources::try_new` refuses a zero but is explicitly not a boundary —
/// `Deserialize` builds the struct field by field and never calls it — so the
/// decision about what a zero means belongs here, where the pod spec is built.
fn resource_requirements_for(resources: Option<ComputeResources>) -> Option<ResourceRequirements> {
    let declared = resources?;
    if declared.cpu_millicores == 0 || declared.memory_mb == 0 {
        return None;
    }

    // `Mi`, never `M`: `memory_mb` is mebibytes, and Kubernetes reads a bare `M`
    // as a megabyte, which would put every limit ~4.9% under what was promised.
    let memory = Quantity(format!("{}Mi", declared.memory_mb));

    Some(ResourceRequirements {
        requests: Some(BTreeMap::from([
            (
                "cpu".to_string(),
                Quantity(format!("{}m", declared.cpu_millicores)),
            ),
            ("memory".to_string(), memory.clone()),
        ])),
        limits: Some(BTreeMap::from([("memory".to_string(), memory)])),
        ..Default::default()
    })
}

/// The StatefulSet patch [`Compute::start`] sends: one replica, plus the `db`
/// container's resources when the start declares them.
///
/// Sent as a strategic merge, which matches containers by name. A JSON merge
/// patch would replace the whole container list with this one partial entry.
/// Patching the template of a StatefulSet at zero replicas restarts nothing:
/// the pod it scales up to is the first to carry the change.
fn start_patch(resources: Option<ComputeResources>) -> serde_json::Value {
    let mut patch = json!({ "spec": { "replicas": 1 } });
    if let Some(requirements) = resource_requirements_for(resources) {
        patch["spec"]["template"] = json!({
            "spec": { "containers": [
                { "name": DB_CONTAINER_NAME, "resources": requirements }
            ] }
        });
    }
    patch
}

/// Whether Kubernetes will accept `value` as a label value.
///
/// At most 63 characters, beginning and ending alphanumeric, with `-`, `_` and
/// `.` allowed between. Empty is valid. Anything else must travel as an
/// annotation, whose values are unconstrained.
fn is_valid_label_value(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    if value.len() > 63 {
        return false;
    }
    let bytes = value.as_bytes();
    let alphanumeric = |byte: u8| byte.is_ascii_alphanumeric();
    alphanumeric(bytes[0])
        && alphanumeric(bytes[bytes.len() - 1])
        && bytes
            .iter()
            .all(|&b| alphanumeric(b) || b == b'-' || b == b'_' || b == b'.')
}

/// Whether Kubernetes will accept `key` as a label or annotation key.
///
/// Both use the same syntax: an optional DNS-subdomain prefix and a `/`, then a
/// name of at most 63 characters that begins and ends alphanumeric.
fn is_valid_metadata_key(key: &str) -> bool {
    let name = match key.split_once('/') {
        Some((prefix, name)) => {
            let prefix_ok = !prefix.is_empty()
                && prefix.len() <= 253
                && prefix.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                });
            if !prefix_ok {
                return false;
            }
            name
        }
        None => key,
    };
    !name.is_empty() && is_valid_label_value(name) && name.len() <= 63
}

/// Split a definition's labels into what can be a Kubernetes label and what has
/// to be an annotation.
///
/// The split is not cosmetic. `gfs.repo` carries a filesystem path, and a single
/// invalid label value makes the API server reject the entire manifest — so a
/// naive merge would take down every provision on this adapter. An entry whose
/// *key* is invalid is dropped: annotation keys obey the same syntax, so there
/// is nowhere valid to put it.
/// The StatefulSets among `sets` that were provisioned for the repository at
/// `repo`: a path is not a valid label value, so it travels as the `gfs.repo`
/// annotation (see [`split_labels_and_annotations`]).
fn instances_provisioned_for(sets: Vec<StatefulSet>, repo: &str) -> Vec<InstanceId> {
    sets.into_iter()
        .filter(|set| {
            set.metadata
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get("gfs.repo"))
                .is_some_and(|annotated| annotated == repo)
        })
        .filter_map(|set| set.metadata.name)
        .map(InstanceId)
        .collect()
}

fn split_labels_and_annotations(
    definition_labels: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut labels = BTreeMap::new();
    let mut annotations = BTreeMap::new();
    for (key, value) in definition_labels {
        if !is_valid_metadata_key(key) {
            tracing::warn!(
                key = %key,
                "dropping definition label: not a valid Kubernetes metadata key"
            );
            continue;
        }
        if is_valid_label_value(value) {
            labels.insert(key.clone(), value.clone());
        } else {
            annotations.insert(key.clone(), value.clone());
        }
    }
    (labels, annotations)
}

/// Parse a Kubernetes CPU quantity into millicores.
///
/// The API server hands these back in whichever form was written: `"4"`,
/// `"3800m"`, `"0.5"`, and — on `allocatable` for some runtimes — nano or micro
/// suffixes. Getting this wrong by a factor of 1000 in either direction is the
/// kind of error that looks like correct behaviour until a node fills up.
fn parse_cpu_millicores(quantity: &str) -> Option<u64> {
    let q = quantity.trim();
    if let Some(v) = q.strip_suffix('m') {
        return v.parse::<u64>().ok();
    }
    if let Some(v) = q.strip_suffix('u') {
        return v.parse::<u64>().ok().map(|micro| micro / 1_000);
    }
    if let Some(v) = q.strip_suffix('n') {
        return v.parse::<u64>().ok().map(|nano| nano / 1_000_000);
    }
    // Whole or fractional cores. Round up: a request must never resolve to less
    // than it asked for, and headroom must never look larger than it is.
    let cores = q.parse::<f64>().ok()?;
    if !cores.is_finite() || cores < 0.0 {
        return None;
    }
    Some((cores * 1000.0).ceil() as u64)
}

/// Parse a Kubernetes memory quantity into MiB.
///
/// Binary suffixes (`Ki`, `Mi`, `Gi`, `Ti`) and decimal ones (`K`, `M`, `G`,
/// `T`) mean different things — 1 MB is about 4.9% smaller than 1 MiB — and a
/// bare figure is bytes. Conflating them silently misreports a node's headroom.
fn parse_memory_mb(quantity: &str) -> Option<u64> {
    const MIB: u64 = 1024 * 1024;
    let q = quantity.trim();
    let (value, multiplier) = if let Some(v) = q.strip_suffix("Ki") {
        (v, 1024u64)
    } else if let Some(v) = q.strip_suffix("Mi") {
        (v, MIB)
    } else if let Some(v) = q.strip_suffix("Gi") {
        (v, 1024 * MIB)
    } else if let Some(v) = q.strip_suffix("Ti") {
        (v, 1024 * 1024 * MIB)
    } else if let Some(v) = q.strip_suffix('K').or_else(|| q.strip_suffix('k')) {
        (v, 1_000u64)
    } else if let Some(v) = q.strip_suffix('M') {
        (v, 1_000_000u64)
    } else if let Some(v) = q.strip_suffix('G') {
        (v, 1_000_000_000u64)
    } else if let Some(v) = q.strip_suffix('T') {
        (v, 1_000_000_000_000u64)
    } else {
        (q, 1u64)
    };
    let bytes = value.trim().parse::<f64>().ok()?;
    if !bytes.is_finite() || bytes < 0.0 {
        return None;
    }
    // Round DOWN to MiB here: this figure describes how much room exists, and
    // rounding it up would invent capacity the node does not have.
    Some(((bytes * multiplier as f64) / MIB as f64).floor() as u64)
}

/// A pod whose resources are no longer held by the scheduler.
fn pod_is_terminal(pod: &Pod) -> bool {
    matches!(
        pod.status.as_ref().and_then(|s| s.phase.as_deref()),
        Some("Succeeded" | "Failed")
    )
}

/// Sum the CPU and memory *requests* of a pod's containers, in millicores/MiB.
///
/// Init containers are counted at their maximum rather than their sum, matching
/// how the scheduler computes a pod's effective request: init containers run
/// one at a time, so the pod needs the largest, not the total.
fn pod_requests(pod: &Pod) -> (u64, u64) {
    let Some(spec) = pod.spec.as_ref() else {
        return (0, 0);
    };
    let request_of = |c: &Container| -> (u64, u64) {
        let Some(requests) = c.resources.as_ref().and_then(|r| r.requests.as_ref()) else {
            return (0, 0);
        };
        (
            requests
                .get("cpu")
                .and_then(|q| parse_cpu_millicores(&q.0))
                .unwrap_or(0),
            requests
                .get("memory")
                .and_then(|q| parse_memory_mb(&q.0))
                .unwrap_or(0),
        )
    };
    let (mut cpu, mut memory) = (0u64, 0u64);
    for c in &spec.containers {
        let (a, b) = request_of(c);
        cpu += a;
        memory += b;
    }
    let (mut init_cpu, mut init_memory) = (0u64, 0u64);
    for c in spec.init_containers.iter().flatten() {
        let (a, b) = request_of(c);
        init_cpu = init_cpu.max(a);
        init_memory = init_memory.max(b);
    }
    (cpu.max(init_cpu), memory.max(init_memory))
}

/// Recover the [`InstanceId`] a managed pod belongs to from its instance label.
fn instance_id_from_pod(pod: &Pod) -> Option<InstanceId> {
    pod.metadata
        .labels
        .as_ref()
        .and_then(|labels| labels.get(INSTANCE_LABEL_KEY))
        .map(|value| InstanceId(value.clone()))
}

/// Map a watched pod to `(InstanceId, InstanceState)` using the same readiness
/// mapping the poll path uses, so the watch changes only the timing of an edge.
fn instance_update_from_pod(pod: &Pod) -> Option<(InstanceId, InstanceState)> {
    let id = instance_id_from_pod(pod)?;
    let state = KubernetesCompute::instance_status_from_pod(&id, Some(pod.clone())).state;
    Some((id, state))
}

/// Name of the per-instance Secret that is the durable home of the
/// deploy-time database credentials (the admin password).
///
/// The StatefulSet references this Secret via `secretKeyRef`, so a
/// checkout/clone reprovision that rebuilds the pod spec from the provider's
/// *default* definition keeps advertising the real deploy-time password
/// instead of the registry default (see `checkout::reprovision_after_pvc_restore`).
pub fn credentials_secret_name(instance: &str) -> String {
    format!("{}-credentials", instance.trim())
}

/// Credential-bearing env vars. Same name rule the domain deploy path uses to
/// inject the generated password (`InitRepositoryUseCase::deploy_database`):
/// any var whose name contains `PASSWORD`.
fn is_credential_env_name(name: &str) -> bool {
    name.contains("PASSWORD")
}

/// Deploy-time credential values present in a definition (credential env vars
/// with a non-empty value).
fn credential_values_from_definition(def: &ComputeDefinition) -> BTreeMap<String, String> {
    def.env
        .iter()
        .filter(|e| is_credential_env_name(&e.name))
        .filter_map(|e| {
            e.default
                .clone()
                .filter(|v| !v.is_empty())
                .map(|v| (e.name.clone(), v))
        })
        .collect()
}

fn credentials_secret_manifest(
    namespace: &str,
    instance: &str,
    values: &BTreeMap<String, String>,
) -> Secret {
    // Populate `data` directly (not the write-only `stringData`): server-side
    // apply then owns the exact field the read path consumes, with no
    // server-side conversion in between.
    let mut data: BTreeMap<String, k8s_openapi::ByteString> = values
        .iter()
        .filter(|(k, _)| k.as_str() != MANAGEMENT_PGPASS_FILE)
        .map(|(k, v)| (k.clone(), k8s_openapi::ByteString(v.clone().into_bytes())))
        .collect();
    if let Some(line) = values
        .get(POSTGRES_PASSWORD_ENV)
        .and_then(|password| pgpass_line(password))
    {
        data.insert(
            MANAGEMENT_PGPASS_FILE.to_string(),
            k8s_openapi::ByteString(line.into_bytes()),
        );
    }
    Secret {
        metadata: ObjectMeta {
            name: Some(credentials_secret_name(instance)),
            namespace: Some(namespace.to_string()),
            labels: Some(labels_for(instance)),
            ..Default::default()
        },
        data: Some(data),
        type_: Some("Opaque".to_string()),
        ..Default::default()
    }
}

fn task_env_and_secret(
    namespace: &str,
    task: &str,
    def: &ComputeDefinition,
) -> (Vec<k8s_openapi::api::core::v1::EnvVar>, Option<Secret>) {
    let mut secret_values: BTreeMap<String, k8s_openapi::ByteString> = BTreeMap::new();
    let env = def
        .env
        .iter()
        .map(|e| match &e.default {
            Some(value) if is_credential_env_name(&e.name) => {
                secret_values.insert(
                    e.name.clone(),
                    k8s_openapi::ByteString(value.clone().into_bytes()),
                );
                k8s_openapi::api::core::v1::EnvVar {
                    name: e.name.clone(),
                    value: None,
                    value_from: Some(EnvVarSource {
                        secret_key_ref: Some(SecretKeySelector {
                            name: task.to_string(),
                            key: e.name.clone(),
                            optional: Some(false),
                        }),
                        ..Default::default()
                    }),
                }
            }
            _ => k8s_openapi::api::core::v1::EnvVar {
                name: e.name.clone(),
                value: e.default.clone(),
                ..Default::default()
            },
        })
        .collect();
    let secret = (!secret_values.is_empty()).then(|| Secret {
        metadata: ObjectMeta {
            name: Some(task.to_string()),
            namespace: Some(namespace.to_string()),
            labels: Some(labels_for(task)),
            ..Default::default()
        },
        data: Some(secret_values),
        type_: Some("Opaque".to_string()),
        ..Default::default()
    });
    (env, secret)
}

#[derive(Clone, PartialEq, Eq)]
pub struct ManagementPassword(String);

impl ManagementPassword {
    pub fn new(password: impl Into<String>) -> Result<Self> {
        let password = password.into();
        if pgpass_line(&password).is_none() {
            return Err(ComputeError::Internal(
                "a management password must be non-empty and hold no line break".to_string(),
            ));
        }
        Ok(Self(password))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ManagementPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagementPassword(<redacted>)")
    }
}

fn credential_values_with_management_password(
    adopted: Option<Secret>,
    password: &ManagementPassword,
) -> BTreeMap<String, String> {
    let mut values = adopted.map(decode_secret_values).unwrap_or_default();
    values.insert(
        POSTGRES_PASSWORD_ENV.to_string(),
        password.expose().to_string(),
    );
    values
}

fn pgpass_key_is_out_of_step(secret: &Secret) -> bool {
    let entry = |key: &str| {
        secret
            .data
            .as_ref()
            .and_then(|data| data.get(key))
            .and_then(|value| std::str::from_utf8(&value.0).ok())
    };
    let expected = entry(POSTGRES_PASSWORD_ENV).and_then(pgpass_line);
    expected.as_deref() != entry(MANAGEMENT_PGPASS_FILE)
}

/// Decode the UTF-8 credential entries of a credentials Secret.
fn decode_secret_values(secret: Secret) -> BTreeMap<String, String> {
    secret
        .data
        .unwrap_or_default()
        .into_iter()
        .filter(|(k, _)| k != MANAGEMENT_PGPASS_FILE)
        .filter_map(|(k, v)| String::from_utf8(v.0).ok().map(|s| (k, s)))
        .collect()
}

/// Container env for the StatefulSet. Credential vars are routed through the
/// per-instance credentials Secret (`secretKeyRef`) instead of a literal
/// value, so a reprovision built from the provider's default definition
/// cannot change the advertised password. `optional: true` keeps pods of
/// pre-Secret instances schedulable: with the var unset, the engine
/// entrypoint skips it (the restored data dir is already initialised) and
/// the platform reports a blank — not wrong — password, which the control
/// plane preserves.
fn container_env_for(
    instance: &str,
    def: &ComputeDefinition,
) -> Vec<k8s_openapi::api::core::v1::EnvVar> {
    def.env
        .iter()
        .map(|e| {
            if is_credential_env_name(&e.name) {
                k8s_openapi::api::core::v1::EnvVar {
                    name: e.name.clone(),
                    value: None,
                    value_from: Some(EnvVarSource {
                        secret_key_ref: Some(SecretKeySelector {
                            name: credentials_secret_name(instance),
                            key: e.name.clone(),
                            optional: Some(true),
                        }),
                        ..Default::default()
                    }),
                }
            } else {
                k8s_openapi::api::core::v1::EnvVar {
                    name: e.name.clone(),
                    value: e.default.clone(),
                    ..Default::default()
                }
            }
        })
        .collect()
}

/// Overlay `overrides` onto `env`: replace same-name entries, append new ones.
fn overlay_env(env: &mut Vec<(String, String)>, overrides: Vec<(String, String)>) {
    for (name, value) in overrides {
        match env.iter_mut().find(|(k, _)| *k == name) {
            Some(entry) => entry.1 = value,
            None => env.push((name, value)),
        }
    }
}

pub mod checkout;

/// A delete succeeded or found nothing to delete. Any other answer, including
/// a cluster that cannot be reached, is an error: treating it as done let
/// `gfs destroy` report the instance removed and drop the only record of a
/// database that was still running.
fn deleted<T>(kind: &str, name: &str, result: std::result::Result<T, kube::Error>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(err)) if err.code == 404 => Ok(()),
        Err(e) => Err(ComputeError::Internal(format!(
            "k8s {kind} '{name}' delete failed: {e}"
        ))),
    }
}

#[derive(Clone)]
pub struct KubernetesCompute {
    client: Client,
    namespace: String,
}

impl KubernetesCompute {
    pub async fn new(namespace: Option<String>) -> std::result::Result<Self, ComputeError> {
        let client = Client::try_default().await.map_err(|e| {
            ComputeError::NotAvailable(format!("kubernetes client unavailable: {e}"))
        })?;
        Ok(Self {
            client,
            namespace: namespace.unwrap_or_else(|| DEFAULT_NAMESPACE.to_string()),
        })
    }

    fn api_statefulsets(&self) -> Api<StatefulSet> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn api_services(&self) -> Api<Service> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn api_pods(&self) -> Api<Pod> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn api_pvcs(&self) -> Api<PersistentVolumeClaim> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn api_secrets(&self) -> Api<Secret> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn svc_name(instance: &str) -> String {
        format!("{instance}-svc")
    }

    fn pvc_name_for(instance: &str, def: &ComputeDefinition) -> String {
        // Kubernetes-specific convention:
        // - if host_data_dir is set to `pvc:<name>` we treat `<name>` as the PVC to mount.
        // - otherwise we default to a PVC derived from instance name.
        if let Some(ref hd) = def.host_data_dir {
            let s = hd.to_string_lossy();
            let s = s.trim();
            if let Some(rest) = s.strip_prefix("pvc:") {
                let rest = rest.trim();
                if !rest.is_empty() {
                    return rest.to_string();
                }
            }
        }
        format!("{instance}-data")
    }

    fn statefulset_manifest(&self, instance: &str, def: &ComputeDefinition) -> StatefulSet {
        Self::statefulset_manifest_in(&self.namespace, instance, def, k8s_tls_secret().as_deref())
    }

    /// The manifest builder, free of the client.
    ///
    /// Split out so what this adapter actually asks Kubernetes for can be
    /// asserted in a unit test. `KubernetesCompute::new` needs a reachable
    /// cluster, so anything reachable only through `&self` is untestable — and
    /// "the pod carries the right limits" is exactly the claim that must not
    /// rest on a live-cluster run alone.
    fn statefulset_manifest_in(
        namespace: &str,
        instance: &str,
        def: &ComputeDefinition,
        tls_secret: Option<&str>,
    ) -> StatefulSet {
        let labels = labels_for(instance);
        let svc_name = Self::svc_name(instance);
        let pvc_name = Self::pvc_name_for(instance, def);

        let mut env = container_env_for(instance, def);

        let container_ports: Vec<k8s_openapi::api::core::v1::ContainerPort> = def
            .ports
            .iter()
            .map(|p| {
                let mut cp = k8s_openapi::api::core::v1::ContainerPort {
                    container_port: i32::from(p.compute_port),
                    name: Some(format!("p{}", p.compute_port)),
                    ..Default::default()
                };
                if is_published(def) {
                    cp.host_port = host_port_from_mapping(p);
                }
                cp
            })
            .collect();

        let mut mounts = vec![VolumeMount {
            name: "data".to_string(),
            mount_path: def.data_dir.to_string_lossy().into_owned(),
            ..Default::default()
        }];

        let mut volumes = vec![Volume {
            name: "data".to_string(),
            persistent_volume_claim: Some(
                k8s_openapi::api::core::v1::PersistentVolumeClaimVolumeSource {
                    claim_name: pvc_name,
                    ..Default::default()
                },
            ),
            ..Default::default()
        }];

        let mut args = def.args.clone();
        let mut init_containers: Vec<Container> = Vec::new();

        // Startup seal: boot Postgres with a node-controlled `hba_file`
        // that admits ONLY loopback, with the password, so NO network path (NodePort / hostPort /
        // in-cluster ClusterIP) can authenticate with the credentials a snapshot
        // restore rolls back. The reconciler runs over the loopback exec seam while
        // sealed; the node opens external auth (appends `host all all all
        // scram-sha-256` + `pg_reload_conf`) only AFTER reconcile completes. An
        // initContainer populates the file in a shared emptyDir before Postgres starts,
        // so the seal is airtight from the pod's first byte on the wire.
        if def.image.contains("postgres") {
            mounts.push(VolumeMount {
                name: "gfs-hba".to_string(),
                mount_path: "/gfs-hba".to_string(),
                ..Default::default()
            });
            volumes.push(Volume {
                name: "gfs-hba".to_string(),
                empty_dir: Some(Default::default()),
                ..Default::default()
            });
            init_containers.push(Container {
                name: "gfs-seal-hba".to_string(),
                image: Some(def.image.clone()),
                image_pull_policy: Some("IfNotPresent".to_string()),
                command: Some(vec!["sh".to_string(), "-c".to_string(), seal_hba_command()]),
                volume_mounts: Some(vec![VolumeMount {
                    name: "gfs-hba".to_string(),
                    mount_path: "/gfs-hba".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            });
            args.push("-c".to_string());
            args.push("hba_file=/gfs-hba/pg_hba.conf".to_string());
            let (volume, mount) = pgpass_secret_volume(instance);
            volumes.push(volume);
            mounts.push(mount);
            env.push(k8s_openapi::api::core::v1::EnvVar {
                name: PGPASSFILE_ENV.to_string(),
                value: Some(MANAGEMENT_PGPASS_PATH.to_string()),
                ..Default::default()
            });
            if let Some(secret_name) = tls_secret {
                let (volume, mount) = tls_secret_volume(secret_name);
                volumes.push(volume);
                mounts.push(mount);
            }
        }
        if let Some(extension) = &def.profile.extension {
            add_extension(
                extension,
                &def.image,
                (&mut volumes, &mut mounts),
                &mut env,
                &mut init_containers,
            );
        }

        // MySQL serves the same mounted pair. Without it the server falls back to
        // its self-signed certificate, which no client can verify.
        if let Some(secret_name) = tls_secret.filter(|_| is_mysql_family(&def.image)) {
            let (secret_volume, secret_mount) = tls_secret_volume(secret_name);
            volumes.push(secret_volume);
            volumes.push(Volume {
                name: MYSQL_TLS_VOLUME.to_string(),
                empty_dir: Some(Default::default()),
                ..Default::default()
            });
            let copy_mount = VolumeMount {
                name: MYSQL_TLS_VOLUME.to_string(),
                mount_path: MYSQL_TLS_DIR.to_string(),
                ..Default::default()
            };
            init_containers.push(Container {
                name: "gfs-copy-tls".to_string(),
                image: Some(def.image.clone()),
                image_pull_policy: Some("IfNotPresent".to_string()),
                command: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    mysql_tls_copy_command(),
                ]),
                volume_mounts: Some(vec![secret_mount, copy_mount.clone()]),
                ..Default::default()
            });
            // Writable: renewal swaps a new pair in and reloads TLS without a restart.
            mounts.push(copy_mount);
            args.push(format!("--ssl-cert={MYSQL_TLS_DIR}/server.crt"));
            args.push(format!("--ssl-key={MYSQL_TLS_DIR}/server.key"));
        }

        // Readiness probe: prove the engine is actually query-serving, so the
        // pod's Ready condition — and therefore the instance's `Running` state
        // (see `instance_status_from_pod`) — reflects "serving", not merely
        // "process started" or "port open". Prefer an engine-aware exec check
        // over loopback: it is seal-independent (never authenticates, so it works
        // while the pod boots under the loopback-only credential seal) AND, unlike
        // a raw TCP connect, it distinguishes "accepting queries" from "port open
        // but still in recovery" and does not accrue aborted-connection errors
        // (which would eventually host-block a MySQL engine). Engines without a
        // cheap exec check fall back to a TCP connect. Tolerant thresholds keep a
        // momentary blip on a healthy engine from flipping it out of Ready.
        let readiness_probe = def.ports.first().map(|p| {
            let port = i32::from(p.compute_port);
            let image = def.image.as_str();
            let is_postgres = ["postgres", "postgis", "timescale"]
                .iter()
                .any(|f| image.contains(f));
            let is_mysql = is_mysql_family(image);
            let exec_command: Option<Vec<String>> = if let Some(command) =
                def.profile.readiness_command.as_deref()
            {
                Some(vec!["sh".into(), "-c".into(), command.to_string()])
            } else if is_postgres {
                // pg_isready exits 0 only once the server accepts connections; it
                // reports "rejecting" (57P03) throughout initdb/WAL recovery.
                //
                // `-U` is not optional here. Without it libpq falls back to the OS
                // user, and this container runs as root -- so every probe logged
                // `FATAL: role "root" does not exist`, once per period, per pod,
                // for the life of the pod. Measured on the dev cluster: 400 of the
                // last 400 log lines, 5s apart, matching periodSeconds.
                //
                // The probe never noticed, which is why it survived: pg_isready
                // exits 0 either way, because a rejected login is still a response.
                // It answers "did the server reply", not "could I log in".
                //
                // Hardcoding `-U postgres` does NOT fix it -- POSTGRES_USER is the
                // image's superuser and is `gfs_super` here, so that only swaps one
                // FATAL for another (verified). Reading the variable needs a shell,
                // since an exec probe is an argv vector with nothing to expand it;
                // same wrapper the MySQL branch below already uses.
                Some(postgres_readiness_command(port))
            } else if is_mysql {
                // `mysqladmin ping` exits 0 when the server responds — including on
                // an auth error — so it is a seal-independent liveness check that
                // does not count toward MySQL's per-host connection-error cap.
                // MariaDB 11+ renamed the tool to `mariadb-admin`; try both.
                let ping =
                    |tool: &str| format!("{tool} ping -h 127.0.0.1 --protocol=TCP --port={port}");
                Some(vec![
                    "sh".into(),
                    "-c".into(),
                    format!("{} || {}", ping("mysqladmin"), ping("mariadb-admin")),
                ])
            } else {
                None
            };
            let (exec, tcp_socket) = match exec_command {
                Some(command) => (
                    Some(k8s_openapi::api::core::v1::ExecAction {
                        command: Some(command),
                    }),
                    None,
                ),
                None => (
                    None,
                    Some(TCPSocketAction {
                        port: IntOrString::Int(port),
                        ..Default::default()
                    }),
                ),
            };
            Probe {
                exec,
                tcp_socket,
                period_seconds: Some(5),
                timeout_seconds: Some(3),
                failure_threshold: Some(3),
                success_threshold: Some(1),
                ..Default::default()
            }
        });

        let container = Container {
            name: "db".to_string(),
            image: Some(def.image.clone()),
            image_pull_policy: Some("IfNotPresent".to_string()),
            env: Some(env),
            ports: Some(container_ports),
            volume_mounts: Some(mounts),
            args: if args.is_empty() { None } else { Some(args) },
            readiness_probe,
            resources: resource_requirements_for(def.resources),
            ..Default::default()
        };

        // The definition's labels join the object and its pod template, but NOT
        // the selector: `spec.selector` is immutable after creation, so widening
        // it would orphan every StatefulSet that already exists from its pods.
        // The adapter-owned labels are merged last and win any key collision,
        // because they are exactly what the selector matches.
        let (definition_labels, definition_annotations) = split_labels_and_annotations(&def.labels);
        let mut metadata_labels = definition_labels;
        metadata_labels.extend(labels.clone());
        let annotations = (!definition_annotations.is_empty()).then_some(definition_annotations);

        StatefulSet {
            metadata: ObjectMeta {
                name: Some(instance.to_string()),
                namespace: Some(namespace.to_string()),
                labels: Some(metadata_labels.clone()),
                annotations: annotations.clone(),
                ..Default::default()
            },
            spec: Some(k8s_openapi::api::apps::v1::StatefulSetSpec {
                service_name: Some(svc_name),
                replicas: Some(1),
                selector: LabelSelector {
                    match_labels: Some(labels.clone()),
                    ..Default::default()
                },
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta {
                        labels: Some(metadata_labels),
                        annotations,
                        ..Default::default()
                    }),
                    spec: Some(PodSpec {
                        // Lazy-clone dblink/pg_dump reach external hosts; k3s CoreDNS
                        // is often broken on agents — use the node's resolver.
                        dns_policy: Some("Default".to_string()),
                        automount_service_account_token: Some(false),
                        enable_service_links: Some(false),
                        // Run as root so the postgres entrypoint can chown its data dir on
                        // a freshly-provisioned (root-owned) PVC, then drop to the postgres
                        // user itself. The image bakes in USER postgres (uid 100), which
                        // cannot chown the volume — initdb then fails with
                        // "could not change permissions of directory". This mirrors how the
                        // official postgres images are meant to be run.
                        // NOTE: restricted Pod-Security-Admission clusters that forbid
                        // runAsUser=0 need a non-root postgres image or an fsGroup-based
                        // volume chown instead of this root entrypoint.
                        security_context: Some(pod_security_context_for(def)),
                        init_containers: if init_containers.is_empty() {
                            None
                        } else {
                            Some(init_containers)
                        },
                        containers: vec![container],
                        volumes: Some(volumes),
                        node_selector: k8s_schedule_node_selector().or_else(|| {
                            // Legacy local-path: pin to control-plane when no ZFS SC.
                            k8s_storage_class().is_none().then(|| {
                                BTreeMap::from([(
                                    "node-role.kubernetes.io/control-plane".to_string(),
                                    "true".to_string(),
                                )])
                            })
                        }),
                        ..Default::default()
                    }),
                },
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn service_manifest(&self, instance: &str, def: &ComputeDefinition) -> Service {
        let labels = labels_for(instance);
        let svc_name = Self::svc_name(instance);
        let service_ports = service_ports_for(&def.ports, is_published(def));

        Service {
            metadata: ObjectMeta {
                name: Some(svc_name),
                namespace: Some(self.namespace.clone()),
                labels: Some(labels.clone()),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                type_: Some(service_type_for(is_published(def)).to_string()),
                selector: Some(labels),
                ports: Some(service_ports),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn get_service(&self, instance: &str) -> Result<Service> {
        let api = self.api_services();
        let name = Self::svc_name(instance);
        api.get(&name)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s service get failed: {e}")))
    }

    fn node_port_from_service(svc: &Service, compute_port: u16) -> Option<u16> {
        let ports = svc.spec.as_ref()?.ports.as_ref()?;
        for p in ports {
            if p.port == i32::from(compute_port)
                && let Some(np) = p.node_port.filter(|n| *n > 0)
            {
                return Some(np as u16);
            }
        }
        None
    }

    fn pvc_manifest(&self, instance: &str, volume_bytes: Option<u64>) -> PersistentVolumeClaim {
        let size = pvc_size(volume_bytes);
        let labels = labels_for(instance);
        // PVC manifest only used for the default PVC naming path.
        let pvc_name = format!("{instance}-data");
        PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some(pvc_name),
                namespace: Some(self.namespace.clone()),
                labels: Some(labels),
                ..Default::default()
            },
            spec: Some(PersistentVolumeClaimSpec {
                access_modes: Some(vec!["ReadWriteOnce".to_string()]),
                storage_class_name: k8s_storage_class(),
                resources: Some(k8s_openapi::api::core::v1::VolumeResourceRequirements {
                    requests: Some(BTreeMap::from([(
                        "storage".to_string(),
                        k8s_openapi::apimachinery::pkg::api::resource::Quantity(size),
                    )])),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn ensure_service(&self, instance: &str, def: &ComputeDefinition) -> Result<()> {
        let api = self.api_services();
        let name = Self::svc_name(instance);
        let svc = self.service_manifest(instance, def);
        let pp = PatchParams::apply("gfs").force();
        api.patch(&name, &pp, &Patch::Apply(&svc))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s service apply failed: {e}")))?;
        Ok(())
    }

    async fn ensure_pvc(&self, instance: &str, volume_bytes: Option<u64>) -> Result<()> {
        let api = self.api_pvcs();
        let name = format!("{instance}-data");
        // Leave an existing claim as it is: re-applying the configured size to
        // one whose quota was raised is a shrink, which Kubernetes rejects.
        if api
            .get_opt(&name)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s pvc get failed: {e}")))?
            .is_some()
        {
            return Ok(());
        }
        let pvc = self.pvc_manifest(instance, volume_bytes);
        let pp = PatchParams::apply("gfs").force();
        api.patch(&name, &pp, &Patch::Apply(&pvc))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s pvc apply failed: {e}")))?;
        Ok(())
    }

    async fn ensure_statefulset(&self, instance: &str, def: &ComputeDefinition) -> Result<()> {
        let sts = self.statefulset_manifest(instance, def);
        refuse_an_unservable_extension(def, &sts)?;
        self.bring_pgpass_key_in_step(instance).await?;
        let api = self.api_statefulsets();
        let pp = PatchParams::apply("gfs").force();
        api.patch(instance, &pp, &Patch::Apply(&sts))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s statefulset apply failed: {e}")))?;
        Ok(())
    }

    async fn find_pod_name(&self, instance: &str) -> Result<String> {
        let api = self.api_pods();
        let lp = ListParams::default().labels(&format!("{INSTANCE_LABEL_KEY}={instance}"));
        let pods = api
            .list(&lp)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s pod list failed: {e}")))?;
        let items = pods.items;
        let name = items
            .iter()
            .find(|p| {
                p.status
                    .as_ref()
                    .and_then(|s| s.phase.as_deref())
                    .map(|ph| ph == "Running")
                    .unwrap_or(false)
            })
            .or_else(|| items.first())
            .and_then(|p| p.metadata.name.clone())
            .ok_or_else(|| ComputeError::NotFound(instance.to_string()))?;
        Ok(name)
    }

    /// Poll for a pod that is Running AND Ready, preferring the newest and
    /// ignoring Terminating pods. After a checkout reprovision the old pod may
    /// still be Terminating while the new one is Pending; exec'ing into a
    /// not-ready pod fails the WebSocket upgrade with `400 Bad Request`.
    async fn wait_ready_pod_name(&self, instance: &str) -> Result<String> {
        self.wait_ready_pod_name_up_to(instance, READY_WINDOW).await
    }

    async fn is_coming_up(&self, instance: &str) -> bool {
        let lp = ListParams::default().labels(&format!("{INSTANCE_LABEL_KEY}={instance}"));
        let Ok(pods) = self.api_pods().list(&lp).await else {
            return false;
        };
        for pod in &pods.items {
            let Some(name) = pod.metadata.name.as_deref() else {
                continue;
            };
            let events = Api::<Event>::namespaced(self.client.clone(), &self.namespace)
                .list(&ListParams::default().fields(&format!(
                    "involvedObject.kind=Pod,involvedObject.name={name}"
                )))
                .await
                .map(|list| list.items)
                .unwrap_or_default();
            if pod_is_coming_up(pod, &events) {
                return true;
            }
        }
        false
    }

    async fn wait_ready_pod_name_up_to(
        &self,
        instance: &str,
        ceiling: std::time::Duration,
    ) -> Result<String> {
        use std::time::Duration;
        // Fast-fail when no pod is coming, so the caller does not burn the full
        // deadline hanging and then get a misleading "not Ready" error: the
        // instance is stopped (StatefulSet scaled to zero), or its StatefulSet is
        // gone (removed, and never rebuilt). Only a StatefulSet that exists with
        // replicas, or one that cannot be read, is waited for. NotAvailable has a
        // bare `{0}` Display: these are expected states, not internal faults.
        match self.api_statefulsets().get_opt(instance).await {
            Ok(Some(statefulset))
                if statefulset.spec.as_ref().and_then(|spec| spec.replicas) == Some(0) =>
            {
                return Err(ComputeError::NotAvailable(format!(
                    "instance '{instance}' is stopped (scaled to zero); resume it \
                     (e.g. `gfs compute start`) before running this operation"
                )));
            }
            Ok(None) => {
                return Err(ComputeError::NotAvailable(format!(
                    "instance '{instance}' has no StatefulSet: it was removed and must be \
                     deployed again before running this operation"
                )));
            }
            Ok(Some(_)) | Err(_) => {}
        }
        use kube::runtime::watcher;
        use tokio_stream::StreamExt;

        let api = self.api_pods();
        let config = watcher::Config::default().labels(&format!("{INSTANCE_LABEL_KEY}={instance}"));

        // Watch the instance's pods and return the newest Ready, non-terminating
        // one the moment it appears — no polling. The watcher's initial list seeds
        // the current pods; ongoing events report each transition (including a
        // Ready-condition flip), so a pod that becomes ready after the watch
        // starts is delivered as an event rather than caught on the next tick.
        let find_ready = async {
            let mut pods: std::collections::HashMap<String, Pod> = std::collections::HashMap::new();
            let stream = watcher(api, config);
            tokio::pin!(stream);
            while let Some(event) = stream.next().await {
                match event {
                    Ok(watcher::Event::Apply(pod)) | Ok(watcher::Event::InitApply(pod)) => {
                        if let Some(name) = pod.metadata.name.clone() {
                            pods.insert(name, pod);
                        }
                    }
                    Ok(watcher::Event::Delete(pod)) => {
                        if let Some(name) = pod.metadata.name.as_ref() {
                            pods.remove(name);
                        }
                    }
                    // A relist begins: drop the stale snapshot and rebuild it from
                    // the InitApply events that follow.
                    Ok(watcher::Event::Init) => pods.clear(),
                    Ok(watcher::Event::InitDone) => {}
                    Err(e) => {
                        tracing::debug!("wait_ready pod watch error (retrying): {e}");
                        continue;
                    }
                }
                // Same selection as the former poll: the newest non-terminating
                // Ready pod, so a checkout reprovision's terminating old pod is
                // ignored in favour of the fresh one.
                let mut ready: Vec<&Pod> = pods
                    .values()
                    .filter(|p| p.metadata.deletion_timestamp.is_none() && pod_is_ready(p))
                    .collect();
                ready.sort_by(|a, b| {
                    a.metadata
                        .creation_timestamp
                        .as_ref()
                        .map(|t| t.0)
                        .cmp(&b.metadata.creation_timestamp.as_ref().map(|t| t.0))
                });
                if let Some(name) = ready.last().and_then(|p| p.metadata.name.clone()) {
                    return Ok::<String, ComputeError>(name);
                }
            }
            Err(ComputeError::Internal(format!(
                "pod watch for instance '{instance}' ended before a Ready pod appeared"
            )))
        };

        // A pod that cannot mount its data volume is never Ready: say so now, not at
        // the deadline. Mount failures are events, not pod changes, so this polls.
        let mount_blocked = async {
            let id = InstanceId(instance.to_string());
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(Some(blocker)) = self.mount_blocker_of(&id).await {
                    return blocker;
                }
            }
        };
        let ready_or_lost = async {
            tokio::select! {
                ready = find_ready => ready,
                blocker = mount_blocked => Err(ComputeError::NotAvailable(match blocker {
                    MountBlocker::VolumeLost => format!(
                        "the data volume of instance '{instance}' no longer exists"
                    ),
                    MountBlocker::PoolNotImported(pool) => format!(
                        "the ZFS pool '{pool}' holding the data volume of instance \
                         '{instance}' is not imported on its node; start it again once \
                         the pool is back"
                    ),
                })),
            }
        };

        tokio::pin!(ready_or_lost);
        let mut waited = Duration::ZERO;
        loop {
            if let Ok(result) = tokio::time::timeout(READY_WINDOW, &mut ready_or_lost).await {
                return result;
            }
            waited += READY_WINDOW;
            let is_coming_up = self.is_coming_up(instance).await;
            if is_coming_up && waited < ceiling {
                tracing::info!(
                    "instance '{instance}' is still starting after {}s{}",
                    waited.as_secs(),
                    self.describe_not_ready(instance).await
                );
                continue;
            }
            let message = format!(
                "instance '{instance}' did not become ready within {}s{}",
                waited.as_secs(),
                self.describe_not_ready(instance).await
            );
            return Err(if is_coming_up {
                ComputeError::StillStarting(message)
            } else {
                ComputeError::NotAvailable(message)
            });
        }
    }

    /// Why the instance's pods are not ready, in the cluster's own words.
    ///
    /// "not Ready in time" is true and useless: the cluster already knows the
    /// answer — `ImagePullBackOff` on a version that does not exist,
    /// `CrashLoopBackOff`, or a pod that cannot schedule because its volume will
    /// never bind — and a caller that has just waited two minutes has earned it.
    ///
    /// Best-effort and bounded: this runs on a path that has already failed, so
    /// it must not fail again or hang. An empty string simply adds nothing.
    async fn describe_not_ready(&self, instance: &str) -> String {
        let lp = ListParams::default().labels(&format!("{INSTANCE_LABEL_KEY}={instance}"));
        let Ok(pods) = self.api_pods().list(&lp).await else {
            return String::new();
        };
        let mut reasons: Vec<String> = Vec::new();
        for pod in &pods.items {
            if let Some(reason) = pod_not_ready_reason(pod) {
                reasons.push(reason);
                continue;
            }
            // A pod waiting on a volume that cannot be provisioned reports
            // nothing itself (WaitForFirstConsumer): the reason is on the claim.
            let claims = pod
                .spec
                .iter()
                .flat_map(|spec| spec.volumes.iter().flatten())
                .filter_map(|v| v.persistent_volume_claim.as_ref())
                .map(|c| c.claim_name.clone());
            for claim in claims {
                let Ok(pvc) = self.api_pvcs().get(&claim).await else {
                    continue;
                };
                let events = Api::<Event>::namespaced(self.client.clone(), &self.namespace)
                    .list(&ListParams::default().fields(&format!(
                        "involvedObject.kind=PersistentVolumeClaim,involvedObject.name={claim},type=Warning"
                    )))
                    .await
                    .map(|list| list.items)
                    .unwrap_or_default();
                reasons.extend(pending_claim_reason(&pvc, &events));
            }
        }
        match reasons.is_empty() {
            true => String::new(),
            false => format!(" — {}", reasons.join(" | ")),
        }
    }

    fn instance_status_from_pod(instance: &InstanceId, pod: Option<Pod>) -> InstanceStatus {
        let Some(pod) = pod else {
            return InstanceStatus {
                id: instance.clone(),
                state: InstanceState::Unknown,
                pid: None,
                started_at: None,
                exit_code: None,
            };
        };
        // A pod scaled to zero (replicas=0) keeps phase=Running throughout its
        // termination grace period. Surface a pod that is being deleted as
        // Stopping, not Running, so callers don't mistake a terminating pod for a
        // live instance — this is what lets the auto-resume path re-scale a
        // db whose previous op just re-paused it, instead of skipping the wake
        // (which left replicas=0 and hung the next op waiting for a pod that
        // would never be created).
        if pod.metadata.deletion_timestamp.is_some() {
            return InstanceStatus {
                id: instance.clone(),
                state: InstanceState::Stopping,
                pid: None,
                started_at: None,
                exit_code: None,
            };
        }
        // A broken engine container (crash loop, or an image/config error that
        // prevents it from ever running) keeps phase=Running/Pending indefinitely,
        // so a phase-only mapping would report it "starting" forever. Detect it
        // explicitly and report Failed so a broken deploy surfaces its failure
        // instead of lingering as a perpetual transition.
        if pod_container_broken(&pod) {
            return InstanceStatus {
                id: instance.clone(),
                state: InstanceState::Failed,
                pid: None,
                started_at: None,
                exit_code: None,
            };
        }
        let phase = pod
            .status
            .as_ref()
            .and_then(|s| s.phase.as_deref())
            .unwrap_or("Unknown");
        let state = match phase {
            // Phase `Running` means the container process is up, NOT that the
            // engine is serving: a pod still running initdb/recovery is not ready.
            // Gate `Running` on the pod's Ready condition (driven by the readiness
            // probe) and report a not-ready pod as `Starting` — the same state as
            // `Pending`, so it is never mistaken for a serving engine and never
            // surfaces as an error during provisioning.
            "Running" if pod_is_ready(&pod) => InstanceState::Running,
            "Running" | "Pending" => InstanceState::Starting,
            "Succeeded" => InstanceState::Stopped,
            "Failed" => InstanceState::Failed,
            _ => InstanceState::Unknown,
        };
        InstanceStatus {
            id: instance.clone(),
            state,
            pid: None,
            started_at: None,
            exit_code: None,
        }
    }

    async fn get_pod(&self, instance: &InstanceId) -> Result<Option<Pod>> {
        let api = self.api_pods();
        let lp = ListParams::default().labels(&format!("{INSTANCE_LABEL_KEY}={}", instance.0));
        let pods = api
            .list(&lp)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s pod list failed: {e}")))?;
        Ok(pods.items.into_iter().next())
    }

    fn env_from_pod(pod: &Pod) -> Vec<(String, String)> {
        let Some(containers) = pod.spec.as_ref().and_then(|s| s.containers.first()) else {
            return vec![];
        };
        containers
            .env
            .as_ref()
            .map(|vars| {
                vars.iter()
                    .filter_map(|e| e.value.as_ref().map(|v| (e.name.clone(), v.clone())))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn pod_env_for_instance(&self, id: &InstanceId) -> Vec<(String, String)> {
        let mut env = match self.get_pod(id).await {
            Ok(Some(pod)) => Self::env_from_pod(&pod),
            _ => vec![],
        };
        // The credentials Secret is authoritative for credential vars: pod
        // env literals can predate the Secret (legacy instances), and
        // `secretKeyRef` entries carry no inline value at all.
        overlay_env(&mut env, self.credentials_from_secret(&id.0).await);
        if !env.is_empty() {
            return env;
        }
        if let Ok(Ok(out)) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.exec(id, "printenv POSTGRES_PASSWORD", None),
        )
        .await
        {
            let pw = out.stdout.trim();
            if out.exit_code == 0 && !pw.is_empty() {
                return vec![("POSTGRES_PASSWORD".to_string(), pw.to_string())];
            }
        }
        vec![]
    }

    /// Persist the deploy-time credentials as the per-instance Secret.
    ///
    /// Called from `provision` (fresh deploy) ONLY. Reprovision paths
    /// (`provision_pinned`, used by checkout / clone-seed restore) must never
    /// write this Secret: their definition is the provider default, and
    /// applying it would durably replace the real deploy-time password with
    /// the registry default — the exact defect this Secret exists to prevent.
    async fn apply_credentials_secret(
        &self,
        instance: &str,
        def: &ComputeDefinition,
    ) -> Result<()> {
        let values = credential_values_from_definition(def);
        if values.is_empty() {
            return Ok(());
        }
        let name = credentials_secret_name(instance);
        let secret = credentials_secret_manifest(&self.namespace, instance, &values);
        let pp = PatchParams::apply("gfs").force();
        self.api_secrets()
            .patch(&name, &pp, &Patch::Apply(&secret))
            .await
            .map_err(|e| {
                ComputeError::Internal(format!("k8s credentials secret apply failed: {e}"))
            })?;
        Ok(())
    }

    pub async fn replace_management_password(
        &self,
        instance: &str,
        password: &ManagementPassword,
    ) -> Result<()> {
        let api = self.api_secrets();
        let name = credentials_secret_name(instance);
        let adopted = api.get_opt(&name).await.map_err(|e| {
            ComputeError::Internal(format!("k8s credentials secret get failed: {e}"))
        })?;
        let values = credential_values_with_management_password(adopted, password);
        let manifest = credentials_secret_manifest(&self.namespace, instance, &values);
        let pp = PatchParams::apply("gfs").force();
        api.patch(&name, &pp, &Patch::Apply(&manifest))
            .await
            .map_err(|e| {
                ComputeError::Internal(format!(
                    "k8s credentials secret management password apply failed: {e}"
                ))
            })?;
        Ok(())
    }

    async fn bring_pgpass_key_in_step(&self, instance: &str) -> Result<()> {
        let api = self.api_secrets();
        let name = credentials_secret_name(instance);
        let secret = api.get_opt(&name).await.map_err(|e| {
            ComputeError::Internal(format!("k8s credentials secret get failed: {e}"))
        })?;
        let Some(secret) = secret.filter(pgpass_key_is_out_of_step) else {
            return Ok(());
        };
        let values = decode_secret_values(secret);
        let manifest = credentials_secret_manifest(&self.namespace, instance, &values);
        let pp = PatchParams::apply("gfs").force();
        api.patch(&name, &pp, &Patch::Apply(&manifest))
            .await
            .map_err(|e| {
                ComputeError::Internal(format!("k8s credentials secret pgpass apply failed: {e}"))
            })?;
        Ok(())
    }

    /// Decoded entries of the per-instance credentials Secret (empty when absent).
    async fn credentials_from_secret(&self, instance: &str) -> Vec<(String, String)> {
        match self
            .api_secrets()
            .get_opt(&credentials_secret_name(instance))
            .await
        {
            Ok(Some(secret)) => decode_secret_values(secret).into_iter().collect(),
            _ => vec![],
        }
    }

    /// Make `target_instance` advertise `source_instance`'s credentials.
    ///
    /// Used by clone seeding: the restored volume carries the SOURCE
    /// instance's auth state, so the data answers to the source's deploy-time
    /// password and the target's Secret must be replaced with the source's.
    /// When the source has no Secret (pre-Secret deploy), the target's own
    /// Secret is deleted instead — its freshly generated password is
    /// guaranteed stale once the volume is swapped, and an absent Secret
    /// yields a blank (control-plane-preserved) report rather than a wrong one.
    pub async fn adopt_credentials_secret(
        &self,
        source_instance: &str,
        target_instance: &str,
    ) -> Result<()> {
        let api = self.api_secrets();
        let source_values = api
            .get_opt(&credentials_secret_name(source_instance))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s credentials secret get failed: {e}")))?
            .map(decode_secret_values)
            .filter(|values| !values.is_empty());

        let target_name = credentials_secret_name(target_instance);
        match source_values {
            Some(values) => {
                let secret = credentials_secret_manifest(&self.namespace, target_instance, &values);
                let pp = PatchParams::apply("gfs").force();
                api.patch(&target_name, &pp, &Patch::Apply(&secret))
                    .await
                    .map_err(|e| {
                        ComputeError::Internal(format!("k8s credentials secret adopt failed: {e}"))
                    })?;
                Ok(())
            }
            None => {
                tracing::warn!(
                    source_instance,
                    target_instance,
                    "source instance has no credentials secret (pre-Secret deploy); deleting \
                     the target's secret so the adopted volume's password is reported blank, \
                     not wrong"
                );
                match api.delete(&target_name, &DeleteParams::default()).await {
                    Ok(_) => Ok(()),
                    Err(kube::Error::Api(err)) if err.code == 404 => Ok(()),
                    Err(e) => Err(ComputeError::Internal(format!(
                        "k8s credentials secret delete failed: {e}"
                    ))),
                }
            }
        }
    }

    /// k3s-only: provision with a fixed StatefulSet name and optional pinned NodePort (30000–32767).
    pub async fn provision_pinned(
        &self,
        definition: &ComputeDefinition,
        instance_name: &str,
        node_port: Option<u16>,
    ) -> Result<InstanceId> {
        let mut ports = definition.ports.clone();
        pin_published_node_port(&mut ports, node_port);
        let mut def = definition.clone();
        def.ports = ports;
        self.provision_with_instance(&def, instance_name).await
    }

    async fn provision_with_instance(
        &self,
        definition: &ComputeDefinition,
        instance_name: &str,
    ) -> Result<InstanceId> {
        let instance = ensure_dns_label(instance_name);
        let wants_override = definition
            .host_data_dir
            .as_ref()
            .map(|p| p.to_string_lossy().trim().starts_with("pvc:"))
            .unwrap_or(false);
        if !wants_override {
            self.ensure_pvc(&instance, definition.profile.volume_bytes)
                .await?;
        }
        self.ensure_service(&instance, definition).await?;
        self.ensure_statefulset(&instance, definition).await?;
        Ok(InstanceId(instance))
    }

    /// Whether the instance's StatefulSet exists and is scaled to zero: a pause.
    /// A read failure answers "not known to be", so callers keep treating the
    /// instance as unknown rather than stopped.
    async fn is_scaled_to_zero(&self, id: &InstanceId) -> bool {
        matches!(
            self.api_statefulsets().get_opt(&id.0).await,
            Ok(Some(statefulset))
                if statefulset.spec.as_ref().and_then(|spec| spec.replicas) == Some(0)
        )
    }

    /// Whether the instance's StatefulSet exists, whatever its replica count.
    ///
    /// [`Compute::status`] reads the instance's pod, so a database scaled to zero
    /// (StatefulSet kept, no pod: what a pause leaves) and one whose StatefulSet is
    /// gone (a checkout that tore it down and never rebuilt it) both read
    /// [`InstanceState::Unknown`]. Only the first can be started again with
    /// [`Compute::start`], which patches the StatefulSet's replicas; the second
    /// answers `statefulsets.apps ... not found`. This tells them apart.
    ///
    /// # Errors
    /// [`ComputeError::Internal`] when the StatefulSet cannot be read. That is not
    /// an answer either way, and callers must not read it as "absent".
    pub async fn runtime_exists(&self, id: &InstanceId) -> Result<bool> {
        self.api_statefulsets()
            .get_opt(&id.0)
            .await
            .map(|statefulset| statefulset.is_some())
            .map_err(|e| ComputeError::Internal(format!("k8s statefulset get failed: {e}")))
    }

    pub async fn data_volume_lost(&self, id: &InstanceId) -> Result<bool> {
        Ok(self.mount_blocker_of(id).await? == Some(MountBlocker::VolumeLost))
    }

    /// What the current pod's mount failures say about its data volume.
    async fn mount_blocker_of(&self, id: &InstanceId) -> Result<Option<MountBlocker>> {
        let pod_name = format!("{}-0", id.0);
        let Some(pod) = self
            .api_pods()
            .get_opt(&pod_name)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s pod get failed: {e}")))?
        else {
            return Ok(None);
        };
        if pod_has_mounted_its_volumes(&pod) {
            return Ok(None);
        }
        let Some(pod_created) = pod.metadata.creation_timestamp else {
            return Ok(None);
        };
        let failed_mounts = Api::<Event>::namespaced(self.client.clone(), &self.namespace)
            .list(&ListParams::default().fields(&format!(
                "involvedObject.kind=Pod,involvedObject.name={pod_name},reason=FailedMount"
            )))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s event list failed: {e}")))?;
        let failures: Vec<(&str, Time)> = failed_mounts
            .items
            .iter()
            .filter_map(|event| {
                let seen = event
                    .last_timestamp
                    .as_ref()
                    .filter(|s| **s >= pod_created)?;
                Some((event.message.as_deref()?, seen.clone()))
            })
            .collect();
        let node = pod.spec.as_ref().and_then(|spec| spec.node_name.as_deref());
        let report = match node {
            Some(node)
                if failures
                    .iter()
                    .any(|(m, _)| zfs_pool_of_missing_dataset(m).is_some()) =>
            {
                self.zfs_pools_on(node).await
            }
            _ => None,
        };
        Ok(mount_blocker_among(&failures, report.as_ref()))
    }

    /// The pools the OpenEBS ZFS node agent reports imported on `node`, from its
    /// `ZFSNode` record, or `None` when there is no record to read. The agent
    /// rewrites that record when its pools change, checking every 60 s, so a pool
    /// that went away in the last minute may still be listed.
    async fn zfs_pools_on(&self, node: &str) -> Option<PoolReport> {
        use kube::api::DynamicObject;
        use kube::core::{ApiResource, GroupVersionKind};
        let resource =
            ApiResource::from_gvk(&GroupVersionKind::gvk("zfs.openebs.io", "v1", "ZFSNode"));
        // The driver's namespace is chosen per install, so find the record by name.
        let record = Api::<DynamicObject>::all_with(self.client.clone(), &resource)
            .list(&ListParams::default().fields(&format!("metadata.name={node}")))
            .await
            .ok()?
            .items
            .into_iter()
            .next()?;
        let updated_at = record
            .metadata
            .managed_fields
            .iter()
            .flatten()
            .filter_map(|f| f.time.clone())
            .max();
        let pools = record.data.get("pools")?.as_array()?;
        Some(PoolReport {
            imported: pools
                .iter()
                .filter_map(|pool| pool.get("name")?.as_str().map(str::to_string))
                .collect(),
            updated_at,
        })
    }

    /// PVC names for an instance: the stable `{id}-data` plus any de-duplicated
    /// non-empty extras.
    fn pvc_names(id: &InstanceId, extra_pvcs: &[String]) -> Vec<String> {
        let mut names = vec![format!("{}-data", id.0)];
        for extra in extra_pvcs {
            let e = extra.trim();
            if !e.is_empty() && !names.iter().any(|n| n == e) {
                names.push(e.to_string());
            }
        }
        names
    }

    async fn statefulset_metadata(&self, name: &str) -> Result<Option<ObjectMeta>> {
        let found = self.api_statefulsets().get_opt(name).await.map_err(|e| {
            ComputeError::Internal(format!("cannot read statefulset '{name}': {e}"))
        })?;
        Ok(found.map(|sts| sts.metadata))
    }

    async fn refuse_foreign_objects(&self, id: &InstanceId, extra_pvcs: &[String]) -> Result<()> {
        refuse_foreign(self.api_statefulsets(), "statefulset", &id.0).await?;
        let own_pvc = format!("{}-data", id.0);
        for pvc in Self::pvc_names(id, extra_pvcs) {
            refuse_foreign(self.api_pvcs(), "pvc", &pvc).await?;
            if let Some(other) = pvc.strip_suffix("-data")
                && pvc != own_pvc
                && self.statefulset_metadata(other).await?.is_some()
            {
                return Err(ComputeError::NotAvailable(format!(
                    "the pvc '{pvc}' belongs to the instance '{other}'; refusing to change it"
                )));
            }
        }
        refuse_foreign(self.api_services(), "service", &Self::svc_name(&id.0)).await?;
        refuse_foreign(
            self.api_secrets(),
            "secret",
            &credentials_secret_name(&id.0),
        )
        .await
    }

    /// Tear down StatefulSet/Service and delete the instance PVCs, WITHOUT
    /// touching VolumeSnapshots. This is the teardown the checkout / clone-seed
    /// RESTORE path needs: it deletes the data PVC and then restores it FROM a
    /// VolumeSnapshot, so the snapshots must survive here. Deleting them here is
    /// the SEV1 data-loss bug — every valid checkout would destroy the snapshot
    /// it is about to restore from.
    pub async fn teardown_instance_keep_snapshots(
        &self,
        id: &InstanceId,
        extra_pvcs: &[String],
    ) -> Result<()> {
        self.teardown_instance_for_restore(id, extra_pvcs).await?;
        let svc = Self::svc_name(&id.0);
        let result = self
            .api_services()
            .delete(&svc, &DeleteParams::default())
            .await;
        deleted("service", &svc, result)
    }

    /// Keeps the Service so the cluster cannot hand its NodePort to another
    /// Service before the restore pins it again (`provided port is already
    /// allocated`, and no StatefulSet left).
    pub async fn teardown_instance_for_restore(
        &self,
        id: &InstanceId,
        extra_pvcs: &[String],
    ) -> Result<()> {
        let stss = self.api_statefulsets();
        let pvcs = self.api_pvcs();
        let params = DeleteParams::default();

        self.refuse_foreign_objects(id, extra_pvcs).await?;
        deleted("statefulset", &id.0, stss.delete(&id.0, &params).await)?;
        for name in Self::pvc_names(id, extra_pvcs) {
            deleted("pvc", &name, pvcs.delete(name.as_str(), &params).await)?;
        }
        Ok(())
    }

    /// Full teardown for a genuine DESTROY: everything
    /// [`Self::teardown_instance_keep_snapshots`] does, plus reclaim the
    /// per-commit VolumeSnapshots sourced from these PVCs (one ZFS snapshot per
    /// commit would otherwise leak) AND retire the per-instance credentials
    /// Secret. Consumers that DESTROY a database call this (the CLI via
    /// `remove_instance`, and the node daemon directly); consumers that RESTORE
    /// from a snapshot MUST use `teardown_instance_for_restore` instead, which
    /// deliberately preserves the Secret (the durable deploy-time password).
    pub async fn remove_instance_with_pvcs(
        &self,
        id: &InstanceId,
        extra_pvcs: &[String],
    ) -> Result<()> {
        let storage = gfs_storage_kubernetes::KubernetesStorage::new(Some(self.namespace.clone()))
            .await
            .ok();

        // Which OpenEBS ZFS volumes hold this database's data has to be read
        // now: once the PVCs and snapshots are deleted nothing links them.
        let mut zfs_volumes = std::collections::BTreeSet::new();
        if let Some(ref storage) = storage {
            for name in Self::pvc_names(id, extra_pvcs) {
                match storage.openebs_volumes_for_pvc(name.as_str()).await {
                    Ok(v) => zfs_volumes.extend(v),
                    Err(e) => tracing::warn!(
                        "remove_instance_with_pvcs: could not list the ZFS volumes behind '{name}': {e}"
                    ),
                }
            }
        }

        self.teardown_instance_keep_snapshots(id, extra_pvcs)
            .await?;

        // A genuine destroy removes everything: retire the credentials Secret so
        // it does not outlive the StatefulSet/Service/PVC it belonged to.
        let _ = self
            .api_secrets()
            .delete(&credentials_secret_name(&id.0), &DeleteParams::default())
            .await;

        let started = std::time::Instant::now();
        // A snapshot left behind keeps its volume's dataset, so the reclaim
        // below would only wait out its deadline for it.
        let mut snapshots_left = false;
        if let Some(ref storage) = storage {
            match storage
                .settle_snapshots_for_pvcs(&Self::pvc_names(id, extra_pvcs))
                .await
            {
                Ok(report) => {
                    for (snapshot, why) in &report.left {
                        tracing::warn!(
                            "remove_instance_with_pvcs: VolumeSnapshot '{snapshot}' is still there: {why}"
                        );
                    }
                    snapshots_left = !report.left.is_empty();
                }
                Err(e) => {
                    tracing::warn!("remove_instance_with_pvcs: snapshot cleanup failed: {e}");
                    snapshots_left = true;
                }
            }
        }

        // Deleting a PV whose dataset still has snapshots only marks the
        // OpenEBS ZFS volume; the driver is meant to delete it with the last
        // snapshot but misses when several go at once. Without this the
        // dataset, and the data, outlive the destroy on the node.
        if let Some(ref storage) = storage {
            let deadline = if snapshots_left {
                std::time::Duration::ZERO
            } else {
                ZFS_RECLAIM_DEADLINE
            };
            match storage
                .finish_deferred_openebs_deletes(&zfs_volumes, deadline)
                .await
            {
                Ok(report) => {
                    if !report.reclaimed.is_empty() {
                        tracing::info!(
                            "remove_instance_with_pvcs: deleted ZFS volumes the driver left behind: {:?}",
                            report.reclaimed
                        );
                    }
                    for (volume, why) in report.pending.iter().chain(report.left.iter()) {
                        tracing::warn!(
                            "remove_instance_with_pvcs: ZFS volume '{volume}' is still on the node: {why}"
                        );
                    }
                }
                Err(e) => tracing::warn!(
                    "remove_instance_with_pvcs: could not finish deleting the ZFS volumes {zfs_volumes:?}: {e}"
                ),
            }
        }
        let waited = started.elapsed();
        if waited >= SLOW_SNAPSHOT_CLEANUP {
            tracing::warn!(
                "remove_instance_with_pvcs: waited {}s for this database's snapshots and volumes to go",
                waited.as_secs()
            );
        }
        Ok(())
    }
}

impl KubernetesCompute {
    /// Run `command` under `/bin/sh -c` in the instance's `db` container, with
    /// stdout and stderr attached, and stdin too when `stdin` is set.
    ///
    /// `bulk` is for moving a file through the exec. It widens the stream
    /// buffers from their 1 KiB default, and uses a client without the default
    /// 295 s write timeout, which stays armed on the upgraded connection: an
    /// upload waits whenever the command stops reading (a long statement in the
    /// middle of a file), and a wait past 295 s failed with "broken pipe" (seen
    /// on k3s while the upload was blocked). A command that is merely silent is
    /// not affected: a 320 s pg_sleep import passed with the default client too.
    async fn attach_db_shell(
        &self,
        instance: &str,
        command: &str,
        stdin: bool,
        bulk: bool,
    ) -> Result<kube::api::AttachedProcess> {
        let command = supervised_command(command);
        let pod = self.wait_ready_pod_name(instance).await?;
        let mut ap = AttachParams::default()
            .container("db")
            .stderr(true)
            .stdout(true)
            .stdin(stdin)
            .tty(false);
        let pods = if bulk {
            const BULK_BUF: usize = 1 << 20;
            ap = ap
                .max_stdin_buf_size(BULK_BUF)
                .max_stdout_buf_size(BULK_BUF)
                .max_stderr_buf_size(BULK_BUF);
            let mut config = kube::Config::infer()
                .await
                .map_err(|e| ComputeError::NotAvailable(format!("kubernetes config: {e}")))?;
            config.read_timeout = None;
            config.write_timeout = None;
            let client = Client::try_from(config).map_err(|e| {
                ComputeError::NotAvailable(format!("kubernetes client unavailable: {e}"))
            })?;
            Api::<Pod>::namespaced(client, &self.namespace)
        } else {
            self.api_pods()
        };
        // The kubelet stream can still reject the WebSocket upgrade (400) for a
        // moment after the pod reports Ready; retry transient upgrade failures.
        let mut attempt = 0;
        loop {
            match pods
                .exec(
                    &pod,
                    vec!["/bin/sh".to_string(), "-c".to_string(), command.clone()],
                    &ap,
                )
                .await
            {
                Ok(a) => return Ok(a),
                Err(e) if attempt < 5 => {
                    attempt += 1;
                    // Exponential backoff (200ms, 400ms, 800ms, …) instead of a
                    // flat 2s. The upgrade rejection right after a pod reports
                    // Ready is almost always transient and clears in well under
                    // a second, so a short first retry avoids adding a fixed ~2s
                    // tail to the common case while still backing off if the
                    // failure genuinely persists.
                    let backoff = std::time::Duration::from_millis(200u64 << (attempt - 1));
                    tokio::time::sleep(backoff).await;
                    tracing::debug!("k8s exec upgrade retry {attempt}/5 in {backoff:?}: {e}");
                }
                Err(e) => {
                    return Err(ComputeError::Internal(format!("k8s exec failed: {e}")));
                }
            }
        }
    }
}

#[async_trait]
impl Compute for KubernetesCompute {
    async fn instances_for_repo(&self, repo: &Path) -> Result<Vec<InstanceId>> {
        // The same form provision recorded: canonical when the path exists.
        let repo = repo
            .canonicalize()
            .unwrap_or_else(|_| repo.to_path_buf())
            .display()
            .to_string();
        let managed = ListParams::default().labels("gfs.managed=true");
        let sets = self
            .api_statefulsets()
            .list(&managed)
            .await
            .map_err(|e| ComputeError::Internal(format!("list statefulsets: {e}")))?;
        Ok(instances_provisioned_for(sets.items, &repo))
    }

    async fn node_allocation(&self) -> Result<Option<NodeAllocation>> {
        // Only meaningful for the node this adapter actually schedules onto.
        // Without a pinned node there is no single answer, and guessing one
        // would be worse than declining to check.
        let Some(node_name) = k8s_schedule_node_name() else {
            return Ok(None);
        };

        let nodes: Api<k8s_openapi::api::core::v1::Node> = Api::all(self.client.clone());
        let node = nodes.get(&node_name).await.map_err(|e| {
            ComputeError::Internal(format!("k8s node get failed for {node_name}: {e}"))
        })?;

        // `allocatable`, not `capacity`: the kubelet reserves a slice for itself
        // and the OS which no pod can ever be given.
        let allocatable = node
            .status
            .as_ref()
            .and_then(|s| s.allocatable.as_ref())
            .ok_or_else(|| {
                ComputeError::Internal(format!("node {node_name} reports no allocatable resources"))
            })?;
        let allocatable_cpu_millicores = allocatable
            .get("cpu")
            .and_then(|q| parse_cpu_millicores(&q.0))
            .ok_or_else(|| {
                ComputeError::Internal(format!(
                    "node {node_name} reports no usable allocatable cpu"
                ))
            })?;
        let allocatable_memory_mb = allocatable
            .get("memory")
            .and_then(|q| parse_memory_mb(&q.0))
            .ok_or_else(|| {
                ComputeError::Internal(format!(
                    "node {node_name} reports no usable allocatable memory"
                ))
            })?;

        // Every pod the scheduler still counts against this node, in any
        // namespace — a database competes with system pods for the same bytes.
        let pods: Api<Pod> = Api::all(self.client.clone());
        let lp = ListParams::default().fields(&format!("spec.nodeName={node_name}"));
        let placed = pods.list(&lp).await.map_err(|e| {
            ComputeError::Internal(format!("k8s pod list failed for node {node_name}: {e}"))
        })?;

        let (mut committed_cpu, mut committed_memory) = (0u64, 0u64);
        for pod in placed.items.iter().filter(|p| !pod_is_terminal(p)) {
            let (cpu, memory) = pod_requests(pod);
            committed_cpu += cpu;
            committed_memory += memory;
        }

        Ok(Some(NodeAllocation {
            allocatable_cpu_millicores: u32::try_from(allocatable_cpu_millicores)
                .unwrap_or(u32::MAX),
            allocatable_memory_mb: u32::try_from(allocatable_memory_mb).unwrap_or(u32::MAX),
            // Saturate rather than wrap: an absurd sum must look like a full
            // node, never an empty one.
            committed_cpu_millicores: u32::try_from(committed_cpu).unwrap_or(u32::MAX),
            committed_memory_mb: u32::try_from(committed_memory).unwrap_or(u32::MAX),
        }))
    }

    async fn provision(&self, definition: &ComputeDefinition) -> Result<InstanceId> {
        let instance = chosen_or_generated_instance_name(definition)?;
        // Fresh deploy is the ONLY writer of the credentials Secret. It must
        // exist before the StatefulSet so the first pod resolves the real
        // password while the engine bakes it into the data volume on init.
        self.apply_credentials_secret(&instance, definition).await?;
        self.provision_with_instance(definition, &instance).await
    }

    /// A new instance whose data volume is created from another instance's
    /// VolumeSnapshot before its first start: no blank database boots, nothing
    /// is torn down or swapped. The instance name is fixed first so the data
    /// volume can carry the name checkout later expects (`{instance}-data`), and
    /// the source's credentials Secret is copied because the data was
    /// initialised with that password.
    async fn provision_seeded(
        &self,
        definition: &ComputeDefinition,
        seed: &VolumeSeed,
    ) -> Result<InstanceId> {
        let instance = ensure_dns_label(&instance_name_from_definition(definition));
        let data_pvc = crate::checkout::stable_data_pvc(&instance);
        let snapshot = gfs_storage_kubernetes::volumesnapshot_name_for_hash(&seed.snapshot_hash);

        let storage = gfs_storage_kubernetes::KubernetesStorage::new(Some(self.namespace.clone()))
            .await
            .map_err(|e| ComputeError::Internal(format!("kubernetes storage: {e}")))?;
        storage
            .wait_snapshot_ready(&snapshot)
            .await
            .map_err(|e| ComputeError::Internal(format!("snapshot {snapshot} not ready: {e}")))?;
        let source_pvc = crate::checkout::stable_data_pvc(&seed.source_instance);
        let node = storage
            .restore_node(&source_pvc, &snapshot)
            .await
            .map_err(|e| ComputeError::Internal(e.to_string()))?;

        let provisioned = async {
            let from_snapshot =
                |e| ComputeError::Internal(format!("data volume from snapshot: {e}"));
            storage
                .restore_pvc(&data_pvc, &snapshot, node.as_deref())
                .await
                .map_err(from_snapshot)?;
            if node.is_some() {
                storage
                    .wait_pvc_bound(&data_pvc)
                    .await
                    .map_err(from_snapshot)?;
            }
            self.adopt_credentials_secret(&seed.source_instance, &instance)
                .await?;
            let mut seeded = definition.clone();
            seeded.host_data_dir = Some(PathBuf::from(format!("pvc:{data_pvc}")));
            self.provision_with_instance(&seeded, &instance).await
        }
        .await;
        if provisioned.is_err() {
            // Nothing records this instance until provisioning returns, so no later
            // teardown can find what was made here: remove it now. The snapshot the
            // volume came from belongs to the source and is kept.
            let id = InstanceId(instance.clone());
            let _ = self.teardown_instance_keep_snapshots(&id, &[]).await;
            let _ = self
                .api_secrets()
                .delete(
                    &credentials_secret_name(&instance),
                    &DeleteParams::default(),
                )
                .await;
        }
        provisioned
    }

    async fn start(&self, id: &InstanceId, options: StartOptions) -> Result<InstanceStatus> {
        // StatefulSet is always desired replicas=1; ensure it exists.
        // If it was scaled to 0 by stop(), scale back to 1.
        let api = self.api_statefulsets();
        let patch = start_patch(options.resources);
        api.patch(&id.0, &PatchParams::default(), &Patch::Strategic(&patch))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s scale up failed: {e}")))?;
        // Propagate a readiness failure rather than discarding it. This used to
        // be `let _ =`, so `start` waited the full 120s against a pod in
        // CrashLoopBackOff and then returned success — and everything built on
        // start, `gfs checkout` included, printed its tick and exited 0. A
        // timeout is not a success.
        self.wait_ready_pod_name_up_to(&id.0, START_CEILING).await?;
        Ok(Self::instance_status_from_pod(id, self.get_pod(id).await?))
    }

    async fn repos_using_instance(&self, id: &InstanceId) -> Result<Vec<PathBuf>> {
        let Some(metadata) = self.statefulset_metadata(&id.0).await? else {
            return Ok(Vec::new());
        };
        Ok([metadata.annotations, metadata.labels]
            .into_iter()
            .flatten()
            .filter_map(|mut marks| marks.remove(REPO_MARK))
            .map(PathBuf::from)
            .collect())
    }

    async fn stop(&self, id: &InstanceId) -> Result<InstanceStatus> {
        let api = self.api_statefulsets();
        refuse_foreign(api.clone(), "statefulset", &id.0).await?;
        let patch = json!({ "spec": { "replicas": 0 } });
        api.patch(&id.0, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s scale down failed: {e}")))?;
        Ok(Self::instance_status_from_pod(id, self.get_pod(id).await?))
    }

    async fn restart(&self, id: &InstanceId) -> Result<InstanceStatus> {
        // Best-effort: delete pod to force recreation, keep replicas=1.
        let pod_name = self.find_pod_name(&id.0).await?;
        let pods = self.api_pods();
        let _ = pods
            .delete(&pod_name, &DeleteParams::default())
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s pod delete failed: {e}")))?;
        self.start(id, StartOptions::default()).await
    }

    /// The StatefulSet's uid and generation. Starting and stopping patch its
    /// replicas, a spec change that bumps the generation; a rebuilt StatefulSet
    /// gets a new uid, so a generation that restarted at 1 never reads as equal.
    async fn instance_epoch(&self, id: &InstanceId) -> Result<Option<String>> {
        let statefulset = self
            .api_statefulsets()
            .get_opt(&id.0)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s statefulset get failed: {e}")))?;
        Ok(statefulset.and_then(|statefulset| {
            let uid = statefulset.metadata.uid?;
            let generation = statefulset.metadata.generation?;
            Some(format!("{uid}:{generation}"))
        }))
    }

    async fn status(&self, id: &InstanceId) -> Result<InstanceStatus> {
        let pod = self.get_pod(id).await?;
        // No pod is what a pause leaves, and what a StatefulSet that is gone or
        // still scaling up looks like; only the first is a stopped database.
        if pod.is_none() && self.is_scaled_to_zero(id).await {
            return Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Stopped,
                pid: None,
                started_at: None,
                exit_code: None,
            });
        }
        Ok(Self::instance_status_from_pod(id, pod))
    }

    async fn watch_status(
        &self,
    ) -> Result<Option<tokio::sync::mpsc::Receiver<(InstanceId, InstanceState)>>> {
        use kube::runtime::watcher;
        use tokio_stream::StreamExt;

        // Stream every managed instance pod (app label) so one watch covers all
        // instances on the node; each pod carries the instance label to recover
        // its id. The readiness verdict reuses the same status mapping the poll
        // uses, so the watch only changes *when* an edge is seen, not *what*.
        let api = self.api_pods();
        let config =
            watcher::Config::default().labels(&format!("{APP_LABEL_KEY}={APP_LABEL_VALUE}"));
        let (tx, rx) = tokio::sync::mpsc::channel(256);

        tokio::spawn(async move {
            let stream = watcher(api, config);
            tokio::pin!(stream);
            while let Some(event) = stream.next().await {
                let updates = match event {
                    Ok(watcher::Event::Apply(pod)) | Ok(watcher::Event::InitApply(pod)) => {
                        instance_update_from_pod(&pod)
                            .into_iter()
                            .collect::<Vec<_>>()
                    }
                    // A deleted pod is gone from the API — the same signal the
                    // poll turns into "stopped" when `get_pod` finds nothing.
                    Ok(watcher::Event::Delete(pod)) => instance_id_from_pod(&pod)
                        .map(|id| (id, InstanceState::Unknown))
                        .into_iter()
                        .collect::<Vec<_>>(),
                    // Init markers bracket the initial/resync list; the individual
                    // InitApply events carry the states, so nothing to emit here.
                    Ok(watcher::Event::Init) | Ok(watcher::Event::InitDone) => Vec::new(),
                    Err(e) => {
                        // `watcher` retries (relist) internally on error; keep the
                        // stream alive so a transient API blip never ends the watch.
                        tracing::warn!("compute pod watcher error (retrying): {e}");
                        continue;
                    }
                };
                for update in updates {
                    if tx.send(update).await.is_err() {
                        // Receiver dropped (health watch shut down) — stop watching.
                        return;
                    }
                }
            }
        });

        Ok(Some(rx))
    }

    async fn get_connection_info(
        &self,
        id: &InstanceId,
        compute_port: u16,
    ) -> Result<InstanceConnectionInfo> {
        let svc_name = Self::svc_name(&id.0);
        let cluster_host = format!("{svc_name}.{}.svc.cluster.local", self.namespace);

        if k8s_expose_nodeport() {
            let host = std::env::var("GFS_K8S_EXTERNAL_HOST")
                .or_else(|_| std::env::var("GUEPARD_EXTERNAL_HOST")) // deprecated alias
                .ok()
                .filter(|h| !h.is_empty())
                .unwrap_or(cluster_host);
            let port = {
                let svc = self.get_service(&id.0).await?;
                if let Some(hp) = instance_expose_port() {
                    hp as u16
                } else {
                    Self::node_port_from_service(&svc, compute_port).ok_or_else(|| {
                        ComputeError::Internal(format!(
                            "NodePort not allocated yet for service {svc_name} port {compute_port}"
                        ))
                    })?
                }
            };
            let env = self.pod_env_for_instance(id).await;
            return Ok(InstanceConnectionInfo { host, port, env });
        }

        let env = self.pod_env_for_instance(id).await;
        Ok(InstanceConnectionInfo {
            host: cluster_host,
            port: compute_port,
            env,
        })
    }

    async fn prepare_for_snapshot(&self, id: &InstanceId, commands: &[String]) -> Result<()> {
        for cmd in commands {
            let cmd = cmd.trim();
            if cmd.is_empty() {
                continue;
            }
            let out = self.exec(id, cmd, None).await?;
            if out.exit_code != 0 {
                return Err(ComputeError::Internal(format!(
                    "prepare_for_snapshot command failed (exit {}): {}\nstderr: {}",
                    out.exit_code,
                    cmd,
                    out.stderr.trim()
                )));
            }
        }
        Ok(())
    }

    async fn capabilities(&self) -> Result<ComputeCapabilities> {
        Ok(ComputeCapabilities {
            supports_stream_snapshot: false,
            supports_exec_as_root: false,
            // Kubernetes `pause()` is a structural no-op (`PauseUnsupported`):
            // the database stays live during the PVC snapshot, so read-only
            // schema extraction can safely overlap it.
            db_live_during_snapshot: true,
        })
    }

    async fn exec(
        &self,
        id: &InstanceId,
        command: &str,
        _user: Option<&str>,
    ) -> Result<ExecOutput> {
        self.exec_impl(id, command, None).await
    }

    async fn exec_with_stdin(
        &self,
        id: &InstanceId,
        command: &str,
        stdin: &[u8],
        _user: Option<&str>,
    ) -> Result<ExecOutput> {
        self.exec_impl(id, command, Some(stdin)).await
    }

    fn supports_exec_streaming(&self) -> bool {
        true
    }

    async fn exec_streaming(
        &self,
        id: &InstanceId,
        command: &str,
        stdin_from: Option<&Path>,
        stdout_to: Option<&Path>,
    ) -> Result<ExecOutput> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (command, input, input_len) = match stdin_from {
            Some(path) => {
                let file = tokio::fs::File::open(path)
                    .await
                    .map_err(ComputeError::Io)?;
                let len = file.metadata().await.map_err(ComputeError::Io)?.len();
                (stdin_bounded_command(command, len), Some(file), len)
            }
            None => (command.to_string(), None, 0),
        };
        let mut attached = self
            .attach_db_shell(&id.0, &command, input.is_some(), true)
            .await?;
        let status = attached.take_status();
        let stdin = attached.stdin();
        let stdout = attached.stdout();
        let stderr = attached.stderr();

        // All three at once: a command that fills its stderr while its stdin is
        // still being written must not stall either side.
        // The writer is handed back, not dropped: on an exec protocol that
        // cannot close stdin alone, dropping it closes the whole connection
        // and loses the command's output and exit status. `head -c` ends the
        // input instead.
        let feed = async {
            let mut kept = None;
            if let (Some(mut file), Some(mut writer)) = (input, stdin) {
                let sent = tokio::io::copy(&mut file, &mut writer).await?;
                writer.flush().await?;
                if sent != input_len {
                    drop(writer);
                    return Err(std::io::Error::other(format!(
                        "the input file changed while it was sent ({sent} of {input_len} bytes)"
                    )));
                }
                kept = Some(writer);
            }
            Ok::<_, std::io::Error>(kept)
        };
        let drain_stdout = async {
            let Some(mut reader) = stdout else {
                return Ok(String::new());
            };
            match stdout_to {
                Some(dest) => {
                    let mut file = tokio::fs::File::create(dest).await?;
                    tokio::io::copy(&mut reader, &mut file).await?;
                    file.flush().await?;
                    Ok(String::new())
                }
                None => {
                    let mut buf = Vec::new();
                    reader.read_to_end(&mut buf).await?;
                    Ok::<_, std::io::Error>(String::from_utf8_lossy(&buf).into_owned())
                }
            }
        };
        let drain_stderr = async {
            let mut buf = Vec::new();
            if let Some(mut reader) = stderr {
                reader.read_to_end(&mut buf).await?;
            }
            Ok::<_, std::io::Error>(String::from_utf8_lossy(&buf).into_owned())
        };
        let (fed, stdout, stderr) = tokio::join!(feed, drain_stdout, drain_stderr);
        let exit_code = match status {
            Some(fut) => exit_code_from_exec_status(fut.await)?,
            None => 1,
        };
        let fed = fed.map(drop);
        let stdout = stdout.map_err(ComputeError::Io)?;
        let stderr = stderr.map_err(ComputeError::Io)?;
        // The command can stop reading early (an error on its first statement);
        // the broken pipe is not the failure, the command's exit code is.
        if let Err(e) = fed
            && exit_code == 0
        {
            return Err(ComputeError::Io(e));
        }
        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    async fn describe_runtime(&self) -> Result<RuntimeDescriptor> {
        Ok(RuntimeDescriptor {
            provider: "kubernetes".to_string(),
            version: "unknown".to_string(),
        })
    }

    async fn read_deploy_credentials(&self, id: &InstanceId) -> Result<Vec<(String, String)>> {
        // Under k8s the DB password is not a pod-env literal: the StatefulSet
        // references the per-instance credentials Secret via `secretKeyRef`.
        // Read that Secret directly (there is no container to inspect).
        let secret = self
            .api_secrets()
            .get(&credentials_secret_name(&id.0))
            .await
            .map_err(|e| {
                ComputeError::Internal(format!("read credentials secret for {}: {e}", id.0))
            })?;
        Ok(decode_secret_values(secret).into_iter().collect())
    }

    async fn logs(&self, id: &InstanceId, options: LogsOptions) -> Result<Vec<LogEntry>> {
        let pod = self.find_pod_name(&id.0).await?;
        let pods = self.api_pods();
        let mut lp = kube::api::LogParams::default();
        if let Some(t) = options.tail {
            lp.tail_lines = Some(t as i64);
        }
        let text = pods
            .logs(&pod, &lp)
            .await
            .map_err(|e| ComputeError::Internal(format!("k8s logs failed: {e}")))?;
        let now = Utc::now();
        Ok(text
            .lines()
            .map(|line| LogEntry {
                timestamp: now,
                stream: LogStream::Stdout,
                message: format!("{line}\n"),
            })
            .collect())
    }

    async fn pause(&self, id: &InstanceId) -> Result<InstanceStatus> {
        Err(ComputeError::PauseUnsupported(format!(
            "pause is not supported for kubernetes runtime (instance '{}')",
            id.0
        )))
    }

    async fn unpause(&self, id: &InstanceId) -> Result<InstanceStatus> {
        Err(ComputeError::PauseUnsupported(format!(
            "unpause is not supported for kubernetes runtime (instance '{}')",
            id.0
        )))
    }

    async fn get_instance_data_mount_host_path(
        &self,
        _id: &InstanceId,
        _compute_data_path: &str,
    ) -> Result<Option<PathBuf>> {
        Ok(None)
    }

    async fn remove_instance(&self, id: &InstanceId) -> Result<()> {
        // Full destroy: `remove_instance_with_pvcs` reclaims the per-commit
        // VolumeSnapshots AND retires the credentials Secret. (The checkout /
        // clone-seed restore path instead uses `teardown_instance_for_restore`,
        // which deliberately preserves the Secret — the durable deploy-time
        // password that must survive StatefulSet recreation.)
        self.remove_instance_with_pvcs(id, &[]).await
    }

    async fn get_task_connection_info(
        &self,
        id: &InstanceId,
        compute_port: u16,
    ) -> Result<InstanceConnectionInfo> {
        // Task pods run in-cluster (not via NodePort / external host). Prefer the
        // Service ClusterIP over DNS: on split k3s server/agent nodes, agent pods
        // often cannot resolve *.svc.cluster.local while kube-proxy still routes
        // ClusterIPs correctly.
        let svc_name = Self::svc_name(&id.0);
        let svc = self.get_service(&id.0).await?;
        let host = svc
            .spec
            .and_then(|spec| spec.cluster_ip)
            .filter(|ip| !ip.is_empty() && ip != "None")
            .unwrap_or_else(|| format!("{svc_name}.{}.svc.cluster.local", self.namespace));
        let env = self.pod_env_for_instance(id).await;
        Ok(InstanceConnectionInfo {
            host,
            port: compute_port,
            env,
        })
    }

    async fn run_task(
        &self,
        definition: &ComputeDefinition,
        command: &str,
        linked_to: Option<&InstanceId>,
    ) -> Result<ExecOutput> {
        self.run_task_impl(definition, command, linked_to).await
    }
}

impl KubernetesCompute {
    async fn exec_impl(
        &self,
        id: &InstanceId,
        command: &str,
        stdin: Option<&[u8]>,
    ) -> Result<ExecOutput> {
        let mut attached = self
            .attach_db_shell(&id.0, command, stdin.is_some(), false)
            .await?;

        // Take the status channel BEFORE draining stdout/stderr; the kubelet sends
        // the exec `Status` (carrying the real exit code) on the v4 error channel
        // when the process exits. Awaited after the streams are fully read.
        let status_fut = attached.take_status();

        if let Some(bytes) = stdin {
            use tokio::io::AsyncWriteExt;
            let Some(mut writer) = attached.stdin() else {
                return Err(ComputeError::Internal("k8s exec opened no stdin".into()));
            };
            writer.write_all(bytes).await.map_err(ComputeError::Io)?;
            writer.shutdown().await.map_err(ComputeError::Io)?;
        }

        let mut stdout = String::new();
        let mut stderr = String::new();
        if let Some(mut reader) = attached.stdout() {
            let mut buf = Vec::new();
            use tokio::io::AsyncReadExt;
            reader
                .read_to_end(&mut buf)
                .await
                .map_err(ComputeError::Io)?;
            stdout = String::from_utf8_lossy(&buf).into_owned();
        }
        if let Some(mut reader) = attached.stderr() {
            let mut buf = Vec::new();
            use tokio::io::AsyncReadExt;
            reader
                .read_to_end(&mut buf)
                .await
                .map_err(ComputeError::Io)?;
            stderr = String::from_utf8_lossy(&buf).into_owned();
        }

        // Recover the command's real exit code from the exec status channel (see
        // `exit_code_from_exec_status`). Without it the caller (e.g. `gfs query`)
        // can't tell a failed SQL statement from an empty result.
        let exit_code = match status_fut {
            Some(fut) => exit_code_from_exec_status(fut.await)?,
            // No status channel at all (should not happen for a normal exec) —
            // treat as failure rather than a silent success.
            None => 1,
        };

        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr,
        })
    }

    /// Shared body of [`Compute::run_task`].
    async fn run_task_impl(
        &self,
        definition: &ComputeDefinition,
        command: &str,
        linked_to: Option<&InstanceId>,
    ) -> Result<ExecOutput> {
        let pods: Api<Pod> = self.api_pods();
        let name = ensure_dns_label(&format!("gfs-task-{}", now_suffix()));
        let labels = labels_for(&name);

        let (mut env, task_secret) = task_env_and_secret(&self.namespace, &name, definition);
        let secrets = self.api_secrets();
        if let Some(secret) = &task_secret {
            secrets
                .create(&PostParams::default(), secret)
                .await
                .map_err(|e| {
                    ComputeError::Internal(format!("k8s task secret create failed: {e}"))
                })?;
        }

        if let Some(id) = linked_to {
            // Provide task-side hints (optional) – callers typically also use get_task_connection_info.
            env.push(k8s_openapi::api::core::v1::EnvVar {
                name: "GFS_LINKED_INSTANCE".to_string(),
                value: Some(id.0.clone()),
                ..Default::default()
            });
        }

        let pod = Pod {
            metadata: ObjectMeta {
                name: Some(name.clone()),
                namespace: Some(self.namespace.clone()),
                labels: Some(labels),
                ..Default::default()
            },
            spec: Some(PodSpec {
                restart_policy: Some("Never".to_string()),
                // Task sidecars pg_dump/psql external hosts; cluster DNS (CoreDNS) is
                // often unreachable on k3s agents — inherit the node's resolver instead.
                dns_policy: Some("Default".to_string()),
                containers: vec![Container {
                    name: "task".to_string(),
                    image: Some(definition.image.clone()),
                    image_pull_policy: Some("IfNotPresent".to_string()),
                    env: Some(env),
                    command: Some(vec![
                        "sh".to_string(),
                        "-c".to_string(),
                        command.to_string(),
                    ]),
                    ..Default::default()
                }],
                node_selector: k8s_schedule_node_selector(),
                ..Default::default()
            }),
            ..Default::default()
        };

        if let Err(e) = pods.create(&PostParams::default(), &pod).await {
            if task_secret.is_some() {
                let _ = secrets.delete(&name, &DeleteParams::default()).await;
            }
            return Err(ComputeError::Internal(format!(
                "k8s task pod create failed: {e}"
            )));
        }

        // Wait for completion by polling phase. Track the terminal phase and the
        // container's terminated exit code so callers (schema extraction, export)
        // can distinguish success from failure instead of always seeing exit 0.
        let mut terminal_phase = String::from("Unknown");
        let mut exit_code: Option<i32> = None;
        // Clone bootstrap: wait for local DB (up to 120s) + pg_dump remote + FDW setup.
        // A failure in here must NOT return early -- record it, leave the loop, and
        // surface it after the cleanup below has run.
        let mut poll_err: Option<ComputeError> = None;
        for _ in 0..360 {
            let p = match pods.get(&name).await {
                Ok(p) => p,
                Err(e) => {
                    poll_err = Some(ComputeError::Internal(format!(
                        "k8s task pod get failed: {e}"
                    )));
                    break;
                }
            };
            let phase = p
                .status
                .as_ref()
                .and_then(|s| s.phase.as_deref())
                .unwrap_or("Unknown")
                .to_string();
            if let Some(code) = task_container_exit_code(&p) {
                exit_code = Some(code);
                terminal_phase = if code == 0 {
                    "Succeeded".to_string()
                } else {
                    "Failed".to_string()
                };
                break;
            }
            if phase == "Succeeded" || phase == "Failed" {
                exit_code = task_container_exit_code(&p);
                terminal_phase = phase;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        // Fetch logs (sidecar stdout/stderr). Try current container first; fall back
        // to previous only when the kubelet has already restarted the container.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let stdout = fetch_task_pod_logs(&pods, &name).await;
        let _ = pods.delete(&name, &DeleteParams::default()).await;
        if task_secret.is_some() {
            let _ = secrets.delete(&name, &DeleteParams::default()).await;
        }

        // Surface a poll failure now that the task pod is gone.
        if let Some(e) = poll_err {
            return Err(e);
        }

        // Derive the exit code: prefer the container's terminated state; fall
        // back to the pod phase (Failed → 1, Succeeded/Unknown → 0). A pod that
        // never reached a terminal phase within the poll window is treated as a
        // timeout failure so the caller does not record an empty schema as valid.
        let exit_code = match exit_code {
            Some(code) => code,
            None => match terminal_phase.as_str() {
                "Succeeded" => 0,
                "Failed" => 1,
                _ => {
                    return Err(ComputeError::Internal(format!(
                        "k8s task pod '{name}' did not reach a terminal phase \
                         (last phase: {terminal_phase})"
                    )));
                }
            },
        };

        Ok(ExecOutput {
            exit_code,
            stdout,
            stderr: String::new(),
        })
    }
}

// Keep this crate linkable on all platforms.
fn _unused(_p: &Path) {}

/// Why a claim is not bound, from its latest warning event (for example
/// `ProvisioningFailed`), or `None` when it is bound or says nothing.
fn pending_claim_reason(pvc: &PersistentVolumeClaim, events: &[Event]) -> Option<String> {
    let phase = pvc.status.as_ref()?.phase.clone().unwrap_or_default();
    if phase == "Bound" {
        return None;
    }
    let latest = events
        .iter()
        .filter(|e| e.message.as_deref().is_some_and(|m| !m.is_empty()))
        .max_by_key(|e| e.last_timestamp.as_ref().map(|t| t.0))?;
    Some(format!(
        "{} is {phase}: {}",
        pvc.metadata.name.as_deref().unwrap_or_default(),
        latest.message.as_deref().unwrap_or_default()
    ))
}

/// Why one pod is not ready, in the cluster's own words, or `None` when it
/// says nothing useful.
///
/// A container stuck waiting names its own reason (ImagePullBackOff,
/// CrashLoopBackOff, CreateContainerConfigError). A pod that cannot schedule
/// at all (unbound PVC, no node with room) has no container status yet and
/// says so in its failing conditions.
fn pod_not_ready_reason(pod: &Pod) -> Option<String> {
    let name = pod.metadata.name.clone().unwrap_or_default();
    let status = pod.status.as_ref()?;
    let phase = status.phase.clone().unwrap_or_else(|| "Unknown".into());

    let waiting: Vec<String> = status
        .container_statuses
        .iter()
        .flatten()
        .chain(status.init_container_statuses.iter().flatten())
        .filter_map(|cs| cs.state.as_ref()?.waiting.as_ref())
        .filter_map(|w| {
            let reason = w.reason.clone()?;
            Some(match w.message.as_deref() {
                Some(m) if !m.is_empty() => format!("{reason}: {m}"),
                _ => reason,
            })
        })
        .collect();

    let unschedulable: Vec<String> = status
        .conditions
        .iter()
        .flatten()
        .filter(|c| c.status == "False")
        .filter_map(|c| c.message.clone())
        .collect();

    let detail = if !waiting.is_empty() {
        waiting.join("; ")
    } else if !unschedulable.is_empty() {
        unschedulable.join("; ")
    } else {
        return None;
    };
    Some(format!("{name} is {phase}: {detail}"))
}

#[cfg(test)]
mod tests {
    /// Run the wrapped command in a real shell: it gets exactly `len` bytes,
    /// keeps its exit code, and the rest of the input is read even when the
    /// command quits early, so the writer never blocks.
    #[cfg(unix)]
    #[test]
    fn a_stdin_bounded_command_reads_all_its_input_and_keeps_its_exit_code() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let run = |inner: &str, input: &[u8], len: u64| {
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(super::stdin_bounded_command(inner, len))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            // Larger than a pipe buffer. If nothing drained the input after the
            // command quit, this write would fail with a broken pipe (here) or
            // block (over a Kubernetes exec).
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input)
                .expect("all of the input must be read");
            let out = child.wait_with_output().unwrap();
            (
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            )
        };
        let big = vec![b'x'; 1 << 20];
        assert_eq!(
            run("wc -c", &big, 1 << 20),
            (Some(0), (1 << 20).to_string())
        );
        assert_eq!(
            run("head -c 1 >/dev/null; exit 3", &big, 1 << 20).0,
            Some(3)
        );
        assert_eq!(run("cat", b"abcdef", 3), (Some(0), "abc".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn a_supervised_command_keeps_its_streams_and_its_exit_code() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        for (command, code, stdout) in [
            ("cat; exit 7", 7, "input"),
            ("cat <<'X'\n)\nX", 0, ")\n"),
            ("cat >/dev/null; echo ok # done", 0, "ok\n"),
        ] {
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(super::supervised_command(command))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let _ = child.stdin.take().unwrap().write_all(b"input");
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(code), "{command}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{command}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn killing_the_exec_shell_leaves_its_command_a_parent_that_reaps_it() {
        use std::process::{Command, Stdio};
        let mut shell = Command::new("/bin/sh")
            .arg("-c")
            .arg(super::supervised_command("sleep 30; true"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let children = |pid: u32| -> Vec<u32> {
            std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect()
        };
        let first_child = |pid: u32| loop {
            if let Some(child) = children(pid).first() {
                break *child;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let supervisor = first_child(shell.id());
        let job = first_child(supervisor);
        shell.kill().unwrap();
        shell.wait().unwrap();
        assert_eq!(children(supervisor), [job], "the supervisor must survive");
        let _ = Command::new("kill")
            .arg(first_child(job).to_string())
            .status();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_command_whose_input_is_cut_short_is_killed_before_it_sees_the_end() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(super::stdin_bounded_command(
                "sh -c 'cat >/dev/null; echo committed'",
                1000,
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"partial").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(!String::from_utf8_lossy(&out.stdout).contains("committed"));
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("only 7 of 1000"));
    }

    use gfs_domain::ports::compute::ComputeResources;

    use super::*;

    fn pending_pod(status: serde_json::Value) -> Pod {
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": "gfs-pg-1-0" },
            "status": status,
        }))
        .expect("valid pod")
    }

    /// The shape a checkout left behind when its restored volume could not be
    /// scheduled: Pending, no container status, PodScheduled False.
    #[test]
    fn an_unschedulable_pod_reports_its_scheduling_message() {
        let pod = pending_pod(serde_json::json!({
            "phase": "Pending",
            "conditions": [{
                "type": "PodScheduled",
                "status": "False",
                "reason": "Unschedulable",
                "message": "0/1 nodes are available: 1 node(s) did not have enough free storage."
            }]
        }));
        assert_eq!(
            pod_not_ready_reason(&pod).as_deref(),
            Some(
                "gfs-pg-1-0 is Pending: 0/1 nodes are available: 1 node(s) did not have \
                 enough free storage."
            )
        );
    }

    #[test]
    fn a_waiting_container_reports_its_reason_before_the_conditions() {
        let pod = pending_pod(serde_json::json!({
            "phase": "Pending",
            "conditions": [{ "type": "Ready", "status": "False", "message": "containers with unready status: [db]" }],
            "containerStatuses": [{
                "name": "db", "image": "gfs-postgres:99", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "waiting": { "reason": "ImagePullBackOff", "message": "Back-off pulling image" } }
            }]
        }));
        assert_eq!(
            pod_not_ready_reason(&pod).as_deref(),
            Some("gfs-pg-1-0 is Pending: ImagePullBackOff: Back-off pulling image")
        );
    }

    #[test]
    fn a_pending_claim_reports_its_latest_warning() {
        let pvc: PersistentVolumeClaim = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "gfs-pg-1-data" },
            "status": { "phase": "Pending" }
        }))
        .expect("valid pvc");
        let event = |at: &str, message: &str| -> Event {
            serde_json::from_value(serde_json::json!({
                "metadata": { "name": "e" },
                "involvedObject": {},
                "lastTimestamp": at,
                "message": message,
            }))
            .expect("valid event")
        };
        let events = [
            event("2026-12-07T10:00:00Z", "older"),
            event(
                "2026-12-07T10:01:00Z",
                "requested volume size 1073741824 is less than the size 2147483648 for the source snapshot",
            ),
        ];
        assert_eq!(
            pending_claim_reason(&pvc, &events).as_deref(),
            Some(
                "gfs-pg-1-data is Pending: requested volume size 1073741824 is less than the \
                 size 2147483648 for the source snapshot"
            )
        );
    }

    #[test]
    fn a_bound_claim_reports_nothing() {
        let pvc: PersistentVolumeClaim = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "gfs-pg-1-data" },
            "status": { "phase": "Bound" }
        }))
        .expect("valid pvc");
        assert_eq!(pending_claim_reason(&pvc, &[]), None);
    }

    #[test]
    fn a_pod_with_nothing_to_say_adds_nothing() {
        let pod = pending_pod(serde_json::json!({ "phase": "Running" }));
        assert_eq!(pod_not_ready_reason(&pod), None);
    }

    #[test]
    fn a_declared_volume_size_wins_over_the_configured_default() {
        assert_eq!(pvc_size(Some(20 << 30)), "21474836480");
        assert_eq!(pvc_size(None), format!("{}Gi", k8s_pvc_size_gi()));
    }

    #[test]
    fn a_node_selector_reads_comma_separated_key_value_pairs() {
        assert_eq!(
            parse_node_selector(" guepard.io/database-host=true , zone=a "),
            Some(BTreeMap::from([
                ("guepard.io/database-host".to_string(), "true".to_string()),
                ("zone".to_string(), "a".to_string()),
            ]))
        );
    }

    #[test]
    fn a_node_selector_without_any_key_selects_no_node_label() {
        assert_eq!(parse_node_selector(""), None);
        assert_eq!(parse_node_selector(" , =x, novalue"), None);
    }

    #[test]
    fn a_pinned_node_wins_over_the_node_selector_which_wins_over_any_node() {
        let labels = BTreeMap::from([("guepard.io/database-host".to_string(), "true".to_string())]);
        assert_eq!(
            schedule_node_selector(Some("dp-2".to_string()), Some(labels.clone())),
            Some(BTreeMap::from([(
                "kubernetes.io/hostname".to_string(),
                "dp-2".to_string()
            )]))
        );
        assert_eq!(
            schedule_node_selector(None, Some(labels.clone())),
            Some(labels)
        );
        assert_eq!(schedule_node_selector(None, None), None);
    }

    const MISSING_DATASET: &str = "MountVolume.SetUp failed for volume \"pvc-1\" : rpc error: \
        code = Internal desc = zfs get mountpoint on \"zfspv-pool/pvc-1\": cannot open \
        'zfspv-pool/pvc-1': dataset does not exist";

    #[test]
    fn only_a_mount_the_csi_driver_answers_not_found_names_a_missing_volume() {
        assert_eq!(
            mount_blocker(
                "MountVolume.SetUp failed for volume \"pvc-1\" : rpc error: code = NotFound \
                 desc = volume id 3957f385 does not exist in the volumes list",
                None,
            ),
            Some(MountBlocker::VolumeLost)
        );
        assert_eq!(
            mount_blocker(
                "MountVolume.SetUp failed for volume \"pvc-1\" : rpc error: code = DeadlineExceeded \
                 desc = context deadline exceeded",
                Some(&["zfspv-pool".to_string()]),
            ),
            None
        );
    }

    // The text the OpenEBS ZFS driver 2.11.2 gave both for a dataset destroyed and
    // for one renamed away while its ZFSVolume record stayed.
    #[test]
    fn a_missing_zfs_dataset_in_an_imported_pool_names_a_missing_volume() {
        assert_eq!(
            mount_blocker(MISSING_DATASET, Some(&["zfspv-pool".to_string()])),
            Some(MountBlocker::VolumeLost)
        );
        assert_eq!(
            mount_blocker(
                "MountVolume.SetUp failed for volume \"pvc-1\" : rpc error: code = Internal \
                 desc = zfs get mountpoint on \"zfspv-pool/pvc-1\": exit status 1",
                Some(&["zfspv-pool".to_string()]),
            ),
            None
        );
    }

    // zfs gives the same text for every dataset of a pool that is not imported.
    #[test]
    fn a_missing_zfs_dataset_in_a_pool_not_imported_is_not_a_lost_volume() {
        assert_eq!(
            mount_blocker(MISSING_DATASET, Some(&["other-pool".to_string()])),
            Some(MountBlocker::PoolNotImported("zfspv-pool".to_string()))
        );
        assert_eq!(
            mount_blocker(MISSING_DATASET, Some(&[])),
            Some(MountBlocker::PoolNotImported("zfspv-pool".to_string()))
        );
        assert_eq!(mount_blocker(MISSING_DATASET, None), None);
    }

    fn at(seconds: i64) -> Time {
        serde_json::from_value(serde_json::json!(
            chrono::DateTime::from_timestamp(1_766_000_000 + seconds, 0)
                .unwrap()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ))
        .unwrap()
    }

    #[test]
    fn a_mount_failure_from_before_the_pool_came_back_is_not_a_lost_volume() {
        let back = PoolReport {
            imported: vec!["zfspv-pool".to_string()],
            updated_at: Some(at(100)),
        };
        assert_eq!(
            mount_blocker_among(&[(MISSING_DATASET, at(90))], Some(&back)),
            None
        );
        assert_eq!(
            mount_blocker_among(&[(MISSING_DATASET, at(110))], Some(&back)),
            Some(MountBlocker::VolumeLost)
        );
    }

    #[test]
    fn a_pod_whose_container_has_run_has_its_volumes() {
        let pod = pending_pod(serde_json::json!({
            "phase": "Running",
            "containerStatuses": [{
                "name": "db", "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "running": {} }
            }]
        }));
        assert!(pod_has_mounted_its_volumes(&pod));
        assert!(!pod_has_mounted_its_volumes(&creating_pod()));
    }

    fn creating_pod() -> Pod {
        pending_pod(serde_json::json!({
            "phase": "Pending",
            "containerStatuses": [{
                "name": "db", "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                "state": { "waiting": { "reason": "ContainerCreating" } }
            }]
        }))
    }

    fn pod_event(reason: &str, seconds: i64) -> Event {
        Event {
            reason: Some(reason.to_string()),
            last_timestamp: Some(at(seconds)),
            ..Default::default()
        }
    }

    #[test]
    fn a_pod_pulling_its_image_is_coming_up_until_the_pull_ends() {
        let pod = creating_pod();
        let pulling = [pod_event("Scheduled", 0), pod_event("Pulling", 1)];
        assert!(pod_is_coming_up(&pod, &pulling));
        let failed = [pod_event("Pulling", 1), pod_event("Failed", 2)];
        assert!(!pod_is_coming_up(&pod, &failed));
        assert!(!pod_is_coming_up(&pod, &[pod_event("Scheduled", 0)]));
    }

    #[test]
    fn a_container_that_crashed_is_not_coming_up() {
        let running = |restarts: i32| {
            pending_pod(serde_json::json!({
                "phase": "Running",
                "containerStatuses": [{
                    "name": "db", "image": "i", "imageID": "", "ready": false,
                    "restartCount": restarts, "state": { "running": {} }
                }]
            }))
        };
        assert!(pod_is_coming_up(&running(0), &[]));
        assert!(!pod_is_coming_up(&running(1), &[]));
    }

    use gfs_domain::ports::compute::EnvVar;

    use k8s_openapi::ByteString;

    fn definition_with_env(env: Vec<EnvVar>) -> ComputeDefinition {
        ComputeDefinition {
            profile: Default::default(),
            resources: None,
            labels: Default::default(),
            image: "postgres:17".into(),
            env,
            ports: vec![],
            data_dir: PathBuf::from("/var/lib/postgresql/data"),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
        }
    }

    fn env_var(name: &str, default: Option<&str>) -> EnvVar {
        EnvVar {
            name: name.to_string(),
            default: default.map(str::to_string),
        }
    }

    fn pod_with_container_state(state: Option<k8s_openapi::api::core::v1::ContainerState>) -> Pod {
        use k8s_openapi::api::core::v1::{ContainerStatus, PodStatus};
        Pod {
            status: Some(PodStatus {
                container_statuses: state.map(|s| {
                    vec![ContainerStatus {
                        name: "task".into(),
                        state: Some(s),
                        ..Default::default()
                    }]
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The probe used to omit `-U`, so libpq fell back to the OS user -- root in
    /// this container -- and Postgres logged `FATAL: role "root" does not exist`
    /// every period, for the life of every pod. `pg_isready` exits 0 regardless,
    /// so nothing downstream could notice; only the server log showed it.
    #[test]
    fn postgres_readiness_probe_names_a_user() {
        let cmd = postgres_readiness_command(5432).join(" ");

        assert!(
            cmd.contains("-U "),
            "probe must name a user; without it libpq uses the OS user (root) \
             and every probe logs a FATAL: {cmd}"
        );
        // Via the env var, not a literal: the superuser is whatever the image was
        // given (`gfs_super` on the dev cluster), so `-U postgres` would just swap
        // one `role ... does not exist` for another.
        assert!(
            cmd.contains("POSTGRES_USER"),
            "the user must come from POSTGRES_USER, not be hardcoded: {cmd}"
        );
        // An exec probe is an argv vector, so the variable only expands if a
        // shell is doing the expanding.
        assert_eq!(
            postgres_readiness_command(5432)[0],
            "sh",
            "an argv vector has nothing to expand ${{POSTGRES_USER}}; needs a shell"
        );
        // `-d` matters as much as `-U`, and was missed on the first attempt:
        // with a user and no database, pg_isready defaults the database name TO
        // the username, so `-U gfs_super` alone logged
        // `FATAL: database "gfs_super" does not exist` -- one FATAL traded for
        // another. Caught against a live pod, before this assertion existed.
        assert!(
            cmd.contains("-d "),
            "probe must name a database; with -U alone pg_isready uses the \
             username as the dbname and still logs a FATAL: {cmd}"
        );
        assert!(
            cmd.contains("POSTGRES_DB"),
            "the database must come from POSTGRES_DB, not be hardcoded: {cmd}"
        );
        assert!(
            cmd.contains("-p 5432"),
            "port must be threaded through: {cmd}"
        );
    }

    #[test]
    fn task_exit_code_reads_terminated_state() {
        use k8s_openapi::api::core::v1::{ContainerState, ContainerStateTerminated};
        // A failed task (e.g. pg_dump could not connect) must surface its real
        // non-zero exit code, not a hardcoded 0 that hides the failure.
        let pod = pod_with_container_state(Some(ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code: 2,
                ..Default::default()
            }),
            ..Default::default()
        }));
        assert_eq!(task_container_exit_code(&pod), Some(2));
    }

    #[test]
    fn task_exit_code_zero_on_success() {
        use k8s_openapi::api::core::v1::{ContainerState, ContainerStateTerminated};
        let pod = pod_with_container_state(Some(ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code: 0,
                ..Default::default()
            }),
            ..Default::default()
        }));
        assert_eq!(task_container_exit_code(&pod), Some(0));
    }

    #[test]
    fn task_exit_code_none_when_not_terminated() {
        use k8s_openapi::api::core::v1::ContainerState;
        // Still running / no status yet → None, so the caller falls back to phase.
        assert_eq!(
            task_container_exit_code(&pod_with_container_state(Some(ContainerState::default()))),
            None
        );
        assert_eq!(
            task_container_exit_code(&pod_with_container_state(None)),
            None
        );
        assert_eq!(task_container_exit_code(&Pod::default()), None);
    }

    #[test]
    fn credentials_secret_name_is_instance_scoped() {
        assert_eq!(credentials_secret_name("gfs-pg-1"), "gfs-pg-1-credentials");
        assert_eq!(
            credentials_secret_name(" gfs-pg-1 "),
            "gfs-pg-1-credentials"
        );
    }

    #[test]
    fn credential_values_pick_password_vars_with_values_only() {
        let def = definition_with_env(vec![
            env_var("POSTGRES_USER", Some("postgres")),
            env_var("POSTGRES_PASSWORD", Some("s3cret")),
            env_var("MYSQL_ROOT_PASSWORD", Some("")),
            env_var("EMPTY_PASSWORD", None),
            env_var("POSTGRES_DB", Some("postgres")),
        ]);
        let values = credential_values_from_definition(&def);
        assert_eq!(values.len(), 1);
        assert_eq!(
            values.get("POSTGRES_PASSWORD").map(String::as_str),
            Some("s3cret")
        );
    }

    #[test]
    fn a_task_pod_reads_its_passwords_from_a_task_secret_never_a_literal() {
        let def = definition_with_env(vec![
            env_var("PGPASSWORD", Some("pw-SECRET")),
            env_var("PGSSLMODE", Some("require")),
        ]);
        let (env, secret) = task_env_and_secret("ns", "gfs-task-1", &def);
        let password = env.iter().find(|v| v.name == "PGPASSWORD").unwrap();
        assert!(
            password.value.is_none(),
            "the password must not be a Pod env literal"
        );
        let reference = password
            .value_from
            .as_ref()
            .and_then(|v| v.secret_key_ref.as_ref())
            .expect("a secretKeyRef");
        assert_eq!(reference.name, "gfs-task-1");
        assert_eq!(reference.key, "PGPASSWORD");
        let sslmode = env.iter().find(|v| v.name == "PGSSLMODE").unwrap();
        assert_eq!(sslmode.value.as_deref(), Some("require"));
        let secret = secret.expect("a task secret");
        assert_eq!(secret.metadata.name.as_deref(), Some("gfs-task-1"));
        assert_eq!(
            secret.data.unwrap().get("PGPASSWORD").map(|b| b.0.clone()),
            Some(b"pw-SECRET".to_vec())
        );
        assert!(
            task_env_and_secret("ns", "t", &definition_with_env(vec![]))
                .1
                .is_none()
        );
    }

    #[test]
    fn container_env_routes_password_through_optional_secret_key_ref() {
        let def = definition_with_env(vec![
            env_var("POSTGRES_USER", Some("postgres")),
            env_var("POSTGRES_PASSWORD", Some("s3cret")),
            env_var("POSTGRES_DB", Some("postgres")),
        ]);
        let env = container_env_for("gfs-pg-1", &def);

        let password = env
            .iter()
            .find(|e| e.name == "POSTGRES_PASSWORD")
            .expect("password env var present");
        // The pod spec must never carry the password as a literal value:
        // a reprovision from the provider default would silently change it.
        assert_eq!(password.value, None);
        let key_ref = password
            .value_from
            .as_ref()
            .and_then(|v| v.secret_key_ref.as_ref())
            .expect("password resolves via secretKeyRef");
        assert_eq!(key_ref.name, "gfs-pg-1-credentials");
        assert_eq!(key_ref.key, "POSTGRES_PASSWORD");
        // optional: a pre-Secret (legacy) instance must still schedule; the
        // unset var yields a blank — not wrong — advertised password.
        assert_eq!(key_ref.optional, Some(true));

        for name in ["POSTGRES_USER", "POSTGRES_DB"] {
            let var = env
                .iter()
                .find(|e| e.name == name)
                .expect("env var present");
            assert_eq!(var.value.as_deref(), Some("postgres"));
            assert!(var.value_from.is_none());
        }
    }

    #[test]
    fn credentials_secret_manifest_carries_deploy_time_values() {
        let values = BTreeMap::from([("POSTGRES_PASSWORD".to_string(), "s3cret".to_string())]);
        let secret = credentials_secret_manifest("gfs", "gfs-pg-1", &values);
        assert_eq!(
            secret.metadata.name.as_deref(),
            Some("gfs-pg-1-credentials")
        );
        assert_eq!(secret.metadata.namespace.as_deref(), Some("gfs"));
        assert_eq!(secret.type_.as_deref(), Some("Opaque"));
        // Write/read symmetry: the manifest populates `data` — the same field
        // the read path (`decode_secret_values`) consumes — not `stringData`.
        assert!(secret.string_data.is_none());
        assert_eq!(
            decode_secret_values(secret)
                .get("POSTGRES_PASSWORD")
                .map(String::as_str),
            Some("s3cret")
        );
    }

    #[test]
    fn decode_secret_values_reads_utf8_data() {
        let secret = Secret {
            data: Some(BTreeMap::from([
                (
                    "POSTGRES_PASSWORD".to_string(),
                    ByteString(b"s3cret".to_vec()),
                ),
                ("BINARY".to_string(), ByteString(vec![0xff, 0xfe])),
            ])),
            ..Default::default()
        };
        let values = decode_secret_values(secret);
        assert_eq!(
            values.get("POSTGRES_PASSWORD").map(String::as_str),
            Some("s3cret")
        );
        assert!(!values.contains_key("BINARY"));
    }

    #[test]
    fn overlay_env_replaces_and_appends() {
        // The Secret value must win over a (possibly lying) pod env literal.
        let mut env = vec![
            ("POSTGRES_USER".to_string(), "postgres".to_string()),
            ("POSTGRES_PASSWORD".to_string(), "postgres".to_string()),
        ];
        overlay_env(
            &mut env,
            vec![
                ("POSTGRES_PASSWORD".to_string(), "s3cret".to_string()),
                ("EXTRA".to_string(), "x".to_string()),
            ],
        );
        assert_eq!(
            env,
            vec![
                ("POSTGRES_USER".to_string(), "postgres".to_string()),
                ("POSTGRES_PASSWORD".to_string(), "s3cret".to_string()),
                ("EXTRA".to_string(), "x".to_string()),
            ]
        );
    }

    #[test]
    fn overlay_env_with_no_overrides_keeps_env() {
        let mut env = vec![("POSTGRES_PASSWORD".to_string(), "literal".to_string())];
        overlay_env(&mut env, vec![]);
        assert_eq!(
            env,
            vec![("POSTGRES_PASSWORD".to_string(), "literal".to_string())]
        );
    }

    fn definition_with_image(image: &str) -> ComputeDefinition {
        ComputeDefinition {
            resources: None,
            image: image.into(),
            ..definition_with_env(vec![])
        }
    }

    fn pod_with_phase_ready(phase: Option<&str>, ready: Option<bool>) -> Pod {
        use k8s_openapi::api::core::v1::{PodCondition, PodStatus};
        Pod {
            status: Some(PodStatus {
                phase: phase.map(str::to_string),
                conditions: ready.map(|r| {
                    vec![PodCondition {
                        type_: "Ready".to_string(),
                        status: if r { "True" } else { "False" }.to_string(),
                        ..Default::default()
                    }]
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn valid_k8s_node_port_enforces_30000_32767_range() {
        // Inclusive Kubernetes NodePort range.
        assert!(is_valid_k8s_node_port(30000));
        assert!(is_valid_k8s_node_port(32767));
        assert!(is_valid_k8s_node_port(31500));
        // Just outside either edge, plus a raw Postgres port and non-positive values.
        assert!(!is_valid_k8s_node_port(29999));
        assert!(!is_valid_k8s_node_port(32768));
        assert!(!is_valid_k8s_node_port(5432));
        assert!(!is_valid_k8s_node_port(0));
        assert!(!is_valid_k8s_node_port(-1));
    }

    #[test]
    fn host_port_from_mapping_prefers_explicit_host_port() {
        let m = PortMapping {
            compute_port: 5432,
            host_port: Some(31000),
        };
        assert_eq!(host_port_from_mapping(&m), Some(31000));
    }

    /// A repository records one `database_port`, so it may pin one mapping.
    /// Writing it onto every mapping gave clickhouse (9000 native, 8123 HTTP)
    /// the same NodePort twice and the API server rejected the Service, which
    /// took a database offline on every branch switch.
    #[test]
    fn a_recorded_port_pins_the_published_mapping_only() {
        let mut ports = vec![
            PortMapping {
                compute_port: 9000,
                host_port: None,
            },
            PortMapping {
                compute_port: 8123,
                host_port: None,
            },
        ];

        pin_published_node_port(&mut ports, Some(32306));

        assert_eq!(ports[0].host_port, Some(32306), "the published port pins");
        assert_eq!(
            ports[1].host_port, None,
            "the second port must not inherit the published NodePort"
        );
    }

    /// `GFS_INSTANCE_NODE_PORT` names one published endpoint, so it must pin at
    /// most one Service port. Applying it to every mapping gave clickhouse — the
    /// only provider with two (9000 native, 8123 HTTP) — the same NodePort twice,
    /// and the API server rejects the object entirely:
    /// `spec.ports[1].nodePort: Invalid value: 31151: provided port is already
    /// allocated`. A single-port provider cannot reproduce it, so this case is
    /// written with two.
    #[test]
    fn a_two_port_service_never_pins_the_same_nodeport_twice() {
        // SAFETY: read synchronously below, in a single-threaded test.
        unsafe {
            std::env::set_var("GFS_INSTANCE_NODE_PORT", "31151");
            std::env::set_var("GFS_K8S_EXPOSE_NODEPORT", "1");
        }
        let ports = service_ports_for(
            &[
                PortMapping {
                    compute_port: 9000,
                    host_port: None,
                },
                PortMapping {
                    compute_port: 8123,
                    host_port: None,
                },
            ],
            true,
        );
        unsafe {
            std::env::remove_var("GFS_INSTANCE_NODE_PORT");
            std::env::remove_var("GFS_K8S_EXPOSE_NODEPORT");
        }

        assert_eq!(ports.len(), 2, "both container ports are published");
        assert_eq!(
            ports[0].node_port,
            Some(31151),
            "the first mapping takes the instance's published NodePort"
        );
        assert_eq!(
            ports[1].node_port, None,
            "the second must be left for Kubernetes to allocate, not pinned to the same value"
        );
        let pinned: Vec<i32> = ports.iter().filter_map(|p| p.node_port).collect();
        let mut uniq = pinned.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(pinned.len(), uniq.len(), "no NodePort appears twice");
    }

    #[test]
    fn service_node_port_only_pins_ports_in_nodeport_range() {
        // A host port inside the NodePort range pins the Service NodePort.
        let in_range = PortMapping {
            compute_port: 5432,
            host_port: Some(31000),
        };
        assert_eq!(service_node_port_from_mapping(&in_range), Some(31000));
        // A host port outside the range (e.g. a raw Postgres port) must NOT be
        // pinned — the apiserver would reject a NodePort of 5432.
        let out_of_range = PortMapping {
            compute_port: 5432,
            host_port: Some(5432),
        };
        assert_eq!(service_node_port_from_mapping(&out_of_range), None);
    }

    #[test]
    fn pod_is_ready_requires_running_phase_and_ready_condition() {
        assert!(pod_is_ready(&pod_with_phase_ready(
            Some("Running"),
            Some(true)
        )));
        // Running but not yet Ready → not exec-able (exec would race the DB).
        assert!(!pod_is_ready(&pod_with_phase_ready(
            Some("Running"),
            Some(false)
        )));
        // Ready condition True but still Pending → not exec-able.
        assert!(!pod_is_ready(&pod_with_phase_ready(
            Some("Pending"),
            Some(true)
        )));
        // No Ready condition at all, and an empty pod.
        assert!(!pod_is_ready(&pod_with_phase_ready(Some("Running"), None)));
        assert!(!pod_is_ready(&Pod::default()));
    }

    #[test]
    fn ensure_dns_label_sanitizes_to_rfc1123() {
        // Uppercase lowercased; underscores/dots/slashes become dashes.
        assert_eq!(ensure_dns_label("Gfs_PG_17"), "gfs-pg-17");
        assert_eq!(ensure_dns_label("my.db/name"), "my-db-name");
        // Leading/trailing non-alphanumerics are trimmed, not left as dashes.
        assert_eq!(ensure_dns_label("__edge__"), "edge");
        // An already-valid label is unchanged.
        assert_eq!(ensure_dns_label("already-valid-1"), "already-valid-1");
    }

    #[test]
    fn instance_name_prefix_follows_image_family() {
        assert!(
            instance_name_from_definition(&definition_with_image("postgres:17"))
                .starts_with("gfs-pg-")
        );
        assert!(
            instance_name_from_definition(&definition_with_image("mysql:8"))
                .starts_with("gfs-mysql-")
        );
        assert!(
            instance_name_from_definition(&definition_with_image("clickhouse/clickhouse-server"))
                .starts_with("gfs-ch-")
        );
        // Unknown engine falls back to the generic prefix.
        assert!(
            instance_name_from_definition(&definition_with_image("redis:7")).starts_with("gfs-db-")
        );
        // Family match is case-insensitive.
        assert!(
            instance_name_from_definition(&definition_with_image("PostgreSQL:16"))
                .starts_with("gfs-pg-")
        );
    }

    #[test]
    fn cpu_quantities_parse_to_millicores() {
        // Every shape the API server actually returns. A factor-of-1000 slip in
        // any of these looks like correct behaviour until a node fills up.
        assert_eq!(parse_cpu_millicores("4"), Some(4000));
        assert_eq!(parse_cpu_millicores("3800m"), Some(3800));
        assert_eq!(parse_cpu_millicores("0.5"), Some(500));
        assert_eq!(parse_cpu_millicores("3500000u"), Some(3500));
        assert_eq!(parse_cpu_millicores("3500000000n"), Some(3500));
        assert_eq!(parse_cpu_millicores("nonsense"), None);
    }

    #[test]
    fn a_fractional_core_rounds_up_never_down() {
        // Rounding a request down hands back less than was asked for; rounding
        // headroom down only ever under-reports room, which is the safe way to
        // be wrong.
        assert_eq!(parse_cpu_millicores("0.0001"), Some(1));
    }

    #[test]
    fn memory_quantities_distinguish_binary_from_decimal() {
        // 1 MB is ~4.9% smaller than 1 MiB. Conflating them misreports headroom
        // by that much on every node, in the optimistic direction.
        assert_eq!(parse_memory_mb("5907Mi"), Some(5907));
        assert_eq!(parse_memory_mb("8Gi"), Some(8192));
        assert_eq!(parse_memory_mb("6030340Ki"), Some(5889)); // 6030340*1024 B = 5889.004 MiB
        assert_eq!(parse_memory_mb("1048576"), Some(1));
        assert_eq!(parse_memory_mb("1M"), Some(0)); // 1_000_000 B < 1 MiB
        assert_eq!(parse_memory_mb("1G"), Some(953)); // decimal, not 1024
        assert_eq!(parse_memory_mb("nonsense"), None);
    }

    #[test]
    fn a_terminal_pod_holds_nothing() {
        let terminal = |phase: &str| Pod {
            status: Some(k8s_openapi::api::core::v1::PodStatus {
                phase: Some(phase.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(pod_is_terminal(&terminal("Succeeded")));
        assert!(pod_is_terminal(&terminal("Failed")));
        assert!(!pod_is_terminal(&terminal("Running")));
        assert!(!pod_is_terminal(&terminal("Pending")));
    }

    fn container_requesting(name: &str, cpu: &str, memory: &str) -> Container {
        Container {
            name: name.to_string(),
            resources: Some(ResourceRequirements {
                requests: Some(BTreeMap::from([
                    ("cpu".to_string(), Quantity(cpu.to_string())),
                    ("memory".to_string(), Quantity(memory.to_string())),
                ])),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn pod_requests_sum_containers_but_take_the_largest_init() {
        // The scheduler's own rule: init containers run one at a time, so a pod
        // needs the biggest of them, not their total. Summing would over-report
        // commitment and refuse deploys that would have fitted.
        let pod = Pod {
            spec: Some(PodSpec {
                containers: vec![
                    container_requesting("db", "500m", "1Gi"),
                    container_requesting("sidecar", "100m", "128Mi"),
                ],
                init_containers: Some(vec![
                    container_requesting("seed", "2", "256Mi"),
                    container_requesting("seal", "50m", "64Mi"),
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        // containers sum to 600m / 1152Mi; the largest init is 2000m / 256Mi.
        assert_eq!(pod_requests(&pod), (2000, 1152));
    }

    #[test]
    fn a_pod_requesting_nothing_commits_nothing() {
        let pod = Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: "db".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(pod_requests(&pod), (0, 0));
    }

    fn definition_with_resources(resources: Option<ComputeResources>) -> ComputeDefinition {
        ComputeDefinition {
            resources,
            ..definition_with_image("postgres:17")
        }
    }

    fn pod_spec_with_tls(image: &str, tls_secret: Option<&str>) -> PodSpec {
        KubernetesCompute::statefulset_manifest_in(
            "gfs",
            "gfs-pg-1",
            &definition_with_image(image),
            tls_secret,
        )
        .spec
        .unwrap()
        .template
        .spec
        .unwrap()
    }

    fn tls_mount_of(container: &Container) -> Option<&VolumeMount> {
        container
            .volume_mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|m| m.name == TLS_VOLUME)
    }

    fn seal_init_container(pod: &PodSpec) -> &Container {
        pod.init_containers
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|c| c.name == "gfs-seal-hba")
            .expect("seal init container")
    }

    #[test]
    fn the_seal_asks_every_local_login_for_a_scram_password() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", None);

        assert_eq!(
            seal_init_container(&pod).command,
            Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                "printf 'local all all scram-sha-256\\nhost all all 127.0.0.1/32 \
                 scram-sha-256\\nhost all all ::1/128 scram-sha-256\\n' > /gfs-hba/pg_hba.conf"
                    .to_string(),
            ])
        );
    }

    // Renders the file with the init container's POSIX `sh` command, run on the host.
    #[cfg(unix)]
    #[test]
    fn the_file_the_seal_renders_holds_three_scram_lines_and_no_trust() {
        let dir = tempfile::tempdir().unwrap();
        let rendered = dir.path().join("pg_hba.conf");
        let command =
            seal_hba_command().replace("/gfs-hba/pg_hba.conf", rendered.to_str().unwrap());

        let status = std::process::Command::new("sh")
            .args(["-c", &command])
            .status()
            .unwrap();

        assert!(status.success());
        assert_eq!(
            std::fs::read_to_string(&rendered).unwrap(),
            "local all all scram-sha-256\n\
             host all all 127.0.0.1/32 scram-sha-256\n\
             host all all ::1/128 scram-sha-256\n"
        );
    }

    #[test]
    fn the_server_reads_the_sealed_file() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", None);

        let args = pod.containers[0].args.clone().unwrap();
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-c", "hba_file=/gfs-hba/pg_hba.conf"])
        );
    }

    fn pgpass_mount_of(container: &Container) -> Option<&VolumeMount> {
        container
            .volume_mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|m| m.name == PGPASS_VOLUME)
    }

    #[test]
    fn the_management_password_file_is_mounted_read_only_from_the_credentials_secret() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", None);

        let mount = pgpass_mount_of(&pod.containers[0]).expect("pgpass mount");
        assert_eq!(mount.mount_path, "/run/guepard/pg");
        assert_eq!(mount.read_only, Some(true));
        assert_eq!(
            mount.sub_path, None,
            "a subPath mount never sees a rotation"
        );

        let volume = pod
            .volumes
            .unwrap()
            .into_iter()
            .find(|v| v.name == PGPASS_VOLUME)
            .expect("pgpass volume");
        let secret = volume.secret.expect("secret volume");
        assert_eq!(secret.secret_name.as_deref(), Some("gfs-pg-1-credentials"));
        assert_eq!(secret.default_mode, Some(0o400));
        assert_eq!(
            secret.optional,
            Some(true),
            "an instance deployed before the key existed must still schedule"
        );
        let items: Vec<(String, String, Option<i32>)> = secret
            .items
            .unwrap()
            .into_iter()
            .map(|i| (i.key, i.path, i.mode))
            .collect();
        assert_eq!(
            items,
            vec![("pgpass".into(), "pgpass".into(), Some(0o400))],
            "only the pgpass key is projected, at /run/guepard/pg/pgpass, owner-read only"
        );
    }

    #[test]
    fn the_database_container_reads_the_password_file_through_pgpassfile() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", None);

        let env = pod.containers[0].env.clone().unwrap();
        let pgpassfile = env
            .iter()
            .find(|e| e.name == "PGPASSFILE")
            .expect("PGPASSFILE");
        assert_eq!(pgpassfile.value.as_deref(), Some("/run/guepard/pg/pgpass"));
        assert!(
            env.iter()
                .filter(|e| e.name.contains("PASSWORD"))
                .all(|e| e.value.is_none()),
            "the password itself is never a literal env value"
        );
    }

    #[test]
    fn the_password_file_reaches_only_the_server_not_the_hba_seal_init_container() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", None);

        let init_containers = pod.init_containers.unwrap();
        assert!(!init_containers.is_empty());
        assert!(
            init_containers.iter().all(|c| pgpass_mount_of(c).is_none()),
            "the init container only writes pg_hba.conf"
        );
        assert!(
            init_containers.iter().all(|c| c.env.is_none()),
            "the init container gets no credential env"
        );
    }

    #[test]
    fn a_non_postgres_image_mounts_no_password_file() {
        let pod = pod_spec_with_tls("mysql:8", None);

        assert!(pgpass_mount_of(&pod.containers[0]).is_none());
        assert!(pod.volumes.unwrap().iter().all(|v| v.name != PGPASS_VOLUME));
        assert!(
            pod.containers[0]
                .env
                .clone()
                .unwrap_or_default()
                .iter()
                .all(|e| e.name != "PGPASSFILE")
        );
    }

    fn secret_entry(secret: &Secret, key: &str) -> Option<String> {
        secret
            .data
            .as_ref()
            .and_then(|data| data.get(key))
            .map(|value| String::from_utf8(value.0.clone()).unwrap())
    }

    #[test]
    fn the_credentials_secret_carries_a_pgpass_key_escaped_for_libpq() {
        let values = BTreeMap::from([("POSTGRES_PASSWORD".to_string(), r"a:b\c".to_string())]);
        let secret = credentials_secret_manifest("gfs", "gfs-pg-1", &values);

        assert_eq!(
            secret_entry(&secret, "pgpass").as_deref(),
            Some("*:*:*:*:a\\:b\\\\c\n")
        );
        assert_eq!(
            secret_entry(&secret, "POSTGRES_PASSWORD").as_deref(),
            Some(r"a:b\c")
        );
    }

    #[test]
    fn adopting_a_secret_rewrites_pgpass_from_the_password_not_from_a_stale_copy() {
        let adopted = BTreeMap::from([
            ("POSTGRES_PASSWORD".to_string(), "rotated".to_string()),
            ("pgpass".to_string(), "*:*:*:*:stale\n".to_string()),
        ]);
        let secret = credentials_secret_manifest("gfs", "gfs-pg-2", &adopted);

        assert_eq!(
            secret_entry(&secret, "pgpass").as_deref(),
            Some("*:*:*:*:rotated\n")
        );
    }

    #[test]
    fn a_supplied_management_password_replaces_the_adopted_one_and_its_pgpass() {
        let adopted = credentials_secret_manifest(
            "gfs",
            "gfs-clone-1",
            &BTreeMap::from([
                ("POSTGRES_PASSWORD".to_string(), "source-pw".to_string()),
                ("REPLICATION_PASSWORD".to_string(), "kept".to_string()),
            ]),
        );
        let fresh = ManagementPassword::new(r"fresh:pw\1").unwrap();

        let values = credential_values_with_management_password(Some(adopted), &fresh);
        let secret = credentials_secret_manifest("gfs", "gfs-clone-1", &values);

        assert_eq!(
            secret_entry(&secret, "POSTGRES_PASSWORD").as_deref(),
            Some(r"fresh:pw\1")
        );
        assert_eq!(
            secret_entry(&secret, "pgpass").as_deref(),
            Some("*:*:*:*:fresh\\:pw\\\\1\n")
        );
        assert_eq!(
            secret_entry(&secret, "REPLICATION_PASSWORD").as_deref(),
            Some("kept")
        );
        assert!(!pgpass_key_is_out_of_step(&secret));
        let rendered = format!("{secret:?}");
        assert!(!rendered.contains("source-pw"));
    }

    #[test]
    fn a_supplied_management_password_creates_the_secret_of_a_target_that_has_none() {
        let fresh = ManagementPassword::new("fresh-pw").unwrap();

        let values = credential_values_with_management_password(None, &fresh);

        assert_eq!(
            values,
            BTreeMap::from([("POSTGRES_PASSWORD".to_string(), "fresh-pw".to_string())])
        );
    }

    #[test]
    fn a_management_password_never_shows_in_debug_output() {
        let password = ManagementPassword::new("s3cret-value").unwrap();

        let rendered = format!("{password:?} {:?}", Some(&password));

        assert!(!rendered.contains("s3cret-value"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn a_management_password_that_pgpass_cannot_hold_is_refused_without_echoing_it() {
        for unusable in ["", "first\nsecond", "first\rsecond"] {
            let message = ManagementPassword::new(unusable).unwrap_err().to_string();

            assert!(!message.contains("first") && !message.contains("second"));
        }
    }

    #[test]
    fn a_secret_written_before_the_pgpass_key_existed_is_out_of_step() {
        let values = BTreeMap::from([("POSTGRES_PASSWORD".to_string(), "pw".to_string())]);
        let current = credentials_secret_manifest("gfs", "gfs-pg-1", &values);
        let mut written_by_an_older_release = current.clone();
        written_by_an_older_release
            .data
            .as_mut()
            .unwrap()
            .remove("pgpass");
        let mut rotated_without_its_file = current.clone();
        rotated_without_its_file.data.as_mut().unwrap().insert(
            "POSTGRES_PASSWORD".to_string(),
            k8s_openapi::ByteString(b"rotated".to_vec()),
        );

        assert!(!pgpass_key_is_out_of_step(&current));
        assert!(pgpass_key_is_out_of_step(&written_by_an_older_release));
        assert!(pgpass_key_is_out_of_step(&rotated_without_its_file));
    }

    #[test]
    fn a_secret_without_a_postgres_password_is_never_out_of_step() {
        let values = BTreeMap::from([("MYSQL_ROOT_PASSWORD".to_string(), "pw".to_string())]);
        let secret = credentials_secret_manifest("gfs", "gfs-my-1", &values);

        assert!(!pgpass_key_is_out_of_step(&secret));
    }

    #[test]
    fn a_secret_without_a_postgres_password_has_no_pgpass_key() {
        let values = BTreeMap::from([("MYSQL_ROOT_PASSWORD".to_string(), "pw".to_string())]);
        let secret = credentials_secret_manifest("gfs", "gfs-my-1", &values);

        assert_eq!(secret_entry(&secret, "pgpass"), None);
    }

    #[test]
    fn the_pgpass_key_is_not_read_back_as_a_deploy_credential() {
        let values = BTreeMap::from([("POSTGRES_PASSWORD".to_string(), "pw".to_string())]);
        let secret = credentials_secret_manifest("gfs", "gfs-pg-1", &values);

        assert_eq!(decode_secret_values(secret), values);
    }

    #[test]
    fn a_tls_secret_is_mounted_read_only_at_the_path_the_gfs_entrypoint_reads() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", Some("db-tls"));

        let mount = tls_mount_of(&pod.containers[0]).expect("tls mount");
        assert_eq!(mount.mount_path, "/etc/gfs-tls");
        assert_eq!(mount.read_only, Some(true));

        let volume = pod
            .volumes
            .unwrap()
            .into_iter()
            .find(|v| v.name == TLS_VOLUME)
            .expect("tls volume");
        let secret = volume.secret.expect("secret volume");
        assert_eq!(secret.secret_name.as_deref(), Some("db-tls"));
        assert_eq!(
            secret.optional, None,
            "a missing secret must not start the server"
        );
        let items: Vec<(String, String, Option<i32>)> = secret
            .items
            .unwrap()
            .into_iter()
            .map(|i| (i.key, i.path, i.mode))
            .collect();
        assert_eq!(
            items,
            vec![
                ("tls.crt".into(), "tls.crt".into(), Some(0o444)),
                ("tls.key".into(), "tls.key".into(), Some(0o400)),
            ]
        );
    }

    fn extension() -> InstanceExtension {
        use gfs_domain::ports::instance_extension::{InitStep, SecretFile, SecretMount};
        InstanceExtension {
            secret: SecretMount {
                volume_name: "guepard-replica-tls".into(),
                secret_name: "guepard-replica-tls-0123".into(),
                mount_path: "/etc/guepard-replica-tls".into(),
                files: vec![
                    SecretFile {
                        key: "tls.crt".into(),
                        mode: 0o444,
                    },
                    SecretFile {
                        key: "tls.key".into(),
                        mode: 0o400,
                    },
                ],
                env: BTreeMap::from([(
                    "GFS_TLS_CERT_FILE".into(),
                    "/etc/guepard-replica-tls/tls.crt".into(),
                )]),
            },
            init_step: Some(InitStep {
                name: "guepard-replica-tls-only-hba".into(),
                command: "echo sealed".into(),
                volumes: vec!["gfs-hba".into()],
            }),
        }
    }

    fn extended_definition(extension: InstanceExtension) -> ComputeDefinition {
        let mut definition = definition_with_image("gfs-postgres:17");
        definition.profile.extension = Some(extension);
        definition
    }

    fn extended_statefulset(definition: &ComputeDefinition) -> StatefulSet {
        KubernetesCompute::statefulset_manifest_in("gfs", "gfs-pg-1", definition, None)
    }

    #[test]
    fn an_extension_mounts_its_secret_in_the_first_pod_and_seals_after_gfs() {
        let pod = extended_statefulset(&extended_definition(extension()))
            .spec
            .unwrap()
            .template
            .spec
            .unwrap();

        let volume = pod
            .volumes
            .iter()
            .flatten()
            .find(|volume| volume.name == "guepard-replica-tls")
            .unwrap();
        let secret = volume.secret.as_ref().unwrap();
        assert_eq!(
            secret.secret_name.as_deref(),
            Some("guepard-replica-tls-0123")
        );
        assert_eq!(secret.optional, Some(true));
        let modes: Vec<_> = secret
            .items
            .iter()
            .flatten()
            .map(|item| (item.key.as_str(), item.mode))
            .collect();
        assert_eq!(modes, [("tls.crt", Some(0o444)), ("tls.key", Some(0o400))]);
        let db = &pod.containers[0];
        let mount = db
            .volume_mounts
            .iter()
            .flatten()
            .find(|mount| mount.name == "guepard-replica-tls")
            .unwrap();
        assert_eq!(mount.mount_path, "/etc/guepard-replica-tls");
        assert_eq!(mount.read_only, Some(true));
        assert!(db.env.iter().flatten().any(|variable| {
            variable.name == "GFS_TLS_CERT_FILE"
                && variable.value.as_deref() == Some("/etc/guepard-replica-tls/tls.crt")
        }));
        let init: Vec<_> = pod
            .init_containers
            .iter()
            .flatten()
            .map(|container| container.name.as_str())
            .collect();
        assert_eq!(init, ["gfs-seal-hba", "guepard-replica-tls-only-hba"]);
        let step = pod.init_containers.as_ref().unwrap().last().unwrap();
        assert_eq!(
            step.command.as_deref().unwrap(),
            ["sh", "-c", "echo sealed"]
        );
        assert_eq!(step.image.as_deref(), Some("gfs-postgres:17"));
        let step_mounts: Vec<_> = step
            .volume_mounts
            .iter()
            .flatten()
            .map(|mount| (mount.name.as_str(), mount.mount_path.as_str()))
            .collect();
        assert_eq!(step_mounts, [("gfs-hba", "/gfs-hba")]);
    }

    #[test]
    fn an_extension_init_step_mounts_scratch_volumes_only() {
        let mut reaching_data = extension();
        reaching_data.init_step.as_mut().unwrap().volumes = vec!["data".into()];
        let definition = extended_definition(reaching_data);

        let refused =
            refuse_an_unservable_extension(&definition, &extended_statefulset(&definition));

        assert!(refused.is_err());
    }

    #[test]
    fn an_extension_cannot_mount_over_a_path_gfs_uses() {
        let mut over_hba = extension();
        over_hba.secret.mount_path = "/gfs-hba".into();
        let definition = extended_definition(over_hba);

        let refused =
            refuse_an_unservable_extension(&definition, &extended_statefulset(&definition));

        assert!(refused.is_err());
    }

    #[test]
    fn a_valid_extension_is_servable() {
        let definition = extended_definition(extension());

        assert!(
            refuse_an_unservable_extension(&definition, &extended_statefulset(&definition)).is_ok()
        );
    }

    #[test]
    fn a_chosen_instance_name_is_kept_and_an_invalid_one_refused() {
        let mut definition = definition_with_image("gfs-postgres:17");
        definition.profile.instance_name = Some("gfs-pg-chosen".into());
        assert_eq!(
            chosen_or_generated_instance_name(&definition).unwrap(),
            "gfs-pg-chosen"
        );

        definition.profile.instance_name = Some("Not_A_Label".into());
        assert!(chosen_or_generated_instance_name(&definition).is_err());

        definition.profile.instance_name = None;
        assert!(
            chosen_or_generated_instance_name(&definition)
                .unwrap()
                .starts_with("gfs-pg-")
        );
    }

    #[test]
    fn the_tls_secret_reaches_only_the_server_not_the_hba_seal_init_container() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", Some("db-tls"));
        for init in pod.init_containers.unwrap_or_default() {
            assert!(
                tls_mount_of(&init).is_none(),
                "{} mounts the key",
                init.name
            );
        }
    }

    #[test]
    fn the_key_is_readable_by_the_root_entrypoint_that_copies_it_for_postgres() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", Some("db-tls"));
        let run_as = pod.security_context.and_then(|c| c.run_as_user);
        assert_eq!(run_as, Some(0));
    }

    fn provider_pod(definition: ComputeDefinition) -> PodSpec {
        KubernetesCompute::statefulset_manifest_in("gfs", "gfs-db-1", &definition, None)
            .spec
            .unwrap()
            .template
            .spec
            .unwrap()
    }

    #[test]
    fn a_database_pod_mounts_no_api_token_and_receives_no_service_links() {
        let pod = provider_pod(definition_with_resources(None));

        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.enable_service_links, Some(false));
    }

    fn mirrored(mut definition: ComputeDefinition) -> ComputeDefinition {
        definition.image = "registry.example.com/engines/search-engine:8.15.3".into();
        definition
    }

    #[test]
    fn the_elasticsearch_pod_runs_as_uid_1000_because_the_provider_declares_it_whatever_the_image()
    {
        use gfs_domain::ports::database_provider::ContainerProvider;
        let definition = gfs_db_providers::elasticsearch::ElasticsearchProvider::new().definition();

        let pod = provider_pod(mirrored(definition));

        let context = pod.security_context.unwrap();
        assert_eq!(context.run_as_user, Some(1000));
        assert_eq!(context.fs_group, Some(1000));
    }

    #[test]
    fn the_mongodb_pod_starts_as_root_because_its_provider_declares_no_user() {
        use gfs_domain::ports::database_provider::ContainerProvider;
        let definition = gfs_db_providers::mongodb::MongodbProvider::new().definition();

        let pod = provider_pod(mirrored(definition));

        assert_eq!(pod.security_context.unwrap().run_as_user, Some(0));
    }

    #[test]
    fn an_image_named_elasticsearch_without_a_declaration_runs_as_root_like_any_other() {
        let pod = pod_spec_with_tls("docker.elastic.co/elasticsearch/elasticsearch:8.15.3", None);

        assert_eq!(pod.security_context.unwrap().run_as_user, Some(0));
    }

    #[test]
    fn the_readiness_probe_runs_the_command_the_provider_declares() {
        use gfs_domain::ports::database_provider::ContainerProvider;
        let definition = gfs_db_providers::elasticsearch::ElasticsearchProvider::new().definition();
        let declared = definition.profile.readiness_command.clone().unwrap();

        let pod = provider_pod(mirrored(definition));

        let probe = pod.containers[0].readiness_probe.clone().unwrap();
        assert_eq!(
            probe.exec.unwrap().command.unwrap(),
            vec!["sh".to_string(), "-c".to_string(), declared]
        );
        assert!(probe.tcp_socket.is_none());
    }

    #[test]
    fn the_mongodb_pod_is_ready_once_its_port_accepts_connections() {
        use gfs_domain::ports::database_provider::ContainerProvider;
        let definition = gfs_db_providers::mongodb::MongodbProvider::new().definition();

        let pod = provider_pod(mirrored(definition));

        let probe = pod.containers[0].readiness_probe.clone().unwrap();
        assert!(probe.exec.is_none());
        assert!(probe.tcp_socket.is_some());
    }

    #[test]
    fn the_instance_name_takes_the_prefix_the_provider_declares() {
        use gfs_domain::ports::database_provider::ContainerProvider;
        let mongodb = gfs_db_providers::mongodb::MongodbProvider::new().definition();
        let elasticsearch =
            gfs_db_providers::elasticsearch::ElasticsearchProvider::new().definition();

        assert!(instance_name_from_definition(&mirrored(mongodb)).starts_with("gfs-mongodb-"));
        assert!(
            instance_name_from_definition(&mirrored(elasticsearch))
                .starts_with("gfs-elasticsearch-")
        );
    }

    #[test]
    fn without_a_tls_secret_the_pod_mounts_no_certificate() {
        let pod = pod_spec_with_tls("guepard/gfs-postgres:17", None);
        assert!(tls_mount_of(&pod.containers[0]).is_none());
        assert!(
            pod.volumes
                .unwrap_or_default()
                .iter()
                .all(|v| v.name != TLS_VOLUME)
        );
    }

    #[test]
    fn mysql_serves_the_mounted_pair_through_a_copy_its_own_user_can_read() {
        let pod = pod_spec_with_tls("mysql:8.0", Some("db-tls"));
        let server = &pod.containers[0];

        assert!(
            tls_mount_of(server).is_none(),
            "the server must not see the root-owned secret"
        );
        let args = server.args.clone().unwrap_or_default();
        assert!(args.contains(&"--ssl-cert=/var/lib/gfs-tls/server.crt".to_string()));
        assert!(args.contains(&"--ssl-key=/var/lib/gfs-tls/server.key".to_string()));
        let copy = server
            .volume_mounts
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|m| m.mount_path == "/var/lib/gfs-tls")
            .expect("copy mount");
        assert_ne!(
            copy.read_only,
            Some(true),
            "renewal writes the new pair here"
        );

        let inits = pod.init_containers.unwrap_or_default();
        let init = inits
            .iter()
            .find(|c| c.name == "gfs-copy-tls")
            .expect("copy init container");
        assert_eq!(
            tls_mount_of(init).map(|m| m.mount_path.as_str()),
            Some("/etc/gfs-tls")
        );
        let script = init.command.clone().unwrap_or_default().join(" ");
        assert!(script.contains("chown mysql:mysql"), "{script}");
        assert!(
            script.contains("/var/lib/gfs-tls/server.crt")
                && script.contains("/var/lib/gfs-tls/server.key"),
            "{script}"
        );
    }

    #[test]
    fn mysql_keeps_its_own_certificate_without_a_tls_secret() {
        let pod = pod_spec_with_tls("mysql:8.0", None);

        assert!(pod.init_containers.unwrap_or_default().is_empty());
        let args = pod.containers[0].args.clone().unwrap_or_default();
        assert!(!args.iter().any(|a| a.starts_with("--ssl-")), "{args:?}");
    }

    #[test]
    fn an_engine_outside_postgres_and_mysql_ignores_the_tls_secret() {
        let pod = pod_spec_with_tls("mongo:7", Some("db-tls"));
        assert!(tls_mount_of(&pod.containers[0]).is_none());
        assert!(pod.init_containers.unwrap_or_default().is_empty());
    }

    fn container_of(def: &ComputeDefinition) -> Container {
        KubernetesCompute::statefulset_manifest_in("gfs", "gfs-pg-1", def, None)
            .spec
            .unwrap()
            .template
            .spec
            .unwrap()
            .containers
            .remove(0)
    }

    #[test]
    fn memory_is_requested_and_limited_but_cpu_is_only_requested() {
        // A CPU ceiling would put a hard quota on latency-sensitive
        // query work; the goal is to leave the weakest QoS class, not to throttle.
        let def = definition_with_resources(Some(ComputeResources {
            cpu_millicores: 625,
            memory_mb: 1024,
        }));

        let resources = container_of(&def).resources.expect("no resource block");
        let requests = resources.requests.unwrap();
        let limits = resources.limits.unwrap();

        assert_eq!(requests.get("cpu").unwrap().0, "625m");
        assert_eq!(requests.get("memory").unwrap().0, "1024Mi");
        assert_eq!(limits.get("memory").unwrap().0, "1024Mi");
        assert!(
            !limits.contains_key("cpu"),
            "CPU must have no ceiling, found {:?}",
            limits.get("cpu")
        );
    }

    #[test]
    fn memory_is_emitted_as_mebibytes_not_megabytes() {
        // `Mi` vs `M` is a ~4.9% shortfall on every limit, and silent.
        let def = definition_with_resources(Some(ComputeResources {
            cpu_millicores: 500,
            memory_mb: 2048,
        }));

        let limits = container_of(&def).resources.unwrap().limits.unwrap();

        assert_eq!(limits.get("memory").unwrap().0, "2048Mi");
    }

    #[test]
    fn no_declaration_means_no_resource_block() {
        // A database deployed before any of this must behave exactly as before.
        assert!(
            container_of(&definition_with_resources(None))
                .resources
                .is_none()
        );
    }

    #[test]
    fn a_start_that_declares_resources_puts_them_on_the_db_container() {
        let patch = start_patch(Some(ComputeResources {
            cpu_millicores: 285,
            memory_mb: 1024,
        }));

        assert_eq!(patch["spec"]["replicas"], 1);
        let containers = patch["spec"]["template"]["spec"]["containers"]
            .as_array()
            .expect("no container entry");
        assert_eq!(containers.len(), 1);
        // The name is the strategic-merge key: any other name adds a container.
        assert_eq!(containers[0]["name"], DB_CONTAINER_NAME);
        let resources = &containers[0]["resources"];
        assert_eq!(resources["requests"]["cpu"], "285m");
        assert_eq!(resources["requests"]["memory"], "1024Mi");
        assert_eq!(resources["limits"]["memory"], "1024Mi");
        assert!(resources["limits"].get("cpu").is_none());
    }

    #[test]
    fn a_start_without_resources_only_scales_up() {
        // Every start before this change sent exactly this, and must still.
        assert_eq!(start_patch(None), json!({ "spec": { "replicas": 1 } }));
        assert_eq!(
            start_patch(Some(ComputeResources {
                cpu_millicores: 0,
                memory_mb: 1024,
            })),
            json!({ "spec": { "replicas": 1 } })
        );
    }

    #[test]
    fn a_zero_is_treated_as_no_declaration_rather_than_a_zero_request() {
        // `ComputeResources::try_new` refuses a zero but serde bypasses it, so a
        // zero can reach here off the wire. Emitting `0m` would be worse than
        // emitting nothing: it asks the scheduler to reserve nothing while
        // looking like enforcement.
        for resources in [
            ComputeResources {
                cpu_millicores: 0,
                memory_mb: 1024,
            },
            ComputeResources {
                cpu_millicores: 625,
                memory_mb: 0,
            },
        ] {
            assert!(
                container_of(&definition_with_resources(Some(resources)))
                    .resources
                    .is_none(),
                "{resources:?} should be treated as absent"
            );
        }
    }

    #[test]
    fn two_classes_produce_different_limits() {
        // The defect this guards against: every size producing a
        // byte-identical container.
        let small = container_of(&definition_with_resources(Some(ComputeResources {
            cpu_millicores: 625,
            memory_mb: 1024,
        })));
        let large = container_of(&definition_with_resources(Some(ComputeResources {
            cpu_millicores: 2500,
            memory_mb: 4096,
        })));

        assert_ne!(small.resources, large.resources);
    }

    fn manifest_with_labels(pairs: &[(&str, &str)]) -> StatefulSet {
        let def = ComputeDefinition {
            labels: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..definition_with_image("postgres:17")
        };
        KubernetesCompute::statefulset_manifest_in("gfs", "gfs-pg-1", &def, None)
    }

    #[test]
    fn an_internal_instance_publishes_no_node_port_and_no_host_port() {
        // SAFETY: read synchronously below, in a single-threaded test.
        unsafe { std::env::set_var("GFS_K8S_EXPOSE_NODEPORT", "1") };
        let ports = vec![PortMapping {
            compute_port: 5432,
            host_port: Some(31234),
        }];
        let published = ComputeDefinition {
            ports: ports.clone(),
            ..definition_with_image("postgres:17")
        };
        let internal = ComputeDefinition {
            labels: [(EXPOSURE_LABEL.to_string(), INTERNAL_EXPOSURE.to_string())].into(),
            ..published.clone()
        };
        let published_port = container_of(&published).ports.unwrap()[0].host_port;
        let internal_port = container_of(&internal).ports.unwrap()[0].host_port;
        let (published_is, internal_is) = (is_published(&published), is_published(&internal));
        unsafe { std::env::remove_var("GFS_K8S_EXPOSE_NODEPORT") };

        assert_eq!(published_port, Some(31234));
        assert_eq!(internal_port, None, "an internal pod binds no host port");
        assert!(published_is && !internal_is);
        assert_eq!(service_type_for(internal_is), "ClusterIP");
        assert!(
            service_ports_for(&ports, internal_is)
                .iter()
                .all(|port| port.node_port.is_none()),
            "an internal service pins no NodePort"
        );
    }

    #[test]
    fn definition_labels_reach_the_object_and_the_pod_template() {
        // The adapter read `def.labels` nowhere, so the discovery
        // labels `gfs init` sets never reached a pod on any path.
        let manifest = manifest_with_labels(&[("gfs.role", "source"), ("gfs.managed", "true")]);

        let object = manifest.metadata.labels.clone().unwrap();
        let template = manifest
            .spec
            .as_ref()
            .unwrap()
            .template
            .metadata
            .as_ref()
            .unwrap()
            .labels
            .clone()
            .unwrap();

        for labels in [&object, &template] {
            assert_eq!(labels.get("gfs.role").map(String::as_str), Some("source"));
            assert_eq!(labels.get("gfs.managed").map(String::as_str), Some("true"));
        }
    }

    #[test]
    fn the_selector_never_widens() {
        // `spec.selector` is immutable after creation. Widening it would orphan
        // every StatefulSet that already exists from its own pods.
        let manifest = manifest_with_labels(&[("gfs.role", "source")]);

        let selector = manifest
            .spec
            .unwrap()
            .selector
            .match_labels
            .expect("no selector");

        assert_eq!(selector, labels_for("gfs-pg-1"));
        assert!(!selector.contains_key("gfs.role"));
    }

    #[test]
    fn an_instance_is_found_by_the_repository_it_was_provisioned_for() {
        let named = |name: &str, repo: Option<&str>| {
            let mut set = match repo {
                Some(repo) => manifest_with_labels(&[("gfs.repo", repo), ("gfs.role", "source")]),
                None => manifest_with_labels(&[("gfs.role", "source")]),
            };
            set.metadata.name = Some(name.to_string());
            set
        };
        let sets = vec![
            named("gfs-pg-1", Some("/var/lib/guepard/repositories/o/p/db-a")),
            named("gfs-pg-2", Some("/var/lib/guepard/repositories/o/p/db-b")),
            named("gfs-pg-3", None),
            named("gfs-pg-4", Some("/var/lib/guepard/repositories/o/p/db-a")),
        ];

        let found = instances_provisioned_for(sets, "/var/lib/guepard/repositories/o/p/db-a");

        assert_eq!(
            found,
            vec![InstanceId("gfs-pg-1".into()), InstanceId("gfs-pg-4".into())]
        );
    }

    #[test]
    fn a_value_kubernetes_would_reject_becomes_an_annotation() {
        // `gfs.repo` holds a filesystem path. One invalid label value makes the
        // API server reject the whole manifest, so this is what stands between
        // the label work and every provision on this adapter failing.
        let manifest = manifest_with_labels(&[
            ("gfs.repo", "/Users/someone/work/repo"),
            ("gfs.role", "source"),
        ]);

        let labels = manifest.metadata.labels.clone().unwrap();
        let annotations = manifest.metadata.annotations.clone().unwrap();

        assert!(!labels.contains_key("gfs.repo"), "path leaked into a label");
        assert_eq!(
            annotations.get("gfs.repo").map(String::as_str),
            Some("/Users/someone/work/repo")
        );
        assert_eq!(labels.get("gfs.role").map(String::as_str), Some("source"));
    }

    #[test]
    fn the_adapters_own_labels_win_a_collision() {
        // They are what the selector matches; a definition must not be able to
        // point the selector at nothing.
        let manifest = manifest_with_labels(&[(INSTANCE_LABEL_KEY, "not-this-instance")]);

        let labels = manifest.metadata.labels.unwrap();

        assert_eq!(
            labels.get(INSTANCE_LABEL_KEY).map(String::as_str),
            Some("gfs-pg-1")
        );
    }

    #[test]
    fn an_unusable_key_is_dropped_rather_than_breaking_the_manifest() {
        // Annotation keys obey the same syntax as label keys, so there is
        // nowhere valid to put it.
        let manifest = manifest_with_labels(&[("not a valid key", "x"), ("gfs.role", "source")]);

        let labels = manifest.metadata.labels.clone().unwrap();
        let annotations = manifest.metadata.annotations.clone().unwrap_or_default();

        assert!(!labels.contains_key("not a valid key"));
        assert!(!annotations.contains_key("not a valid key"));
        assert_eq!(labels.get("gfs.role").map(String::as_str), Some("source"));
    }

    #[test]
    fn no_definition_labels_means_no_annotations_block() {
        let manifest = manifest_with_labels(&[]);
        assert!(manifest.metadata.annotations.is_none());
    }

    #[test]
    fn labels_for_sets_app_and_instance_labels() {
        let labels = labels_for("gfs-pg-42");
        assert_eq!(
            labels.get("app.kubernetes.io/name").map(String::as_str),
            Some("gfs")
        );
        assert_eq!(
            labels.get("gfs.guepard.run/instance").map(String::as_str),
            Some("gfs-pg-42")
        );
        assert_eq!(labels.len(), 2);
    }

    /// Build a `Failure` exec status, optionally carrying an `ExitCode` cause.
    fn failure_status(
        exit_code_cause: Option<&str>,
    ) -> k8s_openapi::apimachinery::pkg::apis::meta::v1::Status {
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Status, StatusCause, StatusDetails};
        Status {
            status: Some("Failure".to_string()),
            details: exit_code_cause.map(|code| StatusDetails {
                causes: Some(vec![StatusCause {
                    reason: Some("ExitCode".to_string()),
                    message: Some(code.to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn exec_exit_code_success_is_zero() {
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::Status;
        let ok = Status {
            status: Some("Success".to_string()),
            ..Default::default()
        };
        assert_eq!(exit_code_from_exec_status(Some(ok)).unwrap(), 0);
    }

    #[test]
    fn exec_exit_code_reads_failure_exitcode_cause() {
        // A failed SQL statement must surface its real non-zero code, not a
        // hardcoded 0 that would make `gfs query` look like an empty success.
        assert_eq!(
            exit_code_from_exec_status(Some(failure_status(Some("2")))).unwrap(),
            2
        );
        assert_eq!(
            exit_code_from_exec_status(Some(failure_status(Some("137")))).unwrap(),
            137
        );
    }

    #[test]
    fn exec_exit_code_failure_without_cause_defaults_nonzero() {
        // A Failure with no ExitCode cause is still a failure → conservative 1.
        assert_eq!(
            exit_code_from_exec_status(Some(failure_status(None))).unwrap(),
            1
        );
    }

    #[test]
    fn a_command_whose_exit_status_never_arrived_is_an_error() {
        assert!(exit_code_from_exec_status(None).is_err());
    }

    #[test]
    fn instance_status_none_pod_is_unknown() {
        let id = InstanceId("gfs-pg-1".to_string());
        assert!(matches!(
            KubernetesCompute::instance_status_from_pod(&id, None).state,
            InstanceState::Unknown
        ));
    }

    #[test]
    fn instance_status_maps_pod_phase_to_state() {
        let id = InstanceId("gfs-pg-1".to_string());
        let case = |phase: Option<&str>, ready: Option<bool>| {
            KubernetesCompute::instance_status_from_pod(
                &id,
                Some(pod_with_phase_ready(phase, ready)),
            )
            .state
        };
        // Only a Running pod whose Ready condition is True is Running.
        assert!(matches!(
            case(Some("Running"), Some(true)),
            InstanceState::Running
        ));
        assert!(matches!(
            case(Some("Pending"), None),
            InstanceState::Starting
        ));
        assert!(matches!(
            case(Some("Succeeded"), None),
            InstanceState::Stopped
        ));
        assert!(matches!(case(Some("Failed"), None), InstanceState::Failed));
        // An unrecognized phase, and a missing phase, both map to Unknown.
        assert!(matches!(case(Some("Weird"), None), InstanceState::Unknown));
        assert!(matches!(case(None, None), InstanceState::Unknown));
    }

    #[test]
    fn instance_status_running_but_not_ready_is_starting() {
        // Phase Running but the engine is not yet (or no longer) accepting
        // connections — initdb/recovery, or a crash-loop that keeps phase=Running
        // under restartPolicy Always. It must read as Starting, never Running,
        // and never as an error.
        let id = InstanceId("gfs-pg-1".to_string());
        let readied = |ready: Option<bool>| {
            KubernetesCompute::instance_status_from_pod(
                &id,
                Some(pod_with_phase_ready(Some("Running"), ready)),
            )
            .state
        };
        assert!(matches!(readied(Some(false)), InstanceState::Starting));
        // No Ready condition reported yet (early in startup) is also not-ready.
        assert!(matches!(readied(None), InstanceState::Starting));
    }

    #[test]
    fn instance_status_crashloop_is_failed() {
        // A container stuck in CrashLoopBackOff keeps phase=Running under
        // restartPolicy Always; it must surface as Failed, not a perpetual
        // Starting, so a broken deploy is detectable.
        let id = InstanceId("gfs-pg-1".to_string());
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "db",
                    "ready": false,
                    "restartCount": 7,
                    "image": "postgres",
                    "imageID": "",
                    "state": { "waiting": { "reason": "CrashLoopBackOff" } }
                }]
            }
        }))
        .expect("valid pod json");
        assert!(matches!(
            KubernetesCompute::instance_status_from_pod(&id, Some(pod)).state,
            InstanceState::Failed
        ));
    }

    #[test]
    fn instance_status_bad_image_is_failed() {
        // An unpullable/misconfigured engine container never runs — it must be
        // Failed, not a perpetual Starting.
        let id = InstanceId("gfs-pg-1".to_string());
        for reason in [
            "ImagePullBackOff",
            "ErrImagePull",
            "InvalidImageName",
            "CreateContainerConfigError",
        ] {
            let pod: Pod = serde_json::from_value(serde_json::json!({
                "status": {
                    "phase": "Pending",
                    "containerStatuses": [{
                        "name": "db", "ready": false, "restartCount": 0,
                        "image": "postgres", "imageID": "",
                        "state": { "waiting": { "reason": reason } }
                    }]
                }
            }))
            .expect("valid pod json");
            assert!(
                matches!(
                    KubernetesCompute::instance_status_from_pod(&id, Some(pod)).state,
                    InstanceState::Failed
                ),
                "reason {reason} should map to Failed"
            );
        }
    }

    #[test]
    fn instance_status_bad_image_on_init_container_is_failed() {
        // The realistic Postgres shape: the image tag is bad, so the shared-image
        // `gfs-seal-hba` INIT container is ImagePullBackOff while the `db`
        // container merely sits in PodInitializing. The pod can never serve, so it
        // must be Failed, not a perpetual Starting.
        let id = InstanceId("gfs-pg-1".to_string());
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Pending",
                "initContainerStatuses": [{
                    "name": "gfs-seal-hba", "ready": false, "restartCount": 0,
                    "image": "gfs-postgres:bad", "imageID": "",
                    "state": { "waiting": { "reason": "ImagePullBackOff" } }
                }],
                "containerStatuses": [{
                    "name": "db", "ready": false, "restartCount": 0,
                    "image": "gfs-postgres:bad", "imageID": "",
                    "state": { "waiting": { "reason": "PodInitializing" } }
                }]
            }
        }))
        .expect("valid pod json");
        assert!(matches!(
            KubernetesCompute::instance_status_from_pod(&id, Some(pod)).state,
            InstanceState::Failed
        ));
    }

    #[test]
    fn instance_status_crashing_sidecar_does_not_condemn_db() {
        // A crashing NON-db container (e.g. a future metrics sidecar) must never
        // make a live engine read Failed — a false condemnation of a live database.
        let id = InstanceId("gfs-pg-1".to_string());
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "status": {
                "phase": "Running",
                "conditions": [{ "type": "Ready", "status": "True" }],
                "containerStatuses": [
                    { "name": "db", "ready": true, "restartCount": 0,
                      "image": "postgres", "imageID": "",
                      "state": { "running": { "startedAt": "2020-01-01T00:00:00Z" } } },
                    { "name": "metrics", "ready": false, "restartCount": 9,
                      "image": "exporter", "imageID": "",
                      "state": { "waiting": { "reason": "CrashLoopBackOff" } } }
                ]
            }
        }))
        .expect("valid pod json");
        // db is ready and the pod Ready condition is True → Running, NOT Failed.
        assert!(matches!(
            KubernetesCompute::instance_status_from_pod(&id, Some(pod)).state,
            InstanceState::Running
        ));
    }

    #[test]
    fn instance_status_deleting_pod_is_stopping() {
        // A terminating pod (deletion_timestamp set) surfaces as Stopping even
        // though its phase is still Running, so auto-resume re-scales it instead
        // of mistaking it for a live instance. Built from JSON to avoid coupling
        // to the meta/v1 `Time` inner representation.
        let id = InstanceId("gfs-pg-1".to_string());
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "deletionTimestamp": "2020-01-01T00:00:00Z" },
            "status": { "phase": "Running" }
        }))
        .expect("valid pod json");
        assert!(matches!(
            KubernetesCompute::instance_status_from_pod(&id, Some(pod)).state,
            InstanceState::Stopping
        ));
    }
}

/// `runtime_exists` against a stand-in API server: a plain-HTTP listener that
/// answers the one StatefulSet read, so the real `kube` client, its request path
/// and its 404 handling are exercised without a cluster.
#[cfg(test)]
mod runtime_exists_tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const STATEFULSET_PATH: &str = "/apis/apps/v1/namespaces/gfs/statefulsets/db-1";

    /// A StatefulSet as a pause leaves it: kept, scaled to zero.
    const SCALED_TO_ZERO: &str = r#"{"apiVersion":"apps/v1","kind":"StatefulSet",
        "metadata":{"name":"db-1","namespace":"gfs","uid":"u-1","generation":4},
        "spec":{"replicas":0,"serviceName":"db-1-svc","selector":{},"template":{}}}"#;

    fn status(code: u16, reason: &str) -> String {
        format!(
            r#"{{"kind":"Status","apiVersion":"v1","status":"Failure","message":"{reason}","reason":"{reason}","code":{code}}}"#
        )
    }

    /// Serves `(code, body)` to every request and records each request line.
    async fn compute_answering(
        code: u16,
        body: String,
    ) -> (KubernetesCompute, Arc<Mutex<Vec<String>>>) {
        compute_routing(vec![("/", code, body)]).await
    }

    /// Serves the first route whose path prefix the request path starts with.
    async fn compute_routing(
        routes: Vec<(&'static str, u16, String)>,
    ) -> (KubernetesCompute, Arc<Mutex<Vec<String>>>) {
        // A workspace build enables both rustls backends, and rustls then refuses
        // to pick one; the CLI's main installs aws-lc-rs for the same reason.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).await.unwrap_or(0) == 1
                {
                    head.push(byte[0]);
                }
                let head_text = String::from_utf8_lossy(&head).to_string();
                // Drain the body (a DELETE carries one) before answering: closing a
                // socket with unread input sends a reset, and Windows then discards
                // the response the client has not read yet.
                let body_len = head_text
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                let mut body_in = vec![0u8; body_len];
                let _ = socket.read_exact(&mut body_in).await;
                let request_line = head_text.lines().next().unwrap_or("").to_string();
                let path = request_line.split(' ').nth(1).unwrap_or("").to_string();
                seen.lock().unwrap().push(request_line);
                let (code, body) = routes
                    .iter()
                    .find(|(prefix, _, _)| path.starts_with(prefix))
                    .map(|(_, code, body)| (*code, body.clone()))
                    .unwrap_or((404, String::new()));
                let response = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        let config = kube::Config::new(format!("http://{address}").parse().unwrap());
        let compute = KubernetesCompute {
            client: Client::try_from(config).unwrap(),
            namespace: DEFAULT_NAMESPACE.to_string(),
        };
        (compute, requests)
    }

    fn instance() -> InstanceId {
        InstanceId("db-1".to_string())
    }

    /// The objects of `db-1` are already gone: a teardown has nothing left to
    /// do, and that is success.
    #[tokio::test]
    async fn a_teardown_of_objects_already_gone_succeeds() {
        let (compute, requests) = compute_answering(404, status(404, "NotFound")).await;

        compute
            .teardown_instance_keep_snapshots(&instance(), &[])
            .await
            .unwrap();
        let requests = requests.lock().unwrap();
        assert!(
            requests.len() == 7 && requests[4..].iter().all(|r| r.starts_with("DELETE ")),
            "expected the statefulset, service and pvc deletes: {requests:?}"
        );
    }

    /// A cluster that refuses the delete has removed nothing; calling that done
    /// let a destroy drop the record of a database that was still running.
    #[tokio::test]
    async fn a_teardown_the_cluster_refuses_is_an_error() {
        let (compute, requests) = compute_answering(403, status(403, "Forbidden")).await;

        let err = compute
            .teardown_instance_keep_snapshots(&instance(), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("statefulset 'db-1'"), "{err}");
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "went on after a refused delete"
        );
    }

    #[tokio::test]
    async fn a_volume_gfs_did_not_create_is_never_removed_when_no_statefulset_is_left() {
        let foreign = r#"{"apiVersion":"v1","kind":"PersistentVolumeClaim",
            "metadata":{"name":"db-1-data","namespace":"gfs"}}"#;
        let (compute, requests) = compute_routing(vec![
            (
                "/api/v1/namespaces/gfs/persistentvolumeclaims/",
                200,
                foreign.to_string(),
            ),
            ("/", 404, status(404, "NotFound")),
        ])
        .await;

        let err = compute.remove_instance(&instance()).await.unwrap_err();

        assert!(err.to_string().contains("pvc 'db-1-data'"), "{err}");
        let requests = requests.lock().unwrap();
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn the_repository_of_an_instance_is_read_from_its_statefulset() {
        let marked = SCALED_TO_ZERO.replace(
            r#""name":"db-1","#,
            r#""name":"db-1","annotations":{"gfs.repo":"/r/shop"},"#,
        );
        let (compute, _) = compute_answering(200, marked).await;

        assert_eq!(
            compute.repos_using_instance(&instance()).await.unwrap(),
            [PathBuf::from("/r/shop")]
        );
    }

    #[tokio::test]
    async fn a_checkout_never_deletes_the_volume_of_another_running_instance() {
        let other = SCALED_TO_ZERO.replace("db-1", "db-2");
        let (compute, requests) = compute_routing(vec![
            ("/apis/apps/v1/namespaces/gfs/statefulsets/db-2", 200, other),
            ("/", 404, status(404, "NotFound")),
        ])
        .await;

        let err = compute
            .teardown_instance_for_restore(&instance(), &["db-2-data".to_string()])
            .await
            .unwrap_err();

        assert!(err.to_string().contains("db-2"), "{err}");
        let requests = requests.lock().unwrap();
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_statefulset_gfs_did_not_create_is_never_stopped() {
        let (compute, requests) = compute_answering(200, SCALED_TO_ZERO.to_string()).await;

        assert!(compute.stop(&instance()).await.is_err());
        let requests = requests.lock().unwrap();
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_statefulset_gfs_did_not_create_is_never_removed() {
        let (compute, requests) = compute_answering(200, SCALED_TO_ZERO.to_string()).await;

        let err = compute
            .teardown_instance_keep_snapshots(&instance(), &[])
            .await
            .unwrap_err();

        assert!(err.to_string().contains("not created by gfs"), "{err}");
        let requests = requests.lock().unwrap();
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:?}"
        );
    }

    /// The Service delete is checked too: a refused one is not a removal.
    #[tokio::test]
    async fn a_teardown_whose_service_delete_is_refused_is_an_error() {
        let ok = r#"{"kind":"Status","apiVersion":"v1","status":"Success"}"#.to_string();
        let (compute, _) = compute_routing(vec![
            (
                "/api/v1/namespaces/gfs/services/",
                403,
                status(403, "Forbidden"),
            ),
            ("/", 404, status(404, "NotFound")),
            ("/", 200, ok),
        ])
        .await;

        let err = compute
            .teardown_instance_keep_snapshots(&instance(), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("service 'db-1"), "{err}");
    }

    /// The same for a cluster that cannot be reached at all.
    #[tokio::test]
    async fn a_teardown_against_an_unreachable_cluster_is_an_error() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        let config = kube::Config::new(format!("http://{address}").parse().unwrap());
        let compute = KubernetesCompute {
            client: Client::try_from(config).unwrap(),
            namespace: DEFAULT_NAMESPACE.to_string(),
        };

        assert!(
            compute
                .teardown_instance_keep_snapshots(&instance(), &[])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_statefulset_scaled_to_zero_still_exists() {
        let (compute, requests) = compute_answering(200, SCALED_TO_ZERO.to_string()).await;

        assert!(compute.runtime_exists(&instance()).await.unwrap());
        let requests = requests.lock().unwrap();
        assert!(
            requests[0].starts_with(&format!("GET {STATEFULSET_PATH}")),
            "read the wrong object: {requests:?}"
        );
    }

    const PODS_PATH: &str = "/api/v1/namespaces/gfs/pods";

    /// An exec into an instance whose StatefulSet is gone fails at once: no pod
    /// is coming, so it must not wait out the readiness deadline (120 s) for one.
    #[tokio::test]
    async fn an_exec_into_an_instance_whose_statefulset_is_gone_fails_at_once() {
        let (compute, requests) = compute_routing(vec![
            (STATEFULSET_PATH, 404, status(404, "NotFound")),
            (PODS_PATH, 200, NO_PODS.to_string()),
        ])
        .await;

        let began = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            compute.exec(&instance(), "true", None),
        )
        .await
        .expect("the exec returns instead of waiting for a pod");
        assert!(began.elapsed() < std::time::Duration::from_secs(5));
        assert!(
            matches!(&result, Err(ComputeError::NotAvailable(m)) if m.contains("no StatefulSet")),
            "{result:?}"
        );
        let requests = requests.lock().unwrap();
        assert!(
            !requests.iter().any(|r| r.contains("/pods")),
            "watched for pods: {requests:?}"
        );
    }

    /// The same for a stopped instance (StatefulSet kept, scaled to zero).
    #[tokio::test]
    async fn an_exec_into_a_stopped_instance_fails_at_once() {
        let (compute, requests) = compute_routing(vec![
            (STATEFULSET_PATH, 200, SCALED_TO_ZERO.to_string()),
            (PODS_PATH, 200, NO_PODS.to_string()),
        ])
        .await;

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            compute.exec(&instance(), "true", None),
        )
        .await
        .expect("the exec returns instead of waiting for a pod");
        assert!(
            matches!(&result, Err(ComputeError::NotAvailable(m)) if m.contains("scaled to zero")),
            "{result:?}"
        );
        assert!(!requests.lock().unwrap().iter().any(|r| r.contains("/pods")));
    }
    const NO_PODS: &str = r#"{"apiVersion":"v1","kind":"PodList","metadata":{},"items":[]}"#;

    /// A paused database (StatefulSet kept, scaled to zero, no pod) reads Stopped.
    #[tokio::test]
    async fn a_database_scaled_to_zero_reads_stopped() {
        let (compute, _) = compute_routing(vec![
            (PODS_PATH, 200, NO_PODS.to_string()),
            (STATEFULSET_PATH, 200, SCALED_TO_ZERO.to_string()),
        ])
        .await;

        let state = compute.status(&instance()).await.unwrap().state;
        assert_eq!(state, InstanceState::Stopped);
    }

    /// No pod and no StatefulSet is not a pause: it stays Unknown.
    #[tokio::test]
    async fn no_pod_and_no_statefulset_reads_unknown() {
        let (compute, _) = compute_routing(vec![
            (PODS_PATH, 200, NO_PODS.to_string()),
            (STATEFULSET_PATH, 404, status(404, "NotFound")),
        ])
        .await;

        let state = compute.status(&instance()).await.unwrap().state;
        assert_eq!(state, InstanceState::Unknown);
    }

    #[tokio::test]
    async fn the_epoch_is_the_statefulsets_uid_and_generation() {
        let (compute, _) = compute_answering(200, SCALED_TO_ZERO.to_string()).await;
        let epoch = compute.instance_epoch(&instance()).await.unwrap();
        assert_eq!(epoch.as_deref(), Some("u-1:4"));
    }

    #[tokio::test]
    async fn a_missing_statefulset_has_no_epoch() {
        let (compute, _) = compute_answering(404, status(404, "NotFound")).await;
        assert_eq!(compute.instance_epoch(&instance()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_missing_statefulset_does_not_exist() {
        let (compute, _) = compute_answering(404, status(404, "NotFound")).await;

        assert!(!compute.runtime_exists(&instance()).await.unwrap());
    }

    /// A refused read answers neither way: it must not be taken for "absent".
    #[tokio::test]
    async fn a_failed_read_is_an_error_not_an_absence() {
        let (compute, _) = compute_answering(403, status(403, "Forbidden")).await;

        let error = compute.runtime_exists(&instance()).await.unwrap_err();
        assert!(
            matches!(error, ComputeError::Internal(ref message) if message.contains("statefulset get failed")),
            "unexpected error: {error:?}"
        );
    }
}
