//! Use case for importing data into a running database instance via the sidecar pattern.
//!
//! Orchestration:
//! 1. Load repo config to get the provider name and container name.
//! 2. Resolve the provider from the registry.
//! 3. Call `Compute::get_task_connection_info` to get the internal host:port the sidecar uses.
//! 4. Call `DatabaseProvider::import_spec` to get the sidecar definition and shell command.
//! 5. Set `host_data_dir` on the sidecar definition to the directory containing the import file.
//! 6. Call `Compute::run_task` (linked to the DB instance) to run the import sidecar.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::model::config::GfsConfig;
use crate::ports::compute::{Compute, ComputeError, InstanceId};
use crate::ports::database_provider::{ConnectionParams, DatabaseProviderRegistry, FailedImport};
use crate::repo_utils::repo_layout;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ImportRepoError {
    #[error("repository not configured for compute: {0}")]
    NotConfigured(String),

    #[error("database provider not found: '{0}'")]
    ProviderNotFound(String),

    #[error("unsupported import format: '{0}'")]
    UnsupportedFormat(String),

    #[error("compute error: {0}")]
    Compute(#[from] ComputeError),

    #[error("import task failed (exit {exit_code}): {stderr}")]
    TaskFailed { exit_code: i32, stderr: String },

    #[error("config error: {0}")]
    Config(String),

    #[error("input file not found: {0}")]
    FileNotFound(String),
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Result of a successful import operation.
pub struct ImportOutput {
    /// Absolute host path of the file that was imported.
    pub imported_from: PathBuf,
    /// Format used for the import.
    pub format: String,
    /// Stdout captured from the import sidecar.
    pub stdout: String,
    /// Stderr captured from the import sidecar.
    pub stderr: String,
}

// ---------------------------------------------------------------------------
// Format detection
// ---------------------------------------------------------------------------

/// Infer a format identifier from a file extension.
/// Returns `None` when the extension is not recognised.
pub fn format_from_extension(path: &Path) -> Option<&'static str> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("sql") => Some("sql"),
        Some("dump") => Some("custom"),
        Some("csv") => Some("csv"),
        _ => None,
    }
}

/// Infer a format identifier from the path, allowing provider-specific compound extensions.
pub fn format_from_path(path: &Path, provider_name: &str) -> Option<&'static str> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();

    if provider_name.eq_ignore_ascii_case("clickhouse") {
        if filename.ends_with(".sql.gz") {
            return Some("sql");
        }
        if filename.ends_with(".csv.gz") {
            return Some("csv");
        }
    }

    if provider_name.eq_ignore_ascii_case("mongodb")
        && (filename.ends_with(".archive") || filename.ends_with(".archive.gz"))
    {
        return Some("archive");
    }

    if provider_name.eq_ignore_ascii_case("elasticsearch")
        && (filename.ends_with(".ndjson") || filename.ends_with(".ndjson.gz"))
    {
        return Some("ndjson");
    }

    format_from_extension(path)
}

// ---------------------------------------------------------------------------
// Use case
// ---------------------------------------------------------------------------

pub struct ImportRepoUseCase<R: DatabaseProviderRegistry> {
    compute: Arc<dyn Compute>,
    registry: Arc<R>,
}

impl<R: DatabaseProviderRegistry> ImportRepoUseCase<R> {
    pub fn new(compute: Arc<dyn Compute>, registry: Arc<R>) -> Self {
        Self { compute, registry }
    }

