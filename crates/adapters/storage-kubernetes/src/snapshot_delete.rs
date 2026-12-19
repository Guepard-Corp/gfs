//! Deleting VolumeSnapshots without wedging them.
//!
//! A VolumeSnapshot deleted before it is `readyToUse` can stay until the
//! snapshot controller restarts. The controller binds it anyway, it keeps the
//! `volumesnapshot-bound-protection` finalizer, and its content (policy
//! Delete, ready) is never reclaimed. On OpenEBS ZFS the ZFS snapshot then
//! pins the datasets, so the repository's volumes outlive the destroy.
//! Measured on k3s (external-snapshotter v8.2.0, zfs-localpv 2.11.1): such a
//! snapshot has a deletionTimestamp equal to its creationTimestamp. Two paths
//! deleted snapshots that early: destroy, which deleted every snapshot of the
//! repository's PVCs in one pass, and a commit whose schema capture failed,
//! which discarded its snapshot as soon as it was cut. Both go through here.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gfs_domain::ports::storage::StorageError;
use kube::api::{DeleteParams, DynamicObject, ListParams};
use tokio::time::Instant;

use super::KubernetesStorage;

/// How long a snapshot may take to become ready before it is left in place.
/// `readyToUse` lags the cut by seconds, and by over a minute under load.
const READY_WAIT: Duration = Duration::from_secs(90);
/// A snapshot deleted before it was ready that is still there after this
/// long will not finish deleting on its own.
const WEDGED_AFTER: Duration = Duration::from_secs(15);
/// No snapshot of the PVCs seen for this long: no commit is still cutting one.
const QUIET: Duration = Duration::from_secs(3);
/// Upper bound on settling a destroy's snapshots.
const SETTLE_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(500);

const WEDGED: &str = "it was deleted before it was ready and is held by its finalizer; \
     restarting the CSI snapshot controller has released such snapshots";
const NEVER_READY: &str = "it did not become ready in time and was left in place, since deleting it \
     unready would wedge it: delete it once it reports readyToUse";
const AT_DEADLINE: &str = "it was still being deleted when the destroy stopped waiting";

/// What one read of a VolumeSnapshot (and its source PVC) says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotState {
    /// It has a deletionTimestamp.
    pub deleting: bool,
    /// `status.readyToUse`.
    pub ready: bool,
    /// `status.boundVolumeSnapshotContentName` is set.
    pub has_content: bool,
    /// `status.error` is set: the controller failed to cut it.
    pub failed: bool,
    /// Its source PVC exists and is not being deleted.
    pub source_live: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Safe to delete now.
    Delete,
    /// Not ready yet: look again.
    Wait,
    /// Being deleted normally: wait for it to go.
    Going,
    /// Deleted before it was ready by someone else, and stuck.
    Wedged,
    /// Never became ready: leave it, deleting it would wedge it.
    LeaveUnready,
}

/// The one rule: a snapshot is deleted only once it is ready, or once no
/// content can ever be cut for it (the controller failed and its source PVC
/// is gone). `seen_for` is how long the caller has been watching it.
pub fn step(s: SnapshotState, seen_for: Duration) -> Step {
    if s.deleting {
        return if !s.ready && seen_for >= WEDGED_AFTER {
            Step::Wedged
        } else {
            Step::Going
        };
    }
    if s.ready || (s.failed && !s.has_content && !s.source_live) {
        return Step::Delete;
    }
    if seen_for >= READY_WAIT {
        Step::LeaveUnready
    } else {
        Step::Wait
    }
}

/// What settling a destroy's snapshots did.
#[derive(Debug, Default)]
pub struct SettleReport {
    pub deleted: usize,
    /// Snapshots still there, and why.
    pub left: BTreeMap<String, &'static str>,
}

fn source_pvc(vs: &DynamicObject) -> Option<&str> {
    vs.data
        .get("spec")
        .and_then(|s| s.get("source"))
        .and_then(|s| s.get("persistentVolumeClaimName"))
        .and_then(|v| v.as_str())
}

fn not_found(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(err) if err.code == 404)
}

