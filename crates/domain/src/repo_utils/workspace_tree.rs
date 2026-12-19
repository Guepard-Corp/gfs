use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::utils::mounts::mounts_at_or_below;
use crate::utils::zfs_dataset::is_gfs_dataset_name;

const RETIRED_DIR: &str = "retired-workspaces";

#[derive(Debug, PartialEq)]
struct Dataset {
    name: String,
    mountpoint: PathBuf,
}

fn zfs(args: &[&str]) -> io::Result<String> {
    let output = Command::new("zfs").args(args).env("LANG", "C").output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(io::Error::other(format!(
            "zfs {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn gfs_datasets_on(listing: &str, mounts: &[PathBuf]) -> io::Result<Vec<Dataset>> {
    let datasets: Vec<Dataset> = listing
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(name, _)| is_gfs_dataset_name(name))
        .map(|(name, mountpoint)| Dataset {
            name: name.to_string(),
            mountpoint: PathBuf::from(mountpoint.trim()),
        })
        .filter(|dataset| mounts.contains(&dataset.mountpoint))
        .collect();
    let foreign = mounts
        .iter()
        .find(|mount| !datasets.iter().any(|d| &d.mountpoint == *mount));
    match foreign {
        Some(mount) => Err(io::Error::other(format!(
            "'{}' is a mount point gfs did not create; unmount it first. Nothing was changed",
            mount.display()
        ))),
        None => Ok(datasets),
    }
}

fn datasets_at_or_below(dir: &Path) -> io::Result<Vec<Dataset>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mounts = mounts_at_or_below(dir)?;
    if mounts.is_empty() {
        return Ok(Vec::new());
    }
    let listing = zfs(&["list", "-H", "-o", "name,mountpoint", "-t", "filesystem"])?;
    gfs_datasets_on(&listing, &mounts)
}

fn set_mountpoint(dataset: &str, mountpoint: &Path) -> io::Result<()> {
    zfs(&[
        "set",
        &format!("mountpoint={}", mountpoint.display()),
        dataset,
    ])
    .map(drop)
}

fn empty_dir(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[must_use]
#[derive(Debug)]
pub struct SetAside {
    retired_dir: PathBuf,
    moved: Vec<Dataset>,
}

impl SetAside {
    pub fn restore(self) -> io::Result<()> {
        for dataset in &self.moved {
            for replacement in datasets_at_or_below(&dataset.mountpoint)? {
                zfs(&["destroy", &replacement.name])?;
            }
            if dataset.mountpoint.exists() {
                fs::remove_dir_all(&dataset.mountpoint)?;
            }
            set_mountpoint(&dataset.name, &dataset.mountpoint)?;
        }
        Ok(())
    }

    pub fn discard(self) {
        if self.moved.is_empty() {
            return;
        }
        let retired = match datasets_at_or_below(&self.retired_dir) {
            Ok(retired) => retired,
            Err(e) => {
                tracing::warn!(error = %e, "could not list the retired workspaces");
                return;
            }
        };
        for dataset in retired {
            if zfs(&["destroy", &dataset.name]).is_ok() {
                let _ = fs::remove_dir(&dataset.mountpoint);
            // Snapshots that back commits keep a dataset alive, so only its own blocks are freed.
            } else if let Err(e) = empty_dir(&dataset.mountpoint) {
                tracing::warn!(
                    dataset = %dataset.name,
                    error = %e,
                    "could not empty a retired workspace; it still uses disk space"
                );
            }
        }
    }
}

// Removing files under a mounted dataset empties it and then fails with EBUSY.
pub fn set_aside(gfs_dir: &Path, dir: &Path) -> io::Result<SetAside> {
    let retired_dir = fs::canonicalize(gfs_dir)?.join(RETIRED_DIR);
    let mut set_aside = SetAside {
        retired_dir: retired_dir.clone(),
        moved: Vec::new(),
    };
    for dataset in datasets_at_or_below(dir)? {
        let leaf = dataset.name.rsplit('/').next().unwrap_or(&dataset.name);
        let moved = fs::create_dir_all(&retired_dir)
            .and_then(|()| set_mountpoint(&dataset.name, &retired_dir.join(leaf)));
        if let Err(e) = moved {
            // `zfs set` can record the new mount point and still fail to remount.
            let _ = set_mountpoint(&dataset.name, &dataset.mountpoint);
            if let Err(restore) = set_aside.restore() {
                tracing::warn!(error = %restore, "could not put a workspace back");
            }
            return Err(io::Error::other(format!(
                "could not move the workspace dataset {} aside: {e}",
                dataset.name
            )));
        }
        set_aside.moved.push(dataset);
    }
    Ok(set_aside)
}

pub fn remove_workspace_tree(gfs_dir: &Path, dir: &Path) -> io::Result<()> {
    let set_aside = set_aside(gfs_dir, dir)?;
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    set_aside.discard();
    Ok(())
}

pub fn remove_store(gfs_dir: &Path) -> io::Result<()> {
    for dataset in datasets_at_or_below(gfs_dir)? {
        zfs(&["destroy", &dataset.name])?;
    }
    fs::remove_dir_all(gfs_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_gfs_did_not_create_is_refused_before_anything_changes() {
        let mounts = [PathBuf::from("/r/.gfs/workspaces/main/0/data")];
        let listing = "pool/mine\t/r/.gfs/workspaces/main/0/data\n";
        let err = gfs_datasets_on(listing, &mounts).unwrap_err().to_string();
        assert!(err.contains("did not create"), "{err}");
    }

    #[test]
    fn only_datasets_mounted_where_asked_are_selected() {
        let mounts = [PathBuf::from("/r/.gfs/workspaces/main/0/data")];
        let listing = "pool/r\t/r\n\
                       pool/r/gfsws-1-1\t/r/.gfs/workspaces/main/0/data\n\
                       pool/r/gfsws-1-2\t/other/.gfs/workspaces/main/0/data\n";
        let found = gfs_datasets_on(listing, &mounts).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "pool/r/gfsws-1-1");
    }

    #[test]
    fn a_tree_without_mounts_is_simply_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let gfs_dir = tmp.path().join(".gfs");
        let tree = gfs_dir.join("workspaces/feature");
        fs::create_dir_all(tree.join("0/data")).unwrap();
        remove_workspace_tree(&gfs_dir, &tree).unwrap();
        assert!(!tree.exists());
        assert!(!gfs_dir.join(RETIRED_DIR).exists());
    }
}
