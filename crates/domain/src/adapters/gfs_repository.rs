//! GFS implementation of the [`Repository`] port.
//!
//! Delegates all operations to the underlying `repo_layout` helpers and maps
//! `RepoError` to `RepositoryError`. This is the only place in the domain that
//! touches `repo_layout` for layout/config operations.

use std::fs;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::process::Command;

use async_trait::async_trait;

use crate::model::commit::{Commit, CommitWithRefs, FileEntry, NewCommit, file_entry_diff_stats};
use crate::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig, UserConfig};
use crate::model::errors::RepoError;
use crate::model::layout::{GFS_DIR, OBJECTS_DIR, WORKSPACES_DIR};
use crate::ports::repository::{LogOptions, RemoteOptions, Repository, RepositoryError, Result};
use crate::repo_utils::{durable_write, repo_layout, workspace_tree};
use crate::utils::hash::hash_commit;

fn map_err(e: RepoError) -> RepositoryError {
    match e {
        RepoError::RevisionNotFound(rev) => RepositoryError::RevisionNotFound(rev),
        RepoError::NoRepoFound(path) => RepositoryError::NotFound(path.display().to_string()),
        RepoError::AlreadyInitialized(path) => {
            RepositoryError::AlreadyInitialized(path.display().to_string())
        }
        _ => RepositoryError::Internal(e.to_string()),
    }
}

/// Recursively copy directory contents from `src` into `dst` (dst must exist).
fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let source = src.join(".");
        let status = Command::new(crate::utils::system_bin::resolve("cp"))
            .arg("-cRp")
            .arg(&source)
            .arg(dst)
            .env("LANG", "C")
            .status()
            .map_err(std::io::Error::other)?;
        if !status.success() {
            return Err(std::io::Error::other("cp -cRp failed"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        // Report, before the copy, when a restore will duplicate every byte
        // rather than share extents with the snapshot it came from.
        crate::utils::reflink::warn_if_full_copy(src, dst);

        let source = src.join(".");
        let output = Command::new(crate::utils::system_bin::resolve("cp"))
            .args(["--reflink=auto", "-a"])
            .arg(&source)
            .arg(dst)
            .env("LANG", "C")
            .output()
            .map_err(std::io::Error::other)?;
        if output.status.success() {
            return Ok(());
        }

        // On rootless Podman the host user may lack read access to files that are
        // owned by the container UID namespace.  `podman unshare` enters that
        // namespace and retries the copy from there.  This path is used during
        // checkout/restore; commit uses `stream_snapshot` instead.
        // Guard with is_likely_podman_runtime() to avoid entering Podman's UID
        // namespace on Docker hosts where a podman binary may still be installed
        // (which would produce copies with unexpected ownership).
        if is_permission_error_output(&output)
            && is_likely_podman_runtime()
            && run_podman_unshare(&format!(
                "LANG=C {} --reflink=auto -a {}/. {}",
                shell_quote(&crate::utils::system_bin::resolve("cp").to_string_lossy()),
                shell_quote(&src.to_string_lossy()),
                shell_quote(&dst.to_string_lossy())
            ))
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return Ok(());
        }

        Err(command_error("cp --reflink=auto -a failed", &output))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mut file_count = 0;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mut dir_count = 0;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            fs::create_dir_all(&dst_path)?;
            copy_dir_all(&entry.path(), &dst_path)?;
            dir_count += 1;
        } else {
            fs::copy(entry.path(), dst_path)?;
            file_count += 1;
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    tracing::debug!(
        "copy_dir_all: copied {} files and {} dirs from {:?} to {:?}",
        file_count,
        dir_count,
        src,
        dst
    );
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    Ok(())
}

#[cfg(target_os = "linux")]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

#[cfg(target_os = "linux")]
fn run_podman_unshare(script: &str) -> std::io::Result<std::process::Output> {
    Command::new("podman")
        .args(["unshare", "sh", "-lc", script])
        .output()
        .map_err(std::io::Error::other)
}

#[cfg(target_os = "linux")]
fn is_permission_error_output(output: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    stderr.contains("permission denied") || stderr.contains("operation not permitted")
}

/// Read the real UID of the current process from `/proc/self/status`.
/// Used by `is_likely_podman_runtime` to locate the rootless Podman socket path.
#[cfg(target_os = "linux")]
fn get_current_uid() -> Option<u32> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
}

/// Returns `true` when the host is running rootless Podman as the container runtime.
///
/// Checks, in order:
/// 1. `DOCKER_HOST` env var — if it contains "podman" it is set to a Podman socket.
/// 2. `/run/user/<uid>/podman/podman.sock` — rootless Podman per-user socket.
/// 3. `/run/podman/podman.sock` — system-wide (rootful) Podman socket.
///
/// This avoids invoking `podman unshare` on Docker hosts where a `podman` binary
/// may happen to be installed, which would copy files with wrong UID namespace
/// ownership.
#[cfg(target_os = "linux")]
fn is_likely_podman_runtime() -> bool {
    if let Ok(host) = std::env::var("DOCKER_HOST")
        && host.contains("podman")
    {
        return true;
    }
    if let Some(uid) = get_current_uid() {
        let sock = std::path::PathBuf::from(format!("/run/user/{uid}/podman/podman.sock"));
        if sock.exists() {
            return true;
        }
    }
    std::path::Path::new("/run/podman/podman.sock").exists()
}

#[cfg(target_os = "linux")]
fn command_error(prefix: &str, output: &std::process::Output) -> std::io::Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    std::io::Error::other(format!("{prefix}: {detail}"))
}

#[cfg(target_os = "linux")]
fn is_btrfs(path: &Path) -> bool {
    Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(path)
        .output()
        .ok()
        .is_some_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "btrfs"
        })
}

#[cfg(target_os = "linux")]
fn existing_probe_path(path: &Path) -> &Path {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.exists() {
            return candidate;
        }
        current = candidate.parent();
    }
    path
}

#[cfg(target_os = "linux")]
fn is_btrfs_subvolume(path: &Path) -> bool {
    fn has_btrfs_root_inode(path: &Path) -> bool {
        Command::new("stat")
            .args(["-c", "%i"])
            .arg(path)
            .output()
            .ok()
            .is_some_and(|output| {
                output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "256"
            })
    }

    let output = Command::new("btrfs")
        .args(["subvolume", "show"])
        .arg(path)
        .output()
        .ok();

    match output {
        Some(output) if output.status.success() => true,
        Some(output) if is_permission_error_output(&output) => run_podman_unshare(&format!(
            "btrfs subvolume show {}",
            shell_quote(&path.to_string_lossy())
        ))
        .ok()
        .map(|output| output.status.success())
        .unwrap_or_else(|| is_btrfs(path) && has_btrfs_root_inode(path)),
        Some(_) if is_btrfs(path) => has_btrfs_root_inode(path),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn run_btrfs(args: &[&str]) -> std::io::Result<()> {
    let output = Command::new("btrfs").args(args).output()?;
    if output.status.success() {
        Ok(())
    } else if is_permission_error_output(&output) {
        let script = format!(
            "btrfs {}",
            args.iter()
                .map(|arg| shell_quote(arg))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let unshare = run_podman_unshare(&script)?;
        if unshare.status.success() {
            Ok(())
        } else {
            Err(command_error("btrfs command failed", &unshare))
        }
    } else {
        Err(command_error("btrfs command failed", &output))
    }
}

#[cfg(target_os = "linux")]
fn create_btrfs_subvolume(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    run_btrfs(&["subvolume", "create", &path.to_string_lossy()])
}

#[cfg(target_os = "linux")]
fn snapshot_btrfs_subvolume(src: &Path, dst: &Path, read_only: bool) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut args = vec!["subvolume", "snapshot"];
    if read_only {
        args.push("-r");
    }
    let src_path = src.to_string_lossy();
    let dst_path = dst.to_string_lossy();
    args.push(src_path.as_ref());
    args.push(dst_path.as_ref());
    run_btrfs(&args)
}

#[cfg(target_os = "linux")]
fn ensure_workspace_subvolume(path: &Path) -> std::io::Result<()> {
    if is_btrfs_subvolume(path) {
        return Ok(());
    }

    if !path.exists() {
        return create_btrfs_subvolume(path);
    }

    if path.read_dir()?.next().is_some() {
        return Err(std::io::Error::other(format!(
            "cannot convert non-empty workspace directory '{}' into a btrfs subvolume",
            path.display()
        )));
    }

    fs::remove_dir(path)?;
    create_btrfs_subvolume(path)
}

// ---------------------------------------------------------------------------
// ZFS workspace copy-on-write (parity with the btrfs path above)
//
// A ZFS host clones a checkout/branch workspace with `zfs snapshot` + `zfs clone`
// instead of a full copy, exactly as the storage-zfs commit adapter does — but
// shelling `zfs` directly here, like the btrfs code above, not through the
// adapter.
//
// DESTROY SAFETY: the only `zfs destroy` here rolls back a snapshot this code
// just created, and it is always plain — never `-R`/`-r`/`-f`.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
const ZFS_COMPRESSION: &str = "lz4";
#[cfg(target_os = "linux")]
const ZFS_RECORDSIZE: &str = "16K";

#[cfg(target_os = "linux")]
fn is_zfs(path: &Path) -> bool {
    Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(path)
        .output()
        .ok()
        .is_some_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "zfs"
        })
}

#[cfg(target_os = "linux")]
fn run_zfs(args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("zfs").args(args).env("LANG", "C").output()
}

#[cfg(target_os = "linux")]
fn zfs_ok(args: &[&str]) -> std::io::Result<()> {
    let output = run_zfs(args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_error("zfs command failed", &output))
    }
}

#[cfg(target_os = "linux")]
fn zfs_unique_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

/// The dataset whose mountpoint IS `path` (so `path` is a dataset root), or
/// `None` when `path` is merely inside a larger dataset, is not on ZFS, or ZFS
/// cannot be queried (e.g. no privilege). The distinction matters: snapshotting
/// the *containing* dataset would clone the whole repository, not this one
/// workspace/snapshot.
#[cfg(target_os = "linux")]
fn zfs_dataset_rooted_at(path: &Path) -> Option<String> {
    let output = run_zfs(&[
        "list",
        "-H",
        "-o",
        "name,mountpoint",
        &path.to_string_lossy(),
    ])
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let (name, mountpoint) = line.trim().split_once('\t')?;
    let same = fs::canonicalize(mountpoint).ok()? == fs::canonicalize(path).ok()?;
    same.then(|| name.to_string())
}

