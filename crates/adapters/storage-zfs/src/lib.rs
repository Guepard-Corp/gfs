//! Native ZFS storage adapter for the [`StoragePort`] port.
//!
//! On a non-Kubernetes Linux/BSD host whose GFS data directory lives on a ZFS
//! dataset, this adapter gives GFS commit/branch the copy-on-write economics ZFS
//! already has, instead of the full-copy path [`gfs_storage_file`] falls back to.
//!
//! # Model (mirrors `storage-btrfs`)
//!
//! GFS's filesystem backends are *path-addressed*: a commit snapshot has to
//! materialise as a browsable directory tree at `.gfs/snapshots/<2>/<62>`, and
//! checkout reads that directory. btrfs satisfies this with
//! `btrfs subvolume snapshot src dest` — one command that both shares blocks and
//! produces a directory at `dest`. ZFS needs two steps:
//!
//! * `zfs snapshot <ds>@<token>` — a point-in-time, zero-cost snapshot object;
//! * `zfs clone -o mountpoint=<dest> <ds>@<token> <clone-ds>` — a writable clone
//!   mounted at `dest`, so the snapshot is a real directory that shares blocks
//!   with the source.
//!
//! So [`ZfsStorage::snapshot`] is `zfs snapshot` + `zfs clone`, and
//! [`ZfsStorage::clone`] is `zfs clone` from a fresh snapshot of the source.
//!
//! # Traps this adapter avoids (measured on ZFS 2.4.1, see
//! `docs/findings/zfs-volume-layout.md`)
//!
//! * **Clone property inheritance.** `zfs clone` takes its properties from its
//!   parent in the *dataset tree*, NOT from the origin snapshot. A clone made
//!   without explicit properties silently runs at the pool default. Every clone
//!   here passes `-o compression=` and `-o recordsize=` **explicitly**.
//! * **`destroy -R` / `rollback -rRf`.** The old `guepard-gfs` scripts discarded
//!   a snapshot with `zfs destroy -R`, which also destroys every newer snapshot
//!   and dependent clone — silent data loss. [`ZfsStorage::discard_snapshot`]
//!   uses plain `zfs destroy` (no `-R`/`-r`/`-f`), whose built-in dependency
//!   check *is* the refusal: a snapshot with a dependent clone cannot be dropped.
//! * **refquota vs quota.** A plain `quota` counts snapshots, so commit history
//!   can take a healthy database down. [`ZfsStorage::quota`] therefore reports
//!   `refquota` (live data only) as the limit when one is set.
//!
//! # Privileges (AC#3)
//!
//! ZFS mutating operations need root or `zfs allow` delegation. Unlike the
//! copying adapters, a `zfs snapshot` captures the dataset's *blocks* and never
//! reads the database files, so a host that cannot read bind-mounted files is
//! irrelevant here — the only thing that can go wrong is a missing ZFS
//! privilege. A privilege failure is therefore surfaced as a clear error naming
//! the permission needed, classified as [`StorageError::Internal`] rather than
//! [`StorageError::PermissionDenied`] **on purpose**: `PermissionDenied` is the
//! signal the commit use case uses to fall back to streaming a full copy through
//! the container, and silently copying is exactly what AC#3 forbids.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;

use async_trait::async_trait;
use gfs_domain::model::config::{GfsConfig, StorageConfig, zfs_recordsize_for};
use gfs_domain::model::layout::GFS_DIR;
use gfs_domain::ports::storage::{
    CloneOptions, MountStatus, Quota, Result, Snapshot, SnapshotId, SnapshotOptions, StorageError,
    StoragePort, VolumeId, VolumeStatus,
};
use gfs_domain::repo_utils::repo_layout;
use gfs_domain::utils::mounts::mounts_at_or_below;
use gfs_domain::utils::zfs_dataset::is_gfs_dataset_name;
use tokio::process::Command;
use tracing::instrument;

