//! Execute SQL against a running database instance via compute exec (no host clients).

use std::path::Path;
use std::sync::Arc;

use thiserror::Error;

use crate::model::config::GfsConfig;
use crate::ports::compute::{Compute, ExecOutput, InstanceId};
use crate::ports::database_provider::{
    ContainerProvider, DatabaseProviderRegistry, ProviderError, RoleLogin, StdinCommand,
};

#[derive(Debug, Error)]
pub enum ExecuteQueryError {
    #[error("config: {0}")]
    Config(String),

    #[error("not configured: {0}")]
    NotConfigured(String),

    #[error("provider not found: {0}")]
    ProviderNotFound(String),

    #[error("query not supported: {0}")]
    Unsupported(String),

    #[error("compute: {0}")]
    Compute(String),

    #[error("query failed (exit {exit_code}): {message}")]
    QueryFailed { exit_code: i32, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteQueryOutput {
    pub stdout: String,
    pub stderr: String,
}

pub struct ExecuteQueryUseCase<R: DatabaseProviderRegistry> {
    compute: Arc<dyn Compute>,
    registry: Arc<R>,
}

impl<R: DatabaseProviderRegistry> ExecuteQueryUseCase<R> {
    pub fn new(compute: Arc<dyn Compute>, registry: Arc<R>) -> Self {
        Self { compute, registry }
    }

    /// Run `sql` inside the database container/pod for the repo at `path`, as
    /// the instance's administrative user. This is standalone gfs's behaviour.
    pub async fn run(
        &self,
        path: &Path,
        sql: &str,
        database: Option<&str>,
    ) -> Result<ExecuteQueryOutput, ExecuteQueryError> {
        self.execute(path, sql, |container| {
            container.query_in_instance_stdin_command(sql, database)
        })
        .await
    }

    /// Like [`Self::run`], but logged in as `login` instead of the
    /// administrative user, for a host that gives people a least-privilege
    /// role: objects the SQL creates belong to that role, and it runs with
    /// only that role's privileges. A provider that cannot do this refuses; it
    /// never falls back to the administrative user.
    pub async fn run_as(
        &self,
        path: &Path,
        sql: &str,
        database: Option<&str>,
        login: &RoleLogin<'_>,
    ) -> Result<ExecuteQueryOutput, ExecuteQueryError> {
        self.execute(path, sql, |container| {
            container.query_in_instance_stdin_command_as(sql, database, login)
        })
        .await
        .map_err(name_an_outdated_client)
    }

    async fn execute(
        &self,
        path: &Path,
        sql: &str,
        build_command: impl FnOnce(&dyn ContainerProvider) -> Result<StdinCommand, ProviderError>,
    ) -> Result<ExecuteQueryOutput, ExecuteQueryError> {
        if sql.trim().is_empty() {
            return Err(ExecuteQueryError::Unsupported(
                "empty SQL is not supported via repo.query".into(),
            ));
        }

        let config = GfsConfig::load(path).map_err(|e| ExecuteQueryError::Config(e.to_string()))?;

        let provider_name = config
            .environment
            .as_ref()
            .map(|e| e.database_provider.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExecuteQueryError::NotConfigured(
                    "no database provider configured (run gfs init)".into(),
                )
            })?
            .to_string();

        let container_name = config
            .runtime
            .as_ref()
            .map(|r| r.container_name.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExecuteQueryError::NotConfigured(
                    "no container configured (run gfs compute start)".into(),
                )
            })?
            .to_string();

        let provider = self
            .registry
            .get(&provider_name)
            .ok_or_else(|| ExecuteQueryError::ProviderNotFound(provider_name.clone()))?;

        let container = provider
            .require_container()
            .map_err(|e| ExecuteQueryError::Unsupported(e.to_string()))?;

        let command =
            build_command(container).map_err(|e| ExecuteQueryError::Unsupported(e.to_string()))?;

        let instance_id = InstanceId(container_name);
        let output = self
            .compute
            .exec_with_stdin(
                &instance_id,
                &command.command,
                command.stdin.as_bytes(),
                None,
            )
            .await
            .map_err(|e| ExecuteQueryError::Compute(e.to_string()))?;

        map_exec_output(output)
    }
}

fn name_an_outdated_client(error: ExecuteQueryError) -> ExecuteQueryError {
    match error {
        ExecuteQueryError::QueryFailed { message, .. }
            if message.contains(r"invalid command \restrict") =>
        {
            ExecuteQueryError::Unsupported(
                "the psql in this database's image is too old to run a query as a role safely \
                 (it has no \\restrict); nothing was run. Move the repository to a current image \
                 of the same PostgreSQL version"
                    .into(),
            )
        }
        other => other,
    }
}