    fn create_import_staging_dir(repo_path: &Path) -> std::io::Result<PathBuf> {
        let base = repo_path.join(".gfs").join("tmp").join("import");
        if repo_path.join(".gfs").exists() {
            crate::repo_utils::repo_layout::refuse_outside_store(repo_path, "tmp", &base)
                .map_err(std::io::Error::other)?;
        }
        std::fs::create_dir_all(&base)?;

        let unique = format!(
            "{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );

        let dir = base.join(unique);
        std::fs::create_dir(&dir)?;
        Ok(dir)
    }

    /// Import data into the database instance associated with the repo at `path`.
    ///
    /// - `path`: GFS repository root.
    /// - `input_file`: absolute host path to the dump file to import.
    /// - `format`: import format identifier; if empty, inferred from the file extension.
    pub async fn run(
        &self,
        path: &Path,
        input_file: PathBuf,
        format: &str,
    ) -> Result<ImportOutput, ImportRepoError> {
        // Resolve absolute path.
        let input_file = if input_file.is_absolute() {
            input_file
        } else {
            path.join(&input_file)
        };

        if !input_file.exists() {
            return Err(ImportRepoError::FileNotFound(
                input_file.display().to_string(),
            ));
        }

        // 1. Load repo config.
        let config = GfsConfig::load(path).map_err(|e| ImportRepoError::Config(e.to_string()))?;

        let provider_name = config
            .environment
            .as_ref()
            .map(|e| e.database_provider.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ImportRepoError::NotConfigured(
                    "no database provider configured (run gfs init --database-provider <name>)"
                        .into(),
                )
            })?
            .to_string();

        // Determine format (explicit or inferred from extension).
        let resolved_format = if format.is_empty() {
            format_from_path(&input_file, &provider_name)
                .ok_or_else(|| {
                    ImportRepoError::UnsupportedFormat(
                        "cannot infer format from file extension; pass --format explicitly".into(),
                    )
                })?
                .to_string()
        } else {
            format.to_string()
        };

        // 2. Resolve provider before looking for a container: an embedded
        //    provider legitimately has none, and replays the script itself.
        let provider = self
            .registry
            .get(&provider_name)
            .ok_or_else(|| ImportRepoError::ProviderNotFound(provider_name.clone()))?;

        if let Some(engine) = provider.local_engine() {
            let params = repo_layout::local_connection_params(path)
                .map_err(|e| ImportRepoError::NotConfigured(e.to_string()))?;
            engine
                .import(&params, &resolved_format, &input_file)
                .map_err(|e| ImportRepoError::TaskFailed {
                    exit_code: 1,
                    stderr: e.to_string(),
                })?;
            return Ok(ImportOutput {
                format: resolved_format,
                imported_from: input_file,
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
                ImportRepoError::NotConfigured(
                    "no container configured (run gfs compute start)".into(),
                )
            })?
            .to_string();

        let container = provider
            .require_container()
            .map_err(|e| ImportRepoError::NotConfigured(e.to_string()))?;

        let instance_id = InstanceId(container_name);

        // A runtime that cannot hand the file to a task container (Kubernetes)
        // streams it into the database's own container instead.
        if self.compute.supports_exec_streaming()
            && let Some(in_instance) = container
                .import_in_instance(&resolved_format, input_filename_of(&input_file))
                .map_err(|e| ImportRepoError::UnsupportedFormat(e.to_string()))?
        {
            let output = self
                .compute
                .exec_streaming(&instance_id, &in_instance.command, Some(&input_file), None)
                .await?;
            if output.exit_code != 0 {
                return Err(task_failed(
                    output.exit_code,
                    &output.stdout,
                    &output.stderr,
                    in_instance.on_failure,
                ));
            }
            return Ok(ImportOutput {
                imported_from: input_file,
                format: resolved_format,
                stdout: output.stdout,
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

        let input_filename = input_filename_of(&input_file);

        // 4. Build the import spec.
        let mut spec = container
            .import_spec(&params, &resolved_format, input_filename)
            .map_err(|e| ImportRepoError::UnsupportedFormat(e.to_string()))?;

        // 5. Stage the input file into an isolated directory under .gfs/tmp/import.
        //    On Podman, bind mounts with :U can recursively chown the source path.
        //    Staging avoids mutating ownership/permissions of user directories.
        let staging_dir = Self::create_import_staging_dir(path).map_err(|e| {
            ImportRepoError::Config(format!("cannot create import staging dir: {e}"))
        })?;

        let staged_file = staging_dir.join(input_filename);
        if let Err(copy_err) = std::fs::copy(&input_file, &staged_file) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(ImportRepoError::Config(format!(
                "cannot stage import file '{}': {copy_err}",
                input_file.display()
            )));
        }

        spec.definition.host_data_dir = Some(staging_dir.clone());
        let on_failure = spec.on_failure;
        // Channel the sidecar image to the database's configured version rather
        // than the provider's hardcoded default tag.
        spec.definition.image = crate::usecases::repository::task_image::task_image_for_version(
            &spec.definition.image,
            &config,
        );

        // 6. Run the import sidecar linked to the database instance.
        let output = self
            .compute
            .run_task(&spec.definition, &spec.command, Some(&instance_id))
            .await;

        let _ = std::fs::remove_dir_all(&staging_dir);

        let output = output?;

        // 7. Check exit code.
        if output.exit_code != 0 {
            return Err(task_failed(
                output.exit_code,
                &output.stdout,
                &output.stderr,
                on_failure,
            ));
        }

        Ok(ImportOutput {
            imported_from: input_file,
            format: resolved_format,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

/// The basename a provider sees, as the sidecar path passes it.
fn input_filename_of(input_file: &Path) -> &str {
    input_file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("import.sql")
}

/// A failed import's error: the tool's own message, and what the failure did
/// to the database, which that message never says. A Kubernetes task returns
/// its pod log as stdout, so stdout stands in when stderr is empty.
fn task_failed(
    exit_code: i32,
    stdout: &str,
    stderr: &str,
    on_failure: FailedImport,
) -> ImportRepoError {
    // A Kubernetes task's pod log arrives as stdout, with stderr empty.
    let said = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    ImportRepoError::TaskFailed {
        exit_code,
        stderr: format!(
            "{}\n{}{}",
            said.trim_end(),
            on_failure.describe(),
            missing_role_advice(said).unwrap_or_default()
        ),
    }
}

fn missing_role_advice(said: &str) -> Option<String> {
    let role = said.lines().find_map(|line| {
        let (_, rest) = line.split_once("role \"")?;
        let (role, _) = rest.split_once("\" does not exist")?;
        Some(role)
    })?;
    Some(format!(
        "\nThe file gives ownership or privileges to the role \"{role}\", which this database \
         does not have. Create it first (gfs user create \"{role}\") and import again. To load \
         the data without its owners and grants instead, make the dump with pg_dump --no-owner \
         --no-privileges, or convert a custom dump with pg_restore --no-owner --no-privileges \
         -f plain.sql."
    ))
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
    use crate::model::layout::GFS_DIR;
    use crate::ports::compute::{
        Compute, ComputeDefinition, InstanceId, InstanceState, InstanceStatus, StartOptions,
    };
    use crate::ports::database_provider::{
        ConnectionParams, ContainerProvider, DatabaseProvider, DatabaseProviderArg,
        DatabaseProviderRegistry, ImportSpec, InInstanceImport, ProviderError,
        Result as RegistryResult, SIGTERM, SupportedFeature,
    };

    #[test]
    fn format_from_extension_sql() {
        assert_eq!(format_from_extension(Path::new("dump.sql")), Some("sql"));
    }

    #[test]
    fn format_from_extension_dump() {
        assert_eq!(
            format_from_extension(Path::new("backup.dump")),
            Some("custom")
        );
    }

    #[test]
    fn format_from_extension_csv() {
        assert_eq!(format_from_extension(Path::new("data.csv")), Some("csv"));
    }

    #[test]
    fn format_from_extension_unknown() {
        assert_eq!(format_from_extension(Path::new("file.txt")), None);
        assert_eq!(format_from_extension(Path::new("noext")), None);
    }

    #[test]
    fn format_from_path_clickhouse_csv_gz() {
        assert_eq!(
            format_from_path(Path::new("sample_stories.csv.gz"), "clickhouse"),
            Some("csv")
        );
    }

    #[test]
    fn format_from_path_clickhouse_sql_gz() {
        assert_eq!(
            format_from_path(Path::new("seed.sql.gz"), "clickhouse"),
            Some("sql")
        );
    }

    #[test]
    fn format_from_path_mongodb_archive_with_and_without_gzip() {
        assert_eq!(
            format_from_path(Path::new("shop.archive"), "mongodb"),
            Some("archive")
        );
        assert_eq!(
            format_from_path(Path::new("shop.archive.gz"), "mongodb"),
            Some("archive")
        );
    }

    #[test]
    fn format_from_path_elasticsearch_bulk_file_with_and_without_gzip() {
        assert_eq!(
            format_from_path(Path::new("tickets.ndjson"), "elasticsearch"),
            Some("ndjson")
        );
        assert_eq!(
            format_from_path(Path::new("tickets.ndjson.gz"), "elasticsearch"),
            Some("ndjson")
        );
        assert_eq!(
            format_from_path(Path::new("tickets.ndjson"), "mongodb"),
            None
        );
    }

    #[test]
    fn format_from_path_archive_is_only_known_to_mongodb() {
        assert_eq!(
            format_from_path(Path::new("shop.archive"), "postgres"),
            None
        );
    }

    #[test]
    fn format_from_path_other_provider_does_not_assume_gzip_support() {
        assert_eq!(format_from_path(Path::new("data.csv.gz"), "postgres"), None);
    }

    #[derive(Default)]
    struct MockCompute {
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
            _: &ComputeDefinition,
            _: &str,
            _: Option<&InstanceId>,
        ) -> crate::ports::compute::Result<crate::ports::compute::ExecOutput> {
            self.ran_task
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::ports::compute::ExecOutput {
                exit_code: self.exit_code,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    struct MockProvider {
        on_failure: FailedImport,
    }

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
        fn import_in_instance(
            &self,
            _: &str,
            _: &str,
        ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
            Ok(Some(InInstanceImport {
                command: "load-from-stdin".into(),
                on_failure: self.on_failure,
            }))
        }
        fn import_spec(
            &self,
            _: &ConnectionParams,
            format: &str,
            input_filename: &str,
        ) -> std::result::Result<ImportSpec, ProviderError> {
            if format == "sql" {
                Ok(ImportSpec {
                    definition: ComputeDefinition {
                        profile: Default::default(),
                        resources: None,
                        labels: Default::default(),
                        image: "postgres:17".into(),
                        env: vec![],
                        ports: vec![],
                        data_dir: PathBuf::from("/input"),
                        host_data_dir: None,
                        user: None,
                        logs_dir: None,
                        conf_dir: None,
                        args: vec![],
                    },
                    command: "psql".into(),
                    input_filename: input_filename.to_string(),
                    on_failure: self.on_failure,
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
                Some(Arc::new(MockProvider {
                    on_failure: FailedImport::AppliesNothing,
                }))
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

    /// Hands out a provider whose failed import leaves this behind.
    struct LeavingRegistry(FailedImport);

    impl DatabaseProviderRegistry for LeavingRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, _: &str) -> Option<Arc<dyn DatabaseProvider>> {
            Some(Arc::new(MockProvider { on_failure: self.0 }))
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

    #[tokio::test]
    async fn import_success() {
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

        let input_file = dir.path().join("data.sql");
        std::fs::write(&input_file, "SELECT 1;").unwrap();

        let usecase = ImportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase.run(dir.path(), input_file.clone(), "sql").await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.format, "sql");
        assert_eq!(output.imported_from, input_file);
    }

    fn repo_with_postgres(dir: &Path) {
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

    /// A runtime that streams gets the file on the database's own stdin, and
    /// no sidecar runs.
    #[tokio::test]
    async fn a_streaming_runtime_imports_inside_the_instance() {
        let dir = tempfile::tempdir().unwrap();
        repo_with_postgres(dir.path());
        let input_file = dir.path().join("data.sql");
        std::fs::write(&input_file, "SELECT 1;").unwrap();
        let compute = Arc::new(MockCompute {
            streaming: true,
            ..Default::default()
        });
        let usecase = ImportRepoUseCase::new(compute.clone(), Arc::new(MockRegistry));
        usecase
            .run(dir.path(), input_file.clone(), "sql")
            .await
            .unwrap_or_else(|e| panic!("streamed import failed: {e}"));
        assert_eq!(
            *compute.streamed.lock().unwrap(),
            vec![("load-from-stdin".to_string(), Some(input_file))]
        );
        assert!(!compute.ran_task.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// A runtime that does not stream keeps the sidecar.
    #[tokio::test]
    async fn a_runtime_that_does_not_stream_runs_the_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        repo_with_postgres(dir.path());
        let input_file = dir.path().join("data.sql");
        std::fs::write(&input_file, "SELECT 1;").unwrap();
        let compute = Arc::new(MockCompute::default());
        let usecase = ImportRepoUseCase::new(compute.clone(), Arc::new(MockRegistry));
        assert!(usecase.run(dir.path(), input_file, "sql").await.is_ok());
        assert!(compute.ran_task.load(std::sync::atomic::Ordering::SeqCst));
        assert!(compute.streamed.lock().unwrap().is_empty());
    }

    /// The reason a failed task gave is shown even when it arrives on stdout,
    /// which is where a Kubernetes task's pod log lands.
    #[tokio::test]
    async fn a_failed_import_shows_the_reason_from_stdout_when_stderr_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        repo_with_postgres(dir.path());
        let input_file = dir.path().join("data.sql");
        std::fs::write(&input_file, "SELECT 1;").unwrap();
        let compute = Arc::new(MockCompute {
            exit_code: 3,
            streaming: true,
            stream_stdout: b"psql:<stdin>:3: ERROR:  relation \"x\" does not exist".to_vec(),
            ..Default::default()
        });
        let usecase = ImportRepoUseCase::new(compute, Arc::new(MockRegistry));
        let message = match usecase.run(dir.path(), input_file, "sql").await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("exit 3 must fail the import"),
        };
        assert!(
            message.contains("relation \"x\" does not exist"),
            "{message}"
        );
    }

    /// A failed import says what it left in the database, which the tool's
    /// own error never does.
    async fn failed_import_message<R: DatabaseProviderRegistry>(
        registry: Arc<R>,
        streaming: bool,
    ) -> String {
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
        let input_file = dir.path().join("data.sql");
        std::fs::write(&input_file, "SELECT 1;").unwrap();
        let usecase = ImportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 3,
                streaming,
                ..Default::default()
            }),
            registry,
        );
        match usecase.run(dir.path(), input_file, "sql").await {
            Err(e @ ImportRepoError::TaskFailed { .. }) => e.to_string(),
            Err(e) => panic!("expected the task's failure, got: {e}"),
            Ok(_) => panic!("a non-zero exit must fail the import"),
        }
    }

    #[tokio::test]
    async fn a_failed_atomic_import_says_nothing_was_applied() {
        for streaming in [false, true] {
            let message = failed_import_message(Arc::new(MockRegistry), streaming).await;
            assert!(
                message.contains("none of the file was applied"),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_non_atomic_import_says_what_it_loaded_remains() {
        for streaming in [false, true] {
            let message = failed_import_message(
                Arc::new(LeavingRegistry(FailedImport::KeepsWhatWasLoaded)),
                streaming,
            )
            .await;
            // Not "before the failure": an Elasticsearch bulk request applies the
            // documents after a rejected one too.
            assert!(
                message.contains("loaded before it stopped was applied and remains"),
                "{message}"
            );
            assert!(!message.contains("none of the file"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_failed_import_never_promises_more_than_the_provider_can_undo() {
        for (leaves, says) in [
            (
                FailedImport::AppliesWhatTheScriptCommitted,
                "unless the file has a COMMIT of its own",
            ),
            (FailedImport::DeletesWhatItCreated, "was deleted again"),
        ] {
            let message = failed_import_message(Arc::new(LeavingRegistry(leaves)), true).await;
            assert!(message.contains(says), "{message}");
            assert!(!message.contains("remains: this database"), "{message}");
        }
    }

    #[test]
    fn a_dump_naming_a_missing_role_says_how_to_load_it() {
        let failed =
            |said: &str| task_failed(3, "", said, FailedImport::AppliesNothing).to_string();
        let message = failed("psql:/data/a.sql:8: ERROR:  role \"app_owner\" does not exist");
        for part in [
            "none of the file was applied",
            "gfs user create \"app_owner\"",
            "--no-owner --no-privileges",
        ] {
            assert!(message.contains(part), "{part}: {message}");
        }
        let other = failed("ERROR:  relation \"x\" does not exist");
        assert!(!other.contains("gfs user create"), "{other}");
    }

    #[tokio::test]
    async fn import_infers_format_from_extension() {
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

        let input_file = dir.path().join("dump.sql");
        std::fs::write(&input_file, "SELECT 1;").unwrap();

        let usecase = ImportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase.run(dir.path(), input_file, "").await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().format, "sql");
    }

    #[tokio::test]
    async fn import_file_not_found() {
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

        let usecase = ImportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase
            .run(dir.path(), dir.path().join("nonexistent.sql"), "sql")
            .await;
        assert!(matches!(result, Err(ImportRepoError::FileNotFound(_))));
    }

    #[tokio::test]
    async fn import_unsupported_format_no_extension() {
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

        let input_file = dir.path().join("data");
        std::fs::write(&input_file, "data").unwrap();

        let usecase = ImportRepoUseCase::new(
            Arc::new(MockCompute {
                exit_code: 0,
                ..Default::default()
            }),
            Arc::new(MockRegistry),
        );
        let result = usecase.run(dir.path(), input_file, "").await;
        assert!(matches!(result, Err(ImportRepoError::UnsupportedFormat(_))));
    }
}
