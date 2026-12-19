use crate::model::commit::{Commit, FileEntry};
use crate::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig, UserConfig};
use crate::model::errors::RepoError;
use crate::model::layout::{
    BRANCH_WORKSPACE_SEGMENT, CONFIG_FILE, DEFAULT_SHORT_HASH_LEN, DELETED_REFS_DIR,
    DETACHED_WORKSPACE_SEGMENT, GFS_DIR, HEAD_FILE, HEADS_DIR, MAIN_BRANCH, MIN_SHORT_HASH_LEN,
    OBJECTS_DIR, REFS_DIR, SHORT_COMMIT_ID_LEN, SNAPSHOTS_DIR, WORKSPACE_DATA_DIR, WORKSPACE_FILE,
    WORKSPACES_DIR,
};
use crate::repo_utils::durable_write::{is_temp_name, write_durable};
use anyhow::Result;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn validate_repo_layout(gfs_dir: &Path) -> Result<(), RepoError> {
    // Check HEAD file
    tracing::trace!("Checking HEAD file in {}", gfs_dir.display());
    let head_path = gfs_dir.join(HEAD_FILE);
    if !head_path.exists() {
        return Err(RepoError::missing_file(head_path));
    }

    // Check config.toml
    tracing::trace!("Checking config.toml in {}", gfs_dir.display());
    let config_path = gfs_dir.join(CONFIG_FILE);
    if !config_path.exists() {
        return Err(RepoError::missing_file(config_path));
    }
    // Validate config.toml is valid TOML
    tracing::trace!("Validating config.toml in {}", gfs_dir.display());
    let config_content = fs::read_to_string(&config_path).map_err(RepoError::from)?;
    toml::from_str::<toml::Value>(&config_content)
        .map_err(|e| RepoError::InvalidConfig(e.to_string()))?;

    // Check refs/heads/main
    tracing::trace!("Checking refs/heads/main in {}", gfs_dir.display());
    let main_ref = gfs_dir.join(REFS_DIR).join(HEADS_DIR).join(MAIN_BRANCH);
    if !main_ref.exists() {
        return Err(RepoError::missing_file(main_ref));
    }

    // Check objects directory
    tracing::trace!("Checking objects directory in {}", gfs_dir.display());
    let objects_dir = gfs_dir.join(OBJECTS_DIR);
    if !objects_dir.exists() || !objects_dir.is_dir() {
        return Err(RepoError::invalid_layout(
            "objects directory is missing or not a directory".to_string(),
        ));
    }

    // Check workspace data dir for current branch/commit (required after init)
    tracing::trace!(
        "Checking workspace data dir for HEAD in {}",
        gfs_dir.display()
    );
    let repo_path = gfs_dir
        .parent()
        .ok_or_else(|| RepoError::invalid_layout("invalid .gfs path".to_string()))?;
    let workspace_data_dir = get_workspace_data_dir_path(repo_path)?;
    if !workspace_data_dir.exists() || !workspace_data_dir.is_dir() {
        return Err(RepoError::invalid_layout(format!(
            "workspace data directory is missing or not a directory: {}",
            workspace_data_dir.display()
        )));
    }

    Ok(())
}

pub fn init_repo_layout(working_dir: &Path, mount_point: Option<String>) -> Result<(), RepoError> {
    let gfs_dir = working_dir.join(GFS_DIR);

    if gfs_dir.exists() {
        validate_repo_layout(&gfs_dir)?;
        return Err(RepoError::already_initialized(gfs_dir));
    }

    tracing::info!(
        "Initializing new .gfs directory at {}",
        working_dir.display()
    );

    fs::create_dir_all(&gfs_dir).map_err(RepoError::from)?;

    // Create refs/heads directory
    let refs_dir = gfs_dir.join(REFS_DIR).join(HEADS_DIR);
    fs::create_dir_all(&refs_dir).map_err(RepoError::from)?;

    // Create objects directory
    let objects_dir = gfs_dir.join(OBJECTS_DIR);
    fs::create_dir_all(&objects_dir).map_err(RepoError::from)?;

    // Create default workspace for main branch (hosts the database; one persistent dir per branch)
    let workspace_data_dir = gfs_dir
        .join(WORKSPACES_DIR)
        .join(MAIN_BRANCH)
        .join(BRANCH_WORKSPACE_SEGMENT)
        .join(WORKSPACE_DATA_DIR);
    fs::create_dir_all(&workspace_data_dir).map_err(RepoError::from)?;

    // Create base snapshots directory (empty on init; COW folders added via storage impl)
    let snapshots_dir = gfs_dir.join(SNAPSHOTS_DIR);
    fs::create_dir_all(&snapshots_dir).map_err(RepoError::from)?;

    let head_content = format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, MAIN_BRANCH);
    write_durable(&gfs_dir.join(HEAD_FILE), head_content.as_bytes(), None)
        .map_err(RepoError::from)?;

    // Create initial main branch reference (0 = no commits yet)
    let main_ref_path = refs_dir.join(MAIN_BRANCH);
    write_durable(&main_ref_path, BRANCH_WORKSPACE_SEGMENT.as_bytes(), None) // Initial commit hash "0"
        .map_err(RepoError::from)?;

    // Record the active workspace data directory.
    //
    // This file is read by the commit use case so it snapshots the directory
    // where the database is actually running, regardless of how many commits
    // have accumulated since init.  It is updated by checkout / branch
    // operations; commit intentionally leaves it unchanged.
    let workspace_file = gfs_dir.join(WORKSPACE_FILE);
    write_durable(
        &workspace_file,
        workspace_data_dir.to_string_lossy().as_bytes(),
        None,
    )
    .map_err(RepoError::from)?;

    // Create config.toml
    let config = GfsConfig {
        mount_point,
        version: env!("CARGO_PKG_VERSION").to_string(),
        description: "Git For database Systems".to_string(),
        user: None,
        environment: None,
        runtime: None,
        storage: None,
        compute: None,
        deleted_branch_retention_days: None,
    };

    let config_path = gfs_dir.join(CONFIG_FILE);
    let content =
        toml::to_string_pretty(&config).map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
    fs::write(&config_path, content).map_err(RepoError::from)?;

    tracing::info!("Successfully initialized .gfs directory");

    // Set new file marker
    let new_marker_path = gfs_dir.join("new");
    fs::write(&new_marker_path, "").map_err(RepoError::from)?;

    Ok(())
}

pub fn is_new_repo(working_dir: &Path) -> bool {
    let new_marker_path = working_dir.join(GFS_DIR).join("new");
    new_marker_path.exists()
}

pub fn remove_new_marker(working_dir: &Path) {
    let new_marker_path = working_dir.join(GFS_DIR).join("new");
    fs::remove_file(&new_marker_path).unwrap();
}

/// Connection parameters for a provider with an in-process engine.
///
/// There is no host, port or credential to supply — the engine opens a file. It
/// is told which directory the active workspace lives in and derives its own
/// layout from there, so callers never name another provider's files.
pub fn local_connection_params(
    repo_path: &Path,
) -> Result<crate::ports::database_provider::ConnectionParams, RepoError> {
    let data_dir = get_active_workspace_data_dir(repo_path)?;
    Ok(crate::ports::database_provider::ConnectionParams {
        host: String::new(),
        port: 0,
        env: vec![(
            crate::ports::database_provider::LOCAL_DATA_DIR_ENV.to_string(),
            data_dir.to_string_lossy().into_owned(),
        )],
    })
}

/// Return the path recorded in `.gfs/WORKSPACE` — the directory where the
/// database is currently running.
///
/// Resolved against `repo_path`, never against the process working directory.
/// `gfs init .` records a relative value (`./.gfs/workspaces/...`) while
/// `checkout` records an absolute one, so a caller that did not happen to be
/// standing in the repository root used to get a path that does not exist —
/// `gfs commit --path <repo>` failed in the storage adapter with
/// `cp -cRp './.gfs/workspaces/main/0/data' ... No such file or directory`.
/// `Path::join` returns the argument unchanged when it is absolute, so this is
/// correct for both forms.
///
/// Falls back to the workspace for the current HEAD commit when the
/// `WORKSPACE` file does not exist (e.g. repos created before this feature).
pub fn get_active_workspace_data_dir(repo_path: &Path) -> Result<std::path::PathBuf, RepoError> {
    let workspace_file = repo_path.join(GFS_DIR).join(WORKSPACE_FILE);
    if workspace_file.exists() {
        let raw = fs::read_to_string(&workspace_file).map_err(RepoError::from)?;
        let workspace = repo_path.join(raw.trim());
        if is_inside_store(repo_path, WORKSPACES_DIR, &workspace) {
            return Ok(workspace);
        }
        if let Some(moved) = workspace_moved_with_the_repository(repo_path, &workspace) {
            return Ok(moved);
        }
        return Err(RepoError::InvalidLayout(format!(
            "the active workspace '{}' is outside this repository. To copy a repository, use \
             `gfs clone`. To keep using this copy, `gfs checkout --force <branch>` restores the \
             branch's last commit here and drops uncommitted changes",
            workspace.display()
        )));
    }
    // Legacy fallback: derive from current HEAD.
    get_workspace_data_dir_for_head(repo_path)
}

fn workspace_moved_with_the_repository(repo_path: &Path, recorded: &Path) -> Option<PathBuf> {
    if recorded.symlink_metadata().is_ok() {
        return None;
    }
    let marker = Path::new(GFS_DIR).join(WORKSPACES_DIR);
    let old_store = recorded.ancestors().find(|p| p.ends_with(&marker))?;
    let here = repo_path
        .join(marker)
        .join(recorded.strip_prefix(old_store).ok()?);
    (here.is_dir() && is_inside_store(repo_path, WORKSPACES_DIR, &here)).then_some(here)
}

/// Overwrite `.gfs/WORKSPACE` with `path`.
///
/// Called by checkout / branch operations to point the active workspace at a
/// different data directory.
pub fn set_active_workspace_data_dir(
    repo_path: &Path,
    path: &std::path::Path,
) -> Result<(), RepoError> {
    let workspace_file = repo_path.join(GFS_DIR).join(WORKSPACE_FILE);
    write_durable(&workspace_file, path.to_string_lossy().as_bytes(), None).map_err(RepoError::from)
}

pub fn get_current_branch(path: &Path) -> Result<String, RepoError> {
    tracing::trace!("Getting current branch from {}", path.display());
    let gfs_dir = path.join(GFS_DIR);
    let head_content = fs::read_to_string(gfs_dir.join(HEAD_FILE)).map_err(RepoError::from)?;

    let trimmed = head_content.trim();
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(trimmed.to_string())
    } else if let Some(branch) = trimmed.strip_prefix(&format!("ref: {}/{}/", REFS_DIR, HEADS_DIR))
    {
        Ok(branch.trim().to_string())
    } else {
        Err(RepoError::invalid_layout(format!(
            "Invalid HEAD file content: {}",
            head_content
        )))
    }
}

/// `Some(commit)` when HEAD is a raw commit hash (detached); `None` when attached
/// to a branch. Mirrors the HEAD parsing in [`get_current_branch`]. A malformed HEAD
/// (neither a `ref:` line nor exactly 64 hex chars) is reported as `None` (attached)
/// here; the commit path surfaces such corruption separately when it resolves the
/// current commit id, before any write.
pub fn detached_head_commit(path: &Path) -> Result<Option<String>, RepoError> {
    let gfs_dir = path.join(GFS_DIR);
    let head_content = fs::read_to_string(gfs_dir.join(HEAD_FILE)).map_err(RepoError::from)?;
    let trimmed = head_content.trim();
    if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(Some(trimmed.to_string()))
    } else {
        Ok(None)
    }
}

pub fn update_project_mount_point(repo_path: &Path, mount_point: String) -> Result<(), RepoError> {
    tracing::trace!("Updating project mount point to {}", mount_point);
    let mut config = GfsConfig::load(repo_path)?;
    config.mount_point = Some(mount_point);
    config.save(repo_path)?;
    Ok(())
}

pub fn update_runtime_config(
    repo_path: &Path,
    runtime_config: RuntimeConfig,
) -> Result<(), RepoError> {
    tracing::trace!("Updating runtime config to {}", runtime_config);
    let mut config = GfsConfig::load(repo_path)?;
    config.runtime = Some(runtime_config);
    config.save(repo_path)?;
    Ok(())
}

pub fn update_environment_config(
    repo_path: &Path,
    environment_config: EnvironmentConfig,
) -> Result<(), RepoError> {
    tracing::trace!(
        "Updating environment config: provider={}, version={}",
        environment_config.database_provider,
        environment_config.database_version
    );
    let mut config = GfsConfig::load(repo_path)?;
    config.environment = Some(environment_config);
    config.save(repo_path)?;
    Ok(())
}

pub fn get_runtime_config(repo_path: &Path) -> Result<Option<RuntimeConfig>, RepoError> {
    let config = GfsConfig::load(repo_path)?;
    Ok(config.runtime)
}

pub fn get_mount_point(repo_path: &Path) -> Result<Option<String>, RepoError> {
    let config = GfsConfig::load(repo_path)?;
    let on_kubernetes = config
        .runtime
        .as_ref()
        .is_some_and(|r| crate::model::config::is_kubernetes_provider(&r.runtime_provider));
    if let Some(mount_point) = &config.mount_point
        && !on_kubernetes
        && !is_inside_store(repo_path, WORKSPACES_DIR, &repo_path.join(mount_point))
    {
        return Err(RepoError::InvalidLayout(format!(
            "mount_point '{mount_point}' in .gfs/config.toml is outside this repository's \
             workspaces; refusing to commit it"
        )));
    }
    Ok(config.mount_point)
}

pub fn get_environment_config(repo_path: &Path) -> Result<Option<EnvironmentConfig>, RepoError> {
    let config = GfsConfig::load(repo_path)?;
    Ok(config.environment)
}

pub fn get_user_config(repo_path: &Path) -> Result<Option<UserConfig>, RepoError> {
    let config = GfsConfig::load(repo_path)?;
    Ok(config.user)
}

/// Read user identity from `git config` (local → global → system).
/// Returns a `UserConfig` whose fields are `None` when git is unavailable
/// or no value is configured.
pub fn get_git_user_config() -> UserConfig {
    UserConfig {
        name: run_git_config("user.name"),
        email: run_git_config("user.email"),
    }
}

fn run_git_config(key: &str) -> Option<String> {
    std::process::Command::new("git")
        .args(["config", key])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                String::from_utf8(o.stdout)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            }
        })
}

/// Create `.gfs/snapshots/<first 2 chars of hash>/<remaining 62 chars>/` and
/// return the full destination path.
///
/// The parent two-char prefix directory is created if it does not already exist.
/// The returned path is the directory where the COW copy of the workspace data
/// should be written (it must not exist yet when `cp -cRp` is invoked).
pub fn ensure_snapshot_path(repo_path: &Path, hash: &str) -> Result<std::path::PathBuf, RepoError> {
    let (prefix, rest) = hash.split_at(2);
    let prefix_dir = repo_path.join(GFS_DIR).join(SNAPSHOTS_DIR).join(prefix);
    if repo_path.join(GFS_DIR).exists() {
        refuse_outside_store(repo_path, SNAPSHOTS_DIR, &prefix_dir)?;
    }
    fs::create_dir_all(&prefix_dir).map_err(RepoError::from)?;
    Ok(prefix_dir.join(rest))
}

/// Return the filesystem path of a snapshot directory for the given hash.
/// Does not create the directory; use [`ensure_snapshot_path`] for that.
pub fn snapshot_path(repo_path: &Path, hash: &str) -> PathBuf {
    let (prefix, rest) = hash.split_at(2);
    repo_path
        .join(GFS_DIR)
        .join(SNAPSHOTS_DIR)
        .join(prefix)
        .join(rest)
}

pub fn stored_snapshot_path(repo_path: &Path, hash: &str) -> Result<PathBuf, RepoError> {
    let (prefix, rest) = split_stored_hash("snapshot_hash", hash)?;
    Ok(repo_path
        .join(GFS_DIR)
        .join(SNAPSHOTS_DIR)
        .join(prefix)
        .join(rest))
}

pub fn restorable_snapshot_path(repo_path: &Path, hash: &str) -> Result<PathBuf, RepoError> {
    let snapshot = stored_snapshot_path(repo_path, hash)?;
    refuse_outside_store(repo_path, SNAPSHOTS_DIR, &snapshot)?;
    Ok(snapshot)
}

fn resolved_location(path: &Path) -> Option<PathBuf> {
    let existing = path.ancestors().find(|p| p.symlink_metadata().is_ok())?;
    let missing = path.strip_prefix(existing).ok()?;
    let only_names = missing
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    let real = fs::canonicalize(existing).ok()?;
    only_names.then(|| real.join(missing))
}

pub fn resolves_within(path: &Path, root: &Path) -> bool {
    resolved_location(path).is_some_and(|real| real.starts_with(root))
}

fn is_inside_store(repo_path: &Path, area: &str, path: &Path) -> bool {
    let repo_path = if repo_path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        repo_path
    };
    fs::canonicalize(repo_path.join(GFS_DIR))
        .is_ok_and(|store| resolves_within(path, &store.join(area)))
}

