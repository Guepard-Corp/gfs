use crate::println_safe;
use std::path::PathBuf;
use std::sync::Arc;

use gfs_compute_docker::DockerCompute;
use gfs_compute_kubernetes::KubernetesCompute;
use gfs_db_providers as containers;
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::model::config::GfsConfig;
use gfs_domain::ports::compute::Compute;
use gfs_domain::ports::database_provider::{
    DatabaseProviderRegistry, InMemoryDatabaseProviderRegistry,
};
use gfs_domain::ports::repository::Repository;
use gfs_domain::repo_utils::repo_layout;
use gfs_domain::usecases::repository::init_repo_usecase::{
    DatabaseCredentials, InitRepositoryUseCase, ProvisionSpec,
};
use gfs_domain::usecases::repository::status_repo_usecase::StatusRepoUseCase;
use serde_json::json;

use crate::cli_utils::get_repo_dir;
use crate::output::{cyan, dimmed, green};

#[allow(clippy::too_many_arguments)]
pub async fn init(
    path: Option<PathBuf>,
    database_provider: Option<String>,
    database_version: Option<String>,
    database_port: Option<u16>,
    credentials: DatabaseCredentials,
    json_output: bool,
    image: Option<String>,
    platform: Option<String>,
    labels: std::collections::BTreeMap<String, String>,
    duckdb_block_size: Option<u64>,
    volume_bytes: Option<u64>,
    params: std::collections::BTreeMap<String, String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    tracing::trace!("Initializing Guepard environment at: {:?}", path);

    let target_path = path.unwrap_or_else(get_repo_dir);
    let has_provider = database_provider.is_some();
    let provider_display = database_provider.clone();

    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let runtime_provider = std::env::var("GFS_RUNTIME_PROVIDER")
        .unwrap_or_else(|_| "docker".to_string())
        .trim()
        .to_ascii_lowercase();

    if volume_bytes.is_some()
        && !(has_provider && gfs_domain::model::config::is_kubernetes_provider(&runtime_provider))
    {
        return Err("--size sizes the database's data volume, so it needs \
                    --database-provider and the Kubernetes runtime \
                    (GFS_RUNTIME_PROVIDER=kubernetes)"
            .into());
    }

    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())?;

    // Validate the provider and version BEFORE anything reaches for a container
    // runtime. `--database-provider sqlite3` used to be reported as "GFS was not
    // able to connect to Docker/Podman", sending the user to debug a daemon they
    // do not need and were never going to need, because the name was only
    // checked after the client had been built.
    if let Some(name) = database_provider.as_deref() {
        let known = registry.list();
        let matched = known.iter().find(|n| n.eq_ignore_ascii_case(name)).cloned();
        let Some(matched) = matched else {
            return Err(format!(
                "unknown database provider '{name}'. Available: {}",
                known.join(", ")
            )
            .into());
        };
        // The version is recorded in the repo config permanently and, for an
        // embedded provider, describes an engine that is linked in rather than
        // chosen — so "sqlite 4" was accepted and then contradicted by every
        // later report of the real version.
        if let (Some(provider), Some(version)) =
            (registry.get(&matched), database_version.as_deref())
        {
            let supported = provider.supported_versions();
            if !supported.is_empty() && !supported.iter().any(|v| v == version) {
                return Err(format!(
                    "'{version}' is not a supported {matched} version. Supported: {}",
                    supported.join(", ")
                )
                .into());
            }
        }
    }

    // An embedded provider (SQLite) has nothing to provision, so do not open a
    // connection to a container runtime that will never be used — that
    // connection failing is otherwise the first thing a user without Docker
    // sees, even though no container is involved.
    let embedded = database_provider
        .as_deref()
        .and_then(|name| {
            let list = registry.list();
            list.iter()
                .find(|n| n.eq_ignore_ascii_case(name))
                .cloned()
                .and_then(|n| registry.get(&n))
        })
        .is_some_and(|p| !p.requires_compute());

    let compute: Option<Arc<dyn Compute>> = if database_provider.is_some() && !embedded {
        match runtime_provider.as_str() {
            "kubernetes" | "k8s" | "k3s" => Some(Arc::new(
                KubernetesCompute::new(None)
                    .await
                    .map_err(|e| std::io::Error::other(e.to_string()))?,
            )),
            _ => Some(Arc::new(
                DockerCompute::new()
                    .map_err(|e| std::io::Error::other(e.to_string()))?
                    .with_platform(platform),
            )),
        }
    } else {
        None
    };

    let duckdb_version = database_version.clone();

    let use_case =
        InitRepositoryUseCase::new(repository.clone(), compute.clone(), registry.clone());
    use_case
        .run(
            target_path.clone(),
            None,
            database_provider,
            database_version,
            database_port,
            credentials,
            None,
            image,
            ProvisionSpec {
                labels,
                // A standalone `gfs init` declares no resource limits: it has
                // nothing to size them from. A caller that knows what a database
                // should get passes a declaration through the port instead.
                resources: None,
                volume_bytes,
                params,
                ..ProvisionSpec::default()
            },
        )
        .await?;

    // Embedded DuckDB: apply the advanced create-time block size now, by laying
    // down an empty file carrying it. The engine fixes block size at creation
    // and cannot change it later, and GFS otherwise leaves the file for the
    // user's process to create. `initialize` is a no-op when no size is
    // requested, for every other embedded engine (SQLite keeps the default
    // no-op), and when a database already exists.
    if let Some(block_size) = duckdb_block_size
        && embedded
        && let Some(provider) = provider_display.as_deref().and_then(|name| {
            registry
                .list()
                .iter()
                .find(|n| n.eq_ignore_ascii_case(name))
                .cloned()
                .and_then(|n| registry.get(&n))
        })
        && let Some(engine) = provider.local_engine()
    {
        let mut params = repo_layout::local_connection_params(&target_path)?;
        params.env.push((
            containers::duckdb::ENV_BLOCK_SIZE.to_string(),
            block_size.to_string(),
        ));
        if let Some(version) = duckdb_version {
            params
                .env
                .push((containers::duckdb::ENV_VERSION.to_string(), version));
        }
        engine.initialize(&params)?;
    }

    // Kubernetes runtime: ensure mount_point is set to PVC name so commits snapshot PVCs
    // instead of trying to snapshot a host filesystem path.
    if has_provider
        && gfs_domain::model::config::is_kubernetes_provider(&runtime_provider)
        && let Ok(mut cfg) = GfsConfig::load(&target_path)
        && cfg.mount_point.as_deref().unwrap_or("").trim().is_empty()
        && let Some(rt) = cfg.runtime.as_ref()
    {
        cfg.mount_point = Some(format!("{}-data", rt.container_name.trim()));
        let _ = cfg.save(&target_path);
    }

    let mut connection_string: Option<String> = None;
    if has_provider && let Some(compute) = compute.clone() {
        let status_uc = StatusRepoUseCase::new(repository, compute, registry.clone());
        if let Ok(status) = status_uc.run(&target_path).await {
            connection_string = status
                .compute
                .and_then(|c| (!c.connection_string.is_empty()).then_some(c.connection_string));
        }
    } else if has_provider {
        // An embedded provider has no compute instance to ask, but the user
        // still needs to know where the database is in order to point an
        // application at it — and nothing else in the CLI tells them.
        connection_string = provider_display
            .as_deref()
            .and_then(|name| registry.get(name))
            .zip(repo_layout::local_connection_params(&target_path).ok())
            .and_then(|(provider, params)| provider.connection_string(&params).ok());
    }

    if json_output {
        println_safe!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "path": target_path.display().to_string(),
                "branch": "main",
                "config": ".gfs/config.toml",
                "provider": provider_display,
                "connection_string": connection_string,
            }))?
        )?;
    } else {
        println_safe!(
            "  {} Initialized GFS repository at {}",
            green("✓"),
            cyan(target_path.display().to_string())
        )?;
        println_safe!()?;
        println_safe!("    {:<16} {}", dimmed("Branch"), cyan("main"))?;
        println_safe!("    {:<16} .gfs/config.toml", dimmed("Config"))?;
        if let Some(ref provider) = provider_display {
            println_safe!("    {:<16} {}", dimmed("Provider"), cyan(provider))?;
        }
        if let Some(ref c) = connection_string {
            println_safe!("    {:<16} {}", dimmed("Connection"), cyan(c))?;
        }
    }

    Ok(())
}