fn map_exec_output(output: ExecOutput) -> Result<ExecuteQueryOutput, ExecuteQueryError> {
    if output.exit_code != 0 {
        let message = if output.stderr.trim().is_empty() {
            output.stdout.trim().to_string()
        } else {
            output.stderr.trim().to_string()
        };
        return Err(ExecuteQueryError::QueryFailed {
            exit_code: output.exit_code,
            message,
        });
    }
    Ok(ExecuteQueryOutput {
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use super::*;
    use crate::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig};
    use crate::ports::compute::{
        ComputeCapabilities, ComputeDefinition, ExecOutput, InstanceConnectionInfo, InstanceState,
        InstanceStatus, LogsOptions, PortMapping, StartOptions,
    };
    use crate::ports::database_provider::{
        ConnectionParams, ContainerProvider, DatabaseProvider, DatabaseProviderRegistry,
        InMemoryDatabaseProviderRegistry, ProviderError, Result as RegistryResult, SIGTERM,
        StdinCommand, SupportedFeature,
    };
    use tempfile::TempDir;

    #[derive(Default)]
    struct QueryMockCompute {
        last_command: Mutex<Option<String>>,
        last_stdin: Mutex<Option<String>>,
        stdout: String,
        exit_code: i32,
        stderr: String,
    }

    #[async_trait]
    impl Compute for QueryMockCompute {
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
            _: LogsOptions,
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
            _: &InstanceId,
            port: u16,
        ) -> crate::ports::compute::Result<InstanceConnectionInfo> {
            Ok(InstanceConnectionInfo {
                host: "127.0.0.1".into(),
                port,
                env: vec![],
            })
        }
        async fn get_instance_data_mount_host_path(
            &self,
            _: &InstanceId,
            _: &str,
        ) -> crate::ports::compute::Result<Option<PathBuf>> {
            Ok(None)
        }
        async fn remove_instance(&self, _: &InstanceId) -> crate::ports::compute::Result<()> {
            Ok(())
        }
        async fn get_task_connection_info(
            &self,
            _: &InstanceId,
            port: u16,
        ) -> crate::ports::compute::Result<InstanceConnectionInfo> {
            Ok(InstanceConnectionInfo {
                host: "127.0.0.1".into(),
                port,
                env: vec![],
            })
        }
        async fn run_task(
            &self,
            _: &ComputeDefinition,
            _: &str,
            _: Option<&InstanceId>,
        ) -> crate::ports::compute::Result<ExecOutput> {
            Ok(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
        async fn capabilities(&self) -> crate::ports::compute::Result<ComputeCapabilities> {
            Ok(ComputeCapabilities {
                supports_stream_snapshot: false,
                supports_exec_as_root: true,
                db_live_during_snapshot: false,
            })
        }
        async fn exec(
            &self,
            _: &InstanceId,
            command: &str,
            _: Option<&str>,
        ) -> crate::ports::compute::Result<ExecOutput> {
            *self.last_command.lock().unwrap() = Some(command.to_string());
            Ok(ExecOutput {
                exit_code: self.exit_code,
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
            })
        }
        async fn exec_with_stdin(
            &self,
            id: &InstanceId,
            command: &str,
            stdin: &[u8],
            user: Option<&str>,
        ) -> crate::ports::compute::Result<ExecOutput> {
            *self.last_stdin.lock().unwrap() = Some(String::from_utf8_lossy(stdin).into_owned());
            self.exec(id, command, user).await
        }
    }

    /// `supports_roles` decides whether it can run a query as a role, as a real
    /// provider can or cannot.
    struct MockQueryProvider {
        supports_roles: bool,
    }

    impl DatabaseProvider for MockQueryProvider {
        fn name(&self) -> &str {
            "mock-query"
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("mock://localhost".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["latest".into()]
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

    impl ContainerProvider for MockQueryProvider {
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: "mock:latest".into(),
                env: vec![],
                ports: vec![PortMapping {
                    compute_port: 5432,
                    host_port: None,
                }],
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
        fn default_args(&self) -> Vec<crate::ports::database_provider::DatabaseProviderArg> {
            vec![]
        }
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
        fn query_in_instance_stdin_command(
            &self,
            sql: &str,
            database: Option<&str>,
        ) -> std::result::Result<StdinCommand, ProviderError> {
            let command = match database {
                Some(db) => format!("mock-exec-query[{db}]"),
                None => "mock-exec-query".to_string(),
            };
            Ok(StdinCommand {
                command,
                stdin: sql.to_string(),
            })
        }
        fn query_in_instance_stdin_command_as(
            &self,
            sql: &str,
            _: Option<&str>,
            login: &RoleLogin<'_>,
        ) -> std::result::Result<StdinCommand, ProviderError> {
            if !self.supports_roles {
                return Err(ProviderError::UnsupportedFormat(
                    "query_in_instance as a role".into(),
                ));
            }
            Ok(StdinCommand {
                command: format!("mock-exec-query-as[{}]", login.username),
                stdin: login.stdin_with(sql)?,
            })
        }
    }

    fn repo_with_config(provider: &str, container: &str) -> (TempDir, PathBuf) {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().to_path_buf();
        std::fs::create_dir_all(path.join(".gfs")).expect("create .gfs");
        let config = GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: provider.into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            runtime: Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "latest".into(),
                container_name: container.into(),
            }),
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        };
        config.save(&path).expect("save config");
        (temp, path)
    }

    #[tokio::test]
    async fn execute_query_runs_in_compute_not_host() {
        let (_temp, repo_path) = repo_with_config("mock-query", "pg-test-1");

        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        registry
            .register(Arc::new(MockQueryProvider {
                supports_roles: true,
            }))
            .unwrap();

        let compute = Arc::new(QueryMockCompute {
            stdout: " ?column? \n----------\n        1\n(1 row)\n".into(),
            stderr: "NOTICE: hello".into(),
            exit_code: 0,
            ..Default::default()
        });

        let uc = ExecuteQueryUseCase::new(compute.clone(), registry);
        let out = uc.run(&repo_path, "SELECT 1", None).await.unwrap();
        assert!(out.stdout.contains("(1 row)"));
        assert_eq!(out.stderr, "NOTICE: hello");

        let cmd = compute.last_command.lock().unwrap().clone().unwrap();
        assert_eq!(cmd, "mock-exec-query");
        assert_eq!(
            compute.last_stdin.lock().unwrap().clone().as_deref(),
            Some("SELECT 1"),
            "the caller's SQL travels on stdin, never in the command"
        );
    }

    const OWNER: RoleLogin<'static> = RoleLogin {
        username: "owner",
        password: "s3cret",
    };

    #[tokio::test]
    async fn run_as_runs_the_role_scoped_command_in_compute() {
        let (_temp, repo_path) = repo_with_config("mock-query", "pg-test-3");
        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        registry
            .register(Arc::new(MockQueryProvider {
                supports_roles: true,
            }))
            .unwrap();
        let compute = Arc::new(QueryMockCompute::default());

        let uc = ExecuteQueryUseCase::new(compute.clone(), registry);
        uc.run_as(&repo_path, "SELECT 1", None, &OWNER)
            .await
            .unwrap();

        let cmd = compute.last_command.lock().unwrap().clone().unwrap();
        assert_eq!(cmd, "mock-exec-query-as[owner]");
        let stdin = compute.last_stdin.lock().unwrap().clone().unwrap();
        assert_eq!(stdin, "s3cret\nSELECT 1", "password then SQL, on stdin");
    }

    #[tokio::test]
    async fn run_as_says_the_image_is_too_old_when_its_psql_cannot_be_restricted() {
        let (_temp, repo_path) = repo_with_config("mock-query", "pg-test-5");
        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        registry
            .register(Arc::new(MockQueryProvider {
                supports_roles: true,
            }))
            .unwrap();
        let compute = Arc::new(QueryMockCompute {
            exit_code: 1,
            stderr: "invalid command \\restrict\nTry \\? for help.".into(),
            ..Default::default()
        });

        let err = ExecuteQueryUseCase::new(compute, registry)
            .run_as(&repo_path, "SELECT 1", None, &OWNER)
            .await
            .unwrap_err();

        assert!(matches!(err, ExecuteQueryError::Unsupported(_)), "{err}");
        assert!(err.to_string().contains("nothing was run"), "{err}");
    }

    #[tokio::test]
    async fn run_as_refuses_and_runs_nothing_when_the_provider_cannot() {
        let (_temp, repo_path) = repo_with_config("mock-query", "pg-test-4");
        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        registry
            .register(Arc::new(MockQueryProvider {
                supports_roles: false,
            }))
            .unwrap();
        let compute = Arc::new(QueryMockCompute::default());

        let uc = ExecuteQueryUseCase::new(compute.clone(), registry);
        let err = uc
            .run_as(&repo_path, "SELECT 1", None, &OWNER)
            .await
            .unwrap_err();

        assert!(matches!(err, ExecuteQueryError::Unsupported(_)), "{err}");
        assert!(
            compute.last_command.lock().unwrap().is_none(),
            "nothing may run, in particular not as the administrative user"
        );
    }

    #[tokio::test]
    async fn execute_query_surfaces_stderr_on_failure() {
        let (_temp, repo_path) = repo_with_config("mock-query", "pg-test-2");

        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        registry
            .register(Arc::new(MockQueryProvider {
                supports_roles: true,
            }))
            .unwrap();

        let compute = Arc::new(QueryMockCompute {
            exit_code: 1,
            stderr: "syntax error at line 1".into(),
            ..Default::default()
        });

        let uc = ExecuteQueryUseCase::new(compute, registry);
        let err = uc.run(&repo_path, "BAD SQL", None).await.unwrap_err();
        match err {
            ExecuteQueryError::QueryFailed { message, .. } => {
                assert!(message.contains("syntax error"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }
}