pub fn refuse_outside_store(repo_path: &Path, area: &str, path: &Path) -> Result<(), RepoError> {
    if is_inside_store(repo_path, area, path) {
        return Ok(());
    }
    Err(RepoError::InvalidLayout(format!(
        "'{}' leads outside the repository's own .gfs/{area} through a link; refusing to use it",
        path.display()
    )))
}

/// Returns the canonical path for the `.needs-repair` marker file associated
/// with the workspace whose data directory is at `workspace_data_dir`.
///
/// The marker is written after a `stream_snapshot` fallback commit (which does
/// not preserve original file ownership) and is consumed by checkout to trigger
/// a pre-start `chown` repair before the database container boots.
///
/// Returns `None` when `workspace_data_dir` has no parent (e.g. `/` or a bare
/// component), so callers skip the marker write rather than placing `.needs-repair`
/// inside the database data directory itself.
///
/// **Always use this function** — never compute `parent().join(".needs-repair")`
/// inline, as the three write/read sites must agree on the exact path.
pub fn repair_marker_path(workspace_data_dir: &Path) -> Option<PathBuf> {
    workspace_data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join(".needs-repair"))
}

/// Logical size of a directory tree (sum of file lengths in bytes).
pub fn directory_logical_size_bytes(dir: &Path) -> Result<u64, RepoError> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir).map_err(RepoError::from)? {
        let entry = entry.map_err(RepoError::from)?;
        let ty = entry.file_type().map_err(RepoError::from)?;
        if ty.is_dir() {
            total += directory_logical_size_bytes(&entry.path())?;
        } else {
            total += entry.metadata().map_err(RepoError::from)?.len();
        }
    }
    Ok(total)
}

/// Bytes this directory tree *references*, as `du -s` would report them.
///
/// On Unix this is the sum of allocated 512-byte blocks per file. **It is not
/// the space that removing the tree would free**, and the two differ by however
/// much the tree shares with something else.
///
/// Every filesystem GFS runs on shares blocks. On APFS a snapshot is a
/// `clonefile` of the workspace; on ZFS — which is what the Kubernetes backend
/// sits on — a snapshot shares by construction. Measured: a 20 MB file cloned
/// with `cp -c` reports `st_blocks = 39064` on *both* copies, so this function
/// returns 20 MB for each while the volume grew by nothing. ZFS names the same
/// distinction explicitly: this is `referenced`, not `used`.
///
/// **Never sum this across snapshots and call the total reclaimable.** Doing so
/// counts every shared block once per sharer. On a real pool that over-reported
/// 35 snapshots as 1.4 GB when the entire pool held 767 MB.
///
/// It is the right number for "how big is this tree", which is what `du`
/// answers and what a single commit's `snapshot_size_bytes` records. It is the
/// wrong number for "how much would I get back".
#[cfg(unix)]
pub fn directory_physical_size_bytes(dir: &Path) -> Result<u64, RepoError> {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0u64;
    for entry in fs::read_dir(dir).map_err(RepoError::from)? {
        let entry = entry.map_err(RepoError::from)?;
        let ty = entry.file_type().map_err(RepoError::from)?;
        if ty.is_dir() {
            total += directory_physical_size_bytes(&entry.path())?;
        } else {
            let blocks = entry.metadata().map_err(RepoError::from)?.blocks();
            total += blocks * 512;
        }
    }
    Ok(total)
}

#[cfg(not(unix))]
/// Physical size: not available on this platform; returns logical size.
pub fn directory_physical_size_bytes(dir: &Path) -> Result<u64, RepoError> {
    directory_logical_size_bytes(dir)
}

/// Result of comparing two snapshot directories: (added, deleted, modified) relative paths.
pub struct SnapshotDiff {
    pub added: Vec<String>,
    pub deleted: Vec<String>,
    pub modified: Vec<String>,
}

fn collect_file_paths(dir: &Path, rel_prefix: &str) -> Result<Vec<String>, RepoError> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).map_err(RepoError::from)? {
        let entry = entry.map_err(RepoError::from)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel_path = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel_prefix, name)
        };
        let ty = entry.file_type().map_err(RepoError::from)?;
        if ty.is_dir() {
            paths.extend(collect_file_paths(&entry.path(), &rel_path)?);
        } else {
            paths.push(rel_path);
        }
    }
    Ok(paths)
}

/// Collect a flattened list of all files under `dir` with metadata (relative path, size, owner, group, permissions).
/// Paths are relative to the given directory (e.g. workspace `data/`). Result is sorted by relative_path.
pub fn collect_file_entries(dir: &Path, rel_prefix: &str) -> Result<Vec<FileEntry>, RepoError> {
    let mut entries = Vec::new();
    collect_file_entries_into(dir, rel_prefix, &mut entries)?;
    entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(entries)
}

fn collect_file_entries_into(
    dir: &Path,
    rel_prefix: &str,
    out: &mut Vec<FileEntry>,
) -> Result<(), RepoError> {
    for entry in fs::read_dir(dir).map_err(RepoError::from)? {
        let entry = entry.map_err(RepoError::from)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel_path = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", rel_prefix, name)
        };
        let ty = entry.file_type().map_err(RepoError::from)?;
        if ty.is_dir() {
            collect_file_entries_into(&entry.path(), &rel_path, out)?;
        } else {
            let meta = entry.metadata().map_err(RepoError::from)?;
            let file_size = meta.len();
            let (owner, group, permissions) = file_metadata_owner_group_mode(&meta);
            // mtime comes from the stat already taken for size and mode, so it is
            // free. Size alone cannot see a write that replaces bytes in place.
            let file_attributes = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| crate::model::commit::FileAttrs {
                    mtime_ns: Some(d.as_nanos() as u64),
                });
            out.push(FileEntry {
                relative_path: rel_path,
                file_size,
                owner,
                group,
                permissions,
                file_attributes,
            });
        }
    }
    Ok(())
}

#[cfg(unix)]
fn file_metadata_owner_group_mode(
    meta: &std::fs::Metadata,
) -> (Option<String>, Option<String>, Option<String>) {
    use std::os::unix::fs::MetadataExt;
    let owner = Some(meta.uid().to_string());
    let group = Some(meta.gid().to_string());
    let permissions = Some(format!("{:o}", meta.mode() & 0o7777));
    (owner, group, permissions)
}

#[cfg(not(unix))]
fn file_metadata_owner_group_mode(
    _meta: &std::fs::Metadata,
) -> (Option<String>, Option<String>, Option<String>) {
    (None, None, None)
}

fn files_content_eq(a: &Path, b: &Path) -> std::io::Result<bool> {
    let aa = fs::read(a)?;
    let bb = fs::read(b)?;
    Ok(aa == bb)
}

/// Compare parent and current snapshot directories. Returns lists of relative paths
/// for added, deleted, and modified files. If `parent_dir` is `None` or does not exist,
/// all files in `current_dir` are considered added.
pub fn snapshot_diff(
    parent_dir: Option<&Path>,
    current_dir: &Path,
) -> Result<SnapshotDiff, RepoError> {
    let current_paths = collect_file_paths(current_dir, "")?;
    let current_set: HashSet<String> = current_paths.iter().cloned().collect();

    let (parent_paths, parent_set) = match parent_dir {
        Some(p) if p.exists() => {
            let paths = collect_file_paths(p, "")?;
            let set: HashSet<String> = paths.iter().cloned().collect();
            (paths, set)
        }
        _ => {
            return Ok(SnapshotDiff {
                added: current_paths,
                deleted: Vec::new(),
                modified: Vec::new(),
            });
        }
    };

    let parent_path = parent_dir.unwrap();
    let added: Vec<String> = current_paths
        .iter()
        .filter(|p| !parent_set.contains(*p))
        .cloned()
        .collect();
    let deleted: Vec<String> = parent_paths
        .iter()
        .filter(|p| !current_set.contains(*p))
        .cloned()
        .collect();
    let modified: Vec<String> = parent_paths
        .iter()
        .filter(|p| {
            current_set.contains(*p)
                && files_content_eq(&parent_path.join(p), &current_dir.join(p))
                    .map(|eq| !eq)
                    .unwrap_or(false)
        })
        .cloned()
        .collect();

    Ok(SnapshotDiff {
        added,
        deleted,
        modified,
    })
}

/// Split a 64-hex object hash into its `<2>/<62>` storage path parts.
///
/// Guarded, because `str::split_at` panics on a boundary past the end and the
/// value that reaches here is not always a hash. A repository with no commits
/// records the sentinel `"0"` as its current commit, so `gfs schema show HEAD`
/// on a fresh repo — step two of the documented workflow — reached
/// `"0".split_at(2)` and took the whole process down with
/// `end byte index 2 is out of bounds for string of length 1`. Over MCP that
/// was worse than a crash: the panic unwound the request while the server
/// stayed up, so the call was never answered and the client waited forever.
///
/// Returning `RevisionNotFound` instead turns it into the same error every
/// other bad revision produces.
pub fn split_object_hash(hash: &str) -> Result<(&str, &str), RepoError> {
    if hash.len() < 3 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(if hash == "0" {
            RepoError::NoCommitsYet
        } else {
            RepoError::RevisionNotFound(hash.to_string())
        });
    }
    Ok(hash.split_at(2))
}

/// Split a hash read out of a stored object (a commit's `files_ref`,
/// `snapshot_hash`, `schema_hash`) into its `<2>/<rest>` path parts.
///
// Not limited to hex: older repositories keep whatever names their commits recorded.
pub(crate) fn split_stored_hash<'a>(
    field: &str,
    hash: &'a str,
) -> Result<(&'a str, &'a str), RepoError> {
    let is_plain_name = hash.len() > 2
        && hash
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !is_plain_name {
        return Err(RepoError::InvalidLayout(format!(
            "{field} '{}' is not an object hash; the object that records it is damaged",
            hash.escape_debug()
        )));
    }
    Ok(hash.split_at(2))
}

pub fn get_commit_from_hash(repo_path: &Path, commit_hash: &str) -> Result<Commit, RepoError> {
    tracing::trace!("Getting commit from hash {}", commit_hash);

    let objects_dir = repo_path.join(GFS_DIR).join(OBJECTS_DIR);
    let (dir_part, file_part) = split_object_hash(commit_hash)?;
    let object_path = objects_dir.join(dir_part).join(file_part);
    let commit_json = fs::read_to_string(object_path).map_err(RepoError::from)?;

    let commit: Commit =
        serde_json::from_str(&commit_json).map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
    Ok(commit)
}

/// Walk back N generations from a commit following first-parent history.
/// Returns the ancestor commit hash, or error if path doesn't exist.
///
/// - `start_commit`: Starting commit hash (must be valid)
/// - `generations`: Number of parents to traverse (0 returns start_commit)
///
/// Returns `RepoError::RevisionNotFound` if ancestry path is too short.
pub fn get_ancestor_commit(
    repo_path: &Path,
    start_commit: &str,
    generations: usize,
) -> Result<String, RepoError> {
    if generations == 0 {
        return Ok(start_commit.to_string());
    }

    let mut current = start_commit.to_string();

    for generation_idx in 0..generations {
        // Handle special "0" marker (initial commit has no parent)
        if current == "0" {
            return Err(RepoError::RevisionNotFound(format!(
                "{}~{}: commit has no parent (reached initial commit at generation {})",
                start_commit, generations, generation_idx
            )));
        }

        // Load current commit
        let commit = get_commit_from_hash(repo_path, &current)?;

        // Get first parent
        let parent = commit
            .parents
            .as_ref()
            .and_then(|p| p.first())
            .ok_or_else(|| {
                RepoError::RevisionNotFound(format!(
                    "{}~{}: commit {} has no parent (generation {})",
                    start_commit, generations, current, generation_idx
                ))
            })?;

        // Check if parent is "0" (initial commit marker)
        if parent == "0" {
            return Err(RepoError::RevisionNotFound(format!(
                "{}~{}: reached initial commit at generation {} (parent is 0)",
                start_commit, generations, generation_idx
            )));
        }

        current = parent.clone();
    }

    Ok(current)
}

/// Deterministic bincode config for file entries (must match hash::hash_file_entries).
fn files_bincode_config() -> bincode::config::Configuration {
    bincode::config::standard()
}

/// Write the file entries list as a binary object under `.gfs/objects/<2>/<62>`.
/// Returns the content hash (64-char hex). Same layout as commit objects.
pub fn write_files_object(repo_path: &Path, entries: &[FileEntry]) -> Result<String, RepoError> {
    let bytes = bincode::serde::encode_to_vec(entries, files_bincode_config())
        .map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
    let hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        format!("{:x}", hasher.finalize())
    };
    let (dir_part, file_part) = hash.split_at(2);
    let object_dir = repo_path.join(GFS_DIR).join(OBJECTS_DIR).join(dir_part);
    fs::create_dir_all(&object_dir).map_err(RepoError::from)?;
    write_durable(&object_dir.join(file_part), &bytes, None).map_err(RepoError::from)?;
    Ok(hash)
}

/// Read the file entries list from the object store by its content hash.
/// Decode a file-list object from raw bytes.
///
/// Asserts the whole buffer was consumed. `decode_from_slice` stops at the end
/// of the value and reports how far it got; ignoring that lets a blob which
/// merely *begins* with something bincode-shaped decode successfully, which
/// matters when the caller is trying to identify an unknown file rather than
/// read one it already trusts.
pub fn decode_file_entries(bytes: &[u8]) -> Result<Vec<FileEntry>, RepoError> {
    let (entries, read): (Vec<FileEntry>, usize) =
        bincode::serde::decode_from_slice(bytes, files_bincode_config())
            .map_err(|e| RepoError::InvalidConfig(e.to_string()))?;
    if read != bytes.len() {
        return Err(RepoError::InvalidConfig(format!(
            "trailing bytes after the file list ({read} of {} consumed)",
            bytes.len()
        )));
    }
    Ok(entries)
}

pub fn get_file_entries_by_ref(
    repo_path: &Path,
    files_ref: &str,
) -> Result<Vec<FileEntry>, RepoError> {
    let objects_dir = repo_path.join(GFS_DIR).join(OBJECTS_DIR);
    let (dir_part, file_part) = split_stored_hash("files_ref", files_ref)?;
    let object_path = objects_dir.join(dir_part).join(file_part);
    let bytes = fs::read(object_path).map_err(RepoError::from)?;
    bincode::serde::decode_from_slice(&bytes, files_bincode_config())
        .map_err(|e| RepoError::InvalidConfig(e.to_string()))
        .map(|(entries, _)| entries)
}

