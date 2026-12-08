//! Kubernetes (k3s) storage adapter for the [`StoragePort`] port.
//!
//! Interprets:
//! - `VolumeId.0` as a **PVC name** in the configured namespace
//! - `SnapshotId.0` as a **VolumeSnapshot name** in the configured namespace
//!
//! Requires the VolumeSnapshot CRDs and a compatible CSI driver.

use std::collections::BTreeMap;
use std::path::Path;

use async_trait::async_trait;
use chrono::Utc;
use gfs_domain::ports::storage::{
    CloneOptions, MountStatus, Quota, Result, Snapshot, SnapshotId, SnapshotOptions, StorageError,
    StoragePort, VolumeId, VolumeStatus,
};
use k8s_openapi::api::core::v1::{
    Node, PersistentVolume, PersistentVolumeClaim, PersistentVolumeClaimSpec,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Client;
use kube::api::{Api, DeleteParams, DynamicObject, ListParams, Patch, PatchParams};
use kube::core::{ApiResource, GroupVersionKind};
use serde_json::json;

use gfs_domain::model::fsck::SnapshotFacts;
use std::time::SystemTime;

mod openebs_zfs;
pub use openebs_zfs::{ReclaimReport, Verdict, VolumeAssessment};

const DEFAULT_NAMESPACE: &str = "gfs";
const DEFAULT_PVC_SIZE_GI: &str = "1";

/// VolumeSnapshotClass to use. When `GFS_K8S_SNAPSHOT_CLASS` is unset the field
/// is omitted so the cluster's default VolumeSnapshotClass applies — works with
/// any CSI snapshot driver, not just OpenEBS-ZFS.
fn k8s_snapshot_class() -> Option<String> {
    std::env::var("GFS_K8S_SNAPSHOT_CLASS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn k8s_storage_class() -> Option<String> {
    std::env::var("GFS_K8S_STORAGE_CLASS")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn k8s_pvc_size_gi() -> String {
    std::env::var("GFS_K8S_PVC_SIZE_GI")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_PVC_SIZE_GI.to_string())
}

fn now_suffix() -> String {
    format!("{}", Utc::now().timestamp_millis())
}

/// How long `set_quota` waits for a resize to reach the volume. On OpenEBS ZFS
/// the node-side step (which sets the dataset quota) landed ~58s after the
/// request on kind, since kubelet only expands on its volume sync.
const RESIZE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Bytes in a Kubernetes quantity such as `2Gi`, `1500M` or `2147483648`.
///
/// shortcut: whole numbers only (no `1.5Gi`, exponents or milli), which covers
/// every form the API server writes back for a byte count; widen it if a CSI
/// driver ever reports a fractional capacity.
pub fn parse_quantity_bytes(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim();
    let (digits, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    if unit.starts_with('.') {
        return Err(format!(
            "'{s}': use a whole number, e.g. 1536Mi rather than 1.5Gi"
        ));
    }
    if digits.is_empty() {
        return Err(format!(
            "'{s}' is not a size: expected a whole number with an optional unit, e.g. 2Gi"
        ));
    }
    let multiplier: u64 = match unit {
        "" => 1,
        "Ki" => 1 << 10,
        "Mi" => 1 << 20,
        "Gi" => 1 << 30,
        "Ti" => 1 << 40,
        "Pi" => 1 << 50,
        "k" => 1_000,
        "M" => 1_000_000,
        "G" => 1_000_000_000,
        "T" => 1_000_000_000_000,
        "P" => 1_000_000_000_000_000,
        _ => {
            return Err(format!(
                "'{s}': unknown unit '{unit}'; use Ki, Mi, Gi, Ti, Pi (powers of 1024), \
                 k, M, G, T, P (powers of 1000), or no unit for bytes"
            ));
        }
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or_else(|| format!("'{s}' is too large"))
}

/// The bytes in a PVC's `storage` entry of `requests` or `capacity`.
fn storage_bytes(
    map: Option<&BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>,
) -> Option<u64> {
    parse_quantity_bytes(&map?.get("storage")?.0).ok()
}

fn pvc_requested_bytes(pvc: &PersistentVolumeClaim) -> Option<u64> {
    storage_bytes(pvc.spec.as_ref()?.resources.as_ref()?.requests.as_ref())
}

fn pvc_capacity_bytes(pvc: &PersistentVolumeClaim) -> Option<u64> {
    storage_bytes(pvc.status.as_ref()?.capacity.as_ref())
}

/// Why a quota change from `current` to `wanted` bytes must be refused, if it must.
fn refuse_quota_change(name: &str, current: u64, wanted: u64, used: Option<u64>) -> Option<String> {
    (wanted < current).then(|| {
        let used = used.map_or_else(String::new, |u| format!(", {u} bytes in use"));
        format!(
            "shrinking '{name}' from {current} to {wanted} bytes{used}: \
             a PersistentVolumeClaim can only grow"
        )
    })
}

/// Annotation the scheduler writes on a claim once it has picked the node.
const SELECTED_NODE: &str = "volume.kubernetes.io/selected-node";

fn selected_node(pvc: &PersistentVolumeClaim) -> Option<String> {
    pvc.metadata
        .annotations
        .as_ref()?
        .get(SELECTED_NODE)
        .filter(|n| !n.is_empty())
        .cloned()
}

/// The `(label, value)` a PV's node affinity pins it to, when it names one value.
fn pv_node_term(pv: &PersistentVolume) -> Option<(String, String)> {
    let affinity = pv
        .spec
        .as_ref()?
        .node_affinity
        .as_ref()?
        .required
        .as_ref()?;
    let expr = affinity
        .node_selector_terms
        .first()?
        .match_expressions
        .as_ref()?
        .first()?;
    match (expr.operator.as_str(), expr.values.as_deref()) {
        ("In", Some([value])) => Some((expr.key.clone(), value.clone())),
        _ => None,
    }
}

/// The claim a snapshot restore creates.
///
/// With `node` set, the claim carries the scheduler's own selected-node
/// annotation, so it is provisioned at once on that node. That matters for a
/// volume grown after it was bound: its snapshot restores only at its own size
/// (OpenEBS ZFS refuses any other: "clone volume size is not matching"), and a
/// claim still waiting for a node is filtered against the node's free capacity,
/// which a thin ZFS clone barely uses but a grown volume's size can exceed. A
/// claim whose node is already chosen skips that filter.
fn restore_pvc_manifest(
    namespace: &str,
    target: &str,
    snapshot: &str,
    size: String,
    node: Option<&str>,
) -> PersistentVolumeClaim {
    PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(target.to_string()),
            namespace: Some(namespace.to_string()),
            labels: Some(BTreeMap::from([(
                "app.kubernetes.io/name".to_string(),
                "gfs".to_string(),
            )])),
            annotations: node.map(|n| BTreeMap::from([(SELECTED_NODE.to_string(), n.to_string())])),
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
            data_source: Some(k8s_openapi::api::core::v1::TypedLocalObjectReference {
                api_group: Some("snapshot.storage.k8s.io".to_string()),
                kind: "VolumeSnapshot".to_string(),
                name: snapshot.to_string(),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// One ZFS dataset's usage, as `zfs list -Hp` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZfsUsage {
    /// `used + available`: the effective capacity under the dataset's quota.
    size: u64,
    /// `used`: live data plus the space its snapshots hold.
    used: u64,
    /// `referenced`: the live data alone, what a `refquota` limits.
    referenced: u64,
    /// The dataset's `refquota`, else its `quota` (0 when neither is set).
    limit: u64,
}

impl ZfsUsage {
    /// `(used, free, limit)` as a quota reports them. Used is the live data
    /// (`referenced`), the database's own size. Free is ZFS `available`, the
    /// room actually left: what `quota` charges differs from live data (it adds
    /// snapshots, and a clone pays only for the blocks it changed), and a thin
    /// volume is also capped by the pool's free space.
    fn reading(&self) -> (u64, u64, u64) {
        (
            self.referenced,
            self.size.saturating_sub(self.used),
            self.limit,
        )
    }
}

/// Best-effort real disk usage for a ZFS-backed PV.
///
/// OpenEBS ZFS LocalPV provisions each PV as a dataset named `<pool>/<pv-name>`
/// on the **local** node, so usage is read by shelling `zfs` on the host this
/// adapter runs on. This assumes the single-node topology where the engine
/// daemon is co-located with the ZFS pool (it is); on any other layout the
/// dataset won't resolve and the caller falls back to `0` rather than erroring.
async fn zfs_dataset_usage(pv_name: &str) -> Option<ZfsUsage> {
    let output = tokio::process::Command::new("zfs")
        .args([
            "list",
            "-Hp",
            "-o",
            "name,used,available,quota,refquota,referenced",
        ])
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_zfs_usage(&String::from_utf8_lossy(&output.stdout), pv_name)
}

/// The usage of the dataset ending in `/<pv_name>` in `zfs list -Hp -o
/// name,used,available,quota,refquota,referenced` output.
fn parse_zfs_usage(listing: &str, pv_name: &str) -> Option<ZfsUsage> {
    let suffix = format!("/{pv_name}");
    for line in listing.lines() {
        let mut cols = line.split('\t');
        let Some(name) = cols.next() else { continue };
        if !name.ends_with(&suffix) {
            continue;
        }
        let Some(used) = cols.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let mut next = || cols.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let available = next();
        let (quota, refquota, referenced) = (next(), next(), next());
        return Some(ZfsUsage {
            size: used.saturating_add(available),
            used,
            referenced,
            limit: if refquota > 0 { refquota } else { quota },
        });
    }
    None
}

fn volume_snapshot_gvk() -> GroupVersionKind {
    GroupVersionKind::gvk("snapshot.storage.k8s.io", "v1", "VolumeSnapshot")
}

fn volume_snapshot_content_gvk() -> GroupVersionKind {
    GroupVersionKind::gvk("snapshot.storage.k8s.io", "v1", "VolumeSnapshotContent")
}

fn snapshot_hash_from_label(label: Option<&str>) -> Option<String> {
    // commit use case passes label as a destination path:
    //   .../.gfs/snapshots/<2>/<62>
    // Reconstruct the 64-char hash from the last two path segments.
    let label = label?;
    let parts: Vec<&str> = label.trim_end_matches('/').split('/').collect();
    if parts.len() < 2 {
        return None;
    }
    let h = format!("{}{}", parts[parts.len() - 2], parts[parts.len() - 1]);
    if h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(h.to_ascii_lowercase())
    } else {
        None
    }
}

/// The VolumeSnapshot a commit's snapshot hash is stored under.
///
/// Public so the restore side — `gfs-compute-kubernetes`'s checkout and the
/// CLI's pre-flight check — names the snapshot with the function that created
/// it. A checkout that confirmed one spelling and restored from another would
/// pass its own check and then destroy the live volume.
pub fn volumesnapshot_name_for_hash(hash: &str) -> String {
    // DNS label <= 63. Keep stable + deterministic.
    // Use first 32 chars to keep name short but collision-resistant.
    format!("gfs-snap-{}", &hash[..32.min(hash.len())])
}

#[derive(Clone)]
pub struct KubernetesStorage {
    client: Client,
    namespace: String,
}

impl KubernetesStorage {
    pub async fn new(namespace: Option<String>) -> std::result::Result<Self, StorageError> {
        let client = Client::try_default()
            .await
            .map_err(|e| StorageError::Internal(format!("kubernetes client unavailable: {e}")))?;
        Ok(Self {
            client,
            namespace: namespace.unwrap_or_else(|| DEFAULT_NAMESPACE.to_string()),
        })
    }

    fn api_pvcs(&self) -> Api<PersistentVolumeClaim> {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn api_volume_snapshots(&self) -> Api<DynamicObject> {
        let gvk = volume_snapshot_gvk();
        let ar = ApiResource::from_gvk(&gvk);
        Api::namespaced_with(self.client.clone(), &self.namespace, &ar)
    }

    /// VolumeSnapshotContents are cluster-scoped; used to read `snapshotHandle`.
    fn api_volume_snapshot_contents(&self) -> Api<DynamicObject> {
        let gvk = volume_snapshot_content_gvk();
        let ar = ApiResource::from_gvk(&gvk);
        Api::all_with(self.client.clone(), &ar)
    }

    /// Delete a PVC if it exists (best-effort; waits for removal).
    pub async fn delete_pvc(&self, name: &str) -> std::result::Result<(), StorageError> {
        let pvcs = self.api_pvcs();
        let name = name.trim();
        if name.is_empty() {
            return Ok(());
        }
        match pvcs.delete(name, &DeleteParams::default()).await {
            Ok(_) => {}
            Err(kube::Error::Api(err)) if err.code == 404 => return Ok(()),
            Err(e) => {
                return Err(StorageError::Internal(format!("delete pvc failed: {e}")));
            }
        }
        for _ in 0..120 {
            if pvcs.get(name).await.is_err() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        Err(StorageError::Internal(format!(
            "pvc '{name}' still exists after delete"
        )))
    }

    /// Every GFS snapshot hash the cluster currently holds a `VolumeSnapshot`
    /// for, taken from the `gfs.guepard.run/snapshot_hash` annotation this
    /// adapter writes when it creates one.
    ///
    /// Exists so an integrity check has something to compare against on this
    /// backend. On a filesystem backend a snapshot is a directory and can be
    /// walked; here it is an API object, so the only way to know whether a
    /// commit's snapshot still exists is to ask Kubernetes.
    ///
    /// Only snapshots that are `readyToUse` are returned. One that exists but
    /// is not ready cannot restore anything, so counting it as present would
    /// report a repository healthy when a checkout from it would fail.
    /// The snapshots **this repository owns**, with what is known about each.
    ///
    /// `owner_prefix` is the repository's own `.gfs/snapshots` directory, and it
    /// is the whole point of this signature. The namespace is shared by every
    /// deployment on the cluster, and this used to list all of it: fsck in one
    /// repository was handed 37 snapshots belonging to 14 others, found no local
    /// commit referencing them — of course not, they are not its snapshots —
    /// and reported another deployment's live branch tips as collectable, into
    /// a plan file. The owning path was on each object the whole time, in the
    /// `gfs.guepard.run/label` annotation written at creation, and simply unread.
    ///
    /// A snapshot that cannot be positively attributed to this repository is
    /// left out. That direction is deliberate: excluding one of ours costs a
    /// missed piece of garbage, while including one of theirs proposes deleting
    /// live data.
    pub async fn list_snapshot_facts(
        &self,
        owner_prefix: &str,
    ) -> std::result::Result<std::collections::HashMap<String, SnapshotFacts>, StorageError> {
        let api = self.api_volume_snapshots();
        let list = api
            .list(&ListParams::default())
            .await
            .map_err(|e| StorageError::Internal(format!("list volumesnapshots failed: {e}")))?;

        let mut out: std::collections::HashMap<String, SnapshotFacts> =
            std::collections::HashMap::new();
        let mut hash_by_content: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();

        for item in list {
            let annotations = item.metadata.annotations.as_ref();
            // Attribution first: everything below is about a snapshot we have
            // already established is ours.
            let owned = annotations
                .and_then(|a| a.get("gfs.guepard.run/label"))
                .map(|l| l.starts_with(owner_prefix))
                .unwrap_or(false);
            if !owned {
                continue;
            }
            let Some(hash) = annotations
                .and_then(|a| a.get("gfs.guepard.run/snapshot_hash"))
                .map(|h| h.trim().to_ascii_lowercase())
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
            else {
                continue;
            };

            let ready = item
                .data
                .get("status")
                .and_then(|s| s.get("readyToUse"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // The cluster's own record of when it was made, which is what the
            // grace window needs. A local file's timestamp says nothing here:
            // there is no local file.
            let created = item
                .metadata
                .creation_timestamp
                .as_ref()
                .map(|t| SystemTime::from(t.0));

            if ready
                && let Some(content) = item
                    .data
                    .get("status")
                    .and_then(|s| s.get("boundVolumeSnapshotContentName"))
                    .and_then(|v| v.as_str())
            {
                hash_by_content.insert(content.to_string(), hash.clone());
            }

            out.insert(
                hash,
                SnapshotFacts {
                    ready,
                    created,
                    bytes: None,
                },
            );
        }

        // hop 2: content name -> ZFS snapshot handle
        let contents = self.api_volume_snapshot_contents();
        let clist = contents
            .list(&ListParams::default())
            .await
            .map_err(|e| StorageError::Internal(format!("list vscontents failed: {e}")))?;
        let mut hash_by_handle: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for item in clist {
            let Some(name) = item.metadata.name.as_deref() else {
                continue;
            };
            let Some(hash) = hash_by_content.get(name) else {
                continue;
            };
            if let Some(handle) = item
                .data
                .get("status")
                .and_then(|s| s.get("snapshotHandle"))
                .and_then(|v| v.as_str())
            {
                hash_by_handle.insert(handle.to_string(), hash.clone());
            }
        }

        // hop 3: handle -> exclusive bytes. Sizes stay `None` when this cannot
        // run — `zfs list` exits 0 with no rows where there is no pool, and a
        // zero written into the map there would read as a measurement.
        let out_zfs = tokio::process::Command::new("zfs")
            .args(["list", "-Hp", "-t", "snapshot", "-o", "name,used"])
            .output()
            .await
            .map_err(|e| StorageError::Internal(format!("zfs list failed: {e}")))?;
        if out_zfs.status.success() {
            for line in String::from_utf8_lossy(&out_zfs.stdout).lines() {
                let mut cols = line.split('\t');
                let (Some(name), Some(used)) = (cols.next(), cols.next()) else {
                    continue;
                };
                let Ok(used) = used.parse::<u64>() else {
                    continue;
                };
                // `zfs list` prints `<pool>/<handle>`; the handle has no pool.
                if let Some((_, tail)) = name.split_once('/')
                    && let Some(hash) = hash_by_handle.get(tail)
                    && let Some(facts) = out.get_mut(hash)
                {
                    facts.bytes = Some(used);
                }
            }
        }
        Ok(out)
    }

    pub async fn delete_snapshots_for_pvc(
        &self,
        pvc_name: &str,
    ) -> std::result::Result<usize, StorageError> {
        let pvc_name = pvc_name.trim();
        if pvc_name.is_empty() {
            return Ok(0);
        }
        let api = self.api_volume_snapshots();
        let list = api
            .list(&ListParams::default())
            .await
            .map_err(|e| StorageError::Internal(format!("list volumesnapshots failed: {e}")))?;
        let mut deleted = 0usize;
        for item in list {
            let src = item
                .data
                .get("spec")
                .and_then(|s| s.get("source"))
                .and_then(|s| s.get("persistentVolumeClaimName"))
                .and_then(|v| v.as_str());
            if src != Some(pvc_name) {
                continue;
            }
            let Some(name) = item.metadata.name.as_deref() else {
                continue;
            };
            match api.delete(name, &DeleteParams::default()).await {
                Ok(_) => deleted += 1,
                Err(kube::Error::Api(err)) if err.code == 404 => {}
                Err(e) => {
                    return Err(StorageError::Internal(format!(
                        "delete volumesnapshot '{name}' failed: {e}"
                    )));
                }
            }
        }
        Ok(deleted)
    }

    /// The storage a PVC requests, or `None` when it is missing or unreadable.
    pub async fn pvc_requested_size(&self, name: &str) -> Option<u64> {
        pvc_requested_bytes(&self.api_pvcs().get(name).await.ok()?)
    }

    /// Wait until PVC phase is Bound (after restore from VolumeSnapshot).
    pub async fn wait_pvc_bound(&self, name: &str) -> std::result::Result<(), StorageError> {
        let pvcs = self.api_pvcs();
        for _ in 0..240 {
            let pvc = pvcs
                .get(name)
                .await
                .map_err(|_| StorageError::NotFound(name.to_string()))?;
            let phase = pvc
                .status
                .as_ref()
                .and_then(|s| s.phase.as_deref())
                .unwrap_or("");
            if phase == "Bound" {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        Err(StorageError::Internal(format!(
            "pvc '{name}' did not reach Bound in time"
        )))
    }

    /// The node a PVC's volume lives on: the node the scheduler chose for it,
    /// else the node its PV is pinned to. `None` when neither can be read.
    pub async fn volume_node(&self, pvc_name: &str) -> Option<String> {
        let pvc = self.api_pvcs().get(pvc_name).await.ok()?;
        if let Some(node) = selected_node(&pvc) {
            return Some(node);
        }
        let pv_name = pvc.spec.as_ref()?.volume_name.clone()?;
        let pv = Api::<PersistentVolume>::all(self.client.clone())
            .get(&pv_name)
            .await
            .ok()?;
        let (key, value) = pv_node_term(&pv)?;
        let nodes = Api::<Node>::all(self.client.clone())
            .list(&ListParams::default().labels(&format!("{key}={value}")))
            .await
            .ok()?;
        match nodes.items.as_slice() {
            [node] => node.metadata.name.clone(),
            _ => None,
        }
    }

    /// Create PVC `target` from VolumeSnapshot `snapshot`, at the snapshot's own
    /// restore size, on `node` when one is given.
    pub async fn restore_pvc(
        &self,
        target: &str,
        snapshot: &str,
        node: Option<&str>,
    ) -> Result<VolumeStatus> {
        let target = target.trim();
        if target.is_empty() {
            return Err(StorageError::Internal("empty target pvc name".into()));
        }
        // Ask for exactly the snapshot's restore size when it is known: the CSI
        // provisioner refuses less, and OpenEBS ZFS refuses anything else ("clone
        // volume size is not matching"), so a snapshot taken after a quota raise
        // does not fit the configured default.
        let restore_size = self
            .api_volume_snapshots()
            .get(snapshot)
            .await
            .ok()
            .and_then(|vs| {
                Some(
                    vs.data
                        .get("status")?
                        .get("restoreSize")?
                        .as_str()?
                        .to_string(),
                )
            });
        let size = restore_size.unwrap_or_else(|| format!("{}Gi", k8s_pvc_size_gi()));
        let pvc = restore_pvc_manifest(&self.namespace, target, snapshot, size, node);
        self.api_pvcs()
            .patch(
                target,
                &PatchParams::apply("gfs").force(),
                &Patch::Apply(&pvc),
            )
            .await
            .map_err(|e| {
                StorageError::Internal(format!("failed to create PVC from snapshot: {e}"))
            })?;
        Ok(VolumeStatus {
            id: VolumeId(target.to_string()),
            mount_point: None,
            status: MountStatus::Mounted,
            size_bytes: 0,
            used_bytes: 0,
        })
    }

    /// Source PVC recorded in a VolumeSnapshot's `spec.source.persistentVolumeClaimName`.
    ///
    /// Identifies which instance's volume (and therefore whose auth state) a
    /// snapshot was taken from — the restore path uses it to keep the
    /// advertised credentials truthful when seeding a clone from another
    /// instance's snapshot.
    pub async fn snapshot_source_pvc(
        &self,
        name: &str,
    ) -> std::result::Result<Option<String>, StorageError> {
        let api = self.api_volume_snapshots();
        let vs = api
            .get(name)
            .await
            .map_err(|e| StorageError::Internal(format!("get volumesnapshot failed: {e}")))?;
        Ok(vs
            .data
            .get("spec")
            .and_then(|s| s.get("source"))
            .and_then(|s| s.get("persistentVolumeClaimName"))
            .and_then(|v| v.as_str())
            .map(str::to_string))
    }

    pub async fn wait_snapshot_ready(&self, name: &str) -> std::result::Result<(), StorageError> {
        let api = self.api_volume_snapshots();
        let contents = self.api_volume_snapshot_contents();
        // `readyToUse` is the external-snapshotter's *final* status flip; on OpenEBS
        // ZFS it lags the actual snapshot by ~1.6s (measured: snapshotHandle ~0.7s,
        // readyToUse ~2.3s). Return as soon as the bound VolumeSnapshotContent reports
        // a `snapshotHandle` — that means the CSI driver already created the
        // copy-on-write snapshot, so the data is captured and a later
        // clone-from-snapshot is valid. The clone path waits for `readyToUse` via the
        // external-provisioner (the clone PVC stays Pending until then), so this only
        // moves the reconcile lag off the commit hot path into the rare checkout path.
        // ZFS VolumeSnapshots on dev k3s can take >60s under load.
        //
        // Poll at 100ms: the snapshotHandle lands at ~0.7s, so a coarser interval
        // adds avg ~half-interval of dead wait after the data is already captured.
        // A `watch` would be marginally tighter but the granularity is a small
        // fraction of the snapshot cost, so the simpler bounded poll is kept.
        for _ in 0..1800 {
            let vs = api
                .get(name)
                .await
                .map_err(|e| StorageError::Internal(format!("get volumesnapshot failed: {e}")))?;
            // A snapshot being DELETED is not usable, however ready it looks.
            //
            // A VolumeSnapshot whose content is bound carries
            // `volumesnapshot-bound-protection`, so deleting it does not remove
            // it: it sits Terminating, still answering `get`, still reporting
            // readyToUse: true. Cloning from one produces a PVC whose dataSource
            // can never resolve — it stays Pending, the pod never schedules, and
            // the only thing that eventually complains is a compute readiness
            // timeout blaming the INSTANCE. Nothing in that path mentions the
            // snapshot. Reproduced exactly that way on the k3s stack, which is
            // why "does it exist" was never the right question.
            if vs.metadata.deletion_timestamp.is_some() {
                return Err(StorageError::Internal(format!(
                    "volumesnapshot '{name}' is being deleted, so it cannot be restored from; \
                     a snapshot whose content is bound stays visible while it terminates, and \
                     cloning from it would create a volume that never binds"
                )));
            }
            let status = vs.data.get("status");
            let ready = status
                .and_then(|s| s.get("readyToUse"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if ready {
                return Ok(());
            }
            // Fast path: the snapshot's data is captured once its content has a handle.
            if let Some(content_name) = status
                .and_then(|s| s.get("boundVolumeSnapshotContentName"))
                .and_then(|v| v.as_str())
                && let Ok(content) = contents.get(content_name).await
                && content
                    .data
                    .get("status")
                    .and_then(|s| s.get("snapshotHandle"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|h| !h.is_empty())
            {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Err(StorageError::Internal(format!(
            "volumesnapshot '{name}' was not captured in time"
        )))
    }
}

#[async_trait]
impl StoragePort for KubernetesStorage {
    async fn mount(&self, _id: &VolumeId, _mount_point: &Path) -> Result<()> {
        // Not applicable: PVCs are mounted by Kubernetes workloads, not the host process.
        Ok(())
    }

    async fn unmount(&self, _id: &VolumeId) -> Result<()> {
        Ok(())
    }

    async fn discard_snapshot(&self, snapshot_hash: &str) -> Result<()> {
        let name = volumesnapshot_name_for_hash(snapshot_hash);
        match self
            .api_volume_snapshots()
            .delete(&name, &DeleteParams::default())
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(err)) if err.code == 404 => Ok(()),
            Err(e) => Err(StorageError::Internal(format!(
                "delete volumesnapshot '{name}' failed: {e}"
            ))),
        }
    }

    async fn snapshot(&self, id: &VolumeId, options: SnapshotOptions) -> Result<Snapshot> {
        let pvc_name = id.0.trim();
        if pvc_name.is_empty() {
            return Err(StorageError::Internal("empty pvc name".into()));
        }

        // Ensure PVC exists (clear NotFound early).
        let pvcs = self.api_pvcs();
        pvcs.get(pvc_name)
            .await
            .map_err(|_| StorageError::NotFound(pvc_name.to_string()))?;

        let api = self.api_volume_snapshots();
        let snap_hash = snapshot_hash_from_label(options.label.as_deref());
        let snap_name = snap_hash
            .as_deref()
            .map(volumesnapshot_name_for_hash)
            .unwrap_or_else(|| format!("gfs-snap-{}", now_suffix()));

        // options.label is a filesystem path in file storage; in k8s we keep it as metadata only.
        // Omit volumeSnapshotClassName when unset so the cluster's default
        // VolumeSnapshotClass applies (any CSI snapshot driver, not just ZFS).
        let mut spec = json!({ "source": { "persistentVolumeClaimName": pvc_name } });
        if let Some(class) = k8s_snapshot_class() {
            spec["volumeSnapshotClassName"] = json!(class);
        }
        let manifest = json!({
          "apiVersion": "snapshot.storage.k8s.io/v1",
          "kind": "VolumeSnapshot",
          "metadata": {
            "name": snap_name,
            "namespace": self.namespace,
            "labels": {
              "app.kubernetes.io/name": "gfs",
            },
            "annotations": {
              "gfs.guepard.run/label": options.label,
              "gfs.guepard.run/snapshot_hash": snap_hash
            }
          },
          "spec": spec
        });

        api.patch(
            &snap_name,
            &PatchParams::apply("gfs").force(),
            &Patch::Apply(&manifest),
        )
        .await
        .map_err(|e| {
            StorageError::Internal(format!(
                "failed to create VolumeSnapshot (CRDs installed?): {e}"
            ))
        })?;

        self.wait_snapshot_ready(&snap_name).await?;

        Ok(Snapshot {
            id: SnapshotId(snap_name),
            volume_id: id.clone(),
            created_at: Utc::now(),
            size_bytes: 0,
            label: options.label,
        })
    }

    async fn clone(
        &self,
        _source: &VolumeId,
        target_id: VolumeId,
        options: CloneOptions,
    ) -> Result<VolumeStatus> {
        let Some(from) = options.from_snapshot else {
            return Err(StorageError::Internal(
                "clone without from_snapshot is not supported for kubernetes storage".into(),
            ));
        };
        self.restore_pvc(&target_id.0, &from.0, None).await
    }

    async fn status(&self, id: &VolumeId) -> Result<VolumeStatus> {
        let pvcs = self.api_pvcs();
        let pvc_name = id.0.trim();
        let pvc = pvcs
            .get(pvc_name)
            .await
            .map_err(|_| StorageError::NotFound(pvc_name.to_string()))?;
        let phase = pvc
            .status
            .as_ref()
            .and_then(|s| s.phase.as_deref())
            .unwrap_or("Unknown");
        let status = if phase == "Bound" {
            MountStatus::Mounted
        } else {
            MountStatus::Unknown
        };
        // Real consumption lives in the node-local ZFS dataset backing this PV,
        // not in any core k8s API field. Resolve PVC -> PV name -> dataset and
        // read it; degrade to 0 if the PV is unbound or zfs can't be reached.
        let pv_name = pvc.spec.as_ref().and_then(|s| s.volume_name.clone());
        let (size_bytes, used_bytes) = match pv_name.as_deref() {
            Some(pv) if !pv.is_empty() => zfs_dataset_usage(pv)
                .await
                .map_or((0, 0), |usage| (usage.size, usage.used)),
            _ => (0, 0),
        };
        Ok(VolumeStatus {
            id: id.clone(),
            mount_point: None,
            status,
            size_bytes,
            used_bytes,
        })
    }

    async fn quota(&self, id: &VolumeId) -> Result<Quota> {
        let pvc_name = id.0.trim();
        let pvc = self
            .api_pvcs()
            .get(pvc_name)
            .await
            .map_err(|_| StorageError::NotFound(pvc_name.to_string()))?;
        // The limit is the dataset's own quota when zfs can be read here: OpenEBS
        // ZFS rounds a resize up to a whole GiB (1700Mi became quota=2Gi), so the
        // PVC's capacity is only the fallback. Use and free are 0 when unreadable.
        let usage = match pvc.spec.as_ref().and_then(|s| s.volume_name.as_deref()) {
            Some(pv) if !pv.is_empty() => zfs_dataset_usage(pv).await,
            _ => None,
        };
        let (used_bytes, free_bytes, zfs_limit) = usage.map_or((0, 0, 0), |u| u.reading());
        Ok(Quota {
            volume_id: id.clone(),
            limit_bytes: Some(zfs_limit)
                .filter(|l| *l > 0)
                .or_else(|| pvc_capacity_bytes(&pvc))
                .unwrap_or(0),
            used_bytes,
            free_bytes,
        })
    }

    async fn set_quota(&self, id: &VolumeId, limit_bytes: u64) -> Result<Quota> {
        let pvcs = self.api_pvcs();
        let name = id.0.trim();
        let pvc = pvcs
            .get(name)
            .await
            .map_err(|_| StorageError::NotFound(name.to_string()))?;
        let current = pvc_requested_bytes(&pvc).unwrap_or(0);
        let used = Some(self.quota(id).await?.used_bytes).filter(|u| *u > 0);
        if let Some(why) = refuse_quota_change(name, current, limit_bytes, used) {
            return Err(StorageError::Unsupported {
                backend: "Kubernetes".into(),
                operation: why,
            });
        }
        if limit_bytes > current {
            let patch =
                json!({"spec": {"resources": {"requests": {"storage": limit_bytes.to_string()}}}});
            pvcs.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
                .await
                .map_err(|e| match e {
                    // The API refuses a resize the StorageClass does not allow.
                    kube::Error::Api(err) if err.code == 403 || err.code == 422 => {
                        StorageError::Unsupported {
                            backend: "Kubernetes".into(),
                            operation: format!("resizing '{name}': {}", err.message),
                        }
                    }
                    e => StorageError::Internal(format!("resize pvc '{name}' failed: {e}")),
                })?;
        }
        let deadline = tokio::time::Instant::now() + RESIZE_TIMEOUT;
        loop {
            let pvc = pvcs
                .get(name)
                .await
                .map_err(|e| StorageError::Internal(format!("get pvc '{name}' failed: {e}")))?;
            if pvc_capacity_bytes(&pvc).is_some_and(|c| c >= limit_bytes) {
                return self.quota(id).await;
            }
            if tokio::time::Instant::now() >= deadline {
                let conditions: Vec<&str> = pvc
                    .status
                    .iter()
                    .flat_map(|s| s.conditions.iter().flatten())
                    .map(|c| c.type_.as_str())
                    .collect();
                return Err(StorageError::Internal(format!(
                    "'{name}' was asked for {limit_bytes} bytes but still reports {} after {}s \
                     (conditions: [{}]); the resize stays requested and completes when \
                     Kubernetes gets to it, e.g. once a pod mounts the volume",
                    pvc_capacity_bytes(&pvc).unwrap_or(0),
                    RESIZE_TIMEOUT.as_secs(),
                    conditions.join(", ")
                )));
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    async fn finalize_snapshot(&self, _dest: &Path) -> Result<()> {
        // Not applicable to CSI snapshots.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zfs_usage_reads_referenced_and_prefers_refquota() {
        let listing = "zfspv-pool\t5000\t900\t0\t0\t24\n\
                       zfspv-pool/pvc-a\t397057536\t676684800\t1073741824\t0\t377885184\n\
                       zfspv-pool/pvc-b\t100\t200\t1073741824\t2147483648\t90\n";
        assert_eq!(
            parse_zfs_usage(listing, "pvc-a"),
            Some(ZfsUsage {
                size: 397057536 + 676684800,
                used: 397057536,
                referenced: 377885184,
                limit: 1073741824,
            })
        );
        assert_eq!(
            parse_zfs_usage(listing, "pvc-b").map(|u| u.limit),
            Some(2147483648)
        );
        assert_eq!(parse_zfs_usage(listing, "pvc-c"), None);
    }

    #[test]
    fn a_reading_counts_live_data_not_the_history_snapshots_hold() {
        // 5 GiB refquota; 300 MiB live, plus 1.2 GiB that commit snapshots hold.
        let usage = ZfsUsage {
            size: 1_610_612_736 + 3_758_096_384,
            used: 1_610_612_736,
            referenced: 314_572_800,
            limit: 5_368_709_120,
        };
        assert_eq!(
            usage.reading(),
            (314_572_800, 3_758_096_384, 5_368_709_120),
            "used is the live data; free is what ZFS says is left"
        );
    }

    #[test]
    fn volumesnapshot_name_is_the_first_32_hex_of_the_hash() {
        // Both the commit path (which creates the snapshot) and the checkout
        // path (which restores from it) now call this one function; this pins
        // the spelling they share.
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(
            volumesnapshot_name_for_hash(hash),
            "gfs-snap-0123456789abcdef0123456789abcdef"
        );
        // Shorter than 32 characters takes everything rather than panicking.
        assert_eq!(volumesnapshot_name_for_hash("abc"), "gfs-snap-abc");
    }

    #[test]
    fn quantity_units_are_binary_decimal_or_bytes() {
        assert_eq!(parse_quantity_bytes("2Gi"), Ok(2 << 30));
        assert_eq!(parse_quantity_bytes("1536Mi"), Ok(1536 << 20));
        assert_eq!(parse_quantity_bytes("2G"), Ok(2_000_000_000));
        assert_eq!(parse_quantity_bytes(" 2147483648 "), Ok(2_147_483_648));
        assert_eq!(parse_quantity_bytes("0"), Ok(0));
    }

    #[test]
    fn quantity_rejects_what_it_cannot_read_exactly() {
        for bad in ["", "Gi", "1.5Gi", "2GB", "2gi", "-1Gi", "1e9", "500m"] {
            assert!(parse_quantity_bytes(bad).is_err(), "{bad:?} was accepted");
        }
        // u64::MAX bytes is 16 EiB: one more unit step overflows instead of wrapping.
        assert!(parse_quantity_bytes("16384Pi").is_err());
        assert!(parse_quantity_bytes("99999999999999999999").is_err());
        assert_eq!(parse_quantity_bytes("16383Pi"), Ok(16383 << 50));
    }

    #[test]
    fn only_a_shrink_is_refused() {
        let gi = 1u64 << 30;
        let why = refuse_quota_change("db-data", 2 * gi, gi, Some(54)).expect("shrink refused");
        assert!(
            why.contains("db-data") && why.contains("54 bytes in use"),
            "{why}"
        );
        assert_eq!(refuse_quota_change("db-data", gi, gi, None), None);
        assert_eq!(refuse_quota_change("db-data", gi, 2 * gi, None), None);
    }

    #[test]
    fn a_restore_pinned_to_a_node_carries_the_schedulers_annotation() {
        let pvc =
            restore_pvc_manifest("gfs", "db-data", "gfs-snap-1", "200Gi".into(), Some("dp-1"));
        assert_eq!(selected_node(&pvc).as_deref(), Some("dp-1"));
        let spec = pvc.spec.unwrap();
        assert_eq!(spec.data_source.unwrap().name, "gfs-snap-1");
        assert_eq!(
            spec.resources.unwrap().requests.unwrap()["storage"].0,
            "200Gi"
        );

        let unpinned = restore_pvc_manifest("gfs", "db-data", "gfs-snap-1", "1Gi".into(), None);
        assert_eq!(selected_node(&unpinned), None);
    }

    #[test]
    fn a_pv_names_its_node_only_through_one_single_value_term() {
        let pv = |operator: &str, values: &[&str]| -> PersistentVolume {
            serde_json::from_value(json!({"spec": {"nodeAffinity": {"required": {
                "nodeSelectorTerms": [{"matchExpressions": [{
                    "key": "openebs.io/nodeid", "operator": operator, "values": values
                }]}]
            }}}}))
            .unwrap()
        };
        assert_eq!(
            pv_node_term(&pv("In", &["dp-1"])),
            Some(("openebs.io/nodeid".to_string(), "dp-1".to_string()))
        );
        assert_eq!(pv_node_term(&pv("In", &["dp-1", "dp-2"])), None);
        assert_eq!(pv_node_term(&pv("NotIn", &["dp-1"])), None);
        assert_eq!(pv_node_term(&PersistentVolume::default()), None);
    }
}
