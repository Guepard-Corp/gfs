use crate::println_safe;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use gfs_compute_docker::DockerCompute;
use gfs_compute_kubernetes::KubernetesCompute;
use gfs_compute_kubernetes::checkout::{reprovision_after_pvc_restore, stable_data_pvc};
use gfs_db_providers as containers;
use gfs_domain::model::config::{GfsConfig, RuntimeConfig, is_kubernetes_provider};
use gfs_domain::ports::compute::{
    Compute, ComputeError, InstanceId, InstanceState, InstanceStatus, LogsOptions,
    RuntimeDescriptor,
};
use gfs_domain::ports::database_provider::{
    DatabaseProviderRegistry, InMemoryDatabaseProviderRegistry,
};
use gfs_domain::ports::repository::Repository;
use gfs_domain::ports::storage::{StoragePort, VolumeId};
use gfs_domain::repo_utils::repo_layout;
use gfs_domain::repo_utils::repo_lock::RepoLock;
use gfs_domain::usecases::repository::checkout_repo_usecase::{
    CheckoutRepoError, CheckoutRepoUseCase, LOCK_WAIT,
};
use gfs_domain::usecases::repository::startup_probes;
#[cfg(unix)]
use gfs_domain::utils::current_user;
use gfs_domain::utils::data_dir;
use serde_json::json;

use crate::ComputeAction;
use crate::cli_utils::{get_repo_dir, relativize_to_repo};
use crate::output::{
    bold, box_bottom, box_row, box_top, dimmed, fmt_box_row, fmt_box_row_colored, green, red,
    yellow,
};

use super::compute_support::compute_for_repo;

// ---------------------------------------------------------------------------
// Entry point called from main
// ---------------------------------------------------------------------------

/// Resolve the compute instance id: from action's --id if set, otherwise from
/// repo config at path (or cwd) as runtime.container_name.
fn resolve_id(path: Option<PathBuf>, action: &ComputeAction) -> Result<String> {
    let id_from_action = match action {
        ComputeAction::Status { id } => id.as_deref(),
        ComputeAction::Start { id } => id.as_deref(),
        ComputeAction::Stop { id } => id.as_deref(),
        ComputeAction::Restart { id } => id.as_deref(),
        ComputeAction::Pause { id } => id.as_deref(),
        ComputeAction::Unpause { id } => id.as_deref(),
        ComputeAction::Logs { id, .. } => id.as_deref(),
        ComputeAction::Reprovision => None,
        ComputeAction::Config { .. } => return Ok(String::new()),
    };
    if let Some(id) = id_from_action {
        return Ok(id.to_string());
    }
    let repo_path = path.unwrap_or_else(get_repo_dir);
    let config = GfsConfig::load(&repo_path)
        .context("not a gfs repository (use --path <repo> or run from a repo)")?;
    if let Some(name) = embedded_provider(&config) {
        anyhow::bail!(
            "'{name}' is an embedded database — a file this process opens, not a server. \
             There is no container to start, stop or inspect, and nothing to connect to: \
             `gfs query` and `gfs commit` work directly on the file"
        );
    }

    let container_name = config
        .runtime
        .as_ref()
        .map(|r| r.container_name.as_str())
        .filter(|s| !s.is_empty())
        .context("no container_name in repo config (set runtime.container_name or pass --id)")?;
    Ok(container_name.to_string())
}

/// The repo's provider, when it is one that runs in this process.
fn embedded_provider(config: &GfsConfig) -> Option<String> {
    let registry = InMemoryDatabaseProviderRegistry::new();
    containers::register_all(&registry).ok()?;
    gfs_domain::ports::database_provider::embedded_provider_name(config, &registry)
}