/// Resolve the file list for a commit. Returns `Some(entries)` if `files_ref` is set, else `None`.
pub fn get_file_entries_for_commit(
    repo_path: &Path,
    commit: &Commit,
) -> Result<Option<Vec<FileEntry>>, RepoError> {
    match &commit.files_ref {
        Some(hash) => get_file_entries_by_ref(repo_path, hash).map(Some),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Schema Object Storage
// ---------------------------------------------------------------------------

/// Write schema object to `.gfs/objects/<2>/<62>/` directory containing:
/// - `schema.json`: Structured metadata from DatasourceMetadata
/// - `schema.sql`: Native DDL dump (pg_dump --schema-only or mysqldump --no-data)
///
/// Returns the 64-char SHA-256 hash computed from schema.json content.
pub fn write_schema_object(
    repo_path: &Path,
    schema_metadata: &crate::model::datasource::DatasourceMetadata,
    schema_sql: &str,
) -> Result<String, RepoError> {
    use sha2::{Digest, Sha256};

    // 1. Serialize schema.json
    let schema_json = serde_json::to_string_pretty(schema_metadata)
        .map_err(|e| RepoError::InvalidConfig(format!("failed to serialize schema: {}", e)))?;

    // 2. Name the object after EVERYTHING it stores, not just half of it.
    //
    //    The hash covered `schema.json` alone while the directory it names also
    //    holds `schema.sql`. Two commits whose structured metadata matches but
    //    whose DDL differs — a dropped CHECK constraint, a changed foreign-key
    //    action, a rewritten trigger body, a different collation — therefore
    //    landed in the SAME directory, and the second write REPLACED the first
    //    commit's `schema.sql`. `gfs schema show <old-commit>` then returned
    //    the newer schema: a stored artefact changing retroactively, with
    //    nothing to indicate it.
    //
    //    Including the DDL makes the name identify the content, which is what a
    //    content-addressed store is for. A separator keeps the two fields from
    //    running together, so a byte moved from the end of one to the start of
    //    the other cannot produce the same digest.
    let mut hasher = Sha256::new();
    hasher.update(schema_json.as_bytes());
    hasher.update(b"\0schema.sql\0");
    hasher.update(schema_sql.as_bytes());
    let hash = format!("{:x}", hasher.finalize());

    // 3. Create directory: objects/<2>/<62>/
    let (dir_part, file_part) = hash.split_at(2);
    let schema_dir = repo_path
        .join(GFS_DIR)
        .join(OBJECTS_DIR)
        .join(dir_part)
        .join(file_part);
    fs::create_dir_all(&schema_dir).map_err(RepoError::from)?;

    // 4. Write both files
    write_durable(
        &schema_dir.join("schema.json"),
        schema_json.as_bytes(),
        None,
    )
    .map_err(RepoError::from)?;
    write_durable(&schema_dir.join("schema.sql"), schema_sql.as_bytes(), None)
        .map_err(RepoError::from)?;

    Ok(hash)
}

/// Read schema object from `.gfs/objects/<2>/<62>/`.
/// Returns tuple of (DatasourceMetadata, schema_sql).
pub fn get_schema_by_hash(
    repo_path: &Path,
    schema_hash: &str,
) -> Result<(crate::model::datasource::DatasourceMetadata, String), RepoError> {
    let (dir_part, file_part) = split_stored_hash("schema_hash", schema_hash)?;
    let schema_dir = repo_path
        .join(GFS_DIR)
        .join(OBJECTS_DIR)
        .join(dir_part)
        .join(file_part);

    let schema_json = fs::read_to_string(schema_dir.join("schema.json"))
        .map_err(|e| RepoError::InvalidConfig(format!("failed to read schema.json: {}", e)))?;
    let schema_sql = fs::read_to_string(schema_dir.join("schema.sql"))
        .map_err(|e| RepoError::InvalidConfig(format!("failed to read schema.sql: {}", e)))?;

    let metadata: crate::model::datasource::DatasourceMetadata = serde_json::from_str(&schema_json)
        .map_err(|e| RepoError::InvalidConfig(format!("failed to parse schema.json: {}", e)))?;

    Ok((metadata, schema_sql))
}

pub fn get_snapshot_from_branch(repo_path: &Path, branch_name: &str) -> Result<String, RepoError> {
    tracing::trace!("Getting snapshot from branch {}", branch_name);

    let refs_dir = repo_path.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
    let branch_path = refs_dir.join(branch_name);
    let commit_hash = fs::read_to_string(branch_path).map_err(RepoError::from)?;

    let commit = get_commit_from_hash(repo_path, &commit_hash)?;

    Ok(commit.snapshot_hash)
}

pub fn get_snapshot_from_commit(repo_path: &Path, commit_hash: &str) -> Result<String, RepoError> {
    tracing::trace!("Getting snapshot from commit {}", commit_hash);

    let commit = get_commit_from_hash(repo_path, commit_hash)?;

    Ok(commit.snapshot_hash)
}

/// The path of a branch ref, or an error if the name would not stay inside
/// `refs/heads`.
///
/// `Path::join` discards the prefix when the argument is absolute, so
/// `refs_dir.join("/tmp/x")` is `/tmp/x`: a branch name could name any writable
/// path on the machine, and `gfs branch /tmp/x` created a file there and reported
/// success. `..` walks out the same way, landing in `.gfs/` itself.
///
/// Every caller that turns a branch name into a path goes through here, so the
/// check cannot be bypassed by adding another one.
pub fn branch_ref_path(repo_path: &Path, name: &str) -> Result<PathBuf, RepoError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(RepoError::invalid_layout(
            "branch name is empty".to_string(),
        ));
    }
    let bad = Path::new(trimmed)
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)));
    if bad {
        return Err(RepoError::invalid_layout(format!(
            "branch name '{}' must not be absolute or contain '..'",
            trimmed.escape_debug()
        )));
    }
    let heads = repo_path.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
    let candidate = heads.join(trimmed);

    // Rejecting `..` and absolute names is not enough on its own: a symlink
    // *already inside* refs/heads walks out just as well, and `sub/x` with
    // `sub -> /tmp` wrote /tmp/x and reported success. Component checks cannot
    // see that, because the escape is on disk rather than in the name.
    //
    // So resolve the nearest existing ancestor and require it to be under a
    // resolved refs/heads. Canonicalising follows symlinks, which is the point:
    // if the answer lands outside, the name is refused whatever it looked like.
    let anchor = heads.canonicalize().unwrap_or_else(|_| heads.clone());
    let mut existing = candidate.as_path();
    let resolved = loop {
        match existing.parent() {
            Some(parent) => {
                if let Ok(c) = parent.canonicalize() {
                    break c;
                }
                existing = parent;
            }
            None => break anchor.clone(),
        }
    };
    if !resolved.starts_with(&anchor) {
        return Err(RepoError::invalid_layout(format!(
            "branch name '{}' resolves outside refs/heads",
            trimmed.escape_debug()
        )));
    }
    Ok(candidate)
}

/// Whether `branch_name` names an existing ref.
///
/// Plain, deliberately: `rev_parse` and the error messages read this too, so
/// resolving an unstat-able ref as "taken" would make a 300-character name report
/// "already exists" rather than "File name too long", and would break `checkout
/// <full-hash>` on a damaged `refs/heads` -- when recovery by hash is what you
/// need. `create_branch` guards the overwrite at the write instead.
pub fn is_branch(repo_path: &Path, branch_name: &str) -> bool {
    let refs_dir = repo_path.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
    let branch_path = refs_dir.join(branch_name);
    branch_path.exists()
}

/// Whether `commit_hash` names a stored object.
///
/// Plain, for the same reason as [`is_branch`]. The guard is against a panic, not
/// a policy: `split_at(2)` panics below two bytes and when byte 2 falls inside a
/// character (`"€"` is three bytes), and this is `pub`.
pub fn is_commit(repo_path: &Path, commit_hash: &str) -> bool {
    if !commit_hash.is_char_boundary(2) {
        return false;
    }
    // Only hex names are objects. Anything else under `objects/<2>/` is a
    // leftover temp from an interrupted write (`.<62 hex>.tmp.<pid>.<n>`) and
    // must not answer "yes, that commit exists".
    if !commit_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let objects_dir = repo_path.join(GFS_DIR).join(OBJECTS_DIR);
    let (dir_part, file_part) = commit_hash.split_at(2);
    let object_path = objects_dir.join(dir_part).join(file_part);
    object_path.exists()
}

pub fn update_head_with_branch(repo_path: &Path, branch_name: &str) -> Result<(), RepoError> {
    tracing::trace!("Updating HEAD to branch '{}'", branch_name);

    let head_path = repo_path.join(GFS_DIR).join(HEAD_FILE);
    write_durable(
        &head_path,
        format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, branch_name).as_bytes(),
        None,
    )
    .map_err(RepoError::from)?;

    Ok(())
}

pub fn update_head_with_commit(repo_path: &Path, commit_hash: &str) -> Result<(), RepoError> {
    tracing::trace!("Updating HEAD to commit '{}'", commit_hash);

    let head_path = repo_path.join(GFS_DIR).join(HEAD_FILE);
    write_durable(&head_path, commit_hash.as_bytes(), None).map_err(RepoError::from)?;

    Ok(())
}

/// Update the ref file for `branch_name` to point to `commit_hash`.
///
/// Writes `refs/heads/<branch_name>` with the given commit hash. This is the
/// operation performed after a new commit is recorded to advance the branch tip.
///
/// Durable and atomic ([`write_durable`]): a reader sees the old tip or the new
/// one, never an empty or partial ref, and a crash at any point leaves one of
/// the two on disk. A truncating write here was the one place a crash could
/// lose a branch's whole history pointer.
pub fn update_branch_ref(
    repo_path: &Path,
    branch_name: &str,
    commit_hash: &str,
) -> Result<(), RepoError> {
    tracing::trace!("Updating branch '{}' ref to '{}'", branch_name, commit_hash);
    let ref_path = repo_path
        .join(GFS_DIR)
        .join(REFS_DIR)
        .join(HEADS_DIR)
        .join(branch_name);
    write_durable(&ref_path, commit_hash.as_bytes(), None).map_err(RepoError::from)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Soft-deleted branch refs
// ---------------------------------------------------------------------------

/// A branch ref that `gfs branch -d` moved aside instead of unlinking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedBranch {
    /// The branch's original name, including any `/` segments.
    pub name: String,
    /// The tip the branch pointed at when it was deleted.
    pub commit_hash: String,
    /// Deletion time in milliseconds since the Unix epoch. This is also the
    /// directory segment the entry lives under.
    pub deleted_at_ms: u64,
}

/// Rejects branch names that would escape `refs/heads` when joined onto a path.
///
/// A branch name is used as a path segment, so `..`, `.` and absolute paths let
/// it address files outside the directory it is supposed to live in. Without
/// this, `branch -d ../heads/main` deletes `main` while the current-branch guard
/// — which compares the raw string — sees a name that is not the current branch.
pub fn validate_branch_name(name: &str) -> Result<(), RepoError> {
    if name.is_empty() {
        return Err(RepoError::invalid_layout(
            "branch name is empty".to_string(),
        ));
    }
    if Path::new(name).is_absolute() {
        return Err(RepoError::invalid_layout(format!(
            "branch name '{name}' must be relative, not an absolute path"
        )));
    }
    for segment in name.split('/') {
        if segment.is_empty() {
            return Err(RepoError::invalid_layout(format!(
                "branch name '{name}' has an empty path segment"
            )));
        }
        if segment == "." || segment == ".." {
            return Err(RepoError::invalid_layout(format!(
                "branch name '{name}' must not contain '.' or '..' segments"
            )));
        }
    }
    if name.contains('\\') {
        return Err(RepoError::invalid_layout(format!(
            "branch name '{name}' must not contain a backslash"
        )));
    }
    // `detached` names the directory holding every detached working copy, and a
    // branch's workspace is `workspaces/<branch>` -- so a branch of that name owns
    // the namespace root rather than a directory inside it.
    //
    // Checked HERE as well as in `branch_name::validate_branch_name` because there
    // are two validators and the paths split between them: `gfs branch` reaches
    // the other one, while `gfs checkout -b` on a filesystem repository reaches
    // only this. Adding the rule to one left the other accepting it, which is how
    // the collision survived its first fix. `a_reserved_name_is_refused_by_both`
    // pins the pair together.
    // Case-insensitive and first-segment, matching `branch_name::` -- see the long
    // note there. `Detached` resolves to the same directory on a case-insensitive
    // filesystem, and `detached/foo` lands inside the namespace.
    if name
        .split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case(DETACHED_WORKSPACE_SEGMENT))
    {
        return Err(RepoError::invalid_layout(format!(
            "branch name '{name}' is reserved: it names the directory holding detached \
             working copies, so a branch starting with that segment would land inside or \
             on that namespace"
        )));
    }
    Ok(())
}

/// `<repo>/.gfs/refs/deleted`.
pub fn deleted_refs_dir(repo_path: &Path) -> PathBuf {
    repo_path
        .join(GFS_DIR)
        .join(REFS_DIR)
        .join(DELETED_REFS_DIR)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Moves `refs/heads/<branch_name>` aside so the branch can be restored later,
/// instead of unlinking it.
///
/// The ref file holds the only record of which commit a branch pointed at: a
/// commit object stores its parents but not the name of any branch, so an
/// unlinked ref makes the name → tip binding unrecoverable even though every
/// commit survives on disk.
///
/// Entries are stored at `refs/deleted/<unix_millis>/<branch path>`, with the
/// timestamp as the *outer* segment. Putting the name first would break on
/// nested branches: deleting `a` and then `a/b` would need `a` to be both a
/// file and a directory. A directory per deletion also lets the same name be
/// deleted, recreated and deleted again without entries colliding.
pub fn soft_delete_branch_ref(
    repo_path: &Path,
    branch_name: &str,
) -> Result<DeletedBranch, RepoError> {
    validate_branch_name(branch_name)?;
    let ref_path = repo_path
        .join(GFS_DIR)
        .join(REFS_DIR)
        .join(HEADS_DIR)
        .join(branch_name);
    let commit_hash = fs::read_to_string(&ref_path)
        .map_err(RepoError::from)?
        .trim()
        .to_string();

    // One deletion per timestamp directory, so step forward while the directory
    // exists at all -- not while this branch's name is already inside it.
    //
    // Probing for the name is not enough, because the collision is between
    // *different* names landing in one millisecond. Delete `a` and then `a/b`
    // inside the same millisecond and the second call asks for
    // `<ts>/a/b`, whose parent `<ts>/a` is the file the first call just wrote:
    // `create_dir_all` fails with EEXIST. That is precisely the nested-branch
    // case this timestamp-outer layout exists to make unreachable, and a
    // name-keyed probe cannot see it -- `<ts>/a/b` does not exist, so the loop
    // never steps.
    //
    // It also breaks pruning: two unrelated names in one directory mean
    // removing the expired one cannot remove the directory, and a restore of
    // either leaves the other's slot half-occupied.
    //
    // Only reachable on a machine fast enough to run two deletions inside a
    // millisecond, which is why CI saw it on Linux and macOS while the slower
    // Windows runner passed.
    let mut deleted_at_ms = now_ms();
    let base = deleted_refs_dir(repo_path);
    while base.join(deleted_at_ms.to_string()).exists() {
        deleted_at_ms += 1;
    }

    let target = base.join(deleted_at_ms.to_string()).join(branch_name);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(RepoError::from)?;
    }
    fs::rename(&ref_path, &target).map_err(RepoError::from)?;

    Ok(DeletedBranch {
        name: branch_name.to_string(),
        commit_hash,
        deleted_at_ms,
    })
}