/// Default compression. lz4 was never worse than `off` on any measured data set
/// and halved base size on application-shaped data (findings §4).
const DEFAULT_COMPRESSION: &str = "lz4";
/// Default recordsize. 16K is cheapest for the sparse, short-lived branches an
/// agent mostly makes (2.6–3.1x cheaper than 128K at 0.1% rewrite, findings §5).
/// Noted, not picked blindly: 128K wins on heavy rewrites and highly
/// compressible data, so representative data should be re-measured before
/// overriding via `[storage]` config. recordsize set on a clone only affects the
/// clone's *new* writes (shared blocks keep the origin's layout).
const DEFAULT_RECORDSIZE: &str = "16K";
/// Dataset-name prefix for clones this adapter creates, so they are
/// recognisable and never collide with a provisioned workspace dataset.
const CLONE_PREFIX: &str = "gfs";

// ---------------------------------------------------------------------------
// Command-runner seam
// ---------------------------------------------------------------------------

/// The single seam through which every `zfs` invocation goes.
///
/// A trait so the command *construction* and the discard-refusal *logic* can be
/// unit-tested without a live pool (and off-Linux): a recording runner asserts
/// the exact argv and that `destroy` is never given `-R`. The production
/// [`SystemRunner`] simply shells out.
#[async_trait]
pub trait ZfsCommandRunner: Send + Sync + std::fmt::Debug {
    /// Run `zfs <args>` and return its raw output.
    async fn run(&self, args: &[String]) -> std::io::Result<Output>;
}

/// Runs `zfs` as a child process via [`tokio::process::Command`].
///
/// Everything is async; nothing blocks the executor (btrfs's `apply_compression`
/// blocked it with a synchronous `std::process::Command` mid-snapshot — avoided
/// here). `LANG=C` keeps stderr classification stable on localised hosts.
#[derive(Debug, Default, Clone)]
pub struct SystemRunner;

#[async_trait]
impl ZfsCommandRunner for SystemRunner {
    async fn run(&self, args: &[String]) -> std::io::Result<Output> {
        Command::new("zfs")
            .args(args)
            .env("LANG", "C")
            .output()
            .await
    }
}

// ---------------------------------------------------------------------------
// Pure argv builders (platform-independent, unit-tested everywhere)
// ---------------------------------------------------------------------------

fn s(v: &str) -> String {
    v.to_string()
}

fn list_dataset_argv(path: &str) -> Vec<String> {
    vec![s("list"), s("-H"), s("-o"), s("name"), s(path)]
}

fn list_snapshots_argv() -> Vec<String> {
    vec![
        s("list"),
        s("-H"),
        s("-o"),
        s("name"),
        s("-t"),
        s("snapshot"),
    ]
}

fn snapshot_argv(snap: &str) -> Vec<String> {
    vec![s("snapshot"), s(snap)]
}

fn clone_argv(
    snap: &str,
    clone_ds: &str,
    mountpoint: &str,
    compression: &str,
    recordsize: &str,
) -> Vec<String> {
    vec![
        s("clone"),
        s("-o"),
        format!("compression={compression}"),
        s("-o"),
        format!("recordsize={recordsize}"),
        s("-o"),
        format!("mountpoint={mountpoint}"),
        s(snap),
        s(clone_ds),
    ]
}

/// Plain `zfs destroy <name>` — **never** `-R`/`-r`/`-f`. Its built-in refusal on
/// dependents is the whole discard-safety contract.
fn destroy_argv(name: &str) -> Vec<String> {
    vec![s("destroy"), s(name)]
}

fn list_filesystems_argv() -> Vec<String> {
    vec![
        s("list"),
        s("-H"),
        s("-o"),
        s("name,mountpoint,origin"),
        s("-t"),
        s("filesystem"),
    ]
}

fn list_snapshot_clones_argv() -> Vec<String> {
    vec![
        s("list"),
        s("-H"),
        s("-o"),
        s("name,clones"),
        s("-t"),
        s("snapshot"),
    ]
}

fn get_value_argv(property: &str, target: &str) -> Vec<String> {
    vec![
        s("get"),
        s("-Hp"),
        s("-o"),
        s("value"),
        s(property),
        s(target),
    ]
}

fn get_props_argv(properties: &str, target: &str) -> Vec<String> {
    vec![
        s("get"),
        s("-Hp"),
        s("-o"),
        s("property,value"),
        s(properties),
        s(target),
    ]
}