pub async fn run(path: Option<PathBuf>, action: ComputeAction, json_output: bool) -> Result<()> {
    if let ComputeAction::Config { ref key, ref value } = action {
        // The embedded-provider refusal lives in `resolve_id`, and this arm
        // returns before reaching it -- `resolve_id` even has an explicit
        // `Config { .. } => return Ok(String::new())`, so the guard was
        // structurally unreachable here. The other seven actions refuse on an
        // embedded provider; this one accepted `db.port 5432` on a database
        // that has no port, wrote it to config.toml, and told the caller to run
        // `gfs compute restart` -- which then refuses.
        let repo_path = path.clone().unwrap_or_else(get_repo_dir);
        if let Ok(config) = GfsConfig::load(&repo_path)
            && let Some(name) = embedded_provider(&config)
        {
            anyhow::bail!(
                "'{name}' is an embedded database — a file this process opens, not a \
                 server. There is no container to configure: `gfs query` and `gfs commit` \
                 work directly on the file"
            );
        }
        return handle_config(path, key, value, json_output);
    }
    let repo_path = path.clone().unwrap_or_else(get_repo_dir);

    let repository: Arc<dyn Repository> =
        Arc::new(gfs_domain::adapters::gfs_repository::GfsRepository::new());
    let compute = compute_for_repo(&repository, &repo_path).await?;
    let id = resolve_id(Some(repo_path.clone()), &action)?;
    if matches!(action, ComputeAction::Reprovision) {
        return reprovision(repository, compute, &id, &repo_path, json_output).await;
    }
    if matches!(action, ComputeAction::Stop { .. }) {
        // What the preparation leaves in the data directory (MySQL's catalog
        // record) lets the next checkout compare this workspace once its server
        // has started again; a checkout prepares the same way before it stops one.
        let registry = InMemoryDatabaseProviderRegistry::new();
        if containers::register_all(&registry).is_ok() {
            gfs_domain::usecases::repository::checkout_repo_usecase::prepare_running_database(
                compute.as_ref(),
                &registry,
                &repo_path,
            )
            .await;
        }
    }
    if matches!(action, ComputeAction::Restart { .. })
        && let Some(rebuilt) =
            rebuild_on_recorded_port(repository, &compute, &id, &repo_path).await?
    {
        let status = compute.status(&rebuilt).await?;
        return print_restarted(&status, path.as_ref(), json_output);
    }
    dispatch_dyn(compute.as_ref(), &id, action, path, json_output).await
}

async fn rebuild_on_recorded_port(
    repository: Arc<dyn Repository>,
    compute: &Arc<dyn Compute>,
    id: &str,
    repo_path: &std::path::Path,
) -> Result<Option<InstanceId>> {
    let is_recorded_instance = GfsConfig::load(repo_path)
        .ok()
        .and_then(|config| config.runtime)
        .is_some_and(|runtime| runtime.container_name == id);
    if !is_recorded_instance {
        return Ok(None);
    }
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref()).context("register providers")?;
    CheckoutRepoUseCase::new(repository, compute.clone(), registry)
        .rebuild_on_recorded_port(repo_path)
        .await
        .map_err(|error| match error {
            CheckoutRepoError::Compute(error) => suggest_reprovision(error),
            other => other.into(),
        })
}

fn print_restarted(
    status: &InstanceStatus,
    path: Option<&PathBuf>,
    json_output: bool,
) -> Result<()> {
    if json_output {
        print_status_json(status, None, path, Some("restart"))
    } else {
        println_safe!("{} Compute restarted", green("✓"))?;
        print_status(status, None, path)
    }
}

async fn reprovision(
    repository: Arc<dyn Repository>,
    compute: Arc<dyn Compute>,
    recorded: &str,
    repo_path: &std::path::Path,
    json_output: bool,
) -> Result<()> {
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref()).context("register providers")?;
    let runs_on_kubernetes = GfsConfig::load(repo_path)?
        .runtime
        .is_some_and(|r| is_kubernetes_provider(&r.runtime_provider));

    let id = if runs_on_kubernetes {
        let _repo_lock =
            RepoLock::acquire_waiting(repo_path, LOCK_WAIT).map_err(|e| anyhow::anyhow!("{e}"))?;
        let data_pvc = stable_data_pvc(recorded);
        let storage = gfs_storage_kubernetes::KubernetesStorage::new(None).await?;
        storage
            .status(&VolumeId(data_pvc.clone()))
            .await
            .with_context(|| {
                format!(
                    "the data volume '{data_pvc}' cannot be read, so there is nothing to \
                     rebuild the database on; `gfs checkout <branch>` restores it from a commit"
                )
            })?;
        reprovision_after_pvc_restore(
            &KubernetesCompute::new(None).await?,
            registry,
            repository,
            repo_path,
            data_pvc,
        )
        .await?;
        InstanceId(recorded.to_string())
    } else {
        CheckoutRepoUseCase::new(repository, compute.clone(), registry)
            .reprovision(repo_path)
            .await?
    };

    let status = compute.status(&id).await?;
    let path = repo_path.to_path_buf();
    if json_output {
        print_status_json(&status, None, Some(&path), Some("reprovision"))
    } else {
        println_safe!("{} Compute reprovisioned", green("✓"))?;
        print_status(&status, None, Some(&path))
    }
}