impl KubernetesStorage {
    async fn snapshot_state(&self, vs: &DynamicObject) -> Result<SnapshotState, StorageError> {
        let status = vs.data.get("status");
        let flag = |key: &str| {
            status
                .and_then(|s| s.get(key))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        };
        let has = |key: &str| {
            status
                .and_then(|s| s.get(key))
                .is_some_and(|v| !v.is_null())
        };
        let mut state = SnapshotState {
            deleting: vs.metadata.deletion_timestamp.is_some(),
            ready: flag("readyToUse"),
            has_content: has("boundVolumeSnapshotContentName"),
            failed: has("error"),
            source_live: true,
        };
        // Only this case turns on the PVC, so only this case reads it.
        if state.failed && !state.has_content && !state.deleting {
            state.source_live = match source_pvc(vs) {
                None => false,
                Some(pvc) => match self.api_pvcs().get(pvc).await {
                    Ok(p) => p.metadata.deletion_timestamp.is_none(),
                    Err(e) if not_found(&e) => false,
                    Err(e) => {
                        return Err(StorageError::Internal(format!("read pvc '{pvc}': {e}")));
                    }
                },
            };
        }
        Ok(state)
    }

    async fn delete_snapshot(&self, name: &str) -> Result<(), StorageError> {
        match self
            .api_volume_snapshots()
            .delete(name, &DeleteParams::default())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if not_found(&e) => Ok(()),
            Err(e) => Err(StorageError::Internal(format!(
                "delete volumesnapshot '{name}' failed: {e}"
            ))),
        }
    }

    /// Delete one VolumeSnapshot once it is safe to (see [`step`]), waiting
    /// at most [`READY_WAIT`] for it to become ready. Gone, or already being
    /// deleted, is done.
    pub async fn delete_snapshot_when_ready(&self, name: &str) -> Result<(), StorageError> {
        let api = self.api_volume_snapshots();
        let started = Instant::now();
        loop {
            let vs = match api.get(name).await {
                Ok(vs) => vs,
                Err(e) if not_found(&e) => return Ok(()),
                Err(e) => {
                    return Err(StorageError::Internal(format!(
                        "get volumesnapshot '{name}' failed: {e}"
                    )));
                }
            };
            match step(self.snapshot_state(&vs).await?, started.elapsed()) {
                Step::Delete => return self.delete_snapshot(name).await,
                Step::Going | Step::Wedged => return Ok(()),
                Step::LeaveUnready => {
                    return Err(StorageError::Internal(format!(
                        "volumesnapshot '{name}' is still there: {NEVER_READY}"
                    )));
                }
                Step::Wait => tokio::time::sleep(POLL).await,
            }
        }
    }

    /// Delete every VolumeSnapshot taken from `pvc_names`, and keep listing
    /// until none has been seen for [`QUIET`], so one a concurrent commit
    /// cuts after the first listing goes too. Bounded by [`SETTLE_DEADLINE`];
    /// a snapshot that cannot go is reported in [`SettleReport::left`] and
    /// not waited on.
    pub async fn settle_snapshots_for_pvcs(
        &self,
        pvc_names: &[String],
    ) -> Result<SettleReport, StorageError> {
        let api = self.api_volume_snapshots();
        let started = Instant::now();
        let mut first_seen: BTreeMap<String, Instant> = BTreeMap::new();
        let mut deleted: BTreeSet<String> = BTreeSet::new();
        let mut report = SettleReport::default();
        let mut quiet_since: Option<Instant> = None;
        loop {
            let list = api
                .list(&ListParams::default())
                .await
                .map_err(|e| StorageError::Internal(format!("list volumesnapshots failed: {e}")))?;
            let mut waiting = Vec::new();
            for vs in list {
                let Some(src) = source_pvc(&vs) else { continue };
                if !pvc_names.iter().any(|p| p.trim() == src) {
                    continue;
                }
                let Some(name) = vs.metadata.name.clone() else {
                    continue;
                };
                if report.left.contains_key(&name) {
                    continue;
                }
                let seen_for = first_seen
                    .entry(name.clone())
                    .or_insert_with(Instant::now)
                    .elapsed();
                match step(self.snapshot_state(&vs).await?, seen_for) {
                    Step::Delete => {
                        self.delete_snapshot(&name).await?;
                        deleted.insert(name.clone());
                        waiting.push(name);
                    }
                    Step::Wait | Step::Going => waiting.push(name),
                    Step::Wedged => {
                        report.left.insert(name, WEDGED);
                    }
                    Step::LeaveUnready => {
                        report.left.insert(name, NEVER_READY);
                    }
                }
            }
            if waiting.is_empty() {
                if quiet_since.get_or_insert_with(Instant::now).elapsed() >= QUIET {
                    break;
                }
            } else {
                quiet_since = None;
                if started.elapsed() >= SETTLE_DEADLINE {
                    report
                        .left
                        .extend(waiting.into_iter().map(|name| (name, AT_DEADLINE)));
                    break;
                }
            }
            tokio::time::sleep(POLL).await;
        }
        report.deleted = deleted.len();
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> SnapshotState {
        SnapshotState {
            deleting: false,
            ready: false,
            has_content: true,
            failed: false,
            source_live: true,
        }
    }

    const NOW: Duration = Duration::ZERO;

    #[test]
    fn a_ready_snapshot_is_deleted() {
        let ready = SnapshotState {
            ready: true,
            ..state()
        };
        assert_eq!(step(ready, NOW), Step::Delete);
    }

    #[test]
    fn a_snapshot_still_being_cut_is_never_deleted() {
        assert_eq!(step(state(), NOW), Step::Wait);
        assert_eq!(step(state(), READY_WAIT - POLL), Step::Wait);
        // Bounded: at the limit it is left in place, still not deleted.
        assert_eq!(step(state(), READY_WAIT), Step::LeaveUnready);
    }

    #[test]
    fn a_failed_snapshot_without_content_goes_once_its_pvc_is_gone() {
        let failed = SnapshotState {
            has_content: false,
            failed: true,
            ..state()
        };
        assert_eq!(
            step(
                SnapshotState {
                    source_live: false,
                    ..failed
                },
                NOW
            ),
            Step::Delete
        );
        // The controller may still cut it while the PVC lives.
        assert_eq!(step(failed, NOW), Step::Wait);
        // No error reported yet: the controller may still be creating content.
        let pending = SnapshotState {
            has_content: false,
            source_live: false,
            ..state()
        };
        assert_eq!(step(pending, NOW), Step::Wait);
        // Content already bound: it waits to be ready like any other.
        let bound = SnapshotState {
            failed: true,
            source_live: false,
            ..state()
        };
        assert_eq!(step(bound, NOW), Step::Wait);
    }

    #[test]
    fn a_snapshot_being_deleted_is_waited_on_then_reported_if_it_was_unready() {
        let deleting = SnapshotState {
            deleting: true,
            ..state()
        };
        assert_eq!(step(deleting, NOW), Step::Going);
        assert_eq!(step(deleting, WEDGED_AFTER), Step::Wedged);
        // A ready one being deleted is going normally, however long it takes.
        let ready = SnapshotState {
            ready: true,
            ..deleting
        };
        assert_eq!(step(ready, WEDGED_AFTER * 4), Step::Going);
    }
}