/// Reconstruct the 64-hex commit hash a destination path encodes as
/// `.../snapshots/<2>/<62>`. `None` when the label is not hash-shaped (e.g. the
/// `clone`/branch path, which uses a random token instead).
fn hash_from_label(label: &str) -> Option<String> {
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

/// Whether a snapshot token (after `@`) is one gfs creates: a commit hash, a
/// random clone token, or a checkout's `gfsco-…`.
fn is_gfs_snapshot_token(token: &str) -> bool {
    token.starts_with("gfsco-")
        || (matches!(token.len(), 32 | 64) && token.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The order in which to destroy what gfs created for the repository whose
/// store is `gfs_dir`, from `zfs list` output (`name,mountpoint,origin` for
/// filesystems, `name,clones` for snapshots).
///
/// gfs's datasets are the ones it named, mounted under `gfs_dir`. Each comes after
/// every clone of its snapshots and after those snapshots; a dataset cloned
/// from a snapshot outside that set is followed by its origin snapshot when the
/// snapshot carries a gfs token. Snapshots without a gfs token are never
/// listed, so ZFS refuses their dataset instead of losing them.
fn teardown_order(gfs_dir: &str, filesystems: &str, snapshots: &str) -> Vec<String> {
    let prefix = format!("{}/", gfs_dir.trim_end_matches('/'));
    let mut owned: Vec<&str> = Vec::new();
    let mut origin_of: HashMap<&str, &str> = HashMap::new();
    for line in filesystems.lines() {
        let mut cols = line.split('\t');
        let (Some(name), Some(mountpoint), Some(origin)) = (cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        if mountpoint.starts_with(&prefix) && is_gfs_dataset_name(name) {
            owned.push(name);
            if origin != "-" {
                origin_of.insert(name, origin);
            }
        }
    }
    let owned_set: HashSet<&str> = owned.iter().copied().collect();

    let mut snapshots_of: HashMap<&str, Vec<(&str, Vec<&str>)>> = HashMap::new();
    for line in snapshots.lines() {
        let (name, clones) = line.split_once('\t').unwrap_or((line, "-"));
        let Some((dataset, token)) = name.split_once('@') else {
            continue;
        };
        if !owned_set.contains(dataset) || !is_gfs_snapshot_token(token) {
            continue;
        }
        let clones = clones
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty() && *c != "-")
            .collect();
        snapshots_of
            .entry(dataset)
            .or_default()
            .push((name, clones));
    }

    fn visit<'a>(
        dataset: &'a str,
        owned: &HashSet<&'a str>,
        snapshots_of: &HashMap<&'a str, Vec<(&'a str, Vec<&'a str>)>>,
        seen: &mut HashSet<&'a str>,
        order: &mut Vec<String>,
    ) {
        if !seen.insert(dataset) {
            return;
        }
        for (snapshot, clones) in snapshots_of.get(dataset).into_iter().flatten() {
            for clone in clones.iter().filter(|c| owned.contains(*c)) {
                visit(clone, owned, snapshots_of, seen, order);
            }
            order.push((*snapshot).to_string());
        }
        order.push(dataset.to_string());
    }

    let mut order = Vec::new();
    let mut seen = HashSet::new();
    for dataset in &owned {
        let origin = origin_of.get(dataset).copied();
        let cloned_from_owned = origin
            .and_then(|o| o.split_once('@'))
            .is_some_and(|(parent, _)| owned_set.contains(parent));
        if cloned_from_owned {
            continue;
        }
        visit(dataset, &owned_set, &snapshots_of, &mut seen, &mut order);
        if let Some(origin) = origin
            && origin
                .split_once('@')
                .is_some_and(|(_, token)| is_gfs_snapshot_token(token))
        {
            order.push(origin.to_string());
        }
    }
    order
}

/// Dataset name for a clone: a sibling of the source dataset, so it lands in the
/// same pool under an always-present parent. The source `tank/a/ws` → clone
/// `tank/a/gfs-<token>`; a top-level `tank/ws` → `tank/gfs-<token>`.
fn clone_dataset_name(source_ds: &str, token: &str) -> String {
    match source_ds.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/{CLONE_PREFIX}-{token}"),
        None => format!("{source_ds}/{CLONE_PREFIX}-{token}"),
    }
}

/// Whether gfs may use ZFS here: only root can mount a dataset on Linux.
fn root_or_warn() -> bool {
    let root = gfs_domain::utils::current_user::is_root();
    if !root {
        tracing::warn!("{}", gfs_domain::utils::current_user::ZFS_NEEDS_ROOT);
    }
    root
}

/// The directory a commit in `repo_path` snapshots: the configured mount
/// point, else the active workspace (the same rule the commit use case uses).
fn commit_source(repo_path: &Path) -> Option<PathBuf> {
    match repo_layout::get_mount_point(repo_path) {
        Ok(Some(mount_point)) => Some(PathBuf::from(mount_point)),
        _ => repo_layout::get_active_workspace_data_dir(repo_path).ok(),
    }
}

/// Whether two paths name the same directory: canonical forms when both
/// resolve, else the literal paths without a trailing slash.
fn same_path(a: &str, b: &str) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.trim_end_matches('/') == b.trim_end_matches('/'),
    }
}