/// A lost instance is recoverable, so the error says how.
fn suggest_reprovision(error: ComputeError) -> anyhow::Error {
    match error {
        ComputeError::NotFound(_) => anyhow::anyhow!(
            "{error}. Its data is still in the repository: run `gfs compute reprovision` to \
             rebuild the instance on it"
        ),
        other => other.into(),
    }
}

fn handle_config(path: Option<PathBuf>, key: &str, value: &str, json_output: bool) -> Result<()> {
    match key {
        "db.port" => {
            let port: u16 = value
                .parse()
                .map_err(|_| anyhow::anyhow!("'{}' is not a valid port number (1-65535)", value))?;
            let repo_path = path.unwrap_or_else(get_repo_dir);
            let mut config = GfsConfig::load(&repo_path)
                .context("not a gfs repository (use --path <repo> or run from a repo)")?;
            if let Some(ref mut env) = config.environment {
                env.database_port = Some(port);
            } else {
                anyhow::bail!(
                    "no environment config found; run 'gfs init --database-provider ...' first"
                );
            }
            config.save(&repo_path).context("failed to save config")?;
            if json_output {
                println_safe!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "action": "config_set",
                        "key": "db.port",
                        "value": port,
                    }))?
                )?;
                return Ok(());
            }
            let applied_by = if config
                .runtime
                .is_some_and(|r| is_kubernetes_provider(&r.runtime_provider))
            {
                "gfs checkout <branch>"
            } else {
                "gfs compute restart"
            };
            println_safe!(
                "{} database_port updated to {}. Run '{}' to apply.",
                green("✓"),
                port,
                applied_by
            )?;
            Ok(())
        }
        _ => anyhow::bail!("unknown config key '{}'; supported keys: db.port", key),
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Started is not ready: return only once the repository's database answers its
/// provider's startup probes, so a command that follows does not meet it starting up.
async fn wait_until_answering(
    compute: &dyn Compute,
    instance_id: &InstanceId,
    repo_path: &std::path::Path,
) -> Result<()> {
    let registry = InMemoryDatabaseProviderRegistry::new();
    containers::register_all(&registry).context("register providers")?;
    startup_probes::wait_until_repo_database_answers(compute, instance_id, repo_path, &registry)
        .await?;
    Ok(())
}

