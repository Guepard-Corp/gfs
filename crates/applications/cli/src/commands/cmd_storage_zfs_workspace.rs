//! `gfs storage zfs-workspace` — move an existing repository's active
//! workspace onto its own ZFS dataset, so its commits stop being full copies.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::model::config::GfsConfig;
use gfs_domain::ports::compute::{InstanceId, InstanceState};
use gfs_domain::ports::repository::Repository;

use super::compute_support::compute_for_repo;
use crate::cli_utils::get_repo_dir;

pub async fn run(path: Option<PathBuf>) -> Result<()> {
    let repo_path = path.unwrap_or_else(get_repo_dir);
    let config = GfsConfig::load(&repo_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    // Copying files under a running database can capture a torn state.
    if let Some(name) = config
        .runtime
        .as_ref()
        .map(|r| r.container_name.trim())
        .filter(|n| !n.is_empty())
    {
        let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
        let compute = compute_for_repo(&repository, &repo_path).await?;
        if let Ok(status) = compute.status(&InstanceId(name.to_string())).await
            && status.state == InstanceState::Running
        {
            bail!("the database is running: stop it first with `gfs compute stop`");
        }
    }

    #[cfg(target_os = "linux")]
    {
        let kept =
            gfs_domain::adapters::gfs_repository::move_workspace_onto_zfs_dataset(&repo_path)?;
        println!(
            "The workspace is now its own ZFS dataset. The old directory is kept at {}; \
             remove it once the database starts and looks right.",
            kept.display()
        );
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        bail!("ZFS workspaces are supported on Linux only")
    }
}
