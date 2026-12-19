use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use gfs_compute_docker::DockerCompute;
use gfs_compute_kubernetes::KubernetesCompute;
use gfs_domain::model::config::RuntimeConfig;
use gfs_domain::ports::compute::{Compute, NoopCompute};
use gfs_domain::ports::repository::Repository;
use gfs_domain::usecases::repository::instance_ownership::refuse_instance_of_another_repo;

pub async fn compute_for_repo(
    repository: &Arc<dyn Repository>,
    repo_path: &Path,
) -> Result<Arc<dyn Compute>> {
    let compute = compute_to_inspect(repository, repo_path).await?;
    refuse_instance_of_another_repo(&*compute, repo_path).await?;
    Ok(compute)
}

pub async fn compute_to_inspect(
    repository: &Arc<dyn Repository>,
    repo_path: &Path,
) -> Result<Arc<dyn Compute>> {
    let runtime = repository.get_runtime_config(repo_path).await?;
    match runtime_kind(runtime.as_ref()) {
        RuntimeKind::Kubernetes => {
            Ok(Arc::new(KubernetesCompute::new(None).await.context(
                "failed to connect to Kubernetes (check KUBECONFIG / k3s)",
            )?))
        }
        RuntimeKind::Docker => Ok(Arc::new(DockerCompute::new().context(
            "failed to connect to Docker/Podman daemon (is your container runtime running?)",
        )?)),
        RuntimeKind::None => Ok(Arc::new(NoopCompute)),
    }
}

/// The compute runtime a repository's config selects.
#[derive(Debug, PartialEq, Eq)]
enum RuntimeKind {
    Kubernetes,
    Docker,
    /// No container (an embedded database such as SQLite).
    None,
}

fn runtime_kind(runtime: Option<&RuntimeConfig>) -> RuntimeKind {
    match runtime {
        Some(r) if !r.container_name.trim().is_empty() => {
            match r.runtime_provider.trim().to_ascii_lowercase().as_str() {
                "kubernetes" | "k8s" | "k3s" => RuntimeKind::Kubernetes,
                _ => RuntimeKind::Docker,
            }
        }
        _ => RuntimeKind::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime(provider: &str, container: &str) -> RuntimeConfig {
        RuntimeConfig {
            runtime_provider: provider.into(),
            runtime_version: "1".into(),
            container_name: container.into(),
        }
    }

    /// The commands that attach to an existing database (import, export,
    /// query, commit, checkout, …) take their runtime from the repository, so
    /// a Kubernetes repository is never sent to Docker.
    #[test]
    fn the_runtime_comes_from_the_repository_config() {
        for provider in ["kubernetes", "k8s", "K3S", " kubernetes "] {
            assert_eq!(
                runtime_kind(Some(&runtime(provider, "gfs-pg-1"))),
                RuntimeKind::Kubernetes,
                "{provider:?}"
            );
        }
        assert_eq!(
            runtime_kind(Some(&runtime("docker", "gfs-postgres-1"))),
            RuntimeKind::Docker
        );
        assert_eq!(
            runtime_kind(Some(&runtime("podman", "gfs-postgres-1"))),
            RuntimeKind::Docker
        );
        assert_eq!(
            runtime_kind(Some(&runtime("kubernetes", " "))),
            RuntimeKind::None
        );
        assert_eq!(runtime_kind(None), RuntimeKind::None);
    }
}