async fn dispatch_dyn(
    compute: &dyn Compute,
    id: &str,
    action: ComputeAction,
    path: Option<PathBuf>,
    json_output: bool,
) -> Result<()> {
    let instance_id = InstanceId(id.to_string());

    match action {
        ComputeAction::Status { .. } => {
            let status = compute
                .status(&instance_id)
                .await
                .map_err(anyhow::Error::from)?;
            // Only Docker compute can report bind-mount host paths; k8s returns None.
            let data_dir: Option<&str> = None;
            if json_output {
                print_status_json(&status, data_dir, path.as_ref(), None)?;
            } else {
                print_status(&status, data_dir, path.as_ref())?;
            }
        }

        ComputeAction::Start { .. } => {
            let repo_path = path.clone().unwrap_or_else(get_repo_dir);
            let status = compute
                .start(&instance_id, Default::default())
                .await
                .map_err(suggest_reprovision)?;
            wait_until_answering(compute, &instance_id, &repo_path).await?;
            let data_dir: Option<&str> = None;
            if json_output {
                print_status_json(&status, data_dir, path.as_ref(), Some("start"))?;
            } else {
                println_safe!("{} Compute started", green("✓"))?;
                print_status(&status, data_dir, path.as_ref())?;
            }
        }

        ComputeAction::Stop { .. } => {
            let status = compute
                .stop(&instance_id)
                .await
                .map_err(anyhow::Error::from)?;
            if json_output {
                print_status_json(&status, None, path.as_ref(), Some("stop"))?;
            } else {
                println_safe!("{} Compute stopped", green("✓"))?;
                print_status(&status, None, path.as_ref())?;
            }
        }

        ComputeAction::Restart { .. } => {
            let status = compute
                .restart(&instance_id)
                .await
                .map_err(suggest_reprovision)?;
            let repo_path = path.clone().unwrap_or_else(get_repo_dir);
            wait_until_answering(compute, &instance_id, &repo_path).await?;
            print_restarted(&status, path.as_ref(), json_output)?;
        }

        ComputeAction::Pause { .. } => {
            let status = compute
                .pause(&instance_id)
                .await
                .map_err(anyhow::Error::from)?;
            if json_output {
                print_status_json(&status, None, path.as_ref(), Some("pause"))?;
            } else {
                println_safe!("{} Compute paused", green("✓"))?;
                print_status(&status, None, path.as_ref())?;
            }
        }

        ComputeAction::Unpause { .. } => {
            let status = compute
                .unpause(&instance_id)
                .await
                .map_err(anyhow::Error::from)?;
            if json_output {
                print_status_json(&status, None, path.as_ref(), Some("unpause"))?;
            } else {
                println_safe!("{} Compute unpaused", green("✓"))?;
                print_status(&status, None, path.as_ref())?;
            }
        }

        ComputeAction::Config { .. } | ComputeAction::Reprovision => {
            unreachable!("handled before dispatch")
        }

        ComputeAction::Logs {
            tail,
            since,
            stdout,
            stderr,
            ..
        } => {
            let since_dt = since
                .as_deref()
                .map(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                        .map_err(|e| anyhow::anyhow!("invalid --since timestamp: {e}"))
                })
                .transpose()?;

            let options = LogsOptions {
                tail,
                since: since_dt,
                stdout: stdout.unwrap_or(true),
                stderr: stderr.unwrap_or(true),
            };

            let entries = compute
                .logs(&instance_id, options)
                .await
                .map_err(anyhow::Error::from)?;

            if json_output {
                let out: Vec<_> = entries
                    .iter()
                    .map(|e| {
                        json!({
                            "timestamp": e.timestamp.to_rfc3339(),
                            "stream": match e.stream {
                                gfs_domain::ports::compute::LogStream::Stdout => "stdout",
                                gfs_domain::ports::compute::LogStream::Stderr => "stderr",
                            },
                            "message": e.message,
                        })
                    })
                    .collect();
                println_safe!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "action": "logs",
                        "id": instance_id.0,
                        "entries": out,
                    }))?
                )?;
                return Ok(());
            }

            for entry in &entries {
                println_safe!(
                    "[{}] [{}] {}",
                    entry.timestamp.format("%Y-%m-%dT%H:%M:%SZ"),
                    match entry.stream {
                        gfs_domain::ports::compute::LogStream::Stdout => "stdout",
                        gfs_domain::ports::compute::LogStream::Stderr => "stderr",
                    },
                    entry.message.trim_end()
                )?;
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Display helper — boxed status
// ---------------------------------------------------------------------------

const BOX_W: usize = 40;
const LABEL_W: usize = 20;

fn print_status_json(
    s: &InstanceStatus,
    data_dir: Option<&str>,
    path: Option<&PathBuf>,
    action: Option<&str>,
) -> Result<()> {
    let repo_path = path.cloned().unwrap_or_else(get_repo_dir);
    let rel_data_dir = data_dir.map(|d| relativize_to_repo(&repo_path, d));

    println_safe!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "action": action,
            "status": {
                "id": s.id.0,
                "state": format_state(&s.state),
                "pid": s.pid,
                "started_at": s.started_at.map(|t| t.to_rfc3339()),
                "exit_code": s.exit_code,
                "data_dir": rel_data_dir,
            }
        }))?
    )?;
    Ok(())
}