/// Every recoverable branch, newest deletion first.
pub fn list_deleted_branch_refs(repo_path: &Path) -> Result<Vec<DeletedBranch>, RepoError> {
    let base = deleted_refs_dir(repo_path);
    if !base.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&base).map_err(RepoError::from)? {
        let entry = entry.map_err(RepoError::from)?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // A directory whose name is not a timestamp was not written by us; skip
        // it rather than failing the whole listing.
        let Some(deleted_at_ms) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        for (name, commit_hash) in collect_branch_refs(&path, "")? {
            out.push(DeletedBranch {
                name,
                commit_hash,
                deleted_at_ms,
            });
        }
    }
    out.sort_by(|a, b| {
        b.deleted_at_ms
            .cmp(&a.deleted_at_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

/// Deleted branches still inside `retention_ms`, newest first.
///
/// Filtered on read rather than relying on pruning: expiry has to hold even when
/// nothing has triggered a prune, otherwise the window is advisory and a branch
/// stays restorable long after it was documented to stop being so.
pub fn list_recoverable_branch_refs(
    repo_path: &Path,
    retention_ms: u64,
) -> Result<Vec<DeletedBranch>, RepoError> {
    // Zero is special-cased rather than left to fall out of the comparison. With
    // `cutoff == now`, an entry deleted in the current millisecond compares as
    // still inside the window, so "no recovery at all" would depend on whether
    // the clock ticked between the delete and the read.
    if retention_ms == 0 {
        return Ok(Vec::new());
    }
    // `>=` here and `<` in `prune_expired_deleted_refs` are complementary, so an
    // entry exactly on the cutoff is listable rather than falling into a gap
    // where it is neither shown nor collected.
    let cutoff = now_ms().saturating_sub(retention_ms);
    Ok(list_deleted_branch_refs(repo_path)?
        .into_iter()
        .filter(|d| d.deleted_at_ms >= cutoff)
        .collect())
}

/// Restores the most recent deletion of `branch_name` back to `refs/heads/`.
///
/// Refuses when a live branch of that name already exists: the caller asked to
/// recover a name that is now in use, and silently overwriting the live ref
/// would trade one lost branch for another.
pub fn restore_deleted_branch_ref(
    repo_path: &Path,
    branch_name: &str,
    retention_ms: u64,
) -> Result<DeletedBranch, RepoError> {
    validate_branch_name(branch_name)?;
    let live = repo_path
        .join(GFS_DIR)
        .join(REFS_DIR)
        .join(HEADS_DIR)
        .join(branch_name);
    // `is_file`, not `exists`: after restoring `a/b`, `refs/heads/a` exists as a
    // directory holding `b`. Treating that as a live branch would report the
    // wrong reason, and the two cases need different advice.
    if live.is_file() {
        return Err(RepoError::invalid_layout(format!(
            "branch '{branch_name}' already exists; rename or delete it before restoring the deleted one"
        )));
    }
    if live.is_dir() {
        return Err(RepoError::invalid_layout(format!(
            "'{branch_name}' cannot be a branch while branches nested under it exist; \
             a ref is a file, so it cannot also be a directory"
        )));
    }

    // Filtered here rather than only in the caller: retention is part of the
    // guarantee, and a library consumer that skipped the check would silently
    // restore branches the window says are gone.
    let entry = list_recoverable_branch_refs(repo_path, retention_ms)?
        .into_iter()
        .find(|d| d.name == branch_name)
        .ok_or_else(|| RepoError::RevisionNotFound(branch_name.to_string()))?;

    // A tombstone should name a commit. Restoring an unparseable one would
    // produce a live ref that no command can resolve, and `checkout` would
    // report a missing *repository* rather than a missing commit.
    let looks_like_commit = entry.commit_hash == "0"
        || (entry.commit_hash.len() == 64
            && entry.commit_hash.chars().all(|c| c.is_ascii_hexdigit()));
    if !looks_like_commit {
        return Err(RepoError::invalid_layout(format!(
            "the stored entry for '{branch_name}' does not name a commit, so restoring it \
             would create a branch nothing can resolve"
        )));
    }

    let base = deleted_refs_dir(repo_path);
    let stored = base.join(entry.deleted_at_ms.to_string()).join(branch_name);
    if let Some(parent) = live.parent() {
        fs::create_dir_all(parent).map_err(RepoError::from)?;
    }
    fs::rename(&stored, &live).map_err(RepoError::from)?;
    // Start at the directory the ref actually sat in, not the timestamp root:
    // for `a/b` the newly empty directory is `<ts>/a`, and `<ts>` still contains
    // it, so starting there would find a non-empty directory and stop.
    if let Some(from) = stored.parent() {
        prune_empty_dirs_under(from, &base);
    }

    Ok(entry)
}

/// Drops deleted-ref entries older than `retention_ms`, returning how many went.
///
/// There is no background process and no garbage collector yet, so this is
/// called opportunistically from `gfs branch -d`. Note that it frees only the
/// ref files: the commit objects and snapshot trees an expired branch pointed at
/// stay on disk until a reachability collector exists.
pub fn prune_expired_deleted_refs(repo_path: &Path, retention_ms: u64) -> Result<usize, RepoError> {
    let base = deleted_refs_dir(repo_path);
    if !base.exists() {
        return Ok(0);
    }
    let cutoff = now_ms().saturating_sub(retention_ms);
    let mut pruned = 0;
    for entry in fs::read_dir(&base).map_err(RepoError::from)? {
        let entry = entry.map_err(RepoError::from)?;
        let path = entry.path();
        let Some(deleted_at_ms) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        if path.is_dir() && deleted_at_ms < cutoff {
            pruned += collect_branch_refs(&path, "")?.len();
            fs::remove_dir_all(&path).map_err(RepoError::from)?;
        }
    }
    Ok(pruned)
}

/// Removes `dir` and its now-empty parents, stopping at `stop_at` exclusive.
fn prune_empty_dirs_under(dir: &Path, stop_at: &Path) {
    let mut current = Some(dir);
    while let Some(d) = current {
        if d == stop_at || !d.starts_with(stop_at) {
            break;
        }
        if d.read_dir().is_ok_and(|mut it| it.next().is_none()) {
            let _ = fs::remove_dir(d);
        } else {
            break;
        }
        current = d.parent();
    }
}

/// Resolves a human-readable revision to a commit id.
///
/// Supported formats:
/// - `"HEAD"` or empty: current commit
/// - Branch name: tip of branch from `refs/heads/<branch>`
/// - Full 64-char hex: validated commit hash
/// - `"0"`: initial commit marker
/// - `<revision>~<n>`: nth ancestor of revision (e.g., `HEAD~1`, `main~5`)
/// - `<revision>~`: same as `<revision>~1` (first parent)
pub fn rev_parse(repo_path: &Path, revision: &str) -> Result<String, RepoError> {
    let revision = revision.trim();

    // Check for tilde notation: <base>~<n>
    if let Some(tilde_pos) = revision.rfind('~') {
        let base_rev = &revision[..tilde_pos];
        let count_str = &revision[tilde_pos + 1..];

        // Parse generation count (default to 1 if empty or just ~)
        let generations = if count_str.is_empty() {
            1
        } else {
            count_str.parse::<usize>().map_err(|_| {
                RepoError::RevisionNotFound(format!(
                    "invalid tilde syntax '{}': count must be a positive integer",
                    revision
                ))
            })?
        };

        // Resolve base revision first
        let base_commit = rev_parse(repo_path, base_rev)?;

        // Walk back N generations
        return get_ancestor_commit(repo_path, &base_commit, generations);
    }

    // Original logic (unchanged)
    if revision.is_empty() || revision.eq_ignore_ascii_case(HEAD_FILE) {
        return get_current_commit_id(repo_path);
    }
    if revision == "0" {
        return Ok("0".to_string());
    }
    if is_branch(repo_path, revision) {
        let refs_dir = repo_path.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
        let branch_path = refs_dir.join(revision);
        let content = fs::read_to_string(branch_path).map_err(RepoError::from)?;
        return Ok(content.trim().to_string());
    }
    // Check for full 64-char hash (fast path)
    if revision.len() == 64
        && revision.chars().all(|c| c.is_ascii_hexdigit())
        && is_commit(repo_path, revision)
    {
        return Ok(revision.to_string());
    }

    // Check for short hash (4-63 chars, all hex)
    if revision.len() >= MIN_SHORT_HASH_LEN
        && revision.len() < 64
        && revision.chars().all(|c| c.is_ascii_hexdigit())
    {
        let matches = find_commits_by_prefix(repo_path, revision)?;

        match matches.len() {
            0 => {
                // No matches - fall through to error
            }
            1 => {
                // Unique match - return it
                return Ok(matches[0].clone());
            }
            _ => {
                // Ambiguous - return error with candidates
                return Err(RepoError::AmbiguousShortHash {
                    prefix: revision.to_string(),
                    matches,
                });
            }
        }
    }

    Err(RepoError::RevisionNotFound(revision.to_string()))
}

/// Find commits matching a short hash prefix.
///
/// Returns list of full 64-char hashes matching the given prefix.
/// Scans `.gfs/objects/` directory structure.
///
/// # Arguments
/// * `repo_path` - Repository root path
/// * `prefix` - Hex string prefix (must be 4-64 chars, all hex digits)
///
/// # Returns
/// * `Ok(Vec<String>)` - List of matching full hashes (empty if none found)
/// * `Err(RepoError)` - If prefix is invalid or I/O error
fn find_commits_by_prefix(repo_path: &Path, prefix: &str) -> Result<Vec<String>, RepoError> {
    // Validate prefix length (4-64 chars)
    if prefix.len() < MIN_SHORT_HASH_LEN || prefix.len() > 64 {
        return Err(RepoError::invalid_layout(format!(
            "short hash must be {}-64 characters, got {}",
            MIN_SHORT_HASH_LEN,
            prefix.len()
        )));
    }

    // Validate all hex characters
    if !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(RepoError::invalid_layout(format!(
            "short hash must contain only hex characters, got '{}'",
            prefix
        )));
    }

    let objects_dir = repo_path.join(GFS_DIR).join(OBJECTS_DIR);
    let mut matches = Vec::new();

    // Hash structure: <2-char-dir>/<62-char-file>
    let (dir_prefix, file_prefix) = if prefix.len() <= 2 {
        (prefix, "")
    } else {
        prefix.split_at(2)
    };

    // Scan object directories
    let entries = fs::read_dir(&objects_dir).map_err(RepoError::from)?;

    for entry in entries {
        let entry = entry.map_err(RepoError::from)?;
        let dir_name = entry.file_name();
        let dir_name_str = dir_name.to_string_lossy();

        // Skip directories that don't match prefix, and anything that is not a
        // two-hex shard directory.
        if dir_name_str.len() != 2
            || !dir_name_str.chars().all(|c| c.is_ascii_hexdigit())
            || !dir_name_str.starts_with(dir_prefix)
        {
            continue;
        }

        let dir_path = entry.path();
        if !dir_path.is_dir() {
            continue;
        }

        // Scan files in matching directories
        let file_entries = fs::read_dir(&dir_path).map_err(RepoError::from)?;

        for file_entry in file_entries {
            let file_entry = file_entry.map_err(RepoError::from)?;
            let file_name = file_entry.file_name();
            let file_name_str = file_name.to_string_lossy();

            // Only a hex name is an object. A crash can leave a temp from an
            // interrupted write next to the objects (`.<62 hex>.tmp.<pid>.<n>`);
            // it is not a commit, and counting it would turn a unique short hash
            // into an ambiguous one. (Hex, not exactly 62: test fixtures in this
            // module use other lengths, and the dot is what marks a temp.)
            if !file_name_str.chars().all(|c| c.is_ascii_hexdigit()) {
                continue;
            }

            // Check if file matches prefix
            if file_name_str.starts_with(file_prefix) {
                let full_hash = format!("{}{}", dir_name_str, file_name_str);

                // Verify full hash starts with original prefix
                if full_hash.starts_with(prefix) {
                    matches.push(full_hash);
                }
            }
        }
    }

    Ok(matches)
}

fn collect_branch_refs(dir: &Path, prefix: &str) -> Result<Vec<(String, String)>, RepoError> {
    let mut result = Vec::new();
    let entries = fs::read_dir(dir).map_err(RepoError::from)?;
    for entry in entries {
        let entry = entry.map_err(RepoError::from)?;
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| RepoError::invalid_layout("invalid ref name".to_string()))?;
        // A dotted entry is a temp left by an interrupted ref write, never a
        // branch (`validate_branch_name` refuses a segment starting with '.').
        if is_temp_name(name) {
            continue;
        }
        let branch_name = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", prefix, name)
        };
        if path.is_file() {
            let tip = fs::read_to_string(&path).map_err(RepoError::from)?;
            result.push((branch_name, tip.trim().to_string()));
        } else if path.is_dir() {
            let sub = collect_branch_refs(&path, &branch_name)?;
            result.extend(sub);
        }
    }
    Ok(result)
}

/// List every branch in `refs/heads/` as `(branch_name, tip_commit_hash)` pairs.
///
/// Returns an empty vec when the heads directory is **absent** (fresh repo with
/// no committed branch refs yet) rather than erroring.
///
/// Absent, specifically, and not merely unreachable. `Path::exists` is also
/// false when a *parent* directory cannot be opened, and collapsing the two here
/// is unusually expensive: branch tips are the roots of every reachability walk
/// in GFS, so "no branches" and "could not read the branches" differ by the
/// entire repository. An unreadable `refs/` made `gfs fsck` see zero roots and
/// therefore consider every object in the repository collectable.
pub fn list_branches(repo_path: &Path) -> Result<Vec<(String, String)>, RepoError> {
    let refs_dir = repo_path.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
    match fs::metadata(&refs_dir) {
        Ok(_) => collect_branch_refs(&refs_dir, ""),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(RepoError::from(e)),
    }
}

/// Returns the list of ref names pointing to the given commit hash.
///
/// For each branch in `refs/heads/` whose tip equals `commit_hash`, includes the branch name.
/// If HEAD (symbolic or detached) points to this commit, includes `"HEAD -> <branch>"` or `"HEAD"`.
pub fn get_refs_pointing_to(repo_path: &Path, commit_hash: &str) -> Result<Vec<String>, RepoError> {
    let gfs_dir = repo_path.join(GFS_DIR);
    let refs_dir = gfs_dir.join(REFS_DIR).join(HEADS_DIR);
    let head_path = gfs_dir.join(HEAD_FILE);

    let mut refs = Vec::new();
    let mut head_branch: Option<String> = None;

    let head_content = fs::read_to_string(&head_path).map_err(RepoError::from)?;
    let head_trimmed = head_content.trim();
    if head_trimmed.len() == 64 && head_trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        if head_trimmed == commit_hash {
            refs.push(HEAD_FILE.to_string());
        }
    } else if let Some(branch) =
        head_trimmed.strip_prefix(&format!("ref: {}/{}/", REFS_DIR, HEADS_DIR))
    {
        head_branch = Some(branch.trim().to_string());
    }

    let branch_refs = collect_branch_refs(&refs_dir, "")?;
    for (branch_name, tip) in branch_refs {
        if tip == commit_hash {
            if head_branch.as_deref() == Some(branch_name.as_str()) {
                refs.insert(0, format!("HEAD -> {}", branch_name));
            }
            refs.push(branch_name);
        }
    }

    Ok(refs)
}

/// Resolves the current HEAD to a commit id (hash or initial "0").
/// When HEAD is a branch ref, reads `refs/heads/<branch>`; when HEAD is a direct commit hash, returns it.
pub fn get_current_commit_id(repo_path: &Path) -> Result<String, RepoError> {
    let head = get_current_branch(repo_path)?;
    let gfs_dir = repo_path.join(GFS_DIR);
    if head.len() == 64 && head.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(head)
    } else {
        let ref_path = gfs_dir.join(REFS_DIR).join(HEADS_DIR).join(&head);
        let commit = fs::read_to_string(ref_path).map_err(RepoError::from)?;
        Ok(commit.trim().to_string())
    }
}

/// Short commit id used for workspace directory path segment (avoids long paths on disk).
/// If `commit_id` is longer than `SHORT_COMMIT_ID_LEN`, returns the prefix; otherwise returns as-is (e.g. `"0"`).
/// Where a checkout of `revision` would land: its commit, and the workspace
/// directory that would be rebuilt.
///
/// Extracted so the caller can ask what a checkout is about to overwrite BEFORE
/// it overwrites it. `GfsRepository::checkout` uses the same function, because
/// two copies of this rule that disagree is exactly how a guard ends up
/// protecting a different directory from the one being destroyed.
pub fn checkout_target(
    repo: &Path,
    revision: &str,
) -> Result<(String, std::path::PathBuf), RepoError> {
    let commit_hash = rev_parse(repo, revision)?;

    // A branch name only keeps its own workspace while it still points at the
    // commit being asked for; otherwise the checkout detaches.
    let branch_segment = if is_branch(repo, revision) {
        let tip = fs::read_to_string(
            repo.join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(revision),
        )
        .map_err(RepoError::from)?;
        if tip.trim() == commit_hash {
            revision.to_string()
        } else {
            "detached".to_string()
        }
    } else {
        "detached".to_string()
    };

    let workspace_segment = if branch_segment == "detached" {
        short_commit_id_for_workspace(&commit_hash)
    } else {
        BRANCH_WORKSPACE_SEGMENT.to_string()
    };

    let path = repo
        .join(GFS_DIR)
        .join(WORKSPACES_DIR)
        .join(&branch_segment)
        .join(&workspace_segment)
        .join(WORKSPACE_DATA_DIR);
    Ok((commit_hash, path))
}

/// The directory holding a branch's working copy.
pub fn branch_workspace_dir(repo_path: &Path, branch: &str) -> std::path::PathBuf {
    repo_path.join(GFS_DIR).join(WORKSPACES_DIR).join(branch)
}

/// Paths in `workspace` that differ from `baseline`, i.e. uncommitted work.
///
/// Checkout restores the workspace from a snapshot, which overwrites whatever is
/// there. Callers use this to refuse rather than overwrite silently.
///
/// WHAT IS COMPARED, and why it is only this. `FileEntry` records path, size,
/// owner, group and mode; there is no content hash, so this is git's cheap tier
/// (stat) without git's second tier (hash on suspicion).
///
/// * SIZE, for files present in both. A write to a SQLite database grows the
///   database or its write-ahead log, so real work shows up here.
/// * PRESENCE, for files in the workspace that the baseline does not have.
/// * NOT permissions. A live workspace is 0700 and a snapshot is read-only, so
///   they always differ and comparing them would report every workspace dirty.
/// * NOT absences. SQLite deletes its `-wal` and `-shm` sidecars when the last
///   connection closes, so a file that has gone away is the normal aftermath of
///   reading the database, not uncommitted work.
///
/// The gap this leaves, stated rather than hidden: an edit that changes no
/// file's size — an in-place UPDATE whose pages are checkpointed back to the
/// same length — is not detected. The direction of the remaining error is the
/// safe one for a false positive (a needless refusal, which `--force` clears)
/// and the unsafe one for a false negative, so it is worth revisiting with a
/// content hash if the commit object ever grows one.
fn mtime_ns(e: &FileEntry) -> Option<u64> {
    e.file_attributes.as_ref().and_then(|a| a.mtime_ns)
}

/// A file SQLite manages on the side, not data the user wrote.
///
/// `-shm` is the shared-memory index; it carries no committed data and appears
/// from a plain read, so it never signals work. `-wal` also appears from a plain
/// read, but at zero length -- once it holds committed frames it is work that a
/// checkout would destroy, so only an empty one is ignored.
fn is_ignorable_sidecar(path: &str, size: u64) -> bool {
    path.ends_with("-shm") || (path.ends_with("-wal") && size == 0)
}

/// Whether `path` is one the engine maintains for itself.
///
/// A pattern matches as an exact relative path, as a directory when it ends in
/// `/`, or as a bare file name when it contains no `/` -- the last because a
/// name like `pg_internal.init` appears once per database under a directory
/// named after an id that is not known in advance.
fn is_engine_owned(path: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| {
        if let Some(dir) = pattern.strip_suffix('/') {
            path == dir || path.starts_with(&format!("{dir}/"))
        } else if pattern.contains('/') {
            path == *pattern
        } else {
            path.rsplit('/').next() == Some(*pattern)
        }
    })
}

/// Whether a `workspace_changes` comparison could consult mtime for every file
/// it found in both places.
///
/// `workspace_changes` falls back to comparing size alone when either side lacks
/// `mtime_ns` -- `FileAttrs.mtime_ns` is `Option` behind `#[serde(default)]` so
/// commits written before the field existed still decode. An empty change list
/// from a size-only comparison means "no file changed length", which for a
/// database is nearly worthless: PostgreSQL pages and SQLite pages are
/// fixed-width, so an in-place update changes content without changing size.
///
/// A caller that only reports differences can ignore this. A caller that acts on
/// the absence of differences -- deleting something because it "matches" -- must
/// not, which is why this is a separate query rather than a stricter comparison:
/// making `workspace_changes` itself report every file changed would turn every
/// pre-`mtime_ns` commit into a false positive for `gfs status`.
pub fn workspace_changes_are_conclusive(
    workspace: &Path,
    baseline: &[FileEntry],
) -> Result<bool, RepoError> {
    if !workspace.exists() {
        return Ok(true);
    }
    let current = collect_file_entries(workspace, "")?;
    let by_path: std::collections::HashMap<&str, &FileEntry> = baseline
        .iter()
        .map(|e| (e.relative_path.as_str(), e))
        .collect();
    Ok(current
        .iter()
        .filter(|entry| !is_ignorable_sidecar(&entry.relative_path, entry.file_size))
        .filter_map(|entry| {
            by_path
                .get(entry.relative_path.as_str())
                .map(|b| (b, entry))
        })
        .all(|(base, entry)| mtime_ns(base).is_some() && mtime_ns(entry).is_some()))
}

