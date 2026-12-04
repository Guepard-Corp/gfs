//! End-to-end test for the connection ceiling and work_mem a performance class
//! derives.
//!
//! `gfs init` declares no resources, so it can only reach the engine default.
//! This drives `InitRepositoryUseCase` directly with `ProvisionSpec.resources`
//! set, the way a caller that knows the class does, on a real container, and
//! reads the setting back from the running server:
//!
//! | declared memory | Postgres     | MySQL |
//! |-----------------|--------------|-------|
//! | none            | 100, 16MB    | 151   |
//! | 1024 MiB        | 32, 4MB      | 16    |
//! | 2048 MiB        | 64, 4MB      | 32    |
//! | 4096 MiB        | 128, 4MB     | 64    |
//!
//! Skips (does not fail) when Docker or an image is absent. `gfs-postgres:17`
//! is built locally (`docker build -t gfs-postgres:17 crates/extensions/gfs`);
//! `mysql:8.0` is the official image. Needs no secrets and no host ports.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::container_runtime::runtime_command;
use gfs_compute_docker::DockerCompute;
use gfs_db_providers as containers;
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::ports::compute::ComputeResources;
use gfs_domain::ports::database_provider::InMemoryDatabaseProviderRegistry;
use gfs_domain::repo_utils::repo_layout;
use gfs_domain::usecases::repository::init_repo_usecase::{
    DatabaseCredentials, InitRepositoryUseCase, ProvisionSpec,
};
use serial_test::serial;
use tempfile::Builder;

/// Removes the provisioned container on drop, including when an assertion panics.
struct ContainerGuard(String);

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let _ = runtime_command().args(["rm", "--force", &self.0]).output();
    }
}

fn image_present(image: &str) -> bool {
    runtime_command()
        .args(["image", "inspect", image])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Provision `provider` on a fresh repo declaring `memory_mb` (or nothing), wait
/// for the server, and return what `query` prints.
fn settings(provider: &str, version: &str, memory_mb: Option<u32>, query: &[&str]) -> String {
    // Docker-shareable base: /tmp is not mountable on every Linux setup.
    let base = std::env::var("HOME")
        .map(|h| Path::new(&h).join(".gfs-test-tmp"))
        .unwrap_or_else(|_| "/var/tmp".into());
    std::fs::create_dir_all(&base).expect("create temp base");
    let temp = Builder::new()
        .prefix("gfs-test-")
        .tempdir_in(&base)
        .expect("create temp dir for repo");
    let repo_path = temp.path().to_path_buf();

    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref()).expect("register providers");
    let compute = Arc::new(DockerCompute::new().expect("connect to the container runtime"));
    let use_case =
        InitRepositoryUseCase::new(Arc::new(GfsRepository::new()), Some(compute), registry);

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let init = rt.block_on(use_case.run(
        repo_path.clone(),
        None,
        Some(provider.to_string()),
        Some(version.to_string()),
        None,
        DatabaseCredentials::default(),
        None,
        None,
        ProvisionSpec {
            resources: memory_mb.map(|mb| ComputeResources::try_new(250, mb).unwrap()),
            ..Default::default()
        },
    ));

    // Register cleanup before asserting: a failed start still leaves a container.
    let container = repo_layout::get_runtime_config(&repo_path)
        .ok()
        .flatten()
        .map(|r| r.container_name);
    let _guard = container.clone().map(ContainerGuard);
    init.expect("init should provision the database");
    let container = container.expect("runtime config with container_name");

    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let out = runtime_command()
            .arg("exec")
            .arg(&container)
            .args(query)
            .output()
            .expect("run exec");
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout).trim().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "{provider} did not answer within 120s: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        thread::sleep(Duration::from_secs(1));
    }
}

#[test]
#[serial]
fn postgres_settings_follow_the_declared_class() {
    if !image_present("gfs-postgres:17") {
        eprintln!(
            "SKIP: image gfs-postgres:17 absent; build: docker build -t gfs-postgres:17 crates/extensions/gfs"
        );
        return;
    }
    let show = [
        "psql",
        "-U",
        "postgres",
        "-tAc",
        "SELECT current_setting('max_connections') || ' ' || current_setting('work_mem')",
    ];
    for (mb, expected) in [
        (None, "100 16MB"),
        (Some(1024), "32 4MB"),
        (Some(2048), "64 4MB"),
        (Some(4096), "128 4MB"),
    ] {
        assert_eq!(
            settings("postgres", "17", mb, &show),
            expected,
            "declared memory {mb:?}"
        );
    }
}

#[test]
#[serial]
fn mysql_max_connections_follows_the_declared_class() {
    if !image_present("mysql:8.0") {
        eprintln!("SKIP: image mysql:8.0 absent; pull: docker pull mysql:8.0");
        return;
    }
    let select = [
        "mysql",
        "-uroot",
        "-pmysql",
        "-N",
        "-B",
        "-e",
        "SELECT @@max_connections",
    ];
    for (mb, expected) in [
        (None, "151"),
        (Some(1024), "16"),
        (Some(2048), "32"),
        (Some(4096), "64"),
    ] {
        assert_eq!(
            settings("mysql", "8.0", mb, &select),
            expected,
            "declared memory {mb:?}"
        );
    }
}