fn print_status(s: &InstanceStatus, data_dir: Option<&str>, path: Option<&PathBuf>) -> Result<()> {
    println_safe!("{}", box_top(&bold("Compute"), BOX_W))?;

    // ID
    let truncated_id = truncate_id(&s.id.0);
    let row = fmt_box_row_colored("id", &dimmed(&truncated_id), &truncated_id, LABEL_W, BOX_W);
    println_safe!("{}", box_row(&row, BOX_W))?;

    // State with dot indicator
    let state_str = format_state(&s.state);
    let dot = status_indicator_colored(&s.state);
    let colored_state = format!("{} {}", dot, format_state_colored_text(&s.state));
    let raw_state = format!("{} {}", status_indicator_raw(&s.state), state_str);
    let row = fmt_box_row_colored("state", &colored_state, &raw_state, LABEL_W, BOX_W);
    println_safe!("{}", box_row(&row, BOX_W))?;

    // PID
    if let Some(pid) = s.pid {
        let pid_str = pid.to_string();
        let row = fmt_box_row("pid", &pid_str, LABEL_W, BOX_W);
        println_safe!("{}", box_row(&row, BOX_W))?;
    }

    // Started at
    if let Some(started_at) = s.started_at {
        let ts = started_at.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let row = fmt_box_row("started_at", &ts, LABEL_W, BOX_W);
        println_safe!("{}", box_row(&row, BOX_W))?;
    }

    // Exit code
    if let Some(code) = s.exit_code {
        let code_str = code.to_string();
        let row = fmt_box_row("exit_code", &code_str, LABEL_W, BOX_W);
        println_safe!("{}", box_row(&row, BOX_W))?;
    }

    // Container data dir
    if let Some(dir) = data_dir {
        let repo_path = path.cloned().unwrap_or_else(get_repo_dir);
        let rel = relativize_to_repo(&repo_path, dir);
        let row = fmt_box_row("data dir", &rel, LABEL_W, BOX_W);
        println_safe!("{}", box_row(&row, BOX_W))?;
    }

    println_safe!("{}", box_bottom(BOX_W))?;
    Ok(())
}

fn format_state(state: &InstanceState) -> &'static str {
    match state {
        InstanceState::Starting => "starting",
        InstanceState::Running => "running",
        InstanceState::Paused => "paused",
        InstanceState::Stopping => "stopping",
        InstanceState::Stopped => "stopped",
        InstanceState::Restarting => "restarting",
        InstanceState::Failed => "failed",
        InstanceState::Unknown => "unknown",
    }
}

fn status_indicator_raw(state: &InstanceState) -> &'static str {
    match state {
        InstanceState::Running => "●",
        InstanceState::Starting | InstanceState::Restarting => "◐",
        InstanceState::Stopped | InstanceState::Stopping | InstanceState::Paused => "○",
        InstanceState::Failed | InstanceState::Unknown => "✕",
    }
}

fn status_indicator_colored(state: &InstanceState) -> String {
    let dot = status_indicator_raw(state);
    match state {
        InstanceState::Running => green(dot),
        InstanceState::Starting | InstanceState::Restarting => yellow(dot),
        InstanceState::Stopped | InstanceState::Stopping | InstanceState::Paused => dimmed(dot),
        InstanceState::Failed | InstanceState::Unknown => red(dot),
    }
}

fn format_state_colored_text(state: &InstanceState) -> String {
    let s = format_state(state);
    match state {
        InstanceState::Running => green(s),
        InstanceState::Starting | InstanceState::Restarting => yellow(s),
        InstanceState::Stopped | InstanceState::Stopping | InstanceState::Paused => dimmed(s),
        InstanceState::Failed | InstanceState::Unknown => red(s),
    }
}

fn truncate_id(id: &str) -> String {
    if id.len() <= 16 {
        id.to_string()
    } else {
        format!("{}…", &id[..12])
    }
}

