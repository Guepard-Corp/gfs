//! `gfs storage zfs-workspace` — move an existing repository's active
//! workspace onto its own ZFS dataset, so its commits stop being full copies.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Result, bail};
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::model::config::GfsConfig;
use gfs_domain::ports::compute::{ComputeError, InstanceId, InstanceState, InstanceStatus};
use gfs_domain::ports::repository::Repository;

use super::compute_support::compute_for_repo;
use crate::cli_utils::get_repo_dir;

fn refuse_unless_stopped(status: Result<InstanceStatus, ComputeError>) -> Result<()> {
    match status {
        Ok(status) if matches!(status.state, InstanceState::Stopped | InstanceState::Failed) => {
            Ok(())
        }
        Ok(status) => bail!(
            "the database is {}: stop it first with `gfs compute stop`",
            status.state.as_status_str()
        ),
        Err(ComputeError::NotFound(_)) => Ok(()),
        Err(e) => bail!(
            "could not check that the database is stopped ({e}); copying the files of a \
             running database can capture a torn state"
        ),
    }
}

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
        refuse_unless_stopped(compute.status(&InstanceId(name.to_string())).await)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn in_state(state: InstanceState) -> Result<InstanceStatus, ComputeError> {
        Ok(InstanceStatus {
            id: InstanceId("db".into()),
            state,
            pid: None,
            started_at: None,
            exit_code: None,
        })
    }

    #[test]
    fn only_a_database_known_to_be_down_lets_its_files_be_moved() {
        for state in [InstanceState::Stopped, InstanceState::Failed] {
            assert!(refuse_unless_stopped(in_state(state)).is_ok());
        }
        assert!(refuse_unless_stopped(Err(ComputeError::NotFound("db".into()))).is_ok());
        for state in [
            InstanceState::Running,
            InstanceState::Paused,
            InstanceState::Restarting,
            InstanceState::Starting,
            InstanceState::Stopping,
            InstanceState::Unknown,
        ] {
            assert!(refuse_unless_stopped(in_state(state)).is_err());
        }
        assert!(
            refuse_unless_stopped(Err(ComputeError::NotAvailable("docker is down".into())))
                .is_err()
        );
    }
}
