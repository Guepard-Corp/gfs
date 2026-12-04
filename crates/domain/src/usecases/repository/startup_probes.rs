//! Wait until a database container accepts queries.
//!
//! Shared by init and checkout: a started container can have its port open
//! (Docker accepts on a published port before anything listens inside) while
//! the database is still initialising, so "started" is not "ready".

use std::time::Duration;

use crate::ports::compute::{Compute, ComputeCapabilities, ComputeError, InstanceId};

/// Run each of the provider's startup probes until it exits 0, failing with
/// the last output after `probe_attempts` (the provider's budget).
pub async fn wait_until_healthy(
    compute: &dyn Compute,
    instance_id: &InstanceId,
    startup_probes: &[&'static str],
    probe_attempts: u32,
) -> Result<(), ComputeError> {
    if startup_probes.is_empty() {
        return Ok(());
    }

    let caps = compute.capabilities().await.unwrap_or(ComputeCapabilities {
        supports_stream_snapshot: false,
        supports_exec_as_root: false,
        db_live_during_snapshot: false,
    });
    // Startup probes are connectivity checks (pg_isready, mysqladmin ping) that do
    // not require root. When exec-as-root is unavailable, run as the container's
    // default user so health is still verified — do not skip entirely.
    let exec_user = if caps.supports_exec_as_root {
        Some("0:0")
    } else {
        tracing::warn!(
            instance = %instance_id,
            "compute runtime cannot exec as root; running startup probes as default container user"
        );
        None
    };

    // Tests use a tiny budget to stay fast.
    #[cfg(not(test))]
    let probe_attempts_budget = probe_attempts;
    #[cfg(test)]
    let probe_attempts_budget = probe_attempts.min(15);
    #[cfg(not(test))]
    const PROBE_SLEEP_MS: u64 = 500;
    #[cfg(test)]
    const PROBE_SLEEP_MS: u64 = 10;

    for probe in startup_probes {
        let cmd = probe.trim();
        if cmd.is_empty() {
            continue;
        }
        let mut last_out = None;
        let mut ok = false;
        for attempt in 0..probe_attempts_budget {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(PROBE_SLEEP_MS)).await;
            }
            let out = compute.exec(instance_id, cmd, exec_user).await?;
            if out.exit_code == 0 {
                ok = true;
                break;
            }
            last_out = Some(out);
        }
        if !ok {
            let out = last_out.unwrap();
            return Err(ComputeError::Internal(format!(
                "database startup probe failed after {} attempts (exit {}): {}\nstdout: {}\nstderr: {}",
                probe_attempts_budget,
                out.exit_code,
                cmd,
                out.stdout.trim(),
                out.stderr.trim()
            )));
        }
    }
    Ok(())
}

/// [`wait_until_healthy`] with the startup probes of the repository's own
/// database provider. A repository with no readable config, an unknown
/// provider, or one without a container has nothing to probe and returns at once.
pub async fn wait_until_repo_database_answers(
    compute: &dyn Compute,
    instance_id: &InstanceId,
    repo_path: &std::path::Path,
    registry: &dyn crate::ports::database_provider::DatabaseProviderRegistry,
) -> Result<(), ComputeError> {
    let Some(provider) = crate::model::config::GfsConfig::load(repo_path)
        .ok()
        .and_then(|c| c.environment)
        .and_then(|e| registry.get(&e.database_provider))
    else {
        return Ok(());
    };
    let Some(container) = provider.container() else {
        return Ok(());
    };
    wait_until_healthy(
        compute,
        instance_id,
        container.container_startup_probes(),
        container.container_startup_probe_attempts(),
    )
    .await
}
