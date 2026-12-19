//! Use case for exporting data from a running database instance via the sidecar pattern.
//!
//! Orchestration:
//! 1. Load repo config to get the provider name and container name.
//! 2. Resolve the provider from the registry.
//! 3. Call `Compute::get_task_connection_info` to get the internal host:port the sidecar uses.
//! 4. Call `DatabaseProvider::export_spec` to get the sidecar definition and shell command.
//! 5. Set `host_data_dir` on the sidecar definition to the requested output directory.
//! 6. Call `Compute::run_task` (linked to the DB instance) to run the export sidecar.
//! 7. Return the path of the exported file on success.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::config::GfsConfig;
use crate::model::layout::GFS_DIR;
use crate::ports::compute::{Compute, ComputeError, InstanceId};
use crate::ports::database_provider::{ConnectionParams, DatabaseProviderRegistry};
use crate::repo_utils::repo_layout;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ExportRepoError {
    #[error("repository not configured for compute: {0}")]
    NotConfigured(String),

    #[error("database provider not found: '{0}'")]
    ProviderNotFound(String),

    #[error("unsupported export format: '{0}'")]
    UnsupportedFormat(String),

    #[error(transparent)]
    Compute(#[from] ComputeError),

    #[error("export task failed (exit {exit_code}): {stderr}")]
    TaskFailed { exit_code: i32, stderr: String },

    #[error("config error: {0}")]
    Config(String),
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Result of a successful export operation.
pub struct ExportOutput {
    /// Absolute host path of the exported file.
    pub file_path: PathBuf,
    /// Format used for the export (e.g. `"sql"`, `"custom"`).
    pub format: String,
    /// Stdout captured from the export sidecar.
    pub stdout: String,
    /// Stderr captured from the export sidecar (non-empty on partial warnings).
    pub stderr: String,
}

// ---------------------------------------------------------------------------
// Use case
// ---------------------------------------------------------------------------

pub struct ExportRepoUseCase<R: DatabaseProviderRegistry> {
    compute: Arc<dyn Compute>,
    registry: Arc<R>,
}

impl<R: DatabaseProviderRegistry> ExportRepoUseCase<R> {
    pub fn new(compute: Arc<dyn Compute>, registry: Arc<R>) -> Self {
        Self { compute, registry }
    }

    /// Export data from the database instance associated with the repo at `path`.
    ///
    /// - `path`: GFS repository root.
    /// - `output_dir`: host directory where the export file will be written (created if absent).
    ///   If `None`, defaults to `.gfs/exports/` within the repository.
    /// - `format`: export format identifier (e.g. `"sql"`, `"custom"`).
    pub async fn run(
        &self,
        path: &Path,
        output_dir: Option<PathBuf>,
        format: &str,
    ) -> Result<ExportOutput, ExportRepoError> {
        // 1. Load repo config.
        let config = GfsConfig::load(path).map_err(|e| ExportRepoError::Config(e.to_string()))?;

        // Resolve output directory: use provided path or default to .gfs/exports/
        let output_dir = if let Some(dir) = output_dir {
            // Validate that the output directory is within the repository (security)
            let canonical_path = std::fs::canonicalize(path).map_err(|e| {
                ExportRepoError::Config(format!("cannot canonicalize repo path: {e}"))
            })?;

            // Resolve output directory relative to repo
            let resolved_output = if dir.is_absolute() {
                dir.clone()
            } else {
                path.join(&dir)
            };

            if !repo_layout::resolves_within(&resolved_output, &canonical_path) {
                return Err(ExportRepoError::Config(format!(
                    "output directory must be within repository: {}",
                    dir.display()
                )));
            }
            resolved_output
        } else {
            let exports = path.join(GFS_DIR).join("exports");
            if path.join(GFS_DIR).exists() {
                repo_layout::refuse_outside_store(path, "exports", &exports)
                    .map_err(|e| ExportRepoError::Config(e.to_string()))?;
            }
            exports
        };

        let provider_name = config
            .environment
            .as_ref()
            .map(|e| e.database_provider.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExportRepoError::NotConfigured(
                    "no database provider configured (run gfs init --database-provider <name>)"
                        .into(),
                )
            })?
            .to_string();

        // 2. Resolve provider before looking for a container: an embedded
        //    provider legitimately has none, and writes the file itself.
        let provider = self
            .registry
            .get(&provider_name)
            .ok_or_else(|| ExportRepoError::ProviderNotFound(provider_name.clone()))?;

        if let Some(engine) = provider.local_engine() {
            let params = repo_layout::local_connection_params(path)
                .map_err(|e| ExportRepoError::NotConfigured(e.to_string()))?;
            let filename = provider
                .supported_export_formats()
                .into_iter()
                .find(|f| f.id == format)
                .map(|f| format!("export{}", f.file_extension))
                .ok_or_else(|| ExportRepoError::UnsupportedFormat(format.to_string()))?;

            std::fs::create_dir_all(&output_dir)
                .map_err(|e| ExportRepoError::Config(format!("cannot create output dir: {e}")))?;
            let file_path = output_dir.join(&filename);
            let staging = create_staging_dir(&output_dir)?;
            let exported = engine
                .export(&params, format, &staging.join(&filename))
                .map_err(|e| ExportRepoError::TaskFailed {
                    exit_code: 1,
                    stderr: e.to_string(),
                })
                .and_then(|()| publish(&staging, &output_dir));
            if let Err(e) = std::fs::remove_dir_all(&staging) {
                tracing::warn!(error = %e, "could not remove {}", staging.display());
            }
            exported?;

            return Ok(ExportOutput {
                file_path,
                format: format.to_string(),
                stdout: String::new(),
                stderr: String::new(),
            });
        }

        let container_name = config
            .runtime
            .as_ref()
            .map(|r| r.container_name.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExportRepoError::NotConfigured(
                    "no container configured (run gfs compute start)".into(),
                )
            })?
            .to_string();

        let container = provider
            .require_container()
            .map_err(|e| ExportRepoError::NotConfigured(e.to_string()))?;

        let instance_id = InstanceId(container_name);

        // A runtime that cannot take a file back from a task container
        // (Kubernetes) streams the dump out of the database's own container.
        if self.compute.supports_exec_streaming()
            && let Some(in_instance) = container
                .export_in_instance(format)
                .map_err(|e| ExportRepoError::UnsupportedFormat(e.to_string()))?
        {
            std::fs::create_dir_all(&output_dir)
                .map_err(|e| ExportRepoError::Config(format!("cannot create output dir: {e}")))?;
            let file_path = output_dir.join(&in_instance.output_filename);
            let partial = output_dir.join(format!(
                ".{}.{}.partial",
                in_instance.output_filename,
                crate::utils::credential_env::generate_password()
                    .map_err(|e| ExportRepoError::Config(format!("cannot name a file: {e}")))?
            ));
            let output = self
                .compute
                .exec_streaming(&instance_id, &in_instance.command, None, Some(&partial))
                .await;
            let output = match output {
                Ok(o) if o.exit_code == 0 => {
                    if let Err(e) = std::fs::rename(&partial, &file_path) {
                        let _ = std::fs::remove_file(&partial);
                        return Err(ExportRepoError::Config(format!(
                            "cannot move the finished export to {}: {e}",
                            file_path.display()
                        )));
                    }
                    o
                }
                failed => {
                    let _ = std::fs::remove_file(&partial);
                    let o = failed?;
                    return Err(ExportRepoError::TaskFailed {
                        exit_code: o.exit_code,
                        stderr: o.stderr.trim_end().to_string(),
                    });
                }
            };
            return Ok(ExportOutput {
                file_path,
                format: format.to_string(),
                stdout: String::new(),
                stderr: output.stderr,
            });
        }

        // 3. Get internal connection info for the sidecar.
        let conn_info = self
            .compute
            .get_task_connection_info(&instance_id, container.default_port())
            .await?;

        let params = ConnectionParams {
            host: conn_info.host,
            port: conn_info.port,
            env: conn_info.env,
        };

        // 4. Build the export spec.
        let mut spec = container
            .export_spec(&params, format)
            .map_err(|e| ExportRepoError::UnsupportedFormat(e.to_string()))?;

        // 5. Point the sidecar volume mount at the host output directory.
        std::fs::create_dir_all(&output_dir)
            .map_err(|e| ExportRepoError::Config(format!("cannot create output dir: {e}")))?;
        let staging = create_staging_dir(&output_dir)?;
        // The sidecar may run as a user that can write to the output directory only by its mode.
        if let Ok(output_mode) = std::fs::metadata(&output_dir) {
            let _ = std::fs::set_permissions(&staging, output_mode.permissions());
        }
        spec.definition.host_data_dir = Some(staging.clone());
        // Channel the sidecar image to the database's configured version rather
        // than the provider's hardcoded default tag.
        spec.definition.image = crate::usecases::repository::task_image::task_image_for_version(
            &spec.definition.image,
            &config,
        );

        // 6. Run the export sidecar linked to the database instance.
        let output = self
            .compute
            .run_task(&spec.definition, &spec.command, Some(&instance_id))
            .await;
        let published = match &output {
            Ok(o) if o.exit_code == 0 => publish(&staging, &output_dir),
            _ => Ok(()),
        };
        if let Err(e) = std::fs::remove_dir_all(&staging) {
            tracing::warn!(error = %e, "could not remove {}", staging.display());
        }
        let output = output?;
        published?;

        // 7. Check exit code. A Kubernetes task returns its pod log as stdout,
        // so stdout stands in when stderr is empty.
        if output.exit_code != 0 {
            let said = if output.stderr.trim().is_empty() {
                &output.stdout
            } else {
                &output.stderr
            };
            return Err(ExportRepoError::TaskFailed {
                exit_code: output.exit_code,
                stderr: said.trim_end().to_string(),
            });
        }

        Ok(ExportOutput {
            file_path: output_dir.join(&spec.output_filename),
            format: format.to_string(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

fn create_staging_dir(output_dir: &Path) -> Result<PathBuf, ExportRepoError> {
    let staging = output_dir.join(format!(
        ".export.{}.partial",
        crate::utils::credential_env::generate_password()
            .map_err(|e| ExportRepoError::Config(format!("cannot name a directory: {e}")))?
    ));
    std::fs::create_dir(&staging)
        .map_err(|e| ExportRepoError::Config(format!("cannot create output dir: {e}")))?;
    Ok(staging)
}

fn publish(staging: &Path, output_dir: &Path) -> Result<(), ExportRepoError> {
    move_files(staging, output_dir).map_err(|e| {
        ExportRepoError::Config(format!(
            "cannot move the finished export to {}: {e}",
            output_dir.display()
        ))
    })
}

fn move_files(from: &Path, to: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        std::fs::rename(entry.path(), to.join(entry.file_name()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::Arc;

    use async_trait::async_trait;

    use crate::model::config::{EnvironmentConfig, RuntimeConfig};
    use crate::ports::compute::{
        Compute, ComputeDefinition, InstanceId, InstanceState, InstanceStatus, StartOptions,
    };
    use crate::ports::database_provider::{
        ConnectionParams, ContainerProvider, DatabaseProvider, DatabaseProviderArg,
        DatabaseProviderRegistry, ExportSpec, InInstanceExport, ProviderError,
        Result as RegistryResult, SIGTERM, SupportedFeature,
    };

    #[derive(Default)]
    struct MockCompute {
        mounted_permissions: std::sync::Mutex<Option<std::fs::Permissions>>,
        exit_code: i32,
        /// Streams the way the Kubernetes runtime does.
        streaming: bool,
        /// What a streamed command writes to stdout.
        stream_stdout: Vec<u8>,
        stream_stderr: String,
        /// Each streamed command, with the file it was given as stdin.
        streamed: std::sync::Mutex<Vec<(String, Option<PathBuf>)>>,
        ran_task: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl Compute for MockCompute {
        fn supports_exec_streaming(&self) -> bool {
            self.streaming
        }
        async fn exec_streaming(
            &self,
            _: &InstanceId,
            command: &str,
            stdin_from: Option<&Path>,
            stdout_to: Option<&Path>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            self.streamed
                .lock()
                .unwrap()
                .push((command.to_string(), stdin_from.map(Path::to_path_buf)));
            let stdout = match stdout_to {
                Some(dest) => {
                    std::fs::write(dest, &self.stream_stdout).unwrap();
                    String::new()
                }
                None => String::from_utf8_lossy(&self.stream_stdout).into_owned(),
            };
            Ok(crate::ports::compute::ExecOutput {
                exit_code: self.exit_code,
                stdout,
                stderr: self.stream_stderr.clone(),
            })
        }
        async fn provision(
            &self,
            _: &ComputeDefinition,
        ) -> crate::ports::compute::Result<InstanceId> {
            Ok(InstanceId("mock".into()))
        }
        async fn start(
            &self,
            id: &InstanceId,
            _: StartOptions,
        ) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn stop(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Stopped,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn restart(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn status(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn prepare_for_snapshot(
            &self,
            _: &InstanceId,
            _: &[String],
        ) -> crate::ports::compute::Result<()> {
            Ok(())
        }
        async fn logs(
            &self,
            _: &InstanceId,
            _: crate::ports::compute::LogsOptions,
        ) -> crate::ports::compute::Result<Vec<crate::ports::compute::LogEntry>> {
            Ok(vec![])
        }
        async fn pause(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Paused,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn unpause(&self, id: &InstanceId) -> crate::ports::compute::Result<InstanceStatus> {
            Ok(InstanceStatus {
                id: id.clone(),
                state: InstanceState::Running,
                pid: None,
                started_at: None,
                exit_code: None,
            })
        }
        async fn get_connection_info(
            &self,
            _id: &InstanceId,
            port: u16,
        ) -> crate::ports::compute::Result<crate::ports::compute::InstanceConnectionInfo> {
            Ok(crate::ports::compute::InstanceConnectionInfo {
                host: "127.0.0.1".into(),
                port,
                env: vec![],
            })
        }
        async fn get_instance_data_mount_host_path(
            &self,
            _id: &InstanceId,
            _: &str,
        ) -> crate::ports::compute::Result<Option<PathBuf>> {
            Ok(None)
        }
        async fn remove_instance(&self, _id: &InstanceId) -> crate::ports::compute::Result<()> {
            Ok(())
        }
        async fn get_task_connection_info(
            &self,
            _id: &InstanceId,
            port: u16,
        ) -> crate::ports::compute::Result<crate::ports::compute::InstanceConnectionInfo> {
            Ok(crate::ports::compute::InstanceConnectionInfo {
                host: "172.17.0.2".into(),
                port,
                env: vec![],
            })
        }
        async fn run_task(
            &self,
            definition: &ComputeDefinition,
            _: &str,
            _: Option<&InstanceId>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            if let Some(dir) = &definition.host_data_dir {
                *self.mounted_permissions.lock().unwrap() =
                    Some(std::fs::metadata(dir).unwrap().permissions());
                std::fs::write(dir.join("export.sql"), &self.stream_stdout).unwrap();
            }
            self.ran_task
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::ports::compute::ExecOutput {
                exit_code: self.exit_code,
                stdout: String::from_utf8_lossy(&self.stream_stdout).into_owned(),
                stderr: String::new(),
            })
        }
    }

    struct MockProvider;

    impl DatabaseProvider for MockProvider {
        fn name(&self) -> &str {
            "postgres"
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("postgres://localhost:5432".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["17".into()]
        }
        fn supported_features(&self) -> Vec<SupportedFeature> {
            vec![]
        }
        fn query_client_command(
            &self,
            _: &ConnectionParams,
            _: Option<&str>,
        ) -> std::result::Result<std::process::Command, ProviderError> {
            Ok(std::process::Command::new("true"))
        }

        fn container(&self) -> Option<&dyn ContainerProvider> {
            Some(self)
        }
    }

    impl ContainerProvider for MockProvider {
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: "postgres:17".into(),
                env: vec![],
                ports: vec![],
                data_dir: PathBuf::from("/data"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
            }
        }
        fn default_port(&self) -> u16 {
            5432
        }
        fn default_args(&self) -> Vec<DatabaseProviderArg> {
            vec![]
        }
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
        fn export_in_instance(
            &self,
            _: &str,
        ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
            Ok(Some(InInstanceExport {
                command: "dump-to-stdout".into(),
                output_filename: "export.sql".into(),
            }))
        }
        fn export_spec(
            &self,
            _: &ConnectionParams,
            format: &str,
        ) -> std::result::Result<ExportSpec, ProviderError> {
            if format == "sql" {
                Ok(ExportSpec {
                    definition: ComputeDefinition {
                        profile: Default::default(),
                        resources: None,
                        labels: Default::default(),
                        image: "postgres:17".into(),
                        env: vec![],
                        ports: vec![],
                        data_dir: PathBuf::from("/output"),
                        host_data_dir: None,
                        user: None,
                        logs_dir: None,
                        conf_dir: None,
                        args: vec![],
                    },
                    command: "pg_dump".into(),
                    output_filename: "export.sql".into(),
                })
            } else {
                Err(ProviderError::UnsupportedFormat(format.to_string()))
            }
        }
    }

    struct MockRegistry;

    impl DatabaseProviderRegistry for MockRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            if name.eq_ignore_ascii_case("postgres") {
                Some(Arc::new(MockProvider))
            } else {
                None
            }
        }
        fn list(&self) -> Vec<String> {
            vec!["postgres".into()]
        }
        fn unregister(&self, _: &str) -> Option<Arc<dyn DatabaseProvider>> {
            None
        }
    }

    fn create_repo_with_config(
        dir: &std::path::Path,
        env: &EnvironmentConfig,
        runtime: &RuntimeConfig,
    ) {
        let gfs_dir = dir.join(GFS_DIR);
        std::fs::create_dir_all(&gfs_dir).unwrap();
        let config = GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: Some(env.clone()),
            runtime: Some(runtime.clone()),
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        };
        config.save(dir).unwrap();
    }

    fn repo_on_kubernetes(dir: &Path) {
        let env = EnvironmentConfig {
            database_provider: "postgres".into(),
            database_version: "17".into(),
            database_port: None,
            display_name: None,
        };
        let runtime = RuntimeConfig {
            runtime_provider: "kubernetes".into(),
            runtime_version: "1".into(),
            container_name: "container-1".into(),
        };
        create_repo_with_config(dir, &env, &runtime);
    }

    /// A streaming runtime's dump lands in the file byte for byte, binary
    /// included, and no sidecar runs.
    #[tokio::test]
    async fn a_streaming_runtime_writes_the_dump_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        repo_on_kubernetes(dir.path());
        let dump: Vec<u8> = b"PGDMP\x00\x01\xff\xfe binary".to_vec();
        let compute = Arc::new(MockCompute {
            streaming: true,
            stream_stdout: dump.clone(),
            ..Default::default()
        });
        let usecase = ExportRepoUseCase::new(compute.clone(), Arc::new(MockRegistry));
        let out = dir.path().join("out");
        let output = usecase
            .run(dir.path(), Some(out.clone()), "sql")
            .await
            .unwrap_or_else(|e| panic!("streamed export failed: {e}"));
        assert_eq!(output.file_path, out.join("export.sql"));
        assert_eq!(std::fs::read(&output.file_path).unwrap(), dump);
        assert_eq!(
            *compute.streamed.lock().unwrap(),
            vec![("dump-to-stdout".to_string(), None)]
        );
        assert!(!compute.ran_task.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A dump that failed part way is not left where a good one is expected.
    #[tokio::test]
    async fn a_failed_streaming_export_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        repo_on_kubernetes(dir.path());
        let compute = Arc::new(MockCompute {
            exit_code: 1,
            streaming: true,
            stream_stdout: b"-- PostgreSQL database dump\nCREATE TABLE half".to_vec(),
            stream_stderr: "pg_dump: error: connection lost".into(),
            ..Default::default()
        });
        let usecase = ExportRepoUseCase::new(compute, Arc::new(MockRegistry));
        let out = dir.path().join("out");
        let message = match usecase.run(dir.path(), Some(out.clone()), "sql").await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("exit 1 must fail the export"),
        };
        assert!(message.contains("connection lost"), "{message}");
        assert!(
            !out.join("export.sql").exists(),
            "the partial dump must be removed"
        );
    }

    #[tokio::test]
    async fn a_failed_streaming_export_keeps_the_previous_export() {
        let dir = tempfile::tempdir().unwrap();
        repo_on_kubernetes(dir.path());
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("export.sql"), "last good dump").unwrap();
        let compute = Arc::new(MockCompute {
            exit_code: 1,
            streaming: true,
            stream_stdout: b"-- half".to_vec(),
            ..Default::default()
        });
        let usecase = ExportRepoUseCase::new(compute, Arc::new(MockRegistry));
        let result = usecase.run(dir.path(), Some(out.clone()), "sql").await;
        assert!(matches!(result, Err(ExportRepoError::TaskFailed { .. })));
        assert_eq!(
            std::fs::read_to_string(out.join("export.sql")).unwrap(),
            "last good dump"
        );
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            1,
            "nothing partial is left"
        );
    }

    #[tokio::test]
    async fn a_sidecar_export_replaces_the_previous_file_only_when_it_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        repo_on_kubernetes(dir.path());
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("export.sql"), "last good dump").unwrap();
        for (exit_code, expected) in [(1, "last good dump"), (0, "new dump")] {
            let compute = Arc::new(MockCompute {
                exit_code,
                stream_stdout: b"new dump".to_vec(),
                ..Default::default()
            });
            let usecase = ExportRepoUseCase::new(compute, Arc::new(MockRegistry));
            let result = usecase.run(dir.path(), Some(out.clone()), "sql").await;
            assert_eq!(result.is_ok(), exit_code == 0);
            assert_eq!(
                std::fs::read_to_string(out.join("export.sql")).unwrap(),
                expected
            );
            assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sidecar_running_as_another_user_can_write_where_the_output_directory_lets_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        repo_on_kubernetes(dir.path());
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o777)).unwrap();
        let compute = Arc::new(MockCompute::default());

        ExportRepoUseCase::new(compute.clone(), Arc::new(MockRegistry))
            .run(dir.path(), Some(out), "sql")
            .await
            .unwrap();

        let mounted = compute.mounted_permissions.lock().unwrap().clone().unwrap();
        assert_eq!(mounted.mode() & 0o777, 0o777);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_default_output_directory_is_refused_when_it_links_outside_the_repository() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        repo_on_kubernetes(repo.path());
        std::os::unix::fs::symlink(outside.path(), repo.path().join(".gfs/exports")).unwrap();
        let usecase =
            ExportRepoUseCase::new(Arc::new(MockCompute::default()), Arc::new(MockRegistry));

        let result = usecase.run(repo.path(), None, "sql").await;

        assert!(matches!(result, Err(ExportRepoError::Config(_))));
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn an_output_directory_outside_the_repository_is_refused_and_not_created() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        repo_on_kubernetes(&repo);
        #[cfg(unix)]
        std::os::unix::fs::symlink(parent.path().join("later"), repo.join("dangling")).unwrap();
        for outside in [
            "../escaped",
            "nope/../../escaped",
            "nope/deeper/../../../escaped",
            #[cfg(unix)]
            "dangling/x",
        ] {
            let usecase =
                ExportRepoUseCase::new(Arc::new(MockCompute::default()), Arc::new(MockRegistry));
            let result = usecase.run(&repo, Some(outside.into()), "sql").await;
            assert!(
                matches!(result, Err(ExportRepoError::Config(_))),
                "{outside}"
            );
            assert!(!parent.path().join("escaped").exists(), "{outside}");
        }
        let usecase =
            ExportRepoUseCase::new(Arc::new(MockCompute::default()), Arc::new(MockRegistry));
        let nested = usecase.run(&repo, Some("a/new/dir".into()), "sql").await;
        assert!(nested.is_ok(), "a new nested directory is still accepted");
    }

    /// A Kubernetes task's pod log arrives as stdout: a sidecar failure with
    /// nothing on stderr still says why.
    #[tokio::test]
    async fn a_failed_sidecar_export_shows_the_reason_from_stdout() {
        let dir = tempfile::tempdir().unwrap();
        repo_on_kubernetes(dir.path());
        let compute = Arc::new(MockCompute {
            exit_code: 1,
            stream_stdout: b"pg_dump: error: could not open output file".to_vec(),
            ..Default::default()
        });
        let usecase = ExportRepoUseCase::new(compute, Arc::new(MockRegistry));
        let message = match usecase.run(dir.path(), None, "sql").await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("exit 1 must fail the export"),
        };
        assert!(message.contains("could not open output file"), "{message}");
    }

    #[tokio::test]
    async fn export_success() {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvironmentConfig {
            database_provider: "postgres".into(),
            database_version: "17".into(),
            database_port: None,
            display_name: None,
        };
        let runtime = RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: "container-1".into(),
        };
        create_repo_with_config(dir.path(), &env, &runtime);

        let usecase = ExportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let output_dir = dir.path().join("export_out");
        let result = usecase
            .run(dir.path(), Some(output_dir.clone()), "sql")
            .await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.format, "sql");
        assert!(output.file_path.ends_with("export.sql"));
    }

    #[tokio::test]
    async fn export_task_failed() {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvironmentConfig {
            database_provider: "postgres".into(),
            database_version: "17".into(),
            database_port: None,
            display_name: None,
        };
        let runtime = RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: "container-1".into(),
        };
        create_repo_with_config(dir.path(), &env, &runtime);

        let usecase = ExportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 1,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let output_dir = dir.path().join("export_out");
        let result = usecase.run(dir.path(), Some(output_dir), "sql").await;
        assert!(matches!(result, Err(ExportRepoError::TaskFailed { .. })));
    }

    #[tokio::test]
    async fn a_relative_output_dir_is_resolved_from_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvironmentConfig {
            database_provider: "postgres".into(),
            database_version: "17".into(),
            database_port: None,
            display_name: None,
        };
        let runtime = RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: "container-1".into(),
        };
        create_repo_with_config(dir.path(), &env, &runtime);
        let usecase =
            ExportRepoUseCase::new(Arc::new(MockCompute::default()), Arc::new(MockRegistry));

        let output = usecase
            .run(dir.path(), Some(PathBuf::from("dumps")), "sql")
            .await
            .unwrap();

        assert_eq!(output.file_path, dir.path().join("dumps/export.sql"));
    }

    #[tokio::test]
    async fn export_not_configured_no_provider() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let config = GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: None,
            runtime: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "c1".into(),
            }),
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        };
        config.save(dir.path()).unwrap();

        let usecase = ExportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase
            .run(dir.path(), Some(dir.path().to_path_buf()), "sql")
            .await;
        assert!(matches!(result, Err(ExportRepoError::NotConfigured(_))));
    }

    #[tokio::test]
    async fn export_not_configured_no_container() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(GFS_DIR)).unwrap();
        let config = GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: "postgres".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            runtime: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "".into(),
            }),
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        };
        config.save(dir.path()).unwrap();

        let usecase = ExportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase
            .run(dir.path(), Some(dir.path().to_path_buf()), "sql")
            .await;
        assert!(matches!(result, Err(ExportRepoError::NotConfigured(_))));
    }

    #[tokio::test]
    async fn export_provider_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvironmentConfig {
            database_provider: "mysql".into(),
            database_version: "8".into(),
            database_port: None,
            display_name: None,
        };
        let runtime = RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: "c1".into(),
        };
        create_repo_with_config(dir.path(), &env, &runtime);

        let usecase = ExportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase
            .run(dir.path(), Some(dir.path().to_path_buf()), "sql")
            .await;
        assert!(matches!(result, Err(ExportRepoError::ProviderNotFound(_))));
    }

    #[tokio::test]
    async fn export_unsupported_format() {
        let dir = tempfile::tempdir().unwrap();
        let env = EnvironmentConfig {
            database_provider: "postgres".into(),
            database_version: "17".into(),
            database_port: None,
            display_name: None,
        };
        let runtime = RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: "c1".into(),
        };
        create_repo_with_config(dir.path(), &env, &runtime);

        let usecase = ExportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase
            .run(dir.path(), Some(dir.path().to_path_buf()), "custom")
            .await;
        assert!(matches!(result, Err(ExportRepoError::UnsupportedFormat(_))));
    }
}