pub fn workspace_changes(
    workspace: &Path,
    baseline: &[FileEntry],
    engine_owned: &[&str],
) -> Result<Vec<String>, RepoError> {
    if !workspace.exists() {
        return Ok(Vec::new());
    }
    let current = collect_file_entries(workspace, "")?;
    let by_path: std::collections::HashMap<&str, &FileEntry> = baseline
        .iter()
        .map(|e| (e.relative_path.as_str(), e))
        .collect();

    let mut changed: Vec<String> = current
        .iter()
        .filter(|entry| {
            if is_ignorable_sidecar(&entry.relative_path, entry.file_size)
                || is_engine_owned(&entry.relative_path, engine_owned)
            {
                return false;
            }
            match by_path.get(entry.relative_path.as_str()) {
                // Present in both: size, then mtime. mtime is only consulted when
                // BOTH sides recorded one, so commits written before the field
                // existed fall back to the size comparison rather than reporting
                // every file changed.
                Some(base) => {
                    if base.file_size != entry.file_size {
                        return true;
                    }
                    match (mtime_ns(base), mtime_ns(entry)) {
                        (Some(a), Some(b)) => a != b,
                        // Size matched and mtime could not be consulted, so this
                        // file is "unchanged as far as we can tell" -- which is not
                        // the same as unchanged. `workspace_changes_are_conclusive`
                        // reports whether that happened, for callers that need the
                        // difference.
                        _ => false,
                    }
                }
                None => true,
            }
        })
        .map(|entry| entry.relative_path.clone())
        .collect();
    changed.sort();
    Ok(changed)
}

pub fn short_commit_id_for_workspace(commit_id: &str) -> String {
    if commit_id.len() <= SHORT_COMMIT_ID_LEN {
        commit_id.to_string()
    } else {
        commit_id
            .chars()
            .take(SHORT_COMMIT_ID_LEN)
            .collect::<String>()
    }
}

/// Format a commit hash for display.
///
/// Uses `DEFAULT_SHORT_HASH_LEN` (7 chars) for short format.
///
/// # Arguments
/// * `hash` - Full commit hash
/// * `full` - If true, return full hash; if false, return first 7 chars
pub fn format_commit_hash(hash: &str, full: bool) -> String {
    if full || hash.len() <= DEFAULT_SHORT_HASH_LEN {
        hash.to_string()
    } else {
        hash.chars().take(DEFAULT_SHORT_HASH_LEN).collect()
    }
}

/// Returns the path of the workspace data directory for the current HEAD.
/// - On a branch: `workspaces/<branch>/0/data` (one persistent workspace per branch).
/// - Detached HEAD: `workspaces/detached/<short_commit_id>/data`.
///
/// Does not create it.
pub fn get_workspace_data_dir_path(repo_path: &Path) -> Result<std::path::PathBuf, RepoError> {
    let branch = get_current_branch(repo_path)?;
    let commit_id = get_current_commit_id(repo_path)?;
    let gfs_dir = repo_path.join(GFS_DIR);
    let (branch_segment, workspace_segment): (String, String) =
        if branch.len() == 64 && branch.chars().all(|c| c.is_ascii_hexdigit()) {
            (
                "detached".to_string(),
                short_commit_id_for_workspace(&commit_id),
            )
        } else {
            (branch.clone(), BRANCH_WORKSPACE_SEGMENT.to_string())
        };
    Ok(gfs_dir
        .join(WORKSPACES_DIR)
        .join(&branch_segment)
        .join(&workspace_segment)
        .join(WORKSPACE_DATA_DIR))
}

/// Returns the workspace data directory for the current branch and commit, creating it if missing.
pub fn get_workspace_data_dir_for_head(repo_path: &Path) -> Result<std::path::PathBuf, RepoError> {
    let workspace_data_dir = get_workspace_data_dir_path(repo_path)?;
    refuse_outside_store(repo_path, WORKSPACES_DIR, &workspace_data_dir)?;
    fs::create_dir_all(&workspace_data_dir).map_err(RepoError::from)?;
    Ok(workspace_data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::layout::{
        GFS_DIR, HEAD_FILE, HEADS_DIR, MAIN_BRANCH, OBJECTS_DIR, REFS_DIR, WORKSPACE_DATA_DIR,
        WORKSPACES_DIR,
    };
    use chrono::Utc;
    use std::fs;
    use std::io;
    use tempfile::TempDir;

    /// The dirty check reports work, and only work.
    #[test]
    fn workspace_changes_reports_writes_and_additions() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("db"), "aaaa").unwrap();
        fs::write(ws.join("keep"), "same").unwrap();
        let baseline = collect_file_entries(ws, "").unwrap();

        // Untouched.
        assert!(workspace_changes(ws, &baseline, &[]).unwrap().is_empty());

        // A write that changes the size.
        fs::write(ws.join("db"), "aaaaaaaa").unwrap();
        assert_eq!(workspace_changes(ws, &baseline, &[]).unwrap(), vec!["db"]);

        // A new file, and `db` rewritten back to its original SIZE.
        //
        // `db` is still reported, and that is the point of the change rather
        // than a regression: this answers "written since the baseline", not
        // "differs from it". A file rewritten to the same length was still
        // written, and for a gate that decides whether to destroy a workspace
        // that is the safe direction to err in -- the caller can always pass
        // `--force`. The old expectation of `["new"]` alone is exactly the
        // blind spot being closed: SQLite writes in place, in 4096-byte pages,
        // so a one-row INSERT is a size-identical write.
        fs::write(ws.join("db"), "aaaa").unwrap();
        let rewritten_at = std::time::SystemTime::now() + std::time::Duration::from_secs(1);
        fs::File::options()
            .write(true)
            .open(ws.join("db"))
            .unwrap()
            .set_modified(rewritten_at)
            .unwrap();
        fs::write(ws.join("new"), "x").unwrap();
        assert_eq!(
            workspace_changes(ws, &baseline, &[]).unwrap(),
            vec!["db", "new"]
        );
    }

    /// A commit written before `mtime_ns` existed must still give a usable
    /// answer, not an error and not "everything changed".
    ///
    /// Every commit already on disk has `file_attributes: None`. If a missing
    /// mtime were treated as "differs", the first checkout after upgrading
    /// would refuse on every file in the workspace; if it were treated as an
    /// error, `uncommitted_changes` swallows it and the refusal disappears
    /// entirely. It falls back to the size comparison, which is exactly what
    /// those commits were written against.
    #[test]
    fn a_baseline_without_mtime_falls_back_to_the_size_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("db"), "aaaa").unwrap();
        let mut baseline = collect_file_entries(ws, "").unwrap();
        // Exactly what a pre-upgrade commit holds.
        for e in &mut baseline {
            e.file_attributes = None;
        }

        // Rewritten, same size: invisible to size alone, and that is the
        // documented limit of an old baseline -- not an error, not everything.
        fs::write(ws.join("db"), "bbbb").unwrap();
        assert!(
            workspace_changes(ws, &baseline, &[]).unwrap().is_empty(),
            "an old baseline degrades to the size comparison, it does not fail"
        );

        // A size change is still caught, so the old guarantee is intact.
        fs::write(ws.join("db"), "bbbbbbbb").unwrap();
        assert_eq!(workspace_changes(ws, &baseline, &[]).unwrap(), vec!["db"]);
    }

    /// Sidecars APPEARING must not read as uncommitted work.
    ///
    /// The suite covered only their disappearance. A baseline taken after a
    /// clean close holds just the database; a bare `SELECT` recreates `-wal`
    /// and `-shm`, and a plain baseline-miss rule counts both as new files, so
    /// checkout refused after a read.
    ///
    /// An empty `-wal` is ignored, a NON-empty one is not: it holds committed
    /// frames that a restore would destroy, so ignoring sidecars wholesale
    /// would trade this false positive for a false negative.
    #[test]
    fn workspace_changes_ignores_sidecars_that_appear_but_not_a_populated_wal() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("app.db"), "data").unwrap();
        let baseline = collect_file_entries(ws, "").unwrap();

        // A read recreates both sidecars; the -wal is empty.
        fs::write(ws.join("app.db-shm"), "").unwrap();
        fs::write(ws.join("app.db-wal"), "").unwrap();
        assert!(
            workspace_changes(ws, &baseline, &[]).unwrap().is_empty(),
            "a plain read must not report uncommitted work"
        );

        // A -wal with frames in it is real work and must be reported.
        fs::write(ws.join("app.db-wal"), "committed frames").unwrap();
        assert_eq!(
            workspace_changes(ws, &baseline, &[]).unwrap(),
            vec!["app.db-wal"],
            "a populated -wal holds data a restore would destroy"
        );
    }

    /// A file that has GONE is not uncommitted work.
    ///
    /// SQLite deletes its `-wal` and `-shm` sidecars when the last connection
    /// closes, so treating an absence as a change would report every workspace
    /// dirty after a plain read.
    #[test]
    fn workspace_changes_ignores_files_that_disappeared() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("db"), "aaaa").unwrap();
        fs::write(ws.join("db-wal"), "").unwrap();
        fs::write(ws.join("db-shm"), "x".repeat(32)).unwrap();
        let baseline = collect_file_entries(ws, "").unwrap();

        fs::remove_file(ws.join("db-wal")).unwrap();
        fs::remove_file(ws.join("db-shm")).unwrap();
        assert!(
            workspace_changes(ws, &baseline, &[]).unwrap().is_empty(),
            "closing the database is not uncommitted work"
        );
    }

    /// Permissions are deliberately not compared.
    ///
    /// A live workspace is 0700 and the snapshot it came from is read-only, so
    /// comparing modes would report every workspace dirty.
    #[test]
    fn workspace_changes_ignores_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let file = ws.join("db");
        fs::write(&file, "aaaa").unwrap();
        let mut baseline = collect_file_entries(ws, "").unwrap();
        baseline[0].permissions = Some("0400".to_string());
        assert!(workspace_changes(ws, &baseline, &[]).unwrap().is_empty());
    }

    /// A workspace that is not there yet has nothing to lose.
    #[test]
    fn workspace_changes_on_a_missing_workspace_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            workspace_changes(&dir.path().join("gone"), &[], &[])
                .unwrap()
                .is_empty()
        );
    }

    /// A schema object must be named by everything it stores.
    ///
    /// The hash covered `schema.json` alone while the directory it names also
    /// holds `schema.sql`, so two commits with identical structured metadata
    /// and different DDL — a dropped CHECK, a changed FK action, a rewritten
    /// trigger — collided, and the second write REPLACED the first commit's
    /// stored DDL. `gfs schema show <old>` then returned the newer schema.
    #[test]
    fn two_schemas_differing_only_in_ddl_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let metadata = crate::model::datasource::DatasourceMetadata {
            version: "3".into(),
            driver: "sqlite".into(),
            schemas: vec![],
            tables: vec![],
            columns: vec![],
            views: None,
            functions: None,
            indexes: None,
            triggers: None,
            materialized_views: None,
            types: None,
            foreign_tables: None,
            policies: None,
            table_privileges: None,
            column_privileges: None,
            config: None,
            publications: None,
            roles: None,
            extensions: None,
        };

        let first =
            write_schema_object(dir.path(), &metadata, "CREATE TABLE t(a INT CHECK(a > 0));")
                .expect("first");
        let second =
            write_schema_object(dir.path(), &metadata, "CREATE TABLE t(a INT);").expect("second");

        assert_ne!(
            first, second,
            "same metadata, different DDL — the objects must not share a name"
        );

        // And the first commit's DDL is still what it was.
        let stored = |hash: &str| {
            let (a, b) = hash.split_at(2);
            fs::read_to_string(
                dir.path()
                    .join(GFS_DIR)
                    .join(OBJECTS_DIR)
                    .join(a)
                    .join(b)
                    .join("schema.sql"),
            )
            .expect("schema.sql")
        };
        assert!(stored(&first).contains("CHECK"), "the older DDL survived");
        assert!(!stored(&second).contains("CHECK"));
    }

    /// A repository with no commits must not take the process down.
    ///
    /// `get_current_commit_id` returns the sentinel `"0"` before the first
    /// commit, and `"0".split_at(2)` panics. `gfs schema show HEAD` on a fresh
    /// repository is step two of the documented workflow, so this was reachable
    /// immediately — and over MCP the panic unwound the request while the
    /// server stayed up, leaving the client waiting forever.
    #[test]
    fn a_hash_that_is_not_a_hash_is_an_error_not_a_panic() {
        assert!(matches!(
            split_object_hash("0"),
            Err(RepoError::NoCommitsYet)
        ));
        for bad in ["", "a", "ab", "zz1234", "not-hex-at-all"] {
            assert!(
                split_object_hash(bad).is_err(),
                "{bad:?} is not an object hash"
            );
        }
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(split_object_hash(hash).unwrap(), ("01", &hash[2..]));
    }

    #[test]
    fn short_commit_id_for_workspace_keeps_short_and_truncates_long() {
        assert_eq!(short_commit_id_for_workspace("0"), "0");
        assert_eq!(short_commit_id_for_workspace("abc"), "abc");
        let long = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(short_commit_id_for_workspace(long), "0123456789ab");
    }

    // -----------------------------------------------------------------------
    // Soft-deleted branch refs
    // -----------------------------------------------------------------------

    /// Creates `refs/heads/<name>` holding `tip`, creating parent dirs.
    fn write_branch(repo: &Path, name: &str, tip: &str) {
        let p = repo.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR).join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, tip).unwrap();
    }

    /// A branch ref is a *file*. `refs/heads/a` can also exist as a directory
    /// when `a/b` is live, which is not the same thing as branch `a` existing.
    fn branch_exists(repo: &Path, name: &str) -> bool {
        repo.join(GFS_DIR)
            .join(REFS_DIR)
            .join(HEADS_DIR)
            .join(name)
            .is_file()
    }

    #[test]
    fn soft_delete_then_restore_round_trips_name_and_tip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        write_branch(repo, "feature", "a".repeat(64).as_str());

        let deleted = soft_delete_branch_ref(repo, "feature").unwrap();
        assert_eq!(deleted.name, "feature");
        assert_eq!(deleted.commit_hash, "a".repeat(64));
        assert!(!branch_exists(repo, "feature"), "ref should have moved");

        let listed = list_deleted_branch_refs(repo).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "feature");
        assert_eq!(listed[0].commit_hash, "a".repeat(64));

        let restored = restore_deleted_branch_ref(repo, "feature", u64::MAX).unwrap();
        assert_eq!(restored.commit_hash, "a".repeat(64));
        assert!(branch_exists(repo, "feature"));
        assert_eq!(
            fs::read_to_string(
                repo.join(GFS_DIR)
                    .join(REFS_DIR)
                    .join(HEADS_DIR)
                    .join("feature")
            )
            .unwrap()
            .trim(),
            "a".repeat(64)
        );
        assert!(
            list_deleted_branch_refs(repo).unwrap().is_empty(),
            "a restored entry should leave the deleted area"
        );
    }

    #[test]
    fn restore_refuses_when_the_name_is_live_again() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        write_branch(repo, "feature", "a".repeat(64).as_str());
        soft_delete_branch_ref(repo, "feature").unwrap();
        write_branch(repo, "feature", "b".repeat(64).as_str());

        assert!(restore_deleted_branch_ref(repo, "feature", u64::MAX).is_err());
        assert_eq!(
            fs::read_to_string(
                repo.join(GFS_DIR)
                    .join(REFS_DIR)
                    .join(HEADS_DIR)
                    .join("feature")
            )
            .unwrap()
            .trim(),
            "b".repeat(64),
            "the live branch must not be clobbered by a refused restore"
        );
    }

    /// The reason the timestamp is the outer path segment.
    ///
    /// `a` and `a/b` can never be live at the same time — a ref is a file, so
    /// `refs/heads/a` being a file blocks `refs/heads/a/b`, the same
    /// directory/file conflict git has. But *deleted* entries have no such
    /// mutual exclusion: delete `a`, then later create and delete `a/b`, and
    /// both are recoverable at once. Keying the deleted area by name first
    /// would need `a` to be a file and a directory simultaneously; keying it by
    /// deletion time makes the collision unreachable.
    #[test]
    fn a_deleted_branch_and_a_deleted_nested_branch_sharing_its_name_coexist() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();

        write_branch(repo, "a", "a".repeat(64).as_str());
        soft_delete_branch_ref(repo, "a").unwrap();

        // Only possible now that `a` is no longer a live ref.
        write_branch(repo, "a/b", "b".repeat(64).as_str());
        soft_delete_branch_ref(repo, "a/b").unwrap();

        let listed = list_deleted_branch_refs(repo).unwrap();
        let mut names: Vec<&str> = listed.iter().map(|d| d.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["a", "a/b"], "both deletions must survive");

        let restored = restore_deleted_branch_ref(repo, "a/b", u64::MAX).unwrap();
        assert_eq!(restored.commit_hash, "b".repeat(64));
        assert!(branch_exists(repo, "a/b"));
        assert!(
            !branch_exists(repo, "a"),
            "restoring one must not restore the other"
        );
    }

    /// The slot search must step on the *directory*, not on the name inside it.
    ///
    /// Keyed by name, two deletions of *different* names in one millisecond
    /// share a directory: the probe looks for `<ts>/<this name>`, which is
    /// absent, so it never steps. That makes the two tests around this one fail
    /// intermittently -- on a machine fast enough to run two deletions inside a
    /// millisecond -- which is how it reached CI green on Windows and red on
    /// Linux and macOS.
    ///
    /// A burst makes the collision reliable instead of leaving it to how fast
    /// the machine is.
    #[test]
    fn a_burst_of_deletions_never_shares_a_timestamp_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();

        const N: usize = 64;
        let mut slots = Vec::with_capacity(N);
        for i in 0..N {
            let name = format!("b{i}");
            write_branch(repo, &name, "a".repeat(64).as_str());
            slots.push(soft_delete_branch_ref(repo, &name).unwrap().deleted_at_ms);
        }

        let unique: std::collections::BTreeSet<u64> = slots.iter().copied().collect();
        assert_eq!(
            unique.len(),
            N,
            "each deletion needs its own slot; {} of {N} were handed a shared one",
            N - unique.len()
        );

        // On disk, not only in the returned value: the slot a caller is told
        // about and the directory the ref landed in have to agree.
        let base = deleted_refs_dir(repo);
        for slot in &unique {
            let held = fs::read_dir(base.join(slot.to_string())).unwrap().count();
            assert_eq!(held, 1, "slot {slot} holds {held} deletions, not one");
        }
        assert_eq!(list_deleted_branch_refs(repo).unwrap().len(), N);
    }

    #[test]
    fn deleting_the_same_name_twice_keeps_both_and_restores_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();

        write_branch(repo, "feature", "a".repeat(64).as_str());
        let first = soft_delete_branch_ref(repo, "feature").unwrap();
        write_branch(repo, "feature", "b".repeat(64).as_str());
        let second = soft_delete_branch_ref(repo, "feature").unwrap();
        assert_ne!(
            first.deleted_at_ms, second.deleted_at_ms,
            "two deletions must not share a slot"
        );

        assert_eq!(list_deleted_branch_refs(repo).unwrap().len(), 2);
        let restored = restore_deleted_branch_ref(repo, "feature", u64::MAX).unwrap();
        assert_eq!(
            restored.commit_hash,
            "b".repeat(64),
            "restore should take the most recent deletion"
        );
        assert_eq!(
            list_deleted_branch_refs(repo).unwrap().len(),
            1,
            "the older deletion should still be recoverable"
        );
    }

    #[test]
    fn prune_drops_expired_entries_and_keeps_in_window_ones() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        write_branch(repo, "fresh", "a".repeat(64).as_str());
        soft_delete_branch_ref(repo, "fresh").unwrap();

        // Backdate one entry by relocating it to an older timestamp directory,
        // which is the same thing the passage of time would do.
        write_branch(repo, "stale", "b".repeat(64).as_str());
        let stale = soft_delete_branch_ref(repo, "stale").unwrap();
        let base = deleted_refs_dir(repo);
        let old_ms = stale.deleted_at_ms - 10_000;
        fs::create_dir_all(base.join(old_ms.to_string())).unwrap();
        fs::rename(
            base.join(stale.deleted_at_ms.to_string()).join("stale"),
            base.join(old_ms.to_string()).join("stale"),
        )
        .unwrap();
        fs::remove_dir(base.join(stale.deleted_at_ms.to_string())).unwrap();

        let pruned = prune_expired_deleted_refs(repo, 5_000).unwrap();
        assert_eq!(pruned, 1);
        let names: Vec<String> = list_deleted_branch_refs(repo)
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(names, vec!["fresh".to_string()]);
    }

    /// A branch name becomes a path segment, so a traversing name addresses
    /// files outside `refs/heads`. `branch -d ../heads/main` otherwise deletes
    /// `main` while the current-branch guard, which compares raw strings, sees a
    /// name that is not the current branch.
    #[test]
    fn validate_branch_name_rejects_names_that_escape_refs_heads() {
        for good in ["main", "feature", "team/alpha", "a.b", "release-1.2"] {
            assert!(validate_branch_name(good).is_ok(), "{good} should be valid");
        }
        for bad in [
            "",
            ".",
            "..",
            "./main",
            "../heads/main",
            "../../../../pwned",
            "team//alpha",
            "team/../../escape",
            "/absolute",
            "back\\slash",
        ] {
            assert!(
                validate_branch_name(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn soft_delete_refuses_a_traversing_name_instead_of_moving_another_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        write_branch(repo, "main", "a".repeat(64).as_str());

        assert!(soft_delete_branch_ref(repo, "../heads/main").is_err());
        assert!(soft_delete_branch_ref(repo, "./main").is_err());
        assert!(
            branch_exists(repo, "main"),
            "a refused delete must not touch the ref it would have resolved to"
        );
    }

    /// Expiry has to hold on read. Pruning alone runs only during `branch -d`,
    /// so a repo where nothing is being deleted would keep entries restorable
    /// long after the window they were documented to have.
    #[test]
    fn recoverable_listing_excludes_entries_past_the_window() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        write_branch(repo, "fresh", "a".repeat(64).as_str());
        soft_delete_branch_ref(repo, "fresh").unwrap();

        assert_eq!(
            list_recoverable_branch_refs(repo, 60_000).unwrap().len(),
            1,
            "an entry inside the window is recoverable"
        );
        assert!(
            list_recoverable_branch_refs(repo, 0).unwrap().is_empty(),
            "a zero window makes it immediately unrecoverable"
        );
        assert_eq!(
            list_deleted_branch_refs(repo).unwrap().len(),
            1,
            "filtering must not delete anything; the entry is still on disk"
        );
    }

    #[test]
    fn listing_is_empty_and_pruning_is_a_no_op_before_any_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        assert!(list_deleted_branch_refs(repo).unwrap().is_empty());
        assert_eq!(prune_expired_deleted_refs(repo, 1).unwrap(), 0);
    }

    fn create_valid_repo_layout(path: &Path) -> io::Result<()> {
        let gfs = path.join(GFS_DIR);
        fs::create_dir_all(&gfs)?;

        fs::write(
            gfs.join(HEAD_FILE),
            format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, MAIN_BRANCH),
        )?;

        let config_toml = r#"version = "1"
[repository]
name = "test-repo"
"#;
        fs::write(gfs.join(CONFIG_FILE), config_toml)?;

        let commit_id = "0000000000000000000000000000000000000000";
        fs::create_dir_all(gfs.join(REFS_DIR).join(HEADS_DIR))?;
        fs::write(
            gfs.join(REFS_DIR).join(HEADS_DIR).join(MAIN_BRANCH),
            commit_id,
        )?;

        fs::create_dir(gfs.join(OBJECTS_DIR))?;

        // workspace for current branch: workspaces/main/0/data (one persistent workspace per branch)
        fs::create_dir_all(
            gfs.join(WORKSPACES_DIR)
                .join(MAIN_BRANCH)
                .join(BRANCH_WORKSPACE_SEGMENT)
                .join(WORKSPACE_DATA_DIR),
        )?;

        Ok(())
    }

    #[test]
    fn test_validate_repo_layout_valid() -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = TempDir::new()?;
        let repo_dir = temp_dir.path().join("repo");
        fs::create_dir(&repo_dir)?;

        // Create a valid repository layout
        create_valid_repo_layout(&repo_dir)?;

        // Validate the repository layout (.gfs dir)
        let result = validate_repo_layout(&repo_dir.join(GFS_DIR));
        assert!(
            result.is_ok(),
            "Valid repository layout should pass validation"
        );

        Ok(())
    }

    #[test]
    fn directory_logical_and_physical_size_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let temp = TempDir::new()?;
        let dir = temp.path();
        fs::write(dir.join("a"), "hello")?; // 5 bytes
        fs::write(dir.join("b"), "world")?; // 5 bytes
        fs::create_dir(dir.join("sub"))?;
        fs::write(dir.join("sub").join("c"), "x")?; // 1 byte
        let logical = directory_logical_size_bytes(dir)?;
        assert_eq!(logical, 11, "logical = 5+5+1");
        let physical = directory_physical_size_bytes(dir)?;
        assert!(
            physical >= logical,
            "physical (blocks) should be >= logical"
        );
        Ok(())
    }

    /// `gfs init .` records a relative WORKSPACE, so resolving it against the
    /// process working directory rather than the repository made `gfs commit
    /// --path <repo>` fail in the storage adapter from any other directory.
    #[test]
    fn a_relative_workspace_resolves_against_the_repository_not_the_cwd() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        let relative = format!("./{GFS_DIR}/{WORKSPACES_DIR}/{MAIN_BRANCH}/0/{WORKSPACE_DATA_DIR}");
        fs::create_dir_all(repo_dir.join(GFS_DIR)).unwrap();
        fs::write(repo_dir.join(GFS_DIR).join(WORKSPACE_FILE), &relative).unwrap();

        let resolved = get_active_workspace_data_dir(&repo_dir).unwrap();

        assert!(
            resolved.starts_with(&repo_dir),
            "expected a path under {}, got {}",
            repo_dir.display(),
            resolved.display()
        );
        assert_eq!(resolved, repo_dir.join(&relative));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_workspace_is_refused_when_the_workspace_file_is_missing_too() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        let outside = temp_dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        init_repo_layout(&repo_dir, None).unwrap();
        let gfs_dir = repo_dir.join(GFS_DIR);
        fs::remove_file(gfs_dir.join(WORKSPACE_FILE)).unwrap();
        let data = get_active_workspace_data_dir(&repo_dir).unwrap();
        fs::remove_dir(&data).unwrap();
        std::os::unix::fs::symlink(&outside, &data).unwrap();

        assert!(get_active_workspace_data_dir(&repo_dir).is_err());
    }

    #[test]
    fn a_mount_point_outside_the_repository_is_refused_except_for_a_kubernetes_volume() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();
        let workspace = get_active_workspace_data_dir(&repo_dir).unwrap();
        for (mount_point, accepted) in [
            (workspace.to_string_lossy().as_ref(), true),
            ("/etc", false),
            ("../elsewhere", false),
        ] {
            update_project_mount_point(&repo_dir, mount_point.into()).unwrap();
            assert_eq!(
                get_mount_point(&repo_dir).is_ok(),
                accepted,
                "{mount_point}"
            );
        }

        let mut config = GfsConfig::load(&repo_dir).unwrap();
        config.mount_point = Some("gfs-pg-1-data".into());
        config.runtime = Some(RuntimeConfig {
            runtime_provider: "kubernetes".into(),
            runtime_version: "1".into(),
            container_name: "gfs-pg-1".into(),
        });
        config.save(&repo_dir).unwrap();
        assert_eq!(
            get_mount_point(&repo_dir).unwrap().as_deref(),
            Some("gfs-pg-1-data")
        );
    }

    #[test]
    fn a_moved_repository_finds_its_workspace_and_a_copy_never_uses_the_originals() {
        let temp_dir = TempDir::new().unwrap();
        let original = temp_dir.path().join("original");
        let moved = temp_dir.path().join("moved");
        let data = Path::new(GFS_DIR)
            .join(WORKSPACES_DIR)
            .join("team/feature/0")
            .join(WORKSPACE_DATA_DIR);
        fs::create_dir_all(original.join(&data)).unwrap();
        set_active_workspace_data_dir(&original, &original.join(&data)).unwrap();

        fs::rename(&original, &moved).unwrap();
        assert_eq!(
            get_active_workspace_data_dir(&moved).unwrap(),
            moved.join(&data)
        );

        fs::create_dir_all(original.join(&data)).unwrap();
        assert!(get_active_workspace_data_dir(&moved).is_err());
    }

    #[test]
    fn an_active_workspace_outside_the_repository_is_refused() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        let outside = temp_dir.path().join("outside");
        fs::create_dir_all(repo_dir.join(GFS_DIR)).unwrap();
        fs::create_dir_all(&outside).unwrap();
        for recorded in [
            outside.to_string_lossy().into_owned(),
            "../outside".into(),
            format!("{GFS_DIR}/{WORKSPACES_DIR}/../../../outside"),
            GFS_DIR.into(),
        ] {
            fs::write(repo_dir.join(GFS_DIR).join(WORKSPACE_FILE), &recorded).unwrap();
            let refused = get_active_workspace_data_dir(&repo_dir);
            assert!(
                matches!(refused, Err(RepoError::InvalidLayout(_))),
                "{recorded}: {refused:?}"
            );
        }
    }

    /// An absolute WORKSPACE, which is what `checkout` writes, must survive the
    /// join unchanged.
    #[test]
    fn an_absolute_workspace_is_returned_as_recorded() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        let absolute = repo_dir
            .join(GFS_DIR)
            .join(WORKSPACES_DIR)
            .join("other")
            .join("0")
            .join(WORKSPACE_DATA_DIR);
        fs::create_dir_all(repo_dir.join(GFS_DIR)).unwrap();
        fs::write(
            repo_dir.join(GFS_DIR).join(WORKSPACE_FILE),
            absolute.to_string_lossy().as_ref(),
        )
        .unwrap();

        assert_eq!(get_active_workspace_data_dir(&repo_dir).unwrap(), absolute);
    }

    #[test]
    fn test_validate_repo_layout_missing_head() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        fs::create_dir_all(repo_dir.join(GFS_DIR)).unwrap();

        // Create everything except HEAD under .gfs
        let config_toml = r#"version = "1"