/// If the container exists and its data bind does not match the active workspace, recreate it
/// (stop, remove, provision with current active workspace, start, update config). Otherwise start or restart the existing container.
/// When `restart_if_same` is true (e.g. for `gfs compute restart`), calls restart instead of start when bind matches.
#[allow(dead_code)]
async fn start_restart_or_recreate(
    compute: &DockerCompute,
    instance_id: &InstanceId,
    repo_path: &std::path::Path,
    restart_if_same: bool,
) -> Result<(InstanceId, InstanceStatus)> {
    let active = match repo_layout::get_active_workspace_data_dir(repo_path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => return just_start_or_restart(compute, instance_id, restart_if_same).await,
    };

    let config = match GfsConfig::load(repo_path) {
        Ok(c) => c,
        Err(_) => return just_start_or_restart(compute, instance_id, restart_if_same).await,
    };
    let provider_name = match &config.environment {
        Some(e) if !e.database_provider.is_empty() => e.database_provider.as_str(),
        _ => return just_start_or_restart(compute, instance_id, restart_if_same).await,
    };

    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    gfs_db_providers::register_all(registry.as_ref()).context("register providers")?;
    let provider = registry
        .get(provider_name)
        .context("unknown database provider")?;
    let compute_data_path = provider
        .require_container()?
        .definition()
        .data_dir
        .to_string_lossy()
        .into_owned();

    let current_bind = match compute
        .get_instance_data_mount_host_path(instance_id, &compute_data_path)
        .await
    {
        Ok(Some(p)) => p.to_string_lossy().into_owned(),
        _ => return just_start_or_restart(compute, instance_id, restart_if_same).await,
    };

    if !paths_differ(&active, &current_bind) {
        return just_start_or_restart(compute, instance_id, restart_if_same).await;
    }

    compute.stop(instance_id).await?;
    compute.remove_instance(instance_id).await?;

    let mut definition =
        gfs_domain::usecases::repository::instance_definition::rebuilt_instance_definition(
            provider.require_container()?,
            &config,
            &gfs_domain::model::config::RepoCredentials::load(repo_path),
        );
    data_dir::prepare_for_database_provider(provider.name(), std::path::Path::new(&active))
        .with_context(|| format!("failed to prepare data dir '{active}'"))?;
    definition.host_data_dir = Some(std::path::PathBuf::from(&active));
    #[cfg(unix)]
    {
        match current_user::current_user_uid_gid() {
            Some(uid_gid) => definition.user = Some(uid_gid),
            None => tracing::warn!(
                "could not determine host uid:gid; container will run as its default user — \
                 workspace files may be unreadable by the host user during snapshot"
            ),
        }
    }
    let new_id = compute.provision(&definition).await?;
    let status = compute.start(&new_id, Default::default()).await?;
    let runtime = compute
        .describe_runtime()
        .await
        .unwrap_or(RuntimeDescriptor {
            provider: "docker".to_string(),
            version: "24".to_string(),
        });

    repo_layout::update_runtime_config(
        repo_path,
        RuntimeConfig {
            runtime_provider: runtime.provider,
            runtime_version: runtime.version,
            container_name: new_id.0.clone(),
        },
    )
    .context("update runtime config with new container name")?;

    Ok((new_id, status))
}

#[allow(dead_code)]
async fn just_start_or_restart(
    compute: &DockerCompute,
    instance_id: &InstanceId,
    restart: bool,
) -> Result<(InstanceId, InstanceStatus)> {
    let status = if restart {
        compute.restart(instance_id).await?
    } else {
        compute.start(instance_id, Default::default()).await?
    };
    Ok((instance_id.clone(), status))
}

#[allow(dead_code)]
fn paths_differ(a: &str, b: &str) -> bool {
    let a = std::path::Path::new(a);
    let b = std::path::Path::new(b);
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a != b,
        _ => a != b,
    }
}

/// Resolve the container's data bind host path from repo config (database provider) and Docker inspect.
#[allow(dead_code)]
async fn container_data_dir(
    compute: &DockerCompute,
    instance_id: &InstanceId,
    path: Option<PathBuf>,
) -> Option<String> {
    let repo_path = path.unwrap_or_else(get_repo_dir);
    let config = GfsConfig::load(&repo_path).ok()?;
    let provider_name = config.environment.as_ref()?.database_provider.as_str();
    if provider_name.is_empty() {
        return None;
    }
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    gfs_db_providers::register_all(registry.as_ref()).ok()?;
    let provider = registry.get(provider_name)?;
    // An embedded provider has no container data path to report.
    let compute_data_path = provider
        .container()?
        .definition()
        .data_dir
        .to_string_lossy()
        .into_owned();
    let host_path = compute
        .get_instance_data_mount_host_path(instance_id, &compute_data_path)
        .await
        .ok()?
        .map(|p| p.to_string_lossy().into_owned())?;
    Some(host_path)
}