/// The dataset that contains `path`'s nearest existing ancestor.
#[cfg(target_os = "linux")]
fn zfs_containing_dataset(path: &Path) -> Option<String> {
    let probe = existing_probe_path(path);
    let output = run_zfs(&["list", "-H", "-o", "name", &probe.to_string_lossy()]).ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Resolve the ZFS recordsize for datasets created under `path`: find the repo
/// root (nearest ancestor containing a `.gfs` directory), read its config, and
/// apply the provider-aware default from `zfs_recordsize_for` (an explicit
/// `[storage].recordsize`, else 128K for DuckDB / 16K for Postgres and others).
/// Falls back to [`ZFS_RECORDSIZE`] when no repository or config is found.
#[cfg(target_os = "linux")]
fn zfs_recordsize_for_path(path: &Path) -> String {
    let mut cur = Some(path);
    while let Some(dir) = cur {
        if dir.join(GFS_DIR).is_dir() {
            if let Ok(cfg) = GfsConfig::load(dir) {
                return crate::model::config::zfs_recordsize_for(&cfg);
            }
            break;
        }
        cur = dir.parent();
    }
    ZFS_RECORDSIZE.to_string()
}

/// Copy-on-write `source_ds` to a new dataset mounted at `workspace_path`:
/// `zfs snapshot` + `zfs clone`, with compression and recordsize set EXPLICITLY
/// (a clone inherits them from its dataset-tree parent, not from the origin
/// snapshot — the documented trap). recordsize follows the repo's config /
/// per-provider default via [`zfs_recordsize_for_path`].
#[cfg(target_os = "linux")]
fn zfs_clone_dataset(source_ds: &str, workspace_path: &Path) -> std::io::Result<()> {
    refuse_zfs_unless_root()?;
    if let Some(parent) = workspace_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let token = zfs_unique_token();
    let snap = format!("{source_ds}@gfsco-{token}");
    let clone_ds = match source_ds.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/gfsco-{token}"),
        None => format!("{source_ds}/gfsco-{token}"),
    };
    zfs_ok(&["snapshot", &snap])?;

    let compression = format!("compression={ZFS_COMPRESSION}");
    let recordsize = format!("recordsize={}", zfs_recordsize_for_path(workspace_path));
    let mountpoint = format!("mountpoint={}", workspace_path.to_string_lossy());
    let clone_res = zfs_ok(&[
        "clone",
        "-o",
        &compression,
        "-o",
        &recordsize,
        "-o",
        &mountpoint,
        &snap,
        &clone_ds,
    ]);
    if clone_res.is_err() {
        // Roll back the snapshot we just took — plain destroy, never -R.
        let _ = zfs_ok(&["destroy", &snap]);
    }
    clone_res
}

/// A dataset created without root stays unmounted, and a later root mount
/// (e.g. at boot) would cover the workspace and hide the database, so nothing
/// is created unless gfs runs as root.
#[cfg(target_os = "linux")]
fn refuse_zfs_unless_root() -> std::io::Result<()> {
    if crate::utils::current_user::is_root() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            crate::utils::current_user::ZFS_NEEDS_ROOT,
        ))
    }
}

/// Make `path` its own ZFS dataset, so the commit adapter later snapshots
/// exactly this workspace rather than the dataset that contains it. Mirrors
/// `ensure_workspace_subvolume` for btrfs; no-op when `path` is already a
/// dataset root.
#[cfg(target_os = "linux")]
fn ensure_workspace_dataset(path: &Path) -> std::io::Result<()> {
    if zfs_dataset_rooted_at(path).is_some() {
        return Ok(());
    }
    refuse_zfs_unless_root()?;
    if path.exists() && path.read_dir()?.next().is_some() {
        return Err(std::io::Error::other(format!(
            "cannot convert non-empty workspace directory '{}' into a zfs dataset",
            path.display()
        )));
    }
    let parent_ds = zfs_containing_dataset(path).ok_or_else(|| {
        std::io::Error::other(format!(
            "cannot resolve the ZFS dataset that would contain '{}'",
            path.display()
        ))
    })?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let new_ds = format!("{parent_ds}/gfsws-{}", zfs_unique_token());
    let compression = format!("compression={ZFS_COMPRESSION}");
    let recordsize = format!("recordsize={}", zfs_recordsize_for_path(path));
    let mountpoint = format!("mountpoint={}", path.to_string_lossy());
    zfs_ok(&[
        "create",
        "-o",
        &compression,
        "-o",
        &recordsize,
        "-o",
        &mountpoint,
        &new_ds,
    ])
}

#[cfg(target_os = "linux")]
fn copy_then_swap(ws: &Path, staging: &Path, kept: &Path, new_ds: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fs::set_permissions(staging, fs::Permissions::from_mode(0o700))?;
    copy_dir_all(ws, staging)?;
    let meta = fs::metadata(ws)?;
    fs::set_permissions(staging, meta.permissions())?;
    std::os::unix::fs::chown(staging, Some(meta.uid()), Some(meta.gid()))?;
    let files =
        |dir: &Path| repo_layout::collect_file_entries(dir, "").map_err(std::io::Error::other);
    if files(ws)? != files(staging)? {
        return Err(std::io::Error::other(format!(
            "'{}' changed while it was copied; nothing was moved",
            ws.display()
        )));
    }
    fs::rename(ws, kept)?;
    if let Err(e) = zfs_ok(&["set", &format!("mountpoint={}", ws.display()), new_ds]) {
        let _ = zfs_ok(&["destroy", new_ds]);
        let _ = fs::remove_dir(ws);
        fs::rename(kept, ws)?;
        return Err(e);
    }
    Ok(())
}

/// Move the active workspace of the repository at `repo_path` onto its own
/// ZFS dataset, so its commits become ZFS snapshots and branches made from
/// them get datasets too. The database must be stopped.
///
/// The data is copied into a new dataset mounted beside the workspace and the
/// two trees are compared (path, size, owner, group, mode, mtime) before the
/// swap. The old directory is never deleted: it is kept as `<data>.pre-zfs`,
/// whose path is returned.
#[cfg(target_os = "linux")]
pub fn move_workspace_onto_zfs_dataset(repo_path: &Path) -> std::io::Result<PathBuf> {
    let ws =
        repo_layout::get_active_workspace_data_dir(repo_path).map_err(std::io::Error::other)?;
    if zfs_dataset_rooted_at(&ws).is_some() {
        return Err(std::io::Error::other(format!(
            "'{}' is already its own ZFS dataset",
            ws.display()
        )));
    }
    refuse_zfs_unless_root()?;
    let staging = ws.with_extension("zfs-new");
    let kept = ws.with_extension("pre-zfs");
    if let Some(taken) = [&staging, &kept].into_iter().find(|p| p.exists()) {
        return Err(std::io::Error::other(format!(
            "'{}' already exists; move it away first",
            taken.display()
        )));
    }
    let parent_ds = zfs_containing_dataset(&ws)
        .ok_or_else(|| std::io::Error::other(format!("'{}' is not on ZFS", ws.display())))?;
    let new_ds = format!("{parent_ds}/gfsws-{}", zfs_unique_token());
    zfs_ok(&[
        "create",
        "-o",
        &format!("compression={ZFS_COMPRESSION}"),
        "-o",
        &format!("recordsize={}", zfs_recordsize_for_path(&ws)),
        "-o",
        &format!("mountpoint={}", staging.display()),
        &new_ds,
    ])?;
    let moved = copy_then_swap(&ws, &staging, &kept, &new_ds);
    if moved.is_err() {
        let _ = zfs_ok(&["destroy", &new_ds]);
        let _ = fs::remove_dir(&staging);
    }
    moved?;
    Ok(kept)
}

#[cfg(target_os = "linux")]
fn populate_workspace_from_snapshot(
    snapshot_dir: &Path,
    workspace_path: &Path,
) -> std::io::Result<()> {
    // ZFS: clone the snapshot's dataset to the workspace (copy-on-write, KiB)
    // instead of a full copy. Only when the snapshot dir is its OWN dataset —
    // the commit adapter mounts a clone there, so it is. A failure (e.g. missing
    // privilege) degrades to the copy below rather than breaking the checkout.
    if is_zfs(existing_probe_path(snapshot_dir))
        && let Some(ds) = zfs_dataset_rooted_at(snapshot_dir)
    {
        match zfs_clone_dataset(&ds, workspace_path) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!(
                error = %e,
                snapshot_dir = %snapshot_dir.display(),
                "zfs clone checkout failed; falling back to a full copy, so commits \
                 from this workspace are full copies too"
            ),
        }
    }

    if is_btrfs(existing_probe_path(snapshot_dir)) && is_btrfs_subvolume(snapshot_dir) {
        return snapshot_btrfs_subvolume(snapshot_dir, workspace_path, false);
    }

    fs::create_dir_all(workspace_path)?;
    copy_dir_all(snapshot_dir, workspace_path)
}

#[cfg(not(target_os = "linux"))]
fn populate_workspace_from_snapshot(
    snapshot_dir: &Path,
    workspace_path: &Path,
) -> std::io::Result<()> {
    fs::create_dir_all(workspace_path)?;
    copy_dir_all(snapshot_dir, workspace_path)
}

#[cfg(target_os = "linux")]
fn create_empty_workspace(path: &Path) -> std::io::Result<()> {
    if is_zfs(existing_probe_path(path)) {
        match ensure_workspace_dataset(path) {
            Ok(()) => return Ok(()),
            Err(e) => tracing::warn!(
                error = %e,
                path = %path.display(),
                "could not create a zfs workspace dataset; using a plain directory, \
                 so commits from here are full copies"
            ),
        }
    }

    if is_btrfs(existing_probe_path(path)) {
        return ensure_workspace_subvolume(path);
    }

    fs::create_dir_all(path)
}