[repository]
name = "test-repo"
"#;
        fs::write(repo_dir.join(GFS_DIR).join(CONFIG_FILE), config_toml).unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR)).unwrap();
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            "0000000000000000000000000000000000000000",
        )
        .unwrap();
        fs::create_dir(repo_dir.join(GFS_DIR).join(OBJECTS_DIR)).unwrap();

        let result = validate_repo_layout(&repo_dir.join(GFS_DIR));
        match result {
            Err(RepoError::MissingFile(path)) => {
                assert_eq!(path, repo_dir.join(GFS_DIR).join(HEAD_FILE));
            }
            _ => panic!("Expected MissingFile error"),
        }
    }

    #[test]
    fn test_validate_repo_layout_invalid_config() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        fs::create_dir_all(repo_dir.join(GFS_DIR)).unwrap();

        fs::write(repo_dir.join(GFS_DIR).join(CONFIG_FILE), "invalid toml [[").unwrap();
        fs::write(
            repo_dir.join(GFS_DIR).join(HEAD_FILE),
            format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, MAIN_BRANCH),
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR)).unwrap();
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            "0000000000000000000000000000000000000000",
        )
        .unwrap();
        fs::create_dir(repo_dir.join(GFS_DIR).join(OBJECTS_DIR)).unwrap();

        let result = validate_repo_layout(&repo_dir.join(GFS_DIR));
        assert!(matches!(result, Err(RepoError::InvalidConfig(_))));
    }

    #[test]
    fn test_validate_repo_layout_missing_workspace() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        fs::create_dir_all(repo_dir.join(GFS_DIR)).unwrap();

        // Create everything except workspaces/main/<commit_id>/data
        let config_toml = r#"version = "1"