fn random_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

// ---------------------------------------------------------------------------
// stderr classification
// ---------------------------------------------------------------------------

/// Map `zfs` stderr onto a domain [`StorageError`].
///
/// Privilege failures are **Internal, not PermissionDenied** — see the module
/// docs: `PermissionDenied` would trigger a silent full-copy fallback in the
/// commit use case, which AC#3 forbids. The message names the fix.
fn classify_zfs_stderr(target: &str, stderr: &str) -> StorageError {
    let lower = stderr.to_ascii_lowercase();
    let trimmed = stderr.trim();
    if lower.contains("must be run as root")
        || lower.contains("permission denied")
        || lower.contains("not authorized")
        || lower.contains("insufficient privileges")
    {
        StorageError::Internal(format!(
            "ZFS operation on '{target}' requires privileges. Run gfs as root, or delegate with: \
             `zfs allow <user> snapshot,clone,create,destroy,mount,hold,send,receive <pool>`. \
             (zfs: {trimmed})"
        ))
    } else if lower.contains("has dependent clones")
        || lower.contains("snapshot has dependent")
        || lower.contains("has children")
        || lower.contains("dataset is busy")
        || lower.contains("target is busy")
        || lower.contains("pool or dataset is busy")
    {
        StorageError::Busy(target.to_owned())
    } else if lower.contains("does not exist")
        || lower.contains("no such")
        || lower.contains("cannot open")
        || lower.contains("not found")
    {
        StorageError::NotFound(target.to_owned())
    } else if lower.contains("already exists") {
        StorageError::AlreadyExists(target.to_owned())
    } else {
        StorageError::Internal(trimmed.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

/// ZFS-backed storage adapter.
///
/// Deliberately not `Clone`: it would make `storage.clone(src, dst, opts)` (the
/// [`StoragePort`] method) ambiguous with `Clone::clone`. Nothing needs to clone
/// the adapter — share it behind an `Arc` like the other adapters.
pub struct ZfsStorage {
    runner: Arc<dyn ZfsCommandRunner>,
    compression: String,
    recordsize: String,
}

impl std::fmt::Debug for ZfsStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZfsStorage")
            .field("compression", &self.compression)
            .field("recordsize", &self.recordsize)
            .finish_non_exhaustive()
    }
}

impl Default for ZfsStorage {
    fn default() -> Self {
        Self {
            runner: Arc::new(SystemRunner),
            compression: DEFAULT_COMPRESSION.to_string(),
            recordsize: DEFAULT_RECORDSIZE.to_string(),
        }
    }
}

impl ZfsStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from a repository's config: compression from `[storage]`, and
    /// recordsize resolved by [`zfs_recordsize_for`] — an explicit
    /// `[storage].recordsize` if set, else the per-database-provider default
    /// (128K for DuckDB, 16K for Postgres and others). Falls back to
    /// [`DEFAULT_RECORDSIZE`] when the repository has no readable config.
    pub fn from_repo(repo_path: &Path) -> Self {
        match GfsConfig::load(repo_path) {
            Ok(cfg) => {
                let mut storage = Self::from_storage_config(cfg.storage.as_ref());
                storage.recordsize = zfs_recordsize_for(&cfg);
                storage
            }
            Err(_) => Self::from_storage_config(None),
        }
    }

    pub fn from_storage_config(storage: Option<&StorageConfig>) -> Self {
        let compression = storage
            .and_then(|c| c.compression.clone())
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_COMPRESSION.to_string());
        Self {
            runner: Arc::new(SystemRunner),
            compression,
            recordsize: DEFAULT_RECORDSIZE.to_string(),
        }
    }

    /// Inject a command runner (tests, or a privilege-wrapping runner such as a
    /// daemon that prepends `sudo`).
    pub fn with_runner(runner: Arc<dyn ZfsCommandRunner>) -> Self {
        Self {
            runner,
            compression: DEFAULT_COMPRESSION.to_string(),
            recordsize: DEFAULT_RECORDSIZE.to_string(),
        }
    }

    async fn run_capture(&self, argv: &[String], target: &str) -> Result<String> {
        let out = self.runner.run(argv).await.map_err(StorageError::Io)?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(classify_zfs_stderr(
                target,
                &String::from_utf8_lossy(&out.stderr),
            ))
        }
    }

    async fn run_ok(&self, argv: &[String], target: &str) -> Result<()> {
        self.run_capture(argv, target).await.map(|_| ())
    }

    /// Resolve a filesystem path to the ZFS dataset that holds it. Works for a
    /// subdirectory, not only a dataset's mountpoint (measured).
    async fn dataset_for_path(&self, path: &Path) -> Result<String> {
        let p = path.to_string_lossy();
        let out = self.run_capture(&list_dataset_argv(&p), &p).await?;
        let name = out.trim();
        if name.is_empty() {
            return Err(StorageError::NotFound(p.into_owned()));
        }
        Ok(name.to_string())
    }

    /// The dataset whose root IS `path`. `zfs list <path>` names the dataset
    /// that CONTAINS the path; snapshotting that when `path` is only a
    /// directory inside it would capture the wrong tree (e.g. the whole
    /// repository), so refuse instead.
    async fn dataset_rooted_at(&self, path: &Path) -> Result<String> {
        let ds = self.dataset_for_path(path).await?;
        let mountpoint = self
            .run_capture(&get_value_argv("mountpoint", &ds), &ds)
            .await?;
        let mountpoint = mountpoint.trim();
        if same_path(mountpoint, &path.to_string_lossy()) {
            Ok(ds)
        } else {
            Err(StorageError::Internal(format!(
                "'{}' is not its own ZFS dataset (it is inside '{ds}', mounted at \
                 '{mountpoint}'); refusing to snapshot the containing dataset",
                path.display()
            )))
        }
    }

    /// Whether `path` is the root of its own ZFS dataset.
    pub async fn is_dataset_root(&self, path: &Path) -> bool {
        self.dataset_rooted_at(path).await.is_ok()
    }

    /// Whether commits in `repo_path` can use this adapter: the directory a
    /// commit snapshots (the configured mount point, else the active
    /// workspace) must be its own dataset.
    pub async fn serves_repo(&self, repo_path: &Path) -> bool {
        match commit_source(repo_path) {
            Some(source) => self.is_dataset_root(&source).await,
            None => false,
        }
    }

    /// The adapter for commits in `repo_path`, or `None` when the repository
    /// is not on ZFS or its workspace is a plain directory inside a larger
    /// dataset (e.g. a repository created before this adapter existed). The
    /// caller then keeps the copying adapter, which warns that each commit is
    /// a full copy.
    pub async fn for_repo(repo_path: &Path) -> Option<Self> {
        if !is_zfs(&repo_path.join(GFS_DIR)) || !root_or_warn() {
            return None;
        }
        let storage = Self::from_repo(repo_path);
        let served = storage.serves_repo(repo_path).await;
        if !served {
            tracing::warn!(
                "the workspace is not its own ZFS dataset (a repository created before \
                 ZFS support, or a checkout that copied), so this commit is a full copy; \
                 `gfs storage zfs-workspace` moves it onto one"
            );
        }
        served.then_some(storage)
    }

    /// The adapter for a `gfs storage` action on `path`, or `None` unless
    /// `path` is on ZFS and is the root of its own dataset.
    pub async fn for_path(path: &Path) -> Option<Self> {
        if !is_zfs(path) || !root_or_warn() {
            return None;
        }
        let storage = Self::new();
        storage.is_dataset_root(path).await.then_some(storage)
    }

    /// Destroy the datasets and snapshots gfs created for the repository at
    /// `repo_path`, before its files are removed (see [`teardown_order`]).
    ///
    /// Every destroy is plain, so ZFS refuses anything still in use or still
    /// depended on; an object already gone counts as done. Returns how many
    /// objects were destroyed, or an error naming each one left.
    pub async fn destroy_repo_datasets(&self, repo_path: &Path) -> Result<usize> {
        let gfs_dir = repo_path.join(GFS_DIR);
        if std::fs::symlink_metadata(&gfs_dir).is_ok_and(|m| m.is_symlink()) {
            return Err(StorageError::Internal(format!(
                "'{}' is a symbolic link; its datasets may belong to something else",
                gfs_dir.display()
            )));
        }
        let gfs_dir = std::fs::canonicalize(&gfs_dir).unwrap_or(gfs_dir);
        let filesystems = match self
            .run_capture(&list_filesystems_argv(), "filesystems")
            .await
        {
            Ok(filesystems) => filesystems,
            Err(e) if mounts_at_or_below(&gfs_dir).is_ok_and(|mounts| mounts.is_empty()) => {
                tracing::warn!(error = %e, "ZFS cannot be queried and nothing is mounted here");
                return Ok(0);
            }
            Err(e) => return Err(e),
        };
        let snapshots = self
            .run_capture(&list_snapshot_clones_argv(), "snapshots")
            .await?;
        let order = teardown_order(&gfs_dir.to_string_lossy(), &filesystems, &snapshots);

        let mut destroyed = 0;
        let mut left = Vec::new();
        for name in &order {
            match self.run_ok(&destroy_argv(name), name).await {
                Ok(()) => destroyed += 1,
                Err(StorageError::NotFound(_)) => {}
                Err(e) => left.push(format!("{name} ({e})")),
            }
        }
        if left.is_empty() {
            Ok(destroyed)
        } else {
            Err(StorageError::Internal(format!(
                "could not destroy {} ZFS dataset(s) or snapshot(s): {}",
                left.len(),
                left.join("; ")
            )))
        }
    }

    async fn get_u64(&self, dataset: &str, property: &str) -> Option<u64> {
        let out = self
            .run_capture(&get_value_argv(property, dataset), dataset)
            .await
            .ok()?;
        out.trim().parse::<u64>().ok()
    }

    async fn get_props(
        &self,
        dataset: &str,
        csv: &str,
    ) -> Result<std::collections::HashMap<String, String>> {
        let out = self
            .run_capture(&get_props_argv(csv, dataset), dataset)
            .await?;
        let mut map = std::collections::HashMap::new();
        for line in out.lines() {
            if let Some((prop, val)) = line.split_once('\t') {
                map.insert(prop.to_string(), val.trim().to_string());
            }
        }
        Ok(map)
    }

    /// Snapshot `source_ds` as `@token` then clone it, mounted at `dest`. On a
    /// clone failure the just-taken snapshot is rolled back so nothing leaks.
    async fn snapshot_and_clone(
        &self,
        source_ds: &str,
        token: &str,
        dest: &Path,
    ) -> Result<String> {
        let snap = format!("{source_ds}@{token}");
        let clone_ds = clone_dataset_name(source_ds, token);
        let dest_str = dest.to_string_lossy();

        self.run_ok(&snapshot_argv(&snap), &snap).await?;

        if let Some(parent) = dest.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }

        let clone_res = self
            .run_ok(
                &clone_argv(
                    &snap,
                    &clone_ds,
                    &dest_str,
                    &self.compression,
                    &self.recordsize,
                ),
                &clone_ds,
            )
            .await;
        if let Err(e) = clone_res {
            // Best-effort rollback; plain destroy, never -R.
            let _ = self.run_ok(&destroy_argv(&snap), &snap).await;
            return Err(e);
        }
        Ok(clone_ds)
    }
}