#[cfg(not(target_os = "linux"))]
fn create_empty_workspace(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

/// Best-effort permission normalization for workspace directories.
///
/// On some runtimes (notably rootless Podman with user namespace remapping),
/// repository files can be owned by subordinate UIDs that are not chmod-able
/// from the host user. In that case, we continue checkout and let the runtime
/// handle access through its own namespace mapping.
/// Whether this repository's restores come from something other than a
/// filesystem snapshot.
///
/// On the Kubernetes runtime the real restore is a PVC VolumeSnapshot, so
/// `.gfs/snapshots` is legitimately empty and a missing directory says nothing
/// about whether the data survives. Everywhere else, a commit naming a snapshot
/// that is not there means the data is gone.
fn restore_is_not_filesystem_based(repo: &Path) -> bool {
    GfsConfig::load(repo)
        .ok()
        .and_then(|config| config.runtime)
        .map(|runtime| {
            matches!(
                runtime
                    .runtime_provider
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "kubernetes" | "k8s" | "k3s"
            )
        })
        .unwrap_or(false)
}

/// Copy a snapshot into a workspace and leave it ready for a database to start
/// on: stale Postgres lock files removed, and the pre-start ownership repair
/// requested. Checkout restores through this; so does seeding a new repository
/// from another one's snapshot, so the two cannot drift apart.
fn restore_workspace_from_snapshot(
    snapshot_dir: &Path,
    workspace_path: &Path,
) -> std::io::Result<()> {
    populate_workspace_from_snapshot(snapshot_dir, workspace_path)?;
    let _ = fs::remove_file(workspace_path.join("postmaster.pid"));
    let _ = fs::remove_file(workspace_path.join("postmaster.opts"));
    if let Some(marker) = repo_layout::repair_marker_path(workspace_path) {
        let _ = durable_write::write_durable(&marker, b"", None);
    }
    Ok(())
}

fn set_workspace_dir_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let output = Command::new("chmod")
            .arg("-R")
            .arg("0700")
            .arg(path)
            .output()
            .map_err(std::io::Error::other)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let first_line = stderr
                .lines()
                .next()
                .unwrap_or("chmod -R 0700 failed")
                .to_string();

            let is_permission_error = {
                let lower = stderr.to_ascii_lowercase();
                lower.contains("operation not permitted")
                    || lower.contains("permission denied")
                    || lower.contains("not permitted")
            };

            if is_permission_error {
                #[cfg(target_os = "linux")]
                {
                    let unshare = run_podman_unshare(&format!(
                        "chmod -R 0700 {}",
                        shell_quote(&path.to_string_lossy())
                    ));
                    if let Ok(unshare) = unshare
                        && unshare.status.success()
                    {
                        return Ok(());
                    }
                }

                tracing::warn!(
                    workspace_path = %path.display(),
                    error = %first_line,
                    "Checkout: failed to normalize workspace permissions; continuing"
                );
            } else {
                return Err(std::io::Error::other(format!(
                    "chmod -R 0700 failed for '{}': {first_line}",
                    path.display()
                )));
            }
        }
    }
    #[cfg(not(unix))]
    clear_read_only(path)?;
    Ok(())
}

/// Clear the read-only attribute of `path` and of everything under it. A
/// snapshot is made read-only on Windows (`attrib +R`), and a workspace restored
/// from one keeps that attribute, so a database could not write to it. Links
/// are left alone: their target is not part of the workspace.
#[cfg(not(unix))]
fn clear_read_only(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            clear_read_only(&entry?.path())?;
        }
    }
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        // On Windows this clears the read-only attribute only; it grants no one
        // a permission, unlike the Unix mode bits the lint warns about.
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

fn restore_workspace(repo: &Path, commit_hash: &str, workspace_path: &Path) -> Result<()> {
    let commit = repo_layout::get_commit_from_hash(repo, commit_hash).map_err(map_err)?;
    let snapshot_hash = commit.snapshot_hash;
    let snapshot_dir = if snapshot_hash.is_empty() {
        PathBuf::new()
    } else {
        repo_layout::restorable_snapshot_path(repo, &snapshot_hash).map_err(map_err)?
    };

    tracing::info!(
        "Checkout: snapshot_dir={:?}, exists={}",
        snapshot_dir,
        snapshot_dir.exists()
    );
    if snapshot_dir.exists() && snapshot_dir.is_dir() {
        tracing::info!("Checkout: populating workspace from snapshot...");
        restore_workspace_from_snapshot(&snapshot_dir, workspace_path)
            .map_err(RepositoryError::Io)?;
        tracing::info!("Checkout: workspace created");
    } else if snapshot_hash.is_empty() || restore_is_not_filesystem_based(repo) {
        // Two legitimate cases: a commit that records no snapshot at
        // all, and the k8s runtime, where the real restore is a PVC
        // VolumeSnapshot rather than a filesystem one. Seed an empty
        // workspace.
        tracing::debug!(
            "Checkout: no filesystem snapshot for this workspace; seeding empty workspace"
        );
        create_empty_workspace(workspace_path).map_err(RepositoryError::Io)?;
    } else {
        // The commit NAMES a snapshot and it is not there. Seeding an
        // empty workspace here reported success and handed over an
        // empty database: `schema show` still printed the real DDL, so
        // only a query noticed, and a commit taken from that state
        // recorded the emptiness as a legitimate breaking change —
        // `schema diff` called it a table drop. Snapshots are the bulky
        // part of a repository and the first thing a partial copy or a
        // careless backup leaves out.
        return Err(RepositoryError::Internal(format!(
            "commit {} refers to snapshot {} but '{}' does not exist. Its data cannot \
             be restored, so this checkout would silently hand you an empty database. \
             If the repository was copied, copy .gfs/snapshots as well",
            &commit_hash[..7.min(commit_hash.len())],
            &snapshot_hash[..7.min(snapshot_hash.len())],
            snapshot_dir.display()
        )));
    }
    Ok(())
}

/// Concrete implementation of [`Repository`] backed by the GFS on-disk layout.
#[derive(Debug, Default)]
pub struct GfsRepository;

impl GfsRepository {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Repository for GfsRepository {
    async fn seed_head_workspace(&self, repo: &Path, snapshot_dir: &Path) -> Result<()> {
        if !snapshot_dir.is_dir() {
            return Err(RepositoryError::Internal(format!(
                "snapshot '{}' does not exist",
                snapshot_dir.display()
            )));
        }
        let workspace = repo_layout::get_workspace_data_dir_for_head(repo).map_err(map_err)?;
        // A new repository's HEAD workspace exists and is empty. Anything in it
        // would be data this copy is about to mix with, so refuse rather than merge.
        if workspace.exists() {
            let occupied = fs::read_dir(&workspace)
                .map_err(RepositoryError::Io)?
                .next()
                .is_some();
            if occupied {
                return Err(RepositoryError::Internal(format!(
                    "workspace '{}' is not empty; a repository can only be seeded before it holds data",
                    workspace.display()
                )));
            }
            // A btrfs snapshot needs its destination absent.
            fs::remove_dir(&workspace).map_err(RepositoryError::Io)?;
        }
        restore_workspace_from_snapshot(snapshot_dir, &workspace).map_err(RepositoryError::Io)?;
        set_workspace_dir_permissions(&workspace).map_err(RepositoryError::Io)?;
        Ok(())
    }

    async fn init(&self, path: &Path, mount_point: Option<String>) -> Result<()> {
        repo_layout::init_repo_layout(path, mount_point).map_err(map_err)?;

        #[cfg(target_os = "linux")]
        {
            let gfs_dir = path.join(GFS_DIR);
            if is_zfs(&gfs_dir) {
                let workspace_data_dir =
                    repo_layout::get_workspace_data_dir_for_head(path).map_err(map_err)?;
                // Graceful: without ZFS privilege the workspace stays a plain
                // directory rather than failing `init`; commits then copy.
                if let Err(e) = ensure_workspace_dataset(&workspace_data_dir) {
                    tracing::warn!(
                        error = %e,
                        "init: could not create a zfs workspace dataset; commits will be \
                         full copies"
                    );
                }
            } else if is_btrfs(&gfs_dir) {
                let workspace_data_dir =
                    repo_layout::get_workspace_data_dir_for_head(path).map_err(map_err)?;
                ensure_workspace_subvolume(&workspace_data_dir).map_err(RepositoryError::Io)?;
            }
        }

        Ok(())
    }

    async fn discard(&self, path: &Path) -> Result<()> {
        workspace_tree::remove_store(&path.join(GFS_DIR)).map_err(RepositoryError::Io)
    }

    async fn get_workspace_data_dir_for_head(&self, repo: &Path) -> Result<PathBuf> {
        repo_layout::get_workspace_data_dir_for_head(repo).map_err(map_err)
    }

    async fn update_environment_config(
        &self,
        repo: &Path,
        config: EnvironmentConfig,
    ) -> Result<()> {
        repo_layout::update_environment_config(repo, config).map_err(map_err)
    }

    async fn update_runtime_config(&self, repo: &Path, config: RuntimeConfig) -> Result<()> {
        repo_layout::update_runtime_config(repo, config).map_err(map_err)
    }

    async fn clone_repo(&self, _url: &str, _target: &Path) -> Result<()> {
        Err(RepositoryError::Internal("not implemented".into()))
    }

    async fn commit(&self, repo: &Path, new_commit: NewCommit) -> Result<String> {
        // Resolve repo to an absolute path so snapshot_path matches where storage wrote the snapshot.
        let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());

        // Refuse to commit at a detached HEAD before writing anything: a commit must
        // land on a named branch, or it would be unreachable (orphaned). Time-travel
        // and read-only inspection at a detached commit stay allowed; only the write
        // is refused. This is the authoritative guard — every caller of the port
        // reaches the write through here.
        if let Some(commit) = repo_layout::detached_head_commit(&repo).map_err(map_err)? {
            return Err(RepositoryError::DetachedHead(commit));
        }

        // 1. Hash the commit content.
        let commit_hash =
            hash_commit(&new_commit).map_err(|e| RepositoryError::Internal(e.to_string()))?;

        // 2. Build the full Commit struct to persist.
        let mut commit = Commit::from_new_commit(&new_commit, commit_hash.clone());

        // 3. Enrich with database_provider and database_version from repo config.
        if let Ok(config) = GfsConfig::load(&repo)
            && let Some(env) = config.environment
        {
            commit.database_provider = Some(env.database_provider);
            commit.database_version = Some(env.database_version);
        }

        // 4. Enrich with files list, file stats, and snapshot physical size.
        let current_snapshot_path = repo_layout::snapshot_path(&repo, &new_commit.snapshot_hash);
        if current_snapshot_path.exists() {
            if let Ok(size) = repo_layout::directory_physical_size_bytes(&current_snapshot_path) {
                commit.snapshot_size_bytes = Some(size);
            }
            if let Ok(entries) = repo_layout::collect_file_entries(&current_snapshot_path, "") {
                let parent_files: Option<Vec<FileEntry>> = new_commit
                    .parents
                    .as_ref()
                    .and_then(|p| p.first())
                    .and_then(|parent_id| repo_layout::get_commit_from_hash(&repo, parent_id).ok())
                    .and_then(|parent_commit| {
                        repo_layout::get_file_entries_for_commit(&repo, &parent_commit)
                            .ok()
                            .flatten()
                    });
                let (added, deleted, modified) =
                    file_entry_diff_stats(&entries, parent_files.as_deref());
                commit.files_added = Some(added);
                commit.files_deleted = Some(deleted);
                commit.files_modified = Some(modified);
                commit.files_count = Some(entries.len());
                let files_hash =
                    repo_layout::write_files_object(&repo, &entries).map_err(map_err)?;
                commit.files_ref = Some(files_hash);
            }
        }