[repository]
name = "test-repo"
"#;
        fs::write(repo_dir.join(GFS_DIR).join(CONFIG_FILE), config_toml).unwrap();
        fs::write(
            repo_dir.join(GFS_DIR).join(HEAD_FILE),
            format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, MAIN_BRANCH),
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR)).unwrap();
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            "0000000000000000000000000000000000000000",
        )
        .unwrap();
        fs::create_dir(repo_dir.join(GFS_DIR).join(OBJECTS_DIR)).unwrap();

        let result = validate_repo_layout(&repo_dir.join(GFS_DIR));
        match result {
            Err(RepoError::InvalidLayout(msg)) => {
                assert!(
                    msg.contains("workspace data directory"),
                    "expected message about workspace data directory, got: {}",
                    msg
                );
            }
            _ => panic!("Expected InvalidLayout error, got {:?}", result),
        }
    }

    #[test]
    fn test_get_current_branch() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let result = get_current_branch(&repo_dir).unwrap();
        assert!(result == MAIN_BRANCH);
    }

    #[test]
    fn init_repo_layout_fails_when_already_initialized() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let result = init_repo_layout(&repo_dir, None);
        assert!(matches!(result, Err(RepoError::AlreadyInitialized(_))));
    }

    #[test]
    fn test_get_snapshot_from_branch() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        //write to branch the commit hash
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            "1000000000000000000000000000000000000000",
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join("10"))
            .map_err(RepoError::from)
            .unwrap();

        let commit = Commit {
            hash: Some("1000000000000000000000000000000000000000".to_string()),
            message: "Initial commit".to_string(),
            timestamp: Utc::now(),
            author: "test".to_string(),
            author_email: None,
            author_date: Utc::now(),
            committer: "test".to_string(),
            committer_email: None,
            committer_date: Utc::now(),
            parents: None,
            snapshot_hash: "0000000000000000000000000000000000000000".to_string(),
            schema_hash: None,
            database_provider: None,
            database_version: None,
            files_added: None,
            files_deleted: None,
            files_modified: None,
            files_renamed: None,
            files_ref: None,
            files_count: None,
            snapshot_size_bytes: None,
            blocks_added: None,
            blocks_deleted: None,
            db_objects_added: None,
            db_objects_deleted: None,
            db_objects_modified: None,
        };

        let commit_path = repo_dir
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join("10")
            .join("00000000000000000000000000000000000000");
        fs::write(&commit_path, serde_json::to_string(&commit).unwrap()).unwrap();

        let result = get_snapshot_from_branch(&repo_dir, MAIN_BRANCH).unwrap();
        assert!(result == "0000000000000000000000000000000000000000");
    }

    #[test]
    fn is_branch_true() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Branch "main" should exist
        let exists = is_branch(&repo_dir, MAIN_BRANCH);
        assert!(exists);

        // Branch "develop" should not exist
        let not_exists = is_branch(&repo_dir, "develop");
        assert!(!not_exists);

        // Create "develop" branch
        let heads_dir = repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
        fs::write(heads_dir.join("develop"), "deadbeef").unwrap();

        // Now "develop" should exist
        let now_exists = is_branch(&repo_dir, "develop");
        assert!(now_exists);
    }

    /// `split_at(2)` panics below two bytes and also when byte 2 lands inside a
    /// character -- `"€"` is three bytes and splits in the middle of one, so a
    /// byte-length check alone does not cover it. `is_commit` is `pub`.
    #[test]
    fn is_commit_does_not_panic_on_a_hash_that_cannot_be_sharded() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        for bad in ["", "a", "\u{20ac}", "\u{20ac}abc"] {
            assert!(!is_commit(&repo_dir, bad), "{bad:?} must not shard");
        }
        assert!(
            !is_commit(&repo_dir, &"c".repeat(64)),
            "well-formed but absent"
        );
    }

    /// `Path::join` discards the prefix when the argument is absolute, so a branch
    /// name could name any writable path on the machine: `gfs branch /tmp/x` wrote
    /// a file there and reported success. `..` walks out the same way.
    #[test]
    fn a_branch_name_cannot_escape_refs_heads() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        for bad in ["/tmp/escaped", "../../traversed", "..", "a/../../b", ""] {
            assert!(
                branch_ref_path(&repo_dir, bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        for good in ["feat", "team/alpha", "a.b", "1234"] {
            let p = branch_ref_path(&repo_dir, good).unwrap();
            assert!(
                p.starts_with(repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR)),
                "{good:?} must stay inside refs/heads, got {p:?}"
            );
        }
    }

    /// Rejecting `..` and absolute names is not enough: a symlink already inside
    /// `refs/heads` escapes just as well, and the name that does it looks
    /// entirely ordinary. `sub/x` with `sub -> /tmp` wrote `/tmp/x` and reported
    /// success -- on both platforms, and on the base build too.
    ///
    /// Unix-only because of how the escape is *built*, not because of what it
    /// proves. `std::os::unix` does not exist on Windows, so an unguarded
    /// reference here fails the whole `gfs-domain` test target to compile there
    /// (E0433) rather than skipping one case. Creating a symlink on Windows also
    /// needs `SeCreateSymbolicLinkPrivilege` or Developer Mode, so the setup is
    /// not portable even spelled the Windows way.
    ///
    /// The guard itself is not unix-only: `branch_ref_path` canonicalises, and
    /// canonicalisation resolves Windows junctions -- which an unprivileged user
    /// *can* create -- just as it resolves symlinks. So the protection holds on
    /// Windows; it is only unverified there.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_component_inside_refs_heads_cannot_escape() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let outside = TempDir::new().unwrap();
        let heads = repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
        std::os::unix::fs::symlink(outside.path(), heads.join("sub")).unwrap();

        assert!(
            branch_ref_path(&repo_dir, "sub/x").is_err(),
            "a name whose parent resolves outside refs/heads must be refused"
        );
        // A real nested branch must still work, or the check is just a ban on '/'.
        std::fs::create_dir_all(heads.join("team")).unwrap();
        assert!(branch_ref_path(&repo_dir, "team/alpha").is_ok());
    }

    /// `get_commit_from_hash` shards with `split_at(2)`, which panics below two
    /// bytes and when byte 2 falls inside a character. It is reached with whatever
    /// a ref file holds, and a one-byte ref is what a crash during a ref write
    /// leaves, so `gfs log` panicked on a damaged repository rather than reporting
    /// it.
    #[test]
    fn a_ref_too_short_to_shard_is_an_error_not_a_panic() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        for bad in ["x", "", "\u{20ac}"] {
            assert!(
                get_commit_from_hash(&repo_dir, bad).is_err(),
                "{bad:?} must error rather than panic"
            );
        }
    }

    /// Nothing checks a commit object's content against the hash it is stored
    /// under, so a damaged `files_ref` or `schema_hash` reaches these readers as
    /// it is. A one-byte value panicked `gfs checkout`; it must be reported as a
    /// damaged object, naming the field.
    #[test]
    fn a_stored_hash_that_is_not_a_plain_name_is_a_damaged_object() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        for bad in [
            "a",
            "",
            "a\u{20ac}",
            "aa",
            "aa/etc/passwd",
            "../x",
            "aa../../x",
            "aa\\x",
        ] {
            match get_file_entries_by_ref(&repo_dir, bad) {
                Err(RepoError::InvalidLayout(msg)) => assert!(msg.contains("files_ref"), "{msg}"),
                other => {
                    panic!("files_ref {bad:?}: expected a damaged-object error, got {other:?}")
                }
            }
            match get_schema_by_hash(&repo_dir, bad) {
                Err(RepoError::InvalidLayout(msg)) => assert!(msg.contains("schema_hash"), "{msg}"),
                other => {
                    panic!("schema_hash {bad:?}: expected a damaged-object error, got {other:?}")
                }
            }
        }
    }

    #[test]
    fn is_branch_long_name_true() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Branch "feature/1234" should not exist
        let not_exists = is_branch(&repo_dir, "feature/1234");
        assert!(!not_exists);

        // Create "feature/1234" branch
        let heads_dir = repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
        fs::create_dir_all(heads_dir.join("feature")).unwrap();
        fs::write(heads_dir.join("feature/1234"), "deadbeef").unwrap();

        // Now "feature/1234" should exist
        let now_exists = is_branch(&repo_dir, "feature/1234");
        assert!(now_exists);
    }

    #[test]
    fn is_branch_false() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Branch "feature" should not exist
        assert!(!is_branch(&repo_dir, "feature/123"));

        // Remove "main" branch file
        let heads_dir = repo_dir.join(GFS_DIR).join(REFS_DIR).join(HEADS_DIR);
        fs::remove_file(heads_dir.join(MAIN_BRANCH)).unwrap();

        // Now "main" should not exist as a branch
        assert!(!is_branch(&repo_dir, MAIN_BRANCH));
    }

    #[test]
    fn is_commit_true() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Create commit with sha256
        let objects_dir = repo_dir.join(GFS_DIR).join(OBJECTS_DIR);
        fs::create_dir_all(objects_dir.join("00")).unwrap();
        fs::write(
            objects_dir
                .join("00")
                .join("0000000000000000000000000000000000000000"),
            "{}",
        )
        .unwrap();

        // Commit "0" should exist
        assert!(is_commit(
            &repo_dir,
            "000000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn is_commit_false() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Commit "0" should not exist
        assert!(!is_commit(
            &repo_dir,
            "000000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn rev_parse_head_returns_current_commit() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let result = rev_parse(&repo_dir, HEAD_FILE).unwrap();
        assert_eq!(result, "0");
    }

    #[test]
    fn rev_parse_branch_returns_branch_tip() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let hash = "ab00000000000000000000000000000000000000000000000000000000000000";
        let (dir_part, file_part) = hash.split_at(2);
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            hash,
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join(dir_part)).unwrap();
        let commit = Commit {
            hash: Some(hash.to_string()),
            message: "test".to_string(),
            timestamp: Utc::now(),
            author: "test".to_string(),
            author_email: None,
            author_date: Utc::now(),
            committer: "test".to_string(),
            committer_email: None,
            committer_date: Utc::now(),
            parents: None,
            snapshot_hash: "00".to_string(),
            schema_hash: None,
            database_provider: None,
            database_version: None,
            files_added: None,
            files_deleted: None,
            files_modified: None,
            files_renamed: None,
            files_ref: None,
            files_count: None,
            snapshot_size_bytes: None,
            blocks_added: None,
            blocks_deleted: None,
            db_objects_added: None,
            db_objects_deleted: None,
            db_objects_modified: None,
        };
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(OBJECTS_DIR)
                .join(dir_part)
                .join(file_part),
            serde_json::to_string(&commit).unwrap(),
        )
        .unwrap();

        let result = rev_parse(&repo_dir, MAIN_BRANCH).unwrap();
        assert_eq!(result, hash);
    }

    #[test]
    fn rev_parse_full_hash_returns_hash() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let hash = "05b7f94787d35209e01292a9da8c844cb59ff907758ba81f1f60eba3b437b2f1";
        let (dir_part, file_part) = hash.split_at(2);
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join(dir_part)).unwrap();
        let commit = Commit {
            hash: Some(hash.to_string()),
            message: "test".to_string(),
            timestamp: Utc::now(),
            author: "test".to_string(),
            author_email: None,
            author_date: Utc::now(),
            committer: "test".to_string(),
            committer_email: None,
            committer_date: Utc::now(),
            parents: None,
            snapshot_hash: "00".to_string(),
            schema_hash: None,
            database_provider: None,
            database_version: None,
            files_added: None,
            files_deleted: None,
            files_modified: None,
            files_renamed: None,
            files_ref: None,
            files_count: None,
            snapshot_size_bytes: None,
            blocks_added: None,
            blocks_deleted: None,
            db_objects_added: None,
            db_objects_deleted: None,
            db_objects_modified: None,
        };
        let object_path = repo_dir
            .join(GFS_DIR)
            .join(OBJECTS_DIR)
            .join(dir_part)
            .join(file_part);
        fs::write(&object_path, serde_json::to_string(&commit).unwrap()).unwrap();

        let result = rev_parse(&repo_dir, hash).unwrap();
        assert_eq!(result, hash);
    }

    #[test]
    fn rev_parse_zero_returns_zero() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let result = rev_parse(&repo_dir, "0").unwrap();
        assert_eq!(result, "0");
    }

    #[test]
    fn rev_parse_invalid_returns_error() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let result = rev_parse(&repo_dir, "unknown-branch");
        assert!(matches!(result, Err(RepoError::RevisionNotFound(_))));
    }

    #[test]
    fn get_refs_pointing_to_branch_tip() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let hash = "ef00000000000000000000000000000000000000000000000000000000000000";
        let (dir_part, file_part) = hash.split_at(2);
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            hash,
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join(dir_part)).unwrap();
        let commit = Commit {
            hash: Some(hash.to_string()),
            message: "test".to_string(),
            timestamp: Utc::now(),
            author: "test".to_string(),
            author_email: None,
            author_date: Utc::now(),
            committer: "test".to_string(),
            committer_email: None,
            committer_date: Utc::now(),
            parents: None,
            snapshot_hash: "00".to_string(),
            schema_hash: None,
            database_provider: None,
            database_version: None,
            files_added: None,
            files_deleted: None,
            files_modified: None,
            files_renamed: None,
            files_ref: None,
            files_count: None,
            snapshot_size_bytes: None,
            blocks_added: None,
            blocks_deleted: None,
            db_objects_added: None,
            db_objects_deleted: None,
            db_objects_modified: None,
        };
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(OBJECTS_DIR)
                .join(dir_part)
                .join(file_part),
            serde_json::to_string(&commit).unwrap(),
        )
        .unwrap();

        let refs = get_refs_pointing_to(&repo_dir, hash).unwrap();
        assert!(refs.contains(&"HEAD -> main".to_string()));
        assert!(refs.contains(&MAIN_BRANCH.to_string()));
    }

    #[test]
    fn get_refs_pointing_to_detached_head() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let hash = "12abcd0000000000000000000000000000000000000000000000000000000000";
        let (dir_part, file_part) = hash.split_at(2);
        fs::write(repo_dir.join(GFS_DIR).join(HEAD_FILE), hash).unwrap();
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(REFS_DIR)
                .join(HEADS_DIR)
                .join(MAIN_BRANCH),
            "0",
        )
        .unwrap();
        fs::create_dir_all(repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join(dir_part)).unwrap();
        let commit = Commit {
            hash: Some(hash.to_string()),
            message: "test".to_string(),
            timestamp: Utc::now(),
            author: "test".to_string(),
            author_email: None,
            author_date: Utc::now(),
            committer: "test".to_string(),
            committer_email: None,
            committer_date: Utc::now(),
            parents: None,
            snapshot_hash: "00".to_string(),
            schema_hash: None,
            database_provider: None,
            database_version: None,
            files_added: None,
            files_deleted: None,
            files_modified: None,
            files_renamed: None,
            files_ref: None,
            files_count: None,
            snapshot_size_bytes: None,
            blocks_added: None,
            blocks_deleted: None,
            db_objects_added: None,
            db_objects_deleted: None,
            db_objects_modified: None,
        };
        fs::write(
            repo_dir
                .join(GFS_DIR)
                .join(OBJECTS_DIR)
                .join(dir_part)
                .join(file_part),
            serde_json::to_string(&commit).unwrap(),
        )
        .unwrap();

        let refs = get_refs_pointing_to(&repo_dir, hash).unwrap();
        assert_eq!(refs, vec![HEAD_FILE.to_string()]);
    }

    #[test]
    fn test_get_ancestor_commit_zero_generations() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(3);
        let result = get_ancestor_commit(&repo, &commits[2], 0).unwrap();
        assert_eq!(result, commits[2]);
    }

    #[test]
    fn test_get_ancestor_commit_one_generation() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(3);
        let result = get_ancestor_commit(&repo, &commits[2], 1).unwrap();
        assert_eq!(result, commits[1]);
    }

    #[test]
    fn test_get_ancestor_commit_multiple_generations() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(5);
        let result = get_ancestor_commit(&repo, &commits[4], 3).unwrap();
        assert_eq!(result, commits[1]);
    }

    #[test]
    fn test_get_ancestor_commit_all_the_way_back() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(5);
        let result = get_ancestor_commit(&repo, &commits[4], 4).unwrap();
        assert_eq!(result, commits[0]);
    }

    #[test]
    fn test_get_ancestor_commit_too_far_returns_error() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(3);
        let result = get_ancestor_commit(&repo, &commits[2], 5);
        assert!(matches!(result, Err(RepoError::RevisionNotFound(_))));
    }

    #[test]
    fn test_rev_parse_head_tilde_one() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(3);
        let result = rev_parse(&repo, "HEAD~1").unwrap();
        assert_eq!(result, commits[1]);
    }

    #[test]
    fn test_rev_parse_head_tilde_two() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(5);
        let result = rev_parse(&repo, "HEAD~2").unwrap();
        assert_eq!(result, commits[2]);
    }

    #[test]
    fn test_rev_parse_branch_tilde_notation() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(4);
        let result = rev_parse(&repo, "main~2").unwrap();
        assert_eq!(result, commits[1]);
    }

    #[test]
    fn test_rev_parse_hash_tilde_notation() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(5);
        let hash = &commits[4];
        let result = rev_parse(&repo, &format!("{}~3", hash)).unwrap();
        assert_eq!(result, commits[1]);
    }

    #[test]
    fn test_rev_parse_tilde_without_number_defaults_to_one() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(3);
        let result = rev_parse(&repo, "HEAD~").unwrap();
        assert_eq!(result, commits[1]);
    }

    #[test]
    fn test_rev_parse_tilde_zero_returns_same_commit() {
        let (_temp, repo, commits) = setup_test_repo_with_commits(3);
        let result = rev_parse(&repo, "HEAD~0").unwrap();
        assert_eq!(result, commits[2]);
    }

    #[test]
    fn test_rev_parse_invalid_tilde_count() {
        let (_temp, repo, _commits) = setup_test_repo_with_commits(3);
        let result = rev_parse(&repo, "HEAD~abc");
        assert!(matches!(result, Err(RepoError::RevisionNotFound(_))));
    }

    #[test]
    fn test_rev_parse_tilde_exceeds_history() {
        let (_temp, repo, _commits) = setup_test_repo_with_commits(3);
        let result = rev_parse(&repo, "HEAD~10");
        assert!(matches!(result, Err(RepoError::RevisionNotFound(_))));
    }

    fn setup_test_repo_with_commits(commit_count: usize) -> (TempDir, PathBuf, Vec<String>) {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        let mut commits = Vec::new();
        let mut parent = None;

        for i in 0..commit_count {
            let hash = format!("{:0>64}", i); // Fake hash for testing
            let gfs_dir = repo_dir.join(GFS_DIR);
            let objects_dir = gfs_dir.join(OBJECTS_DIR);
            let (dir, file) = hash.split_at(2);
            fs::create_dir_all(objects_dir.join(dir)).unwrap();

            let commit = Commit {
                hash: Some(hash.clone()),
                message: format!("Commit {}", i),
                timestamp: Utc::now(),
                parents: parent.as_ref().map(|p: &String| vec![p.clone()]),
                snapshot_hash: format!("snap{}", i),
                author: "test".into(),
                author_email: None,
                author_date: Utc::now(),
                committer: "test".into(),
                committer_email: None,
                committer_date: Utc::now(),
                schema_hash: None,
                database_provider: None,
                database_version: None,
                files_added: None,
                files_deleted: None,
                files_modified: None,
                files_renamed: None,
                files_ref: None,
                files_count: None,
                snapshot_size_bytes: None,
                blocks_added: None,
                blocks_deleted: None,
                db_objects_added: None,
                db_objects_deleted: None,
                db_objects_modified: None,
            };

            let commit_json = serde_json::to_string_pretty(&commit).unwrap();
            fs::write(objects_dir.join(dir).join(file), commit_json).unwrap();

            commits.push(hash.clone());
            parent = Some(hash);
        }

        // Update main branch to point to last commit
        let main_ref = repo_dir
            .join(GFS_DIR)
            .join(REFS_DIR)
            .join(HEADS_DIR)
            .join(MAIN_BRANCH);
        fs::write(main_ref, commits.last().unwrap()).unwrap();

        // Update HEAD to point to main branch
        let head_path = repo_dir.join(GFS_DIR).join(HEAD_FILE);
        fs::write(
            head_path,
            format!("ref: {}/{}/{}", REFS_DIR, HEADS_DIR, MAIN_BRANCH),
        )
        .unwrap();

        (temp_dir, repo_dir, commits)
    }

    // -------------------------------------------------------------------------
    // Short Hash Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_find_commits_by_prefix_unique_match() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Create commits with distinct prefixes
        let hash1 = "a1b2c3d4e5f60000000000000000000000000000000000000000000000000000";
        let hash2 = "b1b2c3d4e5f60000000000000000000000000000000000000000000000000000";

        create_test_commit_with_hash(&repo_dir, hash1, None);
        create_test_commit_with_hash(&repo_dir, hash2, Some(hash1));

        // Search with unique prefix for hash2
        let matches = find_commits_by_prefix(&repo_dir, "b1b2c3").unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0], hash2);
    }

    #[test]
    fn test_find_commits_by_prefix_no_match() {
        let (_temp, repo, _commits) = setup_test_repo_with_commits(3);
        // Search for non-existent prefix
        let matches = find_commits_by_prefix(&repo, "ffffffff").unwrap();
        assert_eq!(matches.len(), 0);
    }

    #[test]
    fn test_find_commits_by_prefix_too_short() {
        let (_temp, repo, _commits) = setup_test_repo_with_commits(3);
        // Try 3-char prefix (minimum is 4)
        let result = find_commits_by_prefix(&repo, "abc");
        assert!(matches!(result, Err(RepoError::InvalidLayout(_))));
    }

    #[test]
    fn test_find_commits_by_prefix_invalid_chars() {
        let (_temp, repo, _commits) = setup_test_repo_with_commits(3);
        // Try prefix with 'g' (not a hex digit)
        let result = find_commits_by_prefix(&repo, "abc12g");
        assert!(matches!(result, Err(RepoError::InvalidLayout(_))));
    }

    #[test]
    fn test_rev_parse_short_hash_unique() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Create commits with distinct prefixes
        let hash = "a1b2c3d4e5f60000000000000000000000000000000000000000000000000000";
        create_test_commit_with_hash(&repo_dir, hash, None);

        // Use 7-char prefix (Git-like)
        let result = rev_parse(&repo_dir, "a1b2c3d").unwrap();
        assert_eq!(result, hash);
    }

    #[test]
    fn test_rev_parse_short_hash_minimum_length() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Create commit with distinct prefix
        let hash = "abcd1234e5f60000000000000000000000000000000000000000000000000000";
        create_test_commit_with_hash(&repo_dir, hash, None);

        // Use 4-char prefix (minimum length)
        let result = rev_parse(&repo_dir, "abcd").unwrap();
        assert_eq!(result, hash);
    }

    #[test]
    fn test_rev_parse_short_hash_with_tilde() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Create commits with distinct prefixes
        let hash1 = "a1111111111111111111111111111111111111111111111111111111111111111";
        let hash2 = "b2222222222222222222222222222222222222222222222222222222222222222";
        let hash3 = "c3333333333333333333333333333333333333333333333333333333333333333";

        create_test_commit_with_hash(&repo_dir, hash1, None);
        create_test_commit_with_hash(&repo_dir, hash2, Some(hash1));
        create_test_commit_with_hash(&repo_dir, hash3, Some(hash2));

        // Update main branch to point to hash3
        let main_ref = repo_dir
            .join(GFS_DIR)
            .join(REFS_DIR)
            .join(HEADS_DIR)
            .join(MAIN_BRANCH);
        fs::write(main_ref, hash3).unwrap();

        // Use short hash with tilde notation
        let result = rev_parse(&repo_dir, "c333333~2").unwrap();
        assert_eq!(result, hash1);
    }

    #[test]
    fn test_rev_parse_short_hash_not_found() {
        let (_temp, repo, _commits) = setup_test_repo_with_commits(3);
        // Try non-existent short hash
        let result = rev_parse(&repo, "ffffffff");
        assert!(matches!(result, Err(RepoError::RevisionNotFound(_))));
    }

    #[test]
    fn test_format_commit_hash_short() {
        let hash = "a1b2c3d4e5f67890123456789012345678901234567890123456789012345678";
        let result = format_commit_hash(hash, false);
        assert_eq!(result, "a1b2c3d");
        assert_eq!(result.len(), DEFAULT_SHORT_HASH_LEN);
    }

    #[test]
    fn test_format_commit_hash_full() {
        let hash = "a1b2c3d4e5f67890123456789012345678901234567890123456789012345678";
        let result = format_commit_hash(hash, true);
        assert_eq!(result, hash);
        assert_eq!(result.len(), 64);
    }

    #[test]
    fn test_format_commit_hash_already_short() {
        let hash = "abc123";
        let result = format_commit_hash(hash, false);
        assert_eq!(result, hash);
    }

    // Helper function to create commits with specific hash prefixes
    fn create_test_commit_with_hash(repo_dir: &Path, hash: &str, parent: Option<&str>) {
        let gfs_dir = repo_dir.join(GFS_DIR);
        let objects_dir = gfs_dir.join(OBJECTS_DIR);
        let (dir, file) = hash.split_at(2);
        fs::create_dir_all(objects_dir.join(dir)).unwrap();

        let commit = Commit {
            hash: Some(hash.to_string()),
            message: "Test commit".to_string(),
            timestamp: Utc::now(),
            parents: parent.map(|p| vec![p.to_string()]),
            snapshot_hash: "snap".to_string(),
            author: "test".into(),
            author_email: None,
            author_date: Utc::now(),
            committer: "test".into(),
            committer_email: None,
            committer_date: Utc::now(),
            schema_hash: None,
            database_provider: None,
            database_version: None,
            files_added: None,
            files_deleted: None,
            files_modified: None,
            files_renamed: None,
            files_ref: None,
            files_count: None,
            snapshot_size_bytes: None,
            blocks_added: None,
            blocks_deleted: None,
            db_objects_added: None,
            db_objects_deleted: None,
            db_objects_modified: None,
        };

        let commit_json = serde_json::to_string_pretty(&commit).unwrap();
        fs::write(objects_dir.join(dir).join(file), commit_json).unwrap();
    }

    #[test]
    fn test_rev_parse_ambiguous_short_hash() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();

        // Create two commits with same prefix
        let hash1 = "abc1234567890000000000000000000000000000000000000000000000000000";
        let hash2 = "abc1234567890111111111111111111111111111111111111111111111111111";

        create_test_commit_with_hash(&repo_dir, hash1, None);
        create_test_commit_with_hash(&repo_dir, hash2, Some(hash1));

        // Try to resolve with ambiguous prefix
        let result = rev_parse(&repo_dir, "abc12345");
        assert!(matches!(result, Err(RepoError::AmbiguousShortHash { .. })));

        // Check error message contains both hashes
        if let Err(RepoError::AmbiguousShortHash { prefix, matches }) = result {
            assert_eq!(prefix, "abc12345");
            assert_eq!(matches.len(), 2);
            assert!(matches.contains(&hash1.to_string()));
            assert!(matches.contains(&hash2.to_string()));
        }
    }

    #[test]
    fn repair_marker_path_normal_returns_sibling_dotfile() {
        let data_dir = std::path::Path::new("/foo/bar/data");
        let marker = repair_marker_path(data_dir);
        assert_eq!(
            marker,
            Some(std::path::PathBuf::from("/foo/bar/.needs-repair"))
        );
    }

    #[test]
    fn repair_marker_path_root_returns_none() {
        let marker = repair_marker_path(std::path::Path::new("/"));
        assert_eq!(marker, None);
    }

    #[test]
    fn repair_marker_path_bare_component_returns_none() {
        let marker = repair_marker_path(std::path::Path::new("data"));
        assert_eq!(marker, None);
    }

    // -------------------------------------------------------------------------
    // Interrupted writes: torn refs and leftover temps
    // -------------------------------------------------------------------------

    /// The defect `write_durable` exists for, at the ref: a writer advances
    /// `refs/heads/main` in a loop while a reader reads it in a loop, and every
    /// read must be a complete 64-hex tip. A truncating write is observable as
    /// an empty or short ref, which `gfs log` cannot resolve.
    #[test]
    fn a_concurrent_reader_never_sees_a_torn_branch_ref() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let temp_dir = TempDir::new().unwrap();
        let repo = Arc::new(temp_dir.path().join("repo"));
        init_repo_layout(&repo, None).unwrap();
        update_branch_ref(&repo, MAIN_BRANCH, &format!("{:064x}", 0)).unwrap();
        let ref_path = repo
            .join(GFS_DIR)
            .join(REFS_DIR)
            .join(HEADS_DIR)
            .join(MAIN_BRANCH);

        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (repo, stop) = (repo.clone(), stop.clone());
            std::thread::spawn(move || {
                for i in 1..=400u64 {
                    update_branch_ref(&repo, MAIN_BRANCH, &format!("{i:064x}")).unwrap();
                }
                stop.store(true, Ordering::SeqCst);
            })
        };

        let mut reads = 0usize;
        let mut torn: Option<String> = None;
        while !stop.load(Ordering::SeqCst) {
            if let Ok(seen) = fs::read_to_string(&ref_path) {
                reads += 1;
                if !(seen.len() == 64 && seen.chars().all(|c| c.is_ascii_hexdigit())) {
                    torn = Some(seen);
                    break;
                }
            }
        }
        stop.store(true, Ordering::SeqCst);
        writer.join().unwrap();
        assert!(
            torn.is_none(),
            "read a torn branch ref after {reads} reads: {:?}",
            torn.unwrap_or_default()
        );
        assert!(reads > 0, "the reader never observed the ref");
    }

    /// A crash mid-write leaves `.main.tmp.<pid>.<n>`. It is not a branch.
    #[test]
    fn list_branches_ignores_a_leftover_temp() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        let tip = "a".repeat(64);
        write_branch(repo, MAIN_BRANCH, &tip);
        write_branch(repo, "team/alpha", &tip);
        write_branch(repo, ".foo.tmp.123", &tip);
        write_branch(repo, "team/.alpha.tmp.123.0", "");

        let mut names: Vec<String> = list_branches(repo)
            .unwrap()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![MAIN_BRANCH.to_string(), "team/alpha".to_string()]
        );
    }

    /// `gfs log` decorates commits with the refs pointing at them; a leftover
    /// temp holding the same tip must not appear as one.
    #[test]
    fn get_refs_pointing_to_ignores_a_leftover_temp() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        let tip = "c".repeat(64);
        write_branch(repo, MAIN_BRANCH, &tip);
        write_branch(repo, ".main.tmp.123.0", &tip);

        let refs = get_refs_pointing_to(repo, &tip).unwrap();
        assert!(
            refs.iter().all(|r| !r.contains(".tmp.")),
            "a temp was reported as a ref: {refs:?}"
        );
        assert!(refs.contains(&MAIN_BRANCH.to_string()), "{refs:?}");
    }

    /// Deleted refs live under `refs/deleted/<ms>/`; a temp inside one is not a
    /// recoverable branch, and a dotted directory beside them is not a deletion.
    #[test]
    fn list_deleted_branch_refs_ignores_a_leftover_temp() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        create_valid_repo_layout(repo).unwrap();
        write_branch(repo, "feature", &"a".repeat(64));
        soft_delete_branch_ref(repo, "feature").unwrap();

        let base = deleted_refs_dir(repo);
        let stamp = fs::read_dir(&base).unwrap().next().unwrap().unwrap().path();
        fs::write(stamp.join(".foo.tmp.123"), "a".repeat(64)).unwrap();
        fs::create_dir_all(base.join(".1700000000000.tmp.1")).unwrap();
        fs::write(base.join(".1700000000000.tmp.1").join("x"), "a".repeat(64)).unwrap();

        let listed = list_deleted_branch_refs(repo).unwrap();
        let names: Vec<&str> = listed.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["feature"]);
    }

    /// Only 62-hex names under a 2-hex shard are objects. Plants a dotted temp
    /// and an undotted one (the shape `write_atomic`'s `with_extension` would
    /// give an object name); neither may turn a unique prefix ambiguous.
    #[test]
    fn find_commits_by_prefix_ignores_a_leftover_temp() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();
        let hash = "a1b2c3d4e5f60000000000000000000000000000000000000000000000000000";
        create_test_commit_with_hash(&repo_dir, hash, None);

        let shard = repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join("a1");
        fs::write(shard.join(".foo.tmp.123"), "{}").unwrap();
        fs::write(shard.join(format!(".{}.tmp.123.0", &hash[2..])), "{}").unwrap();
        fs::write(shard.join(format!("{}.tmp.123", &hash[2..])), "{}").unwrap();

        assert_eq!(
            find_commits_by_prefix(&repo_dir, "a1b2").unwrap(),
            vec![hash.to_string()]
        );
        assert_eq!(rev_parse(&repo_dir, "a1b2c3").unwrap(), hash);
    }

    /// `is_commit` is `pub`; a leftover temp's name must not answer "exists".
    #[test]
    fn is_commit_ignores_a_leftover_temp() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();
        let shard = repo_dir.join(GFS_DIR).join(OBJECTS_DIR).join("ab");
        fs::create_dir_all(&shard).unwrap();
        fs::write(shard.join(".foo.tmp.123"), "{}").unwrap();

        assert!(!is_commit(&repo_dir, "ab.foo.tmp.123"));
    }

    /// The routed writes leave nothing behind on the success path.
    #[test]
    fn routed_writes_leave_no_temp_behind() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("repo");
        init_repo_layout(&repo_dir, None).unwrap();
        update_branch_ref(&repo_dir, MAIN_BRANCH, &"d".repeat(64)).unwrap();
        update_head_with_commit(&repo_dir, &"d".repeat(64)).unwrap();
        update_head_with_branch(&repo_dir, MAIN_BRANCH).unwrap();
        set_active_workspace_data_dir(&repo_dir, Path::new("/x")).unwrap();
        write_files_object(&repo_dir, &[]).unwrap();

        fn strays(d: &Path, out: &mut Vec<PathBuf>) {
            for e in fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if e.file_name().to_string_lossy().contains(".tmp.") {
                    out.push(p.clone());
                }
                if p.is_dir() {
                    strays(&p, out);
                }
            }
        }
        let mut found = Vec::new();
        strays(&repo_dir.join(GFS_DIR), &mut found);
        assert!(found.is_empty(), "temp files left behind: {found:?}");
    }
}