#[async_trait]
impl StoragePort for ZfsStorage {
    #[instrument(skip(self))]
    async fn mount(&self, _id: &VolumeId, mount_point: &Path) -> Result<()> {
        // Datasets are mounted by `zfs clone -o mountpoint`; the directory model
        // needs only the mount point to exist.
        tokio::fs::create_dir_all(mount_point)
            .await
            .map_err(StorageError::Io)
    }

    #[instrument(skip(self))]
    async fn unmount(&self, _id: &VolumeId) -> Result<()> {
        Ok(())
    }

    #[instrument(skip(self))]
    async fn snapshot(&self, id: &VolumeId, options: SnapshotOptions) -> Result<Snapshot> {
        let source = Path::new(&id.0);
        let source_ds = self.dataset_rooted_at(source).await?;

        let dest: PathBuf = match &options.label {
            Some(label) => PathBuf::from(label),
            None => source
                .parent()
                .unwrap_or(source)
                .join(format!("snap-{}", random_token())),
        };
        let dest_str = dest.to_string_lossy().into_owned();

        // Use the commit hash as the snapshot token so `discard_snapshot(hash)`
        // can find it later; fall back to a random token off the commit path.
        let token = hash_from_label(&dest_str).unwrap_or_else(random_token);

        let clone_ds = self.snapshot_and_clone(&source_ds, &token, &dest).await?;
        let size_bytes = self.get_u64(&clone_ds, "referenced").await.unwrap_or(0);

        Ok(Snapshot {
            id: SnapshotId(dest_str),
            volume_id: id.clone(),
            created_at: chrono::Utc::now(),
            size_bytes,
            label: options.label,
        })
    }