/// The two drivers against a stand-in API server: a plain-HTTP listener that
/// answers from a closure, so the real `kube` client and its request paths
/// are exercised without a cluster.
#[cfg(test)]
pub(crate) mod stand_in_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use kube::Client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    const SNAPSHOTS: &str = "/apis/snapshot.storage.k8s.io/v1/namespaces/gfs/volumesnapshots";

    fn snapshot(name: &str, pvc: &str, ready: bool) -> String {
        format!(
            r#"{{"apiVersion":"snapshot.storage.k8s.io/v1","kind":"VolumeSnapshot",
            "metadata":{{"name":"{name}","namespace":"gfs"}},
            "spec":{{"source":{{"persistentVolumeClaimName":"{pvc}"}}}},
            "status":{{"readyToUse":{ready},"boundVolumeSnapshotContentName":"content-{name}"}}}}"#
        )
    }

    fn list(items: &[String]) -> String {
        format!(
            r#"{{"apiVersion":"snapshot.storage.k8s.io/v1","kind":"VolumeSnapshotList","metadata":{{}},"items":[{}]}}"#,
            items.join(",")
        )
    }

    pub(crate) type Responder = dyn Fn(&str, &str) -> (u16, String) + Send + Sync;

    /// Answers each request with `respond(method, path)` and records "METHOD path".
    pub(crate) async fn storage_answering(
        respond: Arc<Responder>,
    ) -> (KubernetesStorage, Arc<Mutex<Vec<String>>>) {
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
                let content_length = String::from_utf8_lossy(&head)
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, value)| value.trim().parse().ok())
                    .unwrap_or(0);
                // Windows resets a connection closed with unread input.
                let _ = socket.read_exact(&mut vec![0u8; content_length]).await;
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let mut words = line.split(' ');
                let method = words.next().unwrap_or("").to_string();
                let path = words
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("")
                    .to_string();
                seen.lock().unwrap().push(format!("{method} {path}"));
                let (code, body) = respond(&method, &path);
                let response = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let config = kube::Config::new(format!("http://{address}").parse().unwrap());
        let storage = KubernetesStorage {
            client: Client::try_from(config).unwrap(),
            namespace: "gfs".to_string(),
        };
        (storage, requests)
    }

    #[tokio::test]
    async fn a_commit_discard_deletes_its_snapshot_only_once_it_is_ready() {
        let path = format!("{SNAPSHOTS}/gfs-snap-a");
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let (storage, requests) = storage_answering(Arc::new(move |method: &str, _: &str| {
            let body = |ready| snapshot("gfs-snap-a", "db-1-data", ready);
            match method {
                // The first two reads find it still being cut.
                "GET" => (200, body(counted.fetch_add(1, Ordering::SeqCst) >= 2)),
                _ => (200, body(true)),
            }
        }))
        .await;

        storage
            .delete_snapshot_when_ready("gfs-snap-a")
            .await
            .unwrap();

        let requests = requests.lock().unwrap();
        assert_eq!(
            *requests,
            vec![
                format!("GET {path}"),
                format!("GET {path}"),
                format!("GET {path}"),
                format!("DELETE {path}"),
            ],
            "deleted before it was ready, or not at all"
        );
    }

    #[tokio::test]
    async fn a_destroy_deletes_only_its_own_ready_snapshots_and_lists_until_quiet() {
        let deleted = Arc::new(AtomicUsize::new(0));
        let gone = deleted.clone();
        let (storage, requests) =
            storage_answering(Arc::new(move |method: &str, path: &str| {
                match (method, path) {
                    ("DELETE", _) => {
                        gone.fetch_add(1, Ordering::SeqCst);
                        (200, snapshot("gfs-snap-mine", "db-1-data", true))
                    }
                    ("GET", p) if p == SNAPSHOTS => {
                        let mut items = vec![snapshot("gfs-snap-other", "db-2-data", true)];
                        if gone.load(Ordering::SeqCst) == 0 {
                            items.push(snapshot("gfs-snap-mine", "db-1-data", true));
                        }
                        (200, list(&items))
                    }
                    _ => (404, String::new()),
                }
            }))
            .await;

        let report = storage
            .settle_snapshots_for_pvcs(&["db-1-data".to_string()])
            .await
            .unwrap();

        assert_eq!(report.deleted, 1);
        assert!(report.left.is_empty(), "{:?}", report.left);
        let requests = requests.lock().unwrap();
        let deletes: Vec<_> = requests
            .iter()
            .filter(|r| r.starts_with("DELETE"))
            .collect();
        assert_eq!(deletes, vec![&format!("DELETE {SNAPSHOTS}/gfs-snap-mine")]);
        // Quiet means listing again after the delete, not stopping at the first pass.
        let lists = requests
            .iter()
            .filter(|r| *r == &format!("GET {SNAPSHOTS}"))
            .count();
        assert!(lists >= 3, "listed {lists} times: {requests:?}");
    }
}