#[cfg(test)]
mod engine_owned_tests {
    use super::is_engine_owned;

    const POSTGRES: &[&str] = &[
        "pg_stat/",
        "global/pg_control",
        "pg_logical/replorigin_checkpoint",
        "pg_internal.init",
    ];

    #[test]
    fn a_directory_pattern_covers_the_directory_and_its_contents() {
        assert!(is_engine_owned("pg_stat", POSTGRES));
        assert!(is_engine_owned("pg_stat/pgstat.stat", POSTGRES));
        assert!(is_engine_owned("pg_stat/nested/other.stat", POSTGRES));
    }

    #[test]
    fn an_exact_pattern_matches_only_that_path() {
        assert!(is_engine_owned("global/pg_control", POSTGRES));
        assert!(!is_engine_owned("pg_control", POSTGRES));
        assert!(!is_engine_owned("base/1/global/pg_control", POSTGRES));
    }

    #[test]
    fn a_bare_name_matches_the_file_in_any_directory() {
        // Each database has its own, under a directory named after an id that is
        // not known in advance.
        assert!(is_engine_owned("base/5/pg_internal.init", POSTGRES));
        assert!(is_engine_owned("base/16384/pg_internal.init", POSTGRES));
        assert!(is_engine_owned("pg_internal.init", POSTGRES));
    }

    #[test]
    fn user_data_is_never_matched() {
        assert!(!is_engine_owned("base/5/16401", POSTGRES));
        assert!(!is_engine_owned("postgresql.conf", POSTGRES));
        assert!(!is_engine_owned(
            "pg_wal/000000010000000000000001",
            POSTGRES
        ));
        // A name that merely contains a pattern is not that pattern.
        assert!(!is_engine_owned("base/5/pg_internal.init.bak", POSTGRES));
        assert!(!is_engine_owned("pg_statistic", POSTGRES));
    }

    #[test]
    fn a_provider_declaring_nothing_keeps_every_path() {
        assert!(!is_engine_owned("pg_stat/pgstat.stat", &[]));
        assert!(!is_engine_owned("global/pg_control", &[]));
    }
}