    #[instrument(skip(self))]
    async fn clone(
        &self,
        source: &VolumeId,
        target_id: VolumeId,
        options: CloneOptions,
    ) -> Result<VolumeStatus> {
        // Clone from the snapshot directory when given, else the live source.
        // Either is itself a dataset path; snapshot it and clone that, so the
        // branch's cost is only the blocks it later diverges by.
        let src_path = options
            .from_snapshot
            .as_ref()
            .map(|snap| PathBuf::from(&snap.0))
            .unwrap_or_else(|| PathBuf::from(&source.0));
        let source_ds = self.dataset_rooted_at(&src_path).await?;

        let target = Path::new(&target_id.0);
        let token = random_token();
        let clone_ds = self.snapshot_and_clone(&source_ds, &token, target).await?;

        let referenced = self.get_u64(&clone_ds, "referenced").await.unwrap_or(0);
        let used = self.get_u64(&clone_ds, "used").await.unwrap_or(0);
        let available = self.get_u64(&clone_ds, "available").await.unwrap_or(0);

        Ok(VolumeStatus {
            id: target_id.clone(),
            mount_point: Some(target.to_path_buf()),
            status: MountStatus::Mounted,
            size_bytes: referenced.saturating_add(available),
            used_bytes: used,
        })
    }