        // 5. Split hash: first 2 chars → subdirectory, remainder → filename.
        let (dir_part, file_part) = commit_hash.split_at(2);
        let object_dir = repo.join(GFS_DIR).join(OBJECTS_DIR).join(dir_part);
        let object_path = object_dir.join(file_part);

        // 6. Create object directory and write the JSON-serialised commit.
        fs::create_dir_all(&object_dir).map_err(RepositoryError::Io)?;
        let json = serde_json::to_string_pretty(&commit)
            .map_err(|e| RepositoryError::Internal(e.to_string()))?;
        // Durable before the ref names it: the ref advance below is what makes
        // this object reachable, so it must not be able to outlive it.
        durable_write::write_durable(&object_path, json.as_bytes(), None)
            .map_err(RepositoryError::Io)?;

        // 7. Advance the current branch ref to the new commit. HEAD is guaranteed
        // attached to a branch here (a detached HEAD is refused at the top of this
        // method), so the ref advance is unconditional.
        let branch = repo_layout::get_current_branch(&repo).map_err(map_err)?;
        repo_layout::update_branch_ref(&repo, &branch, &commit_hash).map_err(map_err)?;

        tracing::info!(
            "Committed '{}' on branch '{}' → {}",
            new_commit.message,
            branch,
            commit_hash
        );

        Ok(commit_hash)
    }

    async fn checkout(&self, repo: &Path, revision: &str) -> Result<()> {
        // Use canonical repo path so snapshot_dir matches where commit wrote (avoids /var vs /private/var etc.).
        let repo = repo.canonicalize().map_err(RepositoryError::Io)?;

        let revision = revision.trim();
        if revision.is_empty() {
            return Err(RepositoryError::RevisionNotFound("(empty)".to_string()));
        }

        // Resolve revision to full commit hash.
        // Where this lands, decided in one place — `CheckoutRepoUseCase` asks the
        // same function what is about to be overwritten before allowing it.
        let (commit_hash, workspace_path) =
            repo_layout::checkout_target(&repo, revision).map_err(map_err)?;

        repo_layout::refuse_outside_store(&repo, WORKSPACES_DIR, &workspace_path)
            .map_err(map_err)?;

        // Reject initial state: cannot checkout "0".
        if commit_hash == "0" {
            let msg = if repo_layout::is_branch(&repo, revision) {
                format!("cannot checkout: branch '{revision}' has no commits")
            } else {
                "cannot checkout: branch has no commits".to_string()
            };
            return Err(RepositoryError::Internal(msg));
        }

        // Everything between `workspaces/` and the trailing `<n>/data`, not just
        // the last component of it.
        //
        // `file_name()` returns one segment, so a nested branch lost every
        // component but the last: `feature/migration` became `migration`, and
        // HEAD was then written as `ref: refs/heads/migration` while the ref
        // file sat at `refs/heads/feature/migration`. The two disagreed, and
        // `status` reported the truncated name. Nested names are supported
        // elsewhere on purpose -- `validate_branch_name` accepts `team/alpha`,
        // and the deleted-refs layout is keyed by time precisely so `a` and
        // `a/b` can coexist -- and both skill files use `feature/migration` as
        // their worked example.
        let branch_segment = workspace_path
            .parent()
            .and_then(|p| p.parent())
            .and_then(|dir| {
                let base = repo.join(GFS_DIR).join(WORKSPACES_DIR);
                dir.strip_prefix(&base).ok().map(|rel| {
                    rel.components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/")
                })
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "detached".to_string());

        // Always restore from the snapshot. Reusing a workspace that happens to
        // still be on disk made checkout non-deterministic in three ways: a
        // deleted branch's working copy was inherited by a new branch that
        // reused the name; returning to a detached commit gave you whatever you
        // last left in its directory rather than that commit; and uncommitted
        // changes leaked across a branch switch. `Switched to X` now means the
        // workspace holds X.
        //
        // Nothing is discarded silently: `CheckoutRepoUseCase` refuses when the
        // workspace has uncommitted work, and only passes through once the
        // caller has committed it or asked for `--force`.
        tracing::info!(
            "Checkout: workspace_path={:?}, exists={}",
            workspace_path,
            workspace_path.exists()
        );
        // Refuse BEFORE the workspace is removed, not after.
        //
        // The check below used to be reached only when the workspace did not
        // exist, so there was nothing to lose by the time it ran. Mainline then
        // made the restore unconditional -- delete, then repopulate -- and the
        // refusal moved to the far side of `remove_dir_all`. The message it
        // prints tells you to recover by copying `.gfs/snapshots` from wherever
        // the repository came from, while the working copy, which in exactly
        // that scenario is the only surviving copy of the data, has just been
        // deleted.
        //
        // Nothing here mutates the repository, so an early return is safe.
        {
            let commit = repo_layout::get_commit_from_hash(&repo, &commit_hash).map_err(map_err)?;
            let snapshot_hash = &commit.snapshot_hash;
            if !snapshot_hash.is_empty() {
                // On every runtime: the Kubernetes one skips the directory check
                // below, but the restore still splits this hash after the removal.
                let snapshot_dir =
                    repo_layout::restorable_snapshot_path(&repo, snapshot_hash).map_err(map_err)?;
                if !restore_is_not_filesystem_based(&repo) && !snapshot_dir.is_dir() {
                    return Err(RepositoryError::Internal(format!(
                        "commit {} refers to snapshot {} but '{}' does not exist. Its data \
                         cannot be restored, so this checkout would silently hand you an \
                         empty database. The workspace has been left untouched. If the \
                         repository was copied, copy .gfs/snapshots as well",
                        &commit_hash[..7.min(commit_hash.len())],
                        snapshot_hash.chars().take(7).collect::<String>(),
                        snapshot_dir.display()
                    )));
                }
            }
        }

        let set_aside = workspace_tree::set_aside(&repo.join(GFS_DIR), &workspace_path)
            .map_err(RepositoryError::Io)?;
        if workspace_path.exists() {
            // Files restored from a snapshot carry its read-only bits, which
            // `remove_dir_all` will not override.
            let _ = set_workspace_dir_permissions(&workspace_path);
            fs::remove_dir_all(&workspace_path).map_err(RepositoryError::Io)?;
        }
        if let Err(e) = restore_workspace(&repo, &commit_hash, &workspace_path) {
            if let Err(restore) = set_aside.restore() {
                tracing::warn!(error = %restore, "could not put the previous workspace back");
            }
            return Err(e);
        }
        set_aside.discard();
        set_workspace_dir_permissions(&workspace_path).map_err(RepositoryError::Io)?;

        // Update HEAD.
        if branch_segment == "detached" {
            repo_layout::update_head_with_commit(&repo, &commit_hash).map_err(map_err)?;
        } else {
            repo_layout::update_head_with_branch(&repo, &branch_segment).map_err(map_err)?;
        }

        // Point active workspace to the new directory.
        repo_layout::set_active_workspace_data_dir(&repo, &workspace_path).map_err(map_err)?;

        tracing::info!(
            "Checkout {} -> {} ({})",
            revision,
            branch_segment,
            &commit_hash[..7.min(commit_hash.len())]
        );
        Ok(())
    }

    async fn create_branch(&self, repo: &Path, name: &str, commit_hash: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(RepositoryError::RevisionNotFound(
                "(empty branch name)".to_string(),
            ));
        }
        // Every door that creates a branch ends here -- the CLI, the MCP checkout
        // tool, and the data plane, which calls this directly -- so the name rules
        // live here too. Checked only in the CLI, `detached` and `x.lock` were
        // created through every other door.
        crate::repo_utils::branch_name::validate_branch_name(name)
            .map_err(|e| RepositoryError::InvalidBranchName(e.to_string()))?;
        let ref_path = repo_layout::branch_ref_path(repo, name).map_err(map_err)?;
        if let Some(parent) = ref_path.parent() {
            fs::create_dir_all(parent).map_err(RepositoryError::Io)?;
        }
        // No-clobber, not a predicate then a write: `exists()` is false both for
        // "no such ref" and for "could not stat it", so an unreadable ref read as a
        // free name and its tip was replaced. Losing a ref costs the branch *name* --
        // the commits stay findable via `find_commits_by_prefix`.
        //
        // `create_durable` keeps that refusal (it fails with `AlreadyExists`) and
        // adds what `create_new` + `write_all` lacked: the ref appears complete
        // and synced in one step, so neither a reader nor a crash can see it empty.
        match durable_write::create_durable(&ref_path, commit_hash.as_bytes()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(RepositoryError::BranchAlreadyExists(name.to_string()))
            }
            Err(e) => Err(RepositoryError::Io(e)),
        }
    }

    async fn log(&self, repo: &Path, options: LogOptions) -> Result<Vec<CommitWithRefs>> {
        let start = if let Some(ref from) = options.from {
            repo_layout::rev_parse(repo, from).map_err(map_err)?
        } else {
            repo_layout::get_current_commit_id(repo).map_err(map_err)?
        };

        if start == "0" {
            return Ok(vec![]);
        }

        let until_hash = match &options.until {
            Some(u) => Some(repo_layout::rev_parse(repo, u).map_err(map_err)?),
            None => None,
        };

        let mut commits = Vec::new();
        let mut current = start;

        loop {
            if let Some(ref until) = until_hash
                && current == *until
            {
                break;
            }
            if let Some(limit) = options.limit
                && commits.len() >= limit
            {
                break;
            }

            let mut commit = repo_layout::get_commit_from_hash(repo, &current).map_err(map_err)?;
            let parent = commit
                .parents
                .as_ref()
                .and_then(|p| p.first())
                .filter(|p| *p != "0")
                .cloned();
            commit.hash = Some(current.clone());
            let refs = repo_layout::get_refs_pointing_to(repo, &current).map_err(map_err)?;
            commits.push(CommitWithRefs { commit, refs });
            match parent {
                Some(p) => current = p,
                None => break,
            }
        }

        Ok(commits)
    }

    async fn rev_parse(&self, repo: &Path, revision: &str) -> Result<String> {
        repo_layout::rev_parse(repo, revision).map_err(map_err)
    }

    async fn push(&self, _repo: &Path, _options: RemoteOptions) -> Result<()> {
        Err(RepositoryError::Internal("not implemented".into()))
    }

    async fn pull(&self, _repo: &Path, _options: RemoteOptions) -> Result<()> {
        Err(RepositoryError::Internal("not implemented".into()))
    }

    async fn fetch(&self, _repo: &Path, _options: RemoteOptions) -> Result<()> {
        Err(RepositoryError::Internal("not implemented".into()))
    }

    async fn get_current_branch(&self, repo: &Path) -> Result<String> {
        repo_layout::get_current_branch(repo).map_err(map_err)
    }

    async fn get_current_commit_id(&self, repo: &Path) -> Result<String> {
        repo_layout::get_current_commit_id(repo).map_err(map_err)
    }

    async fn detached_head_commit(&self, repo: &Path) -> Result<Option<String>> {
        repo_layout::detached_head_commit(repo).map_err(map_err)
    }

    async fn get_runtime_config(&self, repo: &Path) -> Result<Option<RuntimeConfig>> {
        repo_layout::get_runtime_config(repo).map_err(map_err)
    }

    async fn get_mount_point(&self, repo: &Path) -> Result<Option<String>> {
        repo_layout::get_mount_point(repo).map_err(map_err)
    }

    async fn get_environment_config(&self, repo: &Path) -> Result<Option<EnvironmentConfig>> {
        repo_layout::get_environment_config(repo).map_err(map_err)
    }

    async fn get_user_config(&self, repo: &Path) -> Result<Option<UserConfig>> {
        repo_layout::get_user_config(repo).map_err(map_err)
    }

    async fn ensure_snapshot_path(&self, repo: &Path, hash: &str) -> Result<PathBuf> {
        repo_layout::ensure_snapshot_path(repo, hash).map_err(map_err)
    }

    async fn get_active_workspace_data_dir(&self, repo: &Path) -> Result<PathBuf> {
        repo_layout::get_active_workspace_data_dir(repo).map_err(map_err)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::layout::SNAPSHOTS_DIR;

    /// A workspace restored from a read-only snapshot is writable again, files
    /// and folders at any depth.
    #[cfg(windows)]
    #[test]
    fn a_restored_workspace_is_writable_on_windows() {
        let workspace = tempfile::tempdir().unwrap();
        let nested = workspace.path().join("base").join("1");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("data.db");
        fs::write(&file, b"rows").unwrap();
        for path in [&file, &nested, &workspace.path().join("base")] {
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(path, permissions).unwrap();
        }

        set_workspace_dir_permissions(workspace.path()).unwrap();

        for path in [&file, &nested, &workspace.path().join("base")] {
            assert!(
                !fs::metadata(path).unwrap().permissions().readonly(),
                "{} is still read-only",
                path.display()
            );
        }
        fs::write(&file, b"more rows").unwrap();
    }

    use std::fs;
    use tempfile::TempDir;

    // HEADS_DIR and REFS_DIR are test-only here now: this adapter used to build
    // `refs/heads/<name>` inline in `checkout`, and #76 replaced that with the
    // single-source `checkout_target()`. The tests still assert on the on-disk
    // layout directly, so they keep the constants; the lib no longer needs them.
    use crate::model::layout::{
        CONFIG_FILE, HEAD_FILE, HEADS_DIR, MAIN_BRANCH, REFS_DIR, WORKSPACE_DATA_DIR,
        WORKSPACE_FILE, WORKSPACES_DIR,
    };
    use crate::ports::repository::{LogOptions, Repository};
    use crate::utils::hash::hash_commit;

    /// Initialise a minimal .gfs repo layout (equivalent to `init_repo_layout`).
    fn setup_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let gfs = dir.join(GFS_DIR);
        fs::create_dir_all(&gfs).unwrap();
        fs::write(
            gfs.join(HEAD_FILE),
            format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, MAIN_BRANCH),
        )
        .unwrap();

        let config = r#"version = "0.1.0"