    #[instrument(skip(self))]
    async fn status(&self, id: &VolumeId) -> Result<VolumeStatus> {
        let ds = self.dataset_for_path(Path::new(&id.0)).await?;
        let props = self
            .get_props(&ds, "used,available,mounted,mountpoint")
            .await?;
        let used: u64 = props.get("used").and_then(|v| v.parse().ok()).unwrap_or(0);
        let available: u64 = props
            .get("available")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let status = match props.get("mounted").map(String::as_str) {
            Some("yes") => MountStatus::Mounted,
            Some("no") => MountStatus::Unmounted,
            _ => MountStatus::Unknown,
        };
        let mount_point = props
            .get("mountpoint")
            .filter(|m| m.starts_with('/'))
            .map(PathBuf::from);

        Ok(VolumeStatus {
            id: id.clone(),
            mount_point,
            status,
            size_bytes: used.saturating_add(available),
            used_bytes: used,
        })
    }

    #[instrument(skip(self))]
    async fn quota(&self, id: &VolumeId) -> Result<Quota> {
        let ds = self.dataset_for_path(Path::new(&id.0)).await?;
        let props = self
            .get_props(&ds, "refquota,quota,referenced,available")
            .await?;
        let num = |k: &str| {
            props
                .get(k)
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0)
        };

        let refquota = num("refquota");
        let quota = num("quota");
        let referenced = num("referenced"); // live data (what refquota bounds)
        let available = num("available");

        // refquota is the live-data limit; fall back to quota, then to the
        // effective capacity when neither is set.
        let limit_bytes = if refquota > 0 {
            refquota
        } else if quota > 0 {
            quota
        } else {
            referenced.saturating_add(available)
        };

        Ok(Quota {
            volume_id: id.clone(),
            limit_bytes,
            used_bytes: referenced,
            free_bytes: available,
        })
    }

    async fn finalize_snapshot(&self, dest: &Path) -> Result<()> {
        // The clone at `dest` is writable; make it read-only like the other
        // Unix adapters so a stored snapshot is not mutated in place.
        let out = Command::new("chmod")
            .args(["-R", "u+rX,u-w,go-rwx"])
            .arg(dest)
            .env("LANG", "C")
            .output()
            .await
            .map_err(StorageError::Io)?;
        if out.status.success() {
            Ok(())
        } else {
            Err(StorageError::Internal(format!(
                "chmod -R u+rX,u-w,go-rwx '{}' failed: {}",
                dest.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    /// Stop at the first regular file: the only question is whether the snapshot
    /// captured anything, and the clone at `dest` is a browsable tree of exactly
    /// what the source dataset held. Mirrors the btrfs adapter.
    async fn captured_any_data(&self, dest: &Path) -> Result<Option<bool>> {
        if !dest.exists() {
            return Ok(None);
        }
        let mut stack = vec![dest.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(_) => return Ok(None),
            };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else {
                    return Ok(None);
                };
                if meta.is_file() {
                    return Ok(Some(true));
                }
                if meta.is_dir() {
                    stack.push(entry.path());
                }
            }
        }
        Ok(Some(false))
    }

    /// Drop a failed commit's snapshot (and the clone it carries), **refusing**
    /// when a branch still depends on it.
    ///
    /// The refusal is structural: every `destroy` here is plain — no `-R`, `-r`
    /// or `-f` — so ZFS's own dependency check rejects the drop and this returns
    /// an error rather than cascading into newer snapshots and clones. Idempotent
    /// when the snapshot is already gone.
    async fn discard_snapshot(&self, snapshot_hash: &str) -> Result<()> {
        let listing = self
            .run_capture(&list_snapshots_argv(), "snapshots")
            .await?;
        let targets: Vec<String> = listing
            .lines()
            .map(str::trim)
            .filter(|name| name.rsplit_once('@').map(|(_, t)| t) == Some(snapshot_hash))
            .map(String::from)
            .collect();

        for snap in targets {
            // The clone this adapter created for the snapshot, if any.
            let clones = self
                .run_capture(&get_value_argv("clones", &snap), &snap)
                .await?;
            let clones = clones.trim();
            if clones != "-" && !clones.is_empty() {
                for clone_ds in clones.split(',').map(str::trim).filter(|c| !c.is_empty()) {
                    // Plain destroy: fails (→ refuse) if a branch has in turn
                    // been cloned off this one.
                    self.run_ok(&destroy_argv(clone_ds), clone_ds).await?;
                }
            }
            // Plain destroy: fails (→ refuse) if any clone still depends on it.
            self.run_ok(&destroy_argv(&snap), &snap).await?;
        }
        Ok(())
    }
}

/// Whether `path` lives on a ZFS dataset — a filesystem-type probe, not a name
/// guess (AC#2). Privilege-free (`statfs`), so selection can call it without
/// root; the actual ZFS commands then surface any missing privilege loudly.
pub fn is_zfs(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("stat")
            .args(["-f", "-c", "%T"])
            .arg(path)
            .output()
            .ok()
            .is_some_and(|out| {
                out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "zfs"
            })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
mod tests;