description = "test"
"#;
        fs::write(gfs.join(CONFIG_FILE), config).unwrap();

        let commit_id = "0";
        fs::create_dir_all(gfs.join(REFS_DIR).join(HEADS_DIR)).unwrap();
        fs::write(
            gfs.join(REFS_DIR).join(HEADS_DIR).join(MAIN_BRANCH),
            commit_id,
        )
        .unwrap();

        fs::create_dir_all(gfs.join(OBJECTS_DIR)).unwrap();

        let workspace_data_dir = gfs
            .join(WORKSPACES_DIR)
            .join(MAIN_BRANCH)
            .join(commit_id)
            .join(WORKSPACE_DATA_DIR);
        fs::create_dir_all(&workspace_data_dir).unwrap();

        // Write the WORKSPACE file pointing at the initial data dir.
        fs::write(
            gfs.join(WORKSPACE_FILE),
            workspace_data_dir.to_string_lossy().as_ref(),
        )
        .unwrap();

        tmp
    }

    fn make_new_commit(message: &str, snapshot_hash: &str) -> NewCommit {
        NewCommit::new(
            message.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            snapshot_hash.to_string(),
            None,
        )
    }

    fn make_new_commit_with_parent(
        message: &str,
        snapshot_hash: &str,
        parent: String,
    ) -> NewCommit {
        NewCommit::new(
            message.to_string(),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            "alice".to_string(),
            Some("alice@example.com".to_string()),
            snapshot_hash.to_string(),
            Some(vec![parent]),
        )
    }

    #[tokio::test]
    async fn commit_writes_object_file() {
        let tmp = setup_repo();
        let repo_path = tmp.path();

        let gfs = GfsRepository::new();
        let new_commit = make_new_commit("first commit", "snap-aabbcc");

        let expected_hash = hash_commit(&new_commit).unwrap();
        let returned_hash = gfs.commit(repo_path, new_commit).await.unwrap();

        assert_eq!(returned_hash, expected_hash);

        // Verify object file exists at objects/<2>/<rest>
        let (dir_part, file_part) = expected_hash.split_at(2);
        let object_path = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir_part)
            .join(file_part);
        assert!(
            object_path.exists(),
            "object file should exist at {:?}",
            object_path
        );
    }

    #[tokio::test]
    async fn commit_object_is_valid_json_with_correct_fields() {
        let tmp = setup_repo();
        let repo_path = tmp.path();

        let gfs = GfsRepository::new();
        let new_commit = make_new_commit("json check", "snap-json");

        let hash = gfs.commit(repo_path, new_commit).await.unwrap();

        let (dir_part, file_part) = hash.split_at(2);
        let json_bytes = fs::read(
            repo_path
                .join(GFS_DIR)
                .join(OBJECTS_DIR)
                .join(dir_part)
                .join(file_part),
        )
        .unwrap();

        let commit: crate::model::commit::Commit = serde_json::from_slice(&json_bytes).unwrap();
        assert_eq!(commit.message, "json check");
        assert_eq!(commit.snapshot_hash, "snap-json");
        assert_eq!(commit.author, "alice");
        assert_eq!(commit.hash, Some(hash));
    }

    /// A commit object is read without checking its content against the hash it
    /// is stored under, so a damaged `snapshot_hash` reaches checkout as it is.
    /// `"a"` panicked slicing `[..2]`; it must be an error naming the field.
    #[tokio::test]
    async fn checkout_of_a_commit_with_a_damaged_snapshot_hash_is_an_error_not_a_panic() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();
        let hash = gfs
            .commit(repo_path, make_new_commit("first", "snap-aabbcc"))
            .await
            .unwrap();

        let (dir_part, file_part) = hash.split_at(2);
        let object = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir_part)
            .join(file_part);
        // The third splits fine at byte 2 but cut the error message at byte 7.
        for bad in ["a", "a\u{20ac}", "aaaaaa\u{20ac}"] {
            let mut commit: serde_json::Value =
                serde_json::from_slice(&fs::read(&object).unwrap()).unwrap();
            commit["snapshot_hash"] = serde_json::Value::from(bad);
            fs::write(&object, serde_json::to_vec(&commit).unwrap()).unwrap();

            match gfs.checkout(repo_path, &hash).await {
                Err(RepositoryError::Internal(msg)) => {
                    assert!(msg.contains("snapshot"), "{bad:?}: {msg}")
                }
                other => panic!("{bad:?}: expected a damaged-object error, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checkout_never_replaces_or_reads_a_directory_behind_a_link_in_the_store() {
        for (area, linked) in [
            (WORKSPACES_DIR, "main/0"),
            (WORKSPACES_DIR, "main"),
            (WORKSPACES_DIR, ""),
            (SNAPSHOTS_DIR, ""),
        ] {
            let tmp = setup_repo();
            let repo_path = tmp.path();
            let gfs = GfsRepository::new();
            let snapshot = gfs
                .ensure_snapshot_path(repo_path, "snaabbcc")
                .await
                .unwrap();
            fs::create_dir_all(&snapshot).unwrap();
            fs::write(snapshot.join("rows"), "committed").unwrap();
            gfs.commit(repo_path, make_new_commit("first", "snaabbcc"))
                .await
                .unwrap();
            gfs.checkout(repo_path, "main").await.unwrap();

            let outside = tempfile::tempdir().unwrap();
            let link = repo_path.join(GFS_DIR).join(area).join(linked);
            let link = link.components().collect::<PathBuf>();
            let moved = outside.path().join("moved");
            fs::rename(&link, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &link).unwrap();
            let before = repo_layout::collect_file_entries(outside.path(), "").unwrap();

            gfs.checkout(repo_path, "main")
                .await
                .expect_err("a link out of the store must be refused");

            let after = repo_layout::collect_file_entries(outside.path(), "").unwrap();
            assert_eq!(before, after, "{area}/{linked}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn checkout_never_copies_a_directory_from_outside_the_repository() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("key"), "secret").unwrap();
        let gfs = GfsRepository::new();
        let hash = gfs
            .commit(repo_path, make_new_commit("first", "snap-aabbcc"))
            .await
            .unwrap();
        let (dir_part, file_part) = hash.split_at(2);
        let object = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir_part)
            .join(file_part);
        let linked = repo_path.join(GFS_DIR).join(SNAPSHOTS_DIR).join("ln");
        fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(outside.path(), linked.join("ked")).unwrap();

        for crafted in [format!("aa{}", outside.path().display()), "lnked".into()] {
            let mut commit: serde_json::Value =
                serde_json::from_slice(&fs::read(&object).unwrap()).unwrap();
            commit["snapshot_hash"] = serde_json::Value::from(crafted.clone());
            fs::write(&object, serde_json::to_vec(&commit).unwrap()).unwrap();

            gfs.checkout(repo_path, &hash)
                .await
                .expect_err("a snapshot outside the repository must be refused");
            let (_, workspace) =
                repo_layout::checkout_target(&repo_path.canonicalize().unwrap(), &hash).unwrap();
            assert!(!workspace.join("key").exists(), "{crafted}");
        }
    }

    /// The Kubernetes runtime skips the snapshot-directory check, so a damaged
    /// `snapshot_hash` reached an unguarded `[..2]` after the workspace had been
    /// removed. Seen live: a data-plane node on k3s panicked on `"a"`.
    #[tokio::test]
    async fn on_kubernetes_a_damaged_snapshot_hash_is_refused_before_the_workspace_is_touched() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        fs::write(
            repo_path.join(GFS_DIR).join("config.toml"),
            "version = \"1\"\n[runtime]\nruntime_provider = \"kubernetes\"\n\
             runtime_version = \"1\"\ncontainer_name = \"c\"\n",
        )
        .unwrap();
        let gfs = GfsRepository::new();
        let hash = gfs
            .commit(repo_path, make_new_commit("first", "snap-aabbcc"))
            .await
            .unwrap();
        let (dir_part, file_part) = hash.split_at(2);
        let object = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir_part)
            .join(file_part);
        let (_, workspace) =
            repo_layout::checkout_target(&repo_path.canonicalize().unwrap(), &hash).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let sentinel = workspace.join("PG_VERSION");
        fs::write(&sentinel, "17").unwrap();

        for bad in ["a", "a\u{20ac}"] {
            let mut commit: serde_json::Value =
                serde_json::from_slice(&fs::read(&object).unwrap()).unwrap();
            commit["snapshot_hash"] = serde_json::Value::from(bad);
            fs::write(&object, serde_json::to_vec(&commit).unwrap()).unwrap();

            match gfs.checkout(repo_path, &hash).await {
                Err(RepositoryError::Internal(msg)) => {
                    assert!(msg.contains("snapshot_hash"), "{bad:?}: {msg}")
                }
                other => panic!("{bad:?}: expected a damaged-object error, got {other:?}"),
            }
            assert!(
                sentinel.exists(),
                "{bad:?}: the workspace was removed before the refusal"
            );
        }
    }

    /// The restore seeds an empty workspace for a commit object whose
    /// `snapshot_hash` is empty, but sliced the empty hash first and panicked,
    /// so that branch was unreachable. `commit` cannot write such an object
    /// itself; this edits one, as a damaged or foreign-written object would be.
    #[tokio::test]
    async fn checkout_of_a_commit_object_with_an_empty_snapshot_hash_does_not_panic() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();
        let hash = gfs
            .commit(repo_path, make_new_commit("first", "snap-aabbcc"))
            .await
            .unwrap();
        let (dir_part, file_part) = hash.split_at(2);
        let object = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir_part)
            .join(file_part);
        let mut commit: serde_json::Value =
            serde_json::from_slice(&fs::read(&object).unwrap()).unwrap();
        commit["snapshot_hash"] = serde_json::Value::from("");
        fs::write(&object, serde_json::to_vec(&commit).unwrap()).unwrap();

        gfs.checkout(repo_path, &hash).await.unwrap();
    }

    /// Needs a ref whose `stat` fails but whose bytes are writable -- the state a
    /// predicate cannot see. macOS `deny readattr` gives it; there is no portable
    /// equivalent, since removing +x from the parent blocks the write too and both
    /// shapes then error alike. Skips rather than reporting a pass it did not earn.
    ///
    /// A healthy repository does not work here: a predicate also refuses there.
    #[tokio::test]
    #[cfg_attr(not(target_os = "macos"), ignore = "needs macOS ACLs")]
    async fn a_ref_whose_stat_fails_is_not_overwritten() {
        let temp = setup_repo();
        let repo = temp.path();
        let repository = GfsRepository::new();

        let tip = "a".repeat(64);
        repository.create_branch(repo, "feat", &tip).await.unwrap();
        let ref_path = repo
            .join(GFS_DIR)
            .join(REFS_DIR)
            .join(HEADS_DIR)
            .join("feat");

        let user = String::from_utf8(
            std::process::Command::new("/usr/bin/id")
                .arg("-un")
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let acl = std::process::Command::new("/bin/chmod")
            .args(["+a", &format!("{} deny readattr", user.trim())])
            .arg(&ref_path)
            .status();
        if !matches!(acl, Ok(st) if st.success()) || std::fs::metadata(&ref_path).is_ok() {
            eprintln!("SKIP: could not make the ref unstat-able; nothing exercised");
            return;
        }

        let err = repository
            .create_branch(repo, "feat", &"b".repeat(64))
            .await;
        let _ = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(&ref_path)
            .status();

        assert!(
            err.is_err(),
            "an existing ref must not be replaced: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&ref_path).unwrap(),
            tip,
            "the tip must be exactly as it was"
        );
    }

    #[tokio::test]
    async fn commit_advances_branch_ref() {
        let tmp = setup_repo();
        let repo_path = tmp.path();

        let gfs = GfsRepository::new();
        let new_commit = make_new_commit("advance ref", "snap-ref");

        let hash = gfs.commit(repo_path, new_commit).await.unwrap();

        let ref_content = fs::read_to_string(
            repo_path
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
        )
        .unwrap();
        assert_eq!(ref_content.trim(), hash);
    }

    /// A commit at a detached HEAD is refused (never orphaned): the engine returns
    /// `DetachedHead`, writes no object, and leaves HEAD and the branch ref untouched.
    #[tokio::test]
    async fn commit_at_detached_head_is_refused_and_writes_no_object() {
        fn count_objects(repo: &std::path::Path) -> usize {
            fn walk(d: &std::path::Path) -> usize {
                std::fs::read_dir(d)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| {
                        let p = e.path();
                        if p.is_dir() { walk(&p) } else { 1 }
                    })
                    .sum()
            }
            walk(&repo.join(GFS_DIR).join(OBJECTS_DIR))
        }

        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let first = gfs
            .commit(repo_path, make_new_commit("first", "snap-1"))
            .await
            .unwrap();

        repo_layout::update_head_with_commit(repo_path, &first).unwrap();
        let head_path = repo_path.join(GFS_DIR).join(HEAD_FILE);
        assert_eq!(fs::read_to_string(&head_path).unwrap().trim(), first);

        let objects_before = count_objects(repo_path);
        let main_ref = repo_path
            .join(GFS_DIR)
            .join(REFS_DIR)
            .join(HEADS_DIR)
            .join(MAIN_BRANCH);
        let main_before = fs::read_to_string(&main_ref).unwrap();

        let err = gfs
            .commit(repo_path, make_new_commit("detached-work", "snap-2"))
            .await
            .expect_err("commit at a detached HEAD must be refused");
        assert!(
            matches!(err, RepositoryError::DetachedHead(ref c) if *c == first),
            "expected DetachedHead, got {err:?}",
        );

        assert_eq!(
            count_objects(repo_path),
            objects_before,
            "no new object may be written on a refused commit",
        );
        assert_eq!(
            fs::read_to_string(&head_path).unwrap().trim(),
            first,
            "HEAD must be unchanged",
        );
        assert_eq!(
            fs::read_to_string(&main_ref).unwrap(),
            main_before,
            "main ref must be unchanged",
        );
    }

    /// A branch whose NAME is 64 hex chars (e.g. named after a git SHA) is a
    /// perfectly valid attached branch and must not be mistaken for a detached
    /// HEAD: detection reads the raw HEAD form (`ref: refs/heads/...` vs a bare
    /// hash), not the branch name.
    #[tokio::test]
    async fn commit_on_a_hex_named_branch_is_not_mistaken_for_detached() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let first = gfs
            .commit(repo_path, make_new_commit("first", "snap-1"))
            .await
            .unwrap();

        // Attach HEAD to a branch whose name is 64 hex chars.
        let hex_name = "a".repeat(64);
        gfs.create_branch(repo_path, &hex_name, &first)
            .await
            .unwrap();
        repo_layout::update_head_with_branch(repo_path, &hex_name).unwrap();

        // A commit on that (attached) branch must succeed and advance it.
        let second = gfs
            .commit(repo_path, make_new_commit("second", "snap-2"))
            .await
            .expect("commit on a hex-named branch must not be refused as detached");
        let ref_content = fs::read_to_string(
            repo_path
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(&hex_name),
        )
        .unwrap();
        assert_eq!(ref_content.trim(), second, "the hex-named branch advanced");
    }

    #[tokio::test]
    async fn commit_hash_is_deterministic() {
        let tmp1 = setup_repo();
        let tmp2 = setup_repo();

        let new_commit1 = make_new_commit("deterministic", "snap-det");
        // Build an identical commit for hashing
        let new_commit2 = make_new_commit("deterministic", "snap-det");
        // Force same timestamp by using the same NewCommit data
        // (NewCommit::new sets now(), so we derive the hash from the same struct)
        let hash_direct = hash_commit(&new_commit1).unwrap();

        let gfs = GfsRepository::new();
        let hash_via_commit = gfs.commit(tmp1.path(), new_commit1).await.unwrap();

        // A separately constructed but identical commit won't have the exact same timestamp,
        // so we verify the returned hash matches what hash_commit produces for that commit.
        let hash_via_commit2 = gfs.commit(tmp2.path(), new_commit2).await.unwrap();

        assert_eq!(hash_via_commit, hash_direct);
        // Two commits with different timestamps will have different hashes – that's correct.
        // Just assert both are valid hex strings of length 64.
        assert_eq!(hash_via_commit.len(), 64);
        assert_eq!(hash_via_commit2.len(), 64);
        assert!(hash_via_commit.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn get_current_branch_returns_main_after_init() {
        let tmp = setup_repo();
        let gfs = GfsRepository::new();
        let branch = gfs.get_current_branch(tmp.path()).await.unwrap();
        assert_eq!(branch, "main");
    }

    #[tokio::test]
    async fn get_current_commit_id_returns_zero_on_fresh_repo() {
        let tmp = setup_repo();
        let gfs = GfsRepository::new();
        let id = gfs.get_current_commit_id(tmp.path()).await.unwrap();
        assert_eq!(id, "0");
    }

    // -----------------------------------------------------------------------
    // ensure_snapshot_path tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn ensure_snapshot_path_creates_prefix_dir_and_returns_dest() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let hash = "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890ab";
        let dest = gfs.ensure_snapshot_path(repo_path, hash).await.unwrap();

        // Prefix dir (.gfs/snapshots/ab/) must exist.
        let prefix_dir = repo_path.join(GFS_DIR).join(SNAPSHOTS_DIR).join("ab");
        assert!(prefix_dir.exists(), "prefix dir should have been created");

        // The returned dest path = .gfs/snapshots/ab/<62 chars>.
        let expected = prefix_dir.join(&hash[2..]);
        assert_eq!(dest, expected);
        // The dest directory itself is NOT created yet (cp will create it).
        assert!(
            !dest.exists(),
            "dest dir should not exist yet — cp creates it"
        );
    }

    #[tokio::test]
    async fn ensure_snapshot_path_is_idempotent_for_prefix_dir() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let hash = "aabbcc1234567890aabbcc1234567890aabbcc1234567890aabbcc1234567890aa";
        // Call twice — the prefix dir creation should succeed both times.
        let dest1 = gfs.ensure_snapshot_path(repo_path, hash).await.unwrap();
        let dest2 = gfs.ensure_snapshot_path(repo_path, hash).await.unwrap();
        assert_eq!(dest1, dest2);
    }

    #[tokio::test]
    async fn commit_and_ensure_snapshot_path_together_produce_correct_layout() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        // Simulate the use case: compute hash, ensure path, then commit.
        let snap_ts = chrono::Utc::now();
        let snapshot_hash = crate::utils::hash::hash_snapshot("/vol/main", &snap_ts);

        let snapshot_dest = gfs
            .ensure_snapshot_path(repo_path, &snapshot_hash)
            .await
            .unwrap();

        // Verify the prefix directory was created.
        let prefix_dir = repo_path
            .join(GFS_DIR)
            .join(SNAPSHOTS_DIR)
            .join(&snapshot_hash[..2]);
        assert!(prefix_dir.exists());
        assert_eq!(snapshot_dest, prefix_dir.join(&snapshot_hash[2..]));
        assert_eq!(snapshot_hash.len(), 64);
        assert!(snapshot_hash.chars().all(|c| c.is_ascii_hexdigit()));

        // Now commit with this snapshot hash.
        let new_commit = make_new_commit("layout test", &snapshot_hash);
        let commit_hash = gfs.commit(repo_path, new_commit).await.unwrap();

        // Verify the commit object contains the correct snapshot_hash.
        let (dir, file) = commit_hash.split_at(2);
        let obj_path = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir)
            .join(file);
        let json_bytes = fs::read(obj_path).unwrap();
        let commit: crate::model::commit::Commit = serde_json::from_slice(&json_bytes).unwrap();
        assert_eq!(commit.snapshot_hash, snapshot_hash);
    }

    /// When the snapshot directory exists and contains files, commit populates `files` and
    /// files_added/files_deleted/files_modified from the files array.
    #[tokio::test]
    async fn commit_populates_files_and_stats_when_snapshot_dir_exists() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let snapshot_hash = crate::utils::hash::hash_snapshot("/vol/main", &chrono::Utc::now());
        let snapshot_dest = gfs
            .ensure_snapshot_path(repo_path, &snapshot_hash)
            .await
            .unwrap();
        fs::create_dir_all(&snapshot_dest).unwrap();
        fs::write(snapshot_dest.join("file1"), "a").unwrap();
        fs::write(snapshot_dest.join("file2"), "bb").unwrap();

        let new_commit = make_new_commit("first", &snapshot_hash);
        let commit_hash = gfs.commit(repo_path, new_commit).await.unwrap();

        let (dir, file) = commit_hash.split_at(2);
        let obj_path = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir)
            .join(file);
        let commit: crate::model::commit::Commit =
            serde_json::from_slice(&fs::read(obj_path).unwrap()).unwrap();

        assert!(
            commit.files_ref.is_some(),
            "files_ref should be populated when snapshot exists"
        );
        assert_eq!(
            commit.files_count,
            Some(2),
            "files_count should be total file count"
        );
        let files = repo_layout::get_file_entries_for_commit(repo_path, &commit)
            .unwrap()
            .unwrap();
        assert_eq!(files.len(), 2, "should list both files");
        let paths: Vec<&str> = files.iter().map(|e| e.relative_path.as_str()).collect();
        assert!(paths.contains(&"file1"));
        assert!(paths.contains(&"file2"));
        assert_eq!(commit.files_added, Some(2));
        assert_eq!(commit.files_deleted, Some(0));
        assert_eq!(commit.files_modified, Some(0));
    }

    /// Second commit: diff stats are computed from current vs parent commit's files array.
    #[tokio::test]
    async fn commit_computes_diff_stats_from_files_array() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        // First commit: snapshot with file1 and file2.
        let hash1_ts = chrono::Utc::now();
        let snapshot_hash1 = crate::utils::hash::hash_snapshot("/vol/main", &hash1_ts);
        let dest1 = gfs
            .ensure_snapshot_path(repo_path, &snapshot_hash1)
            .await
            .unwrap();
        fs::create_dir_all(&dest1).unwrap();
        fs::write(dest1.join("file1"), "a").unwrap();
        fs::write(dest1.join("file2"), "bb").unwrap();
        let commit_hash1 = gfs
            .commit(repo_path, make_new_commit("first", &snapshot_hash1))
            .await
            .unwrap();

        // Update branch ref so next commit has a parent (setup_repo leaves ref at "0").
        repo_layout::update_branch_ref(repo_path, MAIN_BRANCH, &commit_hash1).unwrap();

        // Second commit: snapshot with file1 (same), file3 (new), file2 removed.
        let snapshot_hash2 = crate::utils::hash::hash_snapshot("/vol/main", &chrono::Utc::now());
        let dest2 = gfs
            .ensure_snapshot_path(repo_path, &snapshot_hash2)
            .await
            .unwrap();
        fs::create_dir_all(&dest2).unwrap();
        fs::write(dest2.join("file1"), "a").unwrap();
        fs::write(dest2.join("file3"), "ccc").unwrap();

        let new_commit = make_new_commit_with_parent("second", &snapshot_hash2, commit_hash1);
        let commit_hash2 = gfs.commit(repo_path, new_commit).await.unwrap();

        let (dir, file) = commit_hash2.split_at(2);
        let obj_path = repo_path
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir)
            .join(file);
        let commit: crate::model::commit::Commit =
            serde_json::from_slice(&fs::read(obj_path).unwrap()).unwrap();

        assert_eq!(commit.files_added, Some(1), "file3 added");
        assert_eq!(commit.files_deleted, Some(1), "file2 deleted");
        assert_eq!(
            commit.files_modified,
            Some(0),
            "file1 unchanged (same size)"
        );
        let files = repo_layout::get_file_entries_for_commit(repo_path, &commit)
            .unwrap()
            .unwrap();
        assert_eq!(files.len(), 2);
        let paths: Vec<&str> = files.iter().map(|e| e.relative_path.as_str()).collect();
        assert!(paths.contains(&"file1"));
        assert!(paths.contains(&"file3"));
    }

    // -----------------------------------------------------------------------
    // get_active_workspace_data_dir tests
    // -----------------------------------------------------------------------

    /// After `setup_repo` (which writes the WORKSPACE file), the returned path
    /// should match the initial workspace data dir.
    #[tokio::test]
    async fn get_active_workspace_data_dir_returns_workspace_file_path() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let expected = repo_path
            .join(GFS_DIR)
            .join(WORKSPACES_DIR)
            .join(MAIN_BRANCH)
            .join("0")
            .join(WORKSPACE_DATA_DIR);

        let active = gfs.get_active_workspace_data_dir(repo_path).await.unwrap();
        assert_eq!(active, expected, "should return path from WORKSPACE file");
    }

    /// When the WORKSPACE file is absent the method falls back to the workspace
    /// for the current HEAD commit (legacy repos created before this feature).
    #[tokio::test]
    async fn get_active_workspace_data_dir_falls_back_when_workspace_file_missing() {
        let tmp = setup_repo();
        let repo_path = tmp.path();

        // Remove the WORKSPACE file to simulate a legacy repo.
        fs::remove_file(repo_path.join(GFS_DIR).join(WORKSPACE_FILE)).unwrap();

        let gfs = GfsRepository::new();
        let active = gfs.get_active_workspace_data_dir(repo_path).await.unwrap();

        // Fallback: HEAD is "0", so workspace is workspaces/main/0/data.
        let expected = repo_path
            .join(GFS_DIR)
            .join(WORKSPACES_DIR)
            .join(MAIN_BRANCH)
            .join("0")
            .join(WORKSPACE_DATA_DIR);
        assert_eq!(active, expected, "should fall back to HEAD workspace");
    }

    #[tokio::test]
    async fn log_returns_empty_when_at_initial_commit() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let options = LogOptions::default();
        let commits = gfs.log(repo_path, options).await.unwrap();

        assert!(commits.is_empty());
    }

    #[tokio::test]
    async fn log_returns_single_commit() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let new_commit = make_new_commit("first commit", "snap-aa");
        let hash = gfs.commit(repo_path, new_commit).await.unwrap();

        let options = LogOptions::default();
        let commits = gfs.log(repo_path, options).await.unwrap();

        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].commit.hash.as_deref(), Some(hash.as_str()));
        assert_eq!(commits[0].commit.message, "first commit");
    }

    #[tokio::test]
    async fn log_returns_multiple_commits_newest_first() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let hash1 = gfs
            .commit(repo_path, make_new_commit("first", "snap-1"))
            .await
            .unwrap();
        let hash2 = gfs
            .commit(
                repo_path,
                make_new_commit_with_parent("second", "snap-2", hash1.clone()),
            )
            .await
            .unwrap();
        let hash3 = gfs
            .commit(
                repo_path,
                make_new_commit_with_parent("third", "snap-3", hash2.clone()),
            )
            .await
            .unwrap();

        let options = LogOptions::default();
        let commits = gfs.log(repo_path, options).await.unwrap();

        assert_eq!(commits.len(), 3);
        assert_eq!(commits[0].commit.message, "third");
        assert_eq!(commits[0].commit.hash.as_deref(), Some(hash3.as_str()));
        assert_eq!(commits[1].commit.message, "second");
        assert_eq!(commits[1].commit.hash.as_deref(), Some(hash2.as_str()));
        assert_eq!(commits[2].commit.message, "first");
        assert_eq!(commits[2].commit.hash.as_deref(), Some(hash1.as_str()));
    }

    #[tokio::test]
    async fn log_respects_limit() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let hash1 = gfs
            .commit(repo_path, make_new_commit("first", "snap-1"))
            .await
            .unwrap();
        let hash2 = gfs
            .commit(
                repo_path,
                make_new_commit_with_parent("second", "snap-2", hash1.clone()),
            )
            .await
            .unwrap();
        gfs.commit(
            repo_path,
            make_new_commit_with_parent("third", "snap-3", hash2),
        )
        .await
        .unwrap();

        let options = LogOptions {
            limit: Some(2),
            ..Default::default()
        };
        let commits = gfs.log(repo_path, options).await.unwrap();

        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].commit.message, "third");
        assert_eq!(commits[1].commit.message, "second");
    }

    #[tokio::test]
    async fn log_respects_from_branch() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let hash1 = gfs
            .commit(repo_path, make_new_commit("first", "snap-1"))
            .await
            .unwrap();
        let hash2 = gfs
            .commit(
                repo_path,
                make_new_commit_with_parent("second", "snap-2", hash1.clone()),
            )
            .await
            .unwrap();
        gfs.commit(
            repo_path,
            make_new_commit_with_parent("third", "snap-3", hash2),
        )
        .await
        .unwrap();

        let options = LogOptions {
            from: Some("main".to_string()),
            ..Default::default()
        };
        let commits = gfs.log(repo_path, options).await.unwrap();

        assert_eq!(commits.len(), 3);
        assert_eq!(commits[2].commit.hash.as_deref(), Some(hash1.as_str()));
    }

    /// After multiple commits the WORKSPACE file still points to the initial
    /// workspace (not the new HEAD), so snapshots are taken from the correct dir.
    #[tokio::test]
    async fn active_workspace_unchanged_after_commit() {
        let tmp = setup_repo();
        let repo_path = tmp.path();
        let gfs = GfsRepository::new();

        let initial_active = gfs.get_active_workspace_data_dir(repo_path).await.unwrap();

        // Perform two commits — HEAD advances each time.
        for msg in ["first", "second"] {
            let nc = make_new_commit(msg, "snap-xx");
            gfs.commit(repo_path, nc).await.unwrap();
        }

        // HEAD is now at a full 64-char hash, but WORKSPACE is still the same.
        let still_active = gfs.get_active_workspace_data_dir(repo_path).await.unwrap();
        assert_eq!(
            still_active, initial_active,
            "active workspace must not change after commits"
        );
    }

    /// `create_branch` must still refuse an existing ref after moving to
    /// `create_durable`, keep the original tip, and leave no temp behind.
    #[tokio::test]
    async fn create_branch_refuses_an_existing_ref_and_leaves_no_temp() {
        let temp = setup_repo();
        let repo = temp.path();
        let repository = GfsRepository::new();
        let heads = repo.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);

        let tip = "a".repeat(64);
        repository
            .create_branch(repo, "team/feat", &tip)
            .await
            .unwrap();
        let err = repository
            .create_branch(repo, "team/feat", &"b".repeat(64))
            .await;
        assert!(
            matches!(err, Err(RepositoryError::BranchAlreadyExists(_))),
            "{err:?}"
        );
        assert_eq!(fs::read_to_string(heads.join("team/feat")).unwrap(), tip);
        let names: Vec<String> = fs::read_dir(heads.join("team"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["feat".to_string()]);
    }

    /// Without root, a dataset would be created but stay unmounted, so the
    /// ZFS paths refuse before running any `zfs` command and name the cause.
    #[cfg(target_os = "linux")]
    #[test]
    fn zfs_paths_refuse_without_root_and_name_the_cause() {
        if crate::utils::current_user::is_root() {
            eprintln!("skipping: runs as root");
            return;
        }
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        for err in [
            ensure_workspace_dataset(&ws).unwrap_err(),
            zfs_clone_dataset("pool/repo/gfsws-1", &ws).unwrap_err(),
        ] {
            assert_eq!(
                err.to_string(),
                crate::utils::current_user::ZFS_NEEDS_ROOT,
                "must refuse before any zfs command"
            );
        }
        assert!(!ws.exists(), "nothing created");
    }

    /// Live: a plain-directory workspace moves onto its own dataset with its
    /// files, mode and owner intact, and the old directory is kept. Self-skips
    /// unless `GFS_ZFS_TEST_POOL` names a scratch pool; must run as root.
    #[cfg(target_os = "linux")]
    #[test]
    fn zfs_moves_a_plain_workspace_onto_its_own_dataset() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let Ok(pool) = std::env::var("GFS_ZFS_TEST_POOL") else {
            eprintln!("skipping: set GFS_ZFS_TEST_POOL=<scratch pool> to run");
            return;
        };
        let repo_ds = format!("{pool}/mig{}", std::process::id());
        assert!(run_zfs(&["create", &repo_ds]).unwrap().status.success());
        let repo = PathBuf::from(format!("/{repo_ds}"));
        let ws = repo.join(".gfs/workspaces/main/0/data");
        fs::create_dir_all(ws.join("base/1")).unwrap();
        fs::write(repo.join(".gfs/WORKSPACE"), ".gfs/workspaces/main/0/data").unwrap();
        fs::write(ws.join("PG_VERSION"), "17\n").unwrap();
        fs::write(ws.join("base/1/1259"), vec![7u8; 1 << 20]).unwrap();
        fs::set_permissions(&ws, fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::chown(&ws, Some(999), Some(999)).unwrap();

        let kept = move_workspace_onto_zfs_dataset(&repo).expect("move");

        let ds = zfs_dataset_rooted_at(&ws).expect("workspace is now its own dataset");
        eprintln!("moved onto {ds}; old directory kept at {}", kept.display());
        assert!(ds.starts_with(&format!("{repo_ds}/gfsws-")));
        assert_eq!(
            fs::read(ws.join("base/1/1259")).unwrap(),
            vec![7u8; 1 << 20]
        );
        assert_eq!(fs::read_to_string(kept.join("PG_VERSION")).unwrap(), "17\n");
        let meta = fs::metadata(&ws).unwrap();
        assert_eq!((meta.mode() & 0o777, meta.uid()), (0o700, 999));

        assert!(run_zfs(&["destroy", &ds]).unwrap().status.success());
        assert!(run_zfs(&["destroy", &repo_ds]).unwrap().status.success());
    }

    /// Live ZFS checkout copy-on-write, against a real pool. Self-skips unless
    /// `GFS_ZFS_TEST_POOL` names a scratch pool; must run as root. Exercises the
    /// real `populate_workspace_from_snapshot` (checkout restore) and
    /// `create_empty_workspace`.
    ///
    /// SAFETY: every dataset created or destroyed is under `<pool>/`, and every
    /// destroy asserts that prefix and never the pool root.
    #[cfg(target_os = "linux")]
    #[test]
    fn zfs_checkout_restore_is_copy_on_write() {
        let Ok(pool) = std::env::var("GFS_ZFS_TEST_POOL") else {
            eprintln!("skipping: set GFS_ZFS_TEST_POOL=<scratch pool> to run");
            return;
        };
        assert!(!pool.is_empty());
        let prefix = format!("{pool}/");

        fn used_bytes(ds: &str, prop: &str) -> u64 {
            run_zfs(&["get", "-Hp", "-o", "value", prop, ds])
                .ok()
                .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
                .unwrap_or(0)
        }
        let sync = || {
            let _ = Command::new("zpool").args(["sync", &pool]).output();
        };
        let destroy = |name: &str| {
            assert!(
                name.starts_with(&prefix) && name.trim_end_matches('/') != pool,
                "SAFETY: refusing to destroy '{name}'"
            );
            let _ = run_zfs(&["destroy", "-r", name]);
        };

        // A "snapshot dir" = its own dataset, as the commit adapter leaves one.
        let pid = std::process::id();
        let snap_ds = format!("{pool}/co{pid}snap");
        let snap_dir = format!("/{snap_ds}");
        let _ = run_zfs(&["destroy", "-r", &snap_ds]);
        let comp = format!("compression={ZFS_COMPRESSION}");
        let mp = format!("mountpoint={snap_dir}");
        assert!(
            run_zfs(&["create", "-o", &comp, "-o", &mp, &snap_ds])
                .unwrap()
                .status
                .success(),
            "create snapshot dataset"
        );

        // Deterministic incompressible payload so `referenced` is real.
        let payload: Vec<u8> = {
            let mut x: u64 = 0x1234_5678_9abc_def0;
            (0..16 * 1024 * 1024)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x & 0xff) as u8
                })
                .collect()
        };
        let snap_db = Path::new(&snap_dir).join("db.data");
        fs::write(&snap_db, &payload).unwrap();
        sync();

        // THE function under test: a checkout/branch workspace restore.
        let ws = Path::new(&snap_dir)
            .parent()
            .unwrap()
            .join(format!("co{pid}ws"));
        populate_workspace_from_snapshot(Path::new(&snap_dir), &ws).expect("populate");
        sync();

        // It is now its own dataset, copy-on-write: used ~0, referenced ~16 MiB.
        let ws_ds = zfs_dataset_rooted_at(&ws)
            .expect("checkout workspace must be its own zfs dataset (copy-on-write)");
        let used = used_bytes(&ws_ds, "used");
        let referenced = used_bytes(&ws_ds, "referenced");
        eprintln!("checkout workspace {ws_ds}: used={used} referenced={referenced}");
        assert!(
            used < 1024 * 1024,
            "checkout must cost KiB, not the data size (used={used})"
        );
        assert!(
            referenced > 10 * 1024 * 1024,
            "workspace references the data (referenced={referenced})"
        );
        assert_eq!(
            fs::read(ws.join("db.data")).unwrap(),
            payload,
            "DB bytes round-trip intact"
        );

        // Writing the workspace leaves the snapshot dir untouched.
        fs::write(ws.join("db.data"), vec![0xABu8; 4096]).unwrap();
        sync();
        assert_eq!(
            fs::read(&snap_db).unwrap(),
            payload,
            "snapshot dir unchanged after workspace write"
        );

        // A fresh empty workspace also becomes its own dataset.
        let empty = Path::new(&snap_dir)
            .parent()
            .unwrap()
            .join(format!("co{pid}empty"));
        create_empty_workspace(&empty).expect("create_empty_workspace");
        assert!(
            zfs_dataset_rooted_at(&empty).is_some(),
            "an empty workspace must be its own dataset"
        );

        // Teardown (prefix-gated to the scratch pool).
        if let Some(ds) = zfs_dataset_rooted_at(&ws) {
            destroy(&ds);
        }
        if let Some(ds) = zfs_dataset_rooted_at(&empty) {
            destroy(&ds);
        }
        destroy(&snap_ds);
    }

    /// The data plane calls `create_branch` directly (Kubernetes checkout and its
    /// `repo.branch` command), so the name rules must hold here, not only in the
    /// CLI. A refused name leaves nothing under refs/heads.
    #[tokio::test]
    async fn create_branch_refuses_the_names_gfs_branch_refuses() {
        let temp = setup_repo();
        let repo = temp.path();
        let repository = GfsRepository::new();
        let heads = repo.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
        let before: Vec<_> = fs::read_dir(&heads)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let tip = "a".repeat(64);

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
            let result = repository.create_branch(repo, name, &tip).await;
            assert!(
                matches!(result, Err(RepositoryError::InvalidBranchName(_))),
                "{name:?} should be refused, got {result:?}"
            );
        }
        let after: Vec<_> = fs::read_dir(&heads)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(before, after, "a refused name must not leave a ref behind");

        for name in ["team/feat", "v1.2", "feature"] {
            repository
                .create_branch(repo, name, &tip)
                .await
                .unwrap_or_else(|e| panic!("{name:?} should be accepted: {e}"));
        }
    }
}
