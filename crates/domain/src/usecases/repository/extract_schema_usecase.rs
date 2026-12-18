//! Use case for extracting schema metadata from a running database instance.
//!
//! Orchestration:
//! 1. Load repo config to get the provider name and container name.
//! 2. Resolve the provider from the registry.
//! 3. Get schema extraction spec from the provider (runs in a container, no host tools required).
//! 4. Run the schema extraction task linked to the database container.
//! 5. Parse stdout output into DatasourceMetadata.
//! 6. Return SchemaOutput with populated metadata.

use std::path::Path;
use std::sync::Arc;

use crate::model::config::GfsConfig;
use crate::model::datasource::{
    Column, DatasourceMetadata, Index, MaterializedView, Schema, Table, View,
};
use crate::ports::compute::{Compute, ComputeError, InstanceId};
use crate::ports::database_provider::{
    ConnectionParams, DatabaseProvider, DatabaseProviderRegistry,
};
use crate::repo_utils::repo_layout;

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum ExtractSchemaError {
    #[error("repository not configured for compute: {0}")]
    NotConfigured(String),

    #[error("database provider not found: '{0}'")]
    ProviderNotFound(String),

    #[error("compute error: {0}")]
    Compute(#[from] ComputeError),

    #[error("schema extraction failed: {0}")]
    ExtractionFailed(String),

    /// The provider has no schema extraction: its commits carry no schema by design.
    #[error("{0}")]
    Unsupported(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("query execution failed: {0}")]
    QueryFailed(String),

    #[error("json parsing failed: {0}")]
    JsonParsing(String),
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Result of a successful schema extraction operation.
#[derive(Debug)]
pub struct SchemaOutput {
    /// Complete schema metadata including schemas, tables, columns, and relationships.
    pub metadata: DatasourceMetadata,
    /// Schema-only DDL dump captured from the extraction sidecar's stdout.
    ///
    /// Empty when the provider does not emit a `GFS_SCHEMA_DDL` section. Carried
    /// through stdout (not a mounted file) so it survives runtimes where the
    /// sidecar runs on a different host than the repository (e.g. Kubernetes).
    pub schema_sql: String,
}

// ---------------------------------------------------------------------------
// Delimiters for parsing schema extraction output (from sidecar stdout)
// ---------------------------------------------------------------------------

const DELIM_VERSION: &str = "GFS_SCHEMA_VERSION";
const DELIM_SCHEMAS: &str = "GFS_SCHEMA_SCHEMAS";
const DELIM_TABLES: &str = "GFS_SCHEMA_TABLES";
const DELIM_COLUMNS: &str = "GFS_SCHEMA_COLUMNS";
const DELIM_INDEXES: &str = "GFS_SCHEMA_INDEXES";
const DELIM_VIEWS: &str = "GFS_SCHEMA_VIEWS";
const DELIM_MATERIALIZED_VIEWS: &str = "GFS_SCHEMA_MATERIALIZED_VIEWS";
/// Optional trailing section carrying the schema-only DDL dump (raw SQL, not JSON).
const DELIM_DDL: &str = "GFS_SCHEMA_DDL";

// ---------------------------------------------------------------------------
// Use case
// ---------------------------------------------------------------------------

pub struct ExtractSchemaUseCase<R: DatabaseProviderRegistry> {
    compute: Arc<dyn Compute>,
    registry: Arc<R>,
}

impl<R: DatabaseProviderRegistry> ExtractSchemaUseCase<R> {
    pub fn new(compute: Arc<dyn Compute>, registry: Arc<R>) -> Self {
        Self { compute, registry }
    }

    /// Extract schema metadata from the database instance associated with the repo at `path`.
    ///
    /// Embedded providers (those exposing a `LocalEngine`) are queried in this
    /// process. Every other provider is queried inside its running container, so
    /// no client tools are required on the host either way.
    ///
    /// - `path`: GFS repository root.
    pub async fn run(&self, path: &Path) -> Result<SchemaOutput, ExtractSchemaError> {
        // 1. Load repo config.
        let config =
            GfsConfig::load(path).map_err(|e| ExtractSchemaError::Config(e.to_string()))?;

        let provider_name = config
            .environment
            .as_ref()
            .map(|e| e.database_provider.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExtractSchemaError::NotConfigured(
                    "no database provider configured (run gfs init --database-provider <name>)"
                        .into(),
                )
            })?
            .to_string();

        // 2. Resolve provider. This happens before any container lookup because
        //    an embedded provider legitimately has no container configured.
        let provider = self
            .registry
            .get(&provider_name)
            .ok_or_else(|| ExtractSchemaError::ProviderNotFound(provider_name.clone()))?;

        // 3. Produce the delimited extraction output, either in this process or
        //    inside the database container. Both arms yield the same format, so
        //    everything below the branch is shared.
        let (stdout, stderr) = match provider.local_engine() {
            Some(engine) => {
                let params = repo_layout::local_connection_params(path)
                    .map_err(|e| ExtractSchemaError::NotConfigured(e.to_string()))?;
                let stdout = engine
                    .extract_schema(&params)
                    .map_err(|e| ExtractSchemaError::ExtractionFailed(e.to_string()))?;
                (stdout, String::new())
            }
            None => {
                self.extract_via_container(&config, &*provider, &provider_name)
                    .await?
            }
        };

        // 4. Parse stdout into version, schemas, tables, columns, and DDL.
        let ParsedSchema {
            version,
            schemas,
            tables,
            columns,
            views,
            indexes,
            materialized_views,
            ddl,
        } = parse_schema_output(&stdout).map_err(|e| {
            // The extraction script exits 0 even when its queries fail, so their
            // error (e.g. the database not accepting connections) is only on stderr.
            match stderr.trim() {
                "" => ExtractSchemaError::ExtractionFailed(e),
                why => ExtractSchemaError::ExtractionFailed(format!("{e}: {why}")),
            }
        })?;

        // 5. Build metadata.
        let metadata = DatasourceMetadata {
            version,
            driver: provider_name,
            schemas,
            tables,
            columns,
            views,
            functions: None,
            indexes,
            triggers: None,
            materialized_views,
            types: None,
            foreign_tables: None,
            policies: None,
            table_privileges: None,
            column_privileges: None,
            config: None,
            publications: None,
            roles: None,
            extensions: None,
        };

        Ok(SchemaOutput {
            metadata,
            schema_sql: ddl,
        })
    }

    /// Extract the schema like [`Self::run`] and store it as a schema object in the
    /// repo, returning its hash: the value a commit records as its `schema_hash`.
    ///
    /// # Errors
    /// Every [`Self::run`] error, and [`ExtractSchemaError::ExtractionFailed`] when
    /// the schema object cannot be written.
    pub async fn run_and_store(&self, path: &Path) -> Result<String, ExtractSchemaError> {
        let schema = self.run(path).await?;
        repo_layout::write_schema_object(path, &schema.metadata, &schema.schema_sql).map_err(|e| {
            ExtractSchemaError::ExtractionFailed(format!("storing the schema object: {e}"))
        })
    }

    /// Run the provider's extraction command inside its running database
    /// container, returning the command's stdout and stderr.
    async fn extract_via_container(
        &self,
        config: &GfsConfig,
        provider: &dyn DatabaseProvider,
        provider_name: &str,
    ) -> Result<(String, String), ExtractSchemaError> {
        let container = provider
            .require_container()
            .map_err(|e| ExtractSchemaError::NotConfigured(e.to_string()))?;
        let container_name = config
            .runtime
            .as_ref()
            .map(|r| r.container_name.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExtractSchemaError::NotConfigured(
                    "no container configured (run gfs compute start)".into(),
                )
            })?
            .to_string();
        let instance_id = InstanceId(container_name);

        // Connection env (credentials, db name) from the running container. The
        // command runs *inside* that container via `exec`, so it reaches the
        // database on 127.0.0.1 rather than the container's network IP.
        let conn_info = self
            .compute
            .get_task_connection_info(&instance_id, container.default_port())
            .await?;

        let params = ConnectionParams {
            host: "127.0.0.1".to_string(),
            port: conn_info.port,
            env: conn_info.env,
        };

        let spec = container
            .schema_extraction_spec(&params)
            .map_err(|e| ExtractSchemaError::ExtractionFailed(e.to_string()))?
            .ok_or_else(|| {
                ExtractSchemaError::Unsupported(format!(
                    "provider '{provider_name}' does not support schema extraction"
                ))
            })?;

        // `exec` into the running database container rather than spawning a
        // throwaway sidecar: the DB image already ships the client tools the
        // command needs, so no separate container, image pull, or network
        // linking is required.
        let output = self.compute.exec(&instance_id, &spec.command, None).await?;

        if output.exit_code != 0 {
            return Err(ExtractSchemaError::QueryFailed(format!(
                "schema extraction task failed (exit {}): {}",
                output.exit_code, output.stderr
            )));
        }

        Ok((output.stdout, output.stderr))
    }
}

/// Parsed schema output from the extraction sidecar.
#[derive(Debug)]
struct ParsedSchema {
    version: String,
    schemas: Vec<Schema>,
    tables: Vec<Table>,
    columns: Vec<Column>,
    /// `None` when the provider emits no `GFS_SCHEMA_VIEWS` section, so a
    /// recorded schema can tell "no views" from "views not recorded".
    views: Option<Vec<View>>,
    /// `None` when the provider emits no `GFS_SCHEMA_INDEXES` section. A
    /// schema recorded with one also carries its primary and foreign keys.
    indexes: Option<Vec<Index>>,
    /// `None` when the provider emits no `GFS_SCHEMA_MATERIALIZED_VIEWS` section.
    materialized_views: Option<Vec<MaterializedView>>,
    /// Schema-only DDL dump. Empty when the sidecar emits no `GFS_SCHEMA_DDL`
    /// section.
    ddl: String,
}

/// Parse the stdout from the schema extraction sidecar.
/// Expected format: delimiter lines followed by content until the next delimiter.
fn parse_schema_output(stdout: &str) -> Result<ParsedSchema, String> {
    let mut parsed = ParsedSchema {
        version: String::new(),
        schemas: Vec::new(),
        tables: Vec::new(),
        columns: Vec::new(),
        views: None,
        indexes: None,
        materialized_views: None,
        ddl: String::new(),
    };

    let mut current_section: Option<&str> = None;
    let mut current_lines: Vec<&str> = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        let next_section = match trimmed {
            DELIM_VERSION => Some("version"),
            DELIM_SCHEMAS => Some("schemas"),
            DELIM_TABLES => Some("tables"),
            DELIM_COLUMNS => Some("columns"),
            DELIM_INDEXES => Some("indexes"),
            DELIM_VIEWS => Some("views"),
            DELIM_MATERIALIZED_VIEWS => Some("materialized_views"),
            DELIM_DDL => Some("ddl"),
            _ => None,
        };
        match next_section {
            Some(section) => {
                flush_section(current_section, &current_lines, &mut parsed)?;
                current_section = Some(section);
                current_lines.clear();
            }
            None => {
                if current_section.is_some() {
                    current_lines.push(line);
                }
            }
        }
    }
    flush_section(current_section, &current_lines, &mut parsed)?;

    if parsed.version.is_empty() {
        return Err("missing schema version in extraction output".to_string());
    }

    Ok(parsed)
}

fn flush_section(
    section: Option<&str>,
    lines: &[&str],
    parsed: &mut ParsedSchema,
) -> Result<(), String> {
    let Some(section) = section else {
        return Ok(());
    };
    // The DDL section is raw SQL: preserve interior blank lines and indentation,
    // trimming only the leading/trailing whitespace introduced by the delimiters.
    if section == "ddl" {
        parsed.ddl = lines.join("\n").trim().to_string();
        return Ok(());
    }
    let content = lines.join("\n").trim().to_string();
    if content.is_empty() {
        return Ok(());
    }
    match section {
        "version" => {
            parsed.version = content.lines().last().unwrap_or("").trim().to_string();
        }
        "schemas" => {
            let json_str = extract_json(&content)?;
            parsed.schemas = serde_json::from_str(&json_str)
                .map_err(|e| format!("failed to parse schemas: {e}"))?;
        }
        "tables" => {
            let json_str = extract_json(&content)?;
            parsed.tables = serde_json::from_str(&json_str)
                .map_err(|e| format!("failed to parse tables: {e}"))?;
        }
        "columns" => {
            let json_str = extract_json(&content)?;
            parsed.columns = serde_json::from_str(&json_str)
                .map_err(|e| format!("failed to parse columns: {e}"))?;
        }
        "indexes" => {
            let json_str = extract_json(&content)?;
            parsed.indexes = Some(
                serde_json::from_str(&json_str)
                    .map_err(|e| format!("failed to parse indexes: {e}"))?,
            );
        }
        "views" => {
            let json_str = extract_json(&content)?;
            parsed.views = Some(
                serde_json::from_str(&json_str)
                    .map_err(|e| format!("failed to parse views: {e}"))?,
            );
        }
        "materialized_views" => {
            let json_str = extract_json(&content)?;
            parsed.materialized_views = Some(
                serde_json::from_str(&json_str)
                    .map_err(|e| format!("failed to parse materialized views: {e}"))?,
            );
        }
        _ => {}
    }
    Ok(())
}

fn extract_json(content: &str) -> Result<String, String> {
    let json_str = content
        .lines()
        .skip_while(|line| !line.trim().starts_with('[') && !line.trim().starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    if json_str.is_empty() {
        return Err("no JSON found in section".to_string());
    }
    Ok(json_str)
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
    use tempfile::TempDir;

    use crate::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig};
    use crate::ports::compute::{
        Compute, ComputeDefinition, ExecOutput, InstanceId, InstanceState, InstanceStatus,
        PortMapping, StartOptions,
    };
    use crate::ports::database_provider::{
        ConnectionParams, ContainerProvider, DatabaseProvider, DatabaseProviderArg,
        DatabaseProviderRegistry, ProviderError, Result as RegistryResult, SIGTERM,
        SchemaExtractionSpec, SupportedFeature,
    };

    fn existing_repo_path() -> (TempDir, std::path::PathBuf) {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path().to_path_buf();
        std::fs::create_dir_all(path.join(".gfs")).expect("create .gfs");
        (temp, path)
    }

    fn write_config(
        path: &std::path::Path,
        env: Option<EnvironmentConfig>,
        runtime: Option<RuntimeConfig>,
    ) {
        let config = GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: env,
            runtime,
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        };
        config.save(path).expect("save config");
    }

    #[test]
    fn test_parse_schema_output_full() {
        let stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0 (Debian 16.0-1.pgdg120+1)
GFS_SCHEMA_SCHEMAS
[{"id":1,"name":"public","owner":"postgres"}]
GFS_SCHEMA_TABLES
[{"id":2,"schema":"public","name":"users","rls_enabled":false,"rls_forced":false,"bytes":0,"size":"0 bytes","live_rows_estimate":0,"dead_rows_estimate":0,"comment":null,"primary_keys":[],"relationships":[]}]
GFS_SCHEMA_COLUMNS
[{"id":"public.users.id","table_id":2,"schema":"public","table":"users","name":"id","ordinal_position":1,"data_type":"int4","format":"int4","is_identity":false,"identity_generation":null,"is_generated":false,"is_nullable":false,"is_updatable":true,"is_unique":false,"check":null,"default_value":null,"enums":[],"comment":null}]
GFS_SCHEMA_DDL
CREATE TABLE public.users (
    id integer NOT NULL
);"#;

        let parsed = parse_schema_output(stdout).unwrap();

        assert_eq!(parsed.version, "PostgreSQL 16.0 (Debian 16.0-1.pgdg120+1)");
        assert_eq!(parsed.schemas.len(), 1);
        assert_eq!(parsed.schemas[0].name, "public");
        assert_eq!(parsed.tables.len(), 1);
        assert_eq!(parsed.tables[0].name, "users");
        assert_eq!(parsed.columns.len(), 1);
        assert_eq!(parsed.columns[0].name, "id");
        assert_eq!(parsed.columns[0].table, "users");
        // The DDL section is captured verbatim, preserving interior newlines.
        assert_eq!(
            parsed.ddl,
            "CREATE TABLE public.users (\n    id integer NOT NULL\n);"
        );
    }

    #[test]
    fn a_views_section_is_recorded_and_its_absence_is_recorded_as_unknown() {
        let base =
            "GFS_SCHEMA_VERSION\nPostgreSQL 17\nGFS_SCHEMA_TABLES\n[]\nGFS_SCHEMA_COLUMNS\n[]\n";
        assert!(parse_schema_output(base).unwrap().views.is_none());

        let with_none = format!("{base}GFS_SCHEMA_VIEWS\n[]\n");
        assert_eq!(
            parse_schema_output(&with_none)
                .unwrap()
                .views
                .map(|v| v.len()),
            Some(0)
        );

        let with_one = format!(
            "{base}GFS_SCHEMA_VIEWS\n[{{\"id\":7,\"schema\":\"public\",\"name\":\"v_users\",\"is_updatable\":true,\"comment\":null}}]\n"
        );
        let views = parse_schema_output(&with_one)
            .unwrap()
            .views
            .expect("views");
        assert_eq!(views[0].name, "v_users");
    }

    #[test]
    fn a_materialized_views_section_is_recorded_and_its_absence_is_recorded_as_unknown() {
        let base =
            "GFS_SCHEMA_VERSION\nPostgreSQL 17\nGFS_SCHEMA_TABLES\n[]\nGFS_SCHEMA_COLUMNS\n[]\n";
        assert!(
            parse_schema_output(base)
                .unwrap()
                .materialized_views
                .is_none()
        );
        let with_one = format!(
            "{base}GFS_SCHEMA_MATERIALIZED_VIEWS\n[{{\"id\":8,\"schema\":\"public\",\"name\":\"order_totals\",\"is_populated\":true,\"comment\":null}}]\nGFS_SCHEMA_DDL\nCREATE MATERIALIZED VIEW x;\n"
        );
        let parsed = parse_schema_output(&with_one).unwrap();
        let views = parsed.materialized_views.expect("materialized views");
        assert_eq!(views[0].name, "order_totals");
        assert!(views[0].is_populated);
        assert!(parsed.ddl.contains("MATERIALIZED VIEW"));
    }

    #[test]
    fn an_indexes_section_is_recorded_and_its_absence_is_recorded_as_unknown() {
        let base =
            "GFS_SCHEMA_VERSION\nPostgreSQL 17\nGFS_SCHEMA_TABLES\n[]\nGFS_SCHEMA_COLUMNS\n[]\n";
        assert!(parse_schema_output(base).unwrap().indexes.is_none());
        let with_one = format!(
            "{base}GFS_SCHEMA_INDEXES\n[{{\"id\":9,\"table_id\":2,\"schema\":\"public\",\"name\":\"users_email_key\",\"is_unique\":true,\"is_primary\":false,\"index_definition\":\"CREATE UNIQUE INDEX users_email_key ON public.users USING btree (email)\",\"access_method\":\"btree\",\"comment\":null}}]\n"
        );
        let indexes = parse_schema_output(&with_one)
            .unwrap()
            .indexes
            .expect("indexes");
        assert_eq!(indexes[0].name.as_deref(), Some("users_email_key"));
        assert!(indexes[0].is_unique);
    }

    #[test]
    fn test_parse_schema_output_empty_sections() {
        // Empty tables and columns (just public schema)
        let stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0
GFS_SCHEMA_SCHEMAS
[{"id":1,"name":"public","owner":"postgres"}]
GFS_SCHEMA_TABLES
[]
GFS_SCHEMA_COLUMNS
[]"#;

        let parsed = parse_schema_output(stdout).unwrap();

        assert_eq!(parsed.version, "PostgreSQL 16.0");
        assert_eq!(parsed.schemas.len(), 1);
        assert!(parsed.tables.is_empty());
        assert!(parsed.columns.is_empty());
        // No DDL section emitted → empty DDL, not an error.
        assert!(parsed.ddl.is_empty());
    }

    #[test]
    fn test_parse_schema_output_missing_json() {
        // Schemas section has no JSON array
        let stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0
GFS_SCHEMA_SCHEMAS
some non-json garbage
GFS_SCHEMA_TABLES
[]"#;

        let result = parse_schema_output(stdout);
        let err = result.unwrap_err();
        assert!(
            err.contains("no JSON found") || err.contains("parse schemas"),
            "expected parse error, got: {err}"
        );
    }

    #[test]
    fn test_parse_schema_output_invalid_json() {
        // Schemas section has invalid JSON (not parseable)
        let stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0
GFS_SCHEMA_SCHEMAS
[invalid json here
GFS_SCHEMA_TABLES
[]"#;

        let result = parse_schema_output(stdout);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_schema_output_missing_version_fails() {
        let stdout = r#"GFS_SCHEMA_SCHEMAS
[]
GFS_SCHEMA_TABLES
[]
GFS_SCHEMA_COLUMNS
[]"#;

        let result = parse_schema_output(stdout);
        let err = result.unwrap_err();
        assert!(err.contains("missing schema version"));
    }

    // -----------------------------------------------------------------------
    // Mock Compute for ExtractSchemaUseCase
    // -----------------------------------------------------------------------

    #[derive(Default)]
    struct SchemaExtractMockCompute {
        run_task_stdout: String,
        run_task_exit_code: i32,
    }

    #[async_trait]
    impl Compute for SchemaExtractMockCompute {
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
            _: &InstanceId,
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
        ) -> crate::ports::compute::Result<ExecOutput> {
            Ok(ExecOutput {
                exit_code: self.run_task_exit_code,
                stdout: self.run_task_stdout.clone(),
                stderr: "task failed".into(),
            })
        }
        async fn exec(
            &self,
            _: &InstanceId,
            _: &str,
            _: Option<&str>,
        ) -> crate::ports::compute::Result<ExecOutput> {
            Ok(ExecOutput {
                exit_code: self.run_task_exit_code,
                stdout: self.run_task_stdout.clone(),
                stderr: "exec failed".into(),
            })
        }
    }

    // -----------------------------------------------------------------------
    // Mock provider with schema_extraction_spec
    // -----------------------------------------------------------------------

    struct MockSchemaProvider {
        schema_spec: Option<SchemaExtractionSpec>,
    }

    impl DatabaseProvider for MockSchemaProvider {
        fn name(&self) -> &str {
            "mock-schema"
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("mock://localhost:5432".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["latest".to_string()]
        }
        fn supported_features(&self) -> Vec<SupportedFeature> {
            vec![SupportedFeature {
                id: "schema".into(),
                description: "Schema support.".into(),
            }]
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

    impl ContainerProvider for MockSchemaProvider {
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
        fn default_args(&self) -> Vec<DatabaseProviderArg> {
            vec![]
        }
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
        fn schema_extraction_spec(
            &self,
            _params: &ConnectionParams,
        ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
            if let Some(ref spec) = self.schema_spec {
                Ok(Some(spec.clone()))
            } else {
                Ok(None)
            }
        }
    }

    struct MockSchemaRegistry {
        provider: Option<Arc<MockSchemaProvider>>,
    }

    impl DatabaseProviderRegistry for MockSchemaRegistry {
        fn register(&self, _: Arc<dyn DatabaseProvider>) -> RegistryResult<()> {
            Ok(())
        }
        fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
            if name == "mock-schema" {
                self.provider
                    .as_ref()
                    .map(|p| Arc::clone(p) as Arc<dyn DatabaseProvider>)
            } else {
                None
            }
        }
        fn list(&self) -> Vec<String> {
            if self.provider.is_some() {
                vec!["mock-schema".into()]
            } else {
                vec![]
            }
        }
        fn unregister(&self, _: &str) -> Option<Arc<dyn DatabaseProvider>> {
            None
        }
    }

    #[tokio::test]
    async fn test_extract_schema_not_configured() {
        let (_temp, path) = existing_repo_path();
        write_config(&path, None, None);

        let sample_stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0
GFS_SCHEMA_SCHEMAS
[{"id":1,"name":"public","owner":"postgres"}]
GFS_SCHEMA_TABLES
[]
GFS_SCHEMA_COLUMNS
[]"#;

        let compute = Arc::new(SchemaExtractMockCompute {
            run_task_stdout: sample_stdout.into(),
            run_task_exit_code: 0,
        });
        let provider = MockSchemaProvider {
            schema_spec: Some(SchemaExtractionSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: "postgres:latest".into(),
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/tmp"),
                    host_data_dir: None,
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: "echo test".into(),
            }),
        };
        let registry = Arc::new(MockSchemaRegistry {
            provider: Some(Arc::new(provider)),
        });

        let use_case = ExtractSchemaUseCase::new(compute, registry);
        let result = use_case.run(&path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("no container configured")
                || err.to_string().contains("no database provider configured")
                || err.to_string().contains("NotConfigured"),
            "expected NotConfigured, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_extract_schema_provider_not_found() {
        let (_temp, path) = existing_repo_path();
        write_config(
            &path,
            Some(EnvironmentConfig {
                database_provider: "unknown-provider".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "gfs-postgres-123".into(),
            }),
        );

        let compute = Arc::new(SchemaExtractMockCompute {
            run_task_stdout: String::new(),
            run_task_exit_code: 0,
        });
        let registry = Arc::new(MockSchemaRegistry { provider: None });

        let use_case = ExtractSchemaUseCase::new(compute, registry);
        let result = use_case.run(&path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("unknown-provider")
                || err.to_string().contains("ProviderNotFound")
        );
    }

    #[tokio::test]
    async fn test_extract_schema_provider_no_spec() {
        let (_temp, path) = existing_repo_path();
        write_config(
            &path,
            Some(EnvironmentConfig {
                database_provider: "mock-schema".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "gfs-postgres-123".into(),
            }),
        );

        let compute = Arc::new(SchemaExtractMockCompute {
            run_task_stdout: String::new(),
            run_task_exit_code: 0,
        });
        let provider = MockSchemaProvider {
            schema_spec: None, // provider does not support schema extraction
        };
        let registry = Arc::new(MockSchemaRegistry {
            provider: Some(Arc::new(provider)),
        });

        let use_case = ExtractSchemaUseCase::new(compute, registry);
        let result = use_case.run(&path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("does not support schema extraction"),
            "expected ExtractionFailed, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_extract_schema_success() {
        let (_temp, path) = existing_repo_path();
        write_config(
            &path,
            Some(EnvironmentConfig {
                database_provider: "mock-schema".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "gfs-postgres-123".into(),
            }),
        );

        let sample_stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0
GFS_SCHEMA_SCHEMAS
[{"id":1,"name":"public","owner":"postgres"}]
GFS_SCHEMA_TABLES
[{"id":2,"schema":"public","name":"users","rls_enabled":false,"rls_forced":false,"bytes":0,"size":"0 bytes","live_rows_estimate":0,"dead_rows_estimate":0,"comment":null,"primary_keys":[],"relationships":[]}]
GFS_SCHEMA_COLUMNS
[{"id":"public.users.id","table_id":2,"schema":"public","table":"users","name":"id","ordinal_position":1,"data_type":"int4","format":"int4","is_identity":false,"identity_generation":null,"is_generated":false,"is_nullable":false,"is_updatable":true,"is_unique":false,"check":null,"default_value":null,"enums":[],"comment":null}]
GFS_SCHEMA_DDL
CREATE TABLE public.users (
    id integer NOT NULL
);"#;

        let compute = Arc::new(SchemaExtractMockCompute {
            run_task_stdout: sample_stdout.into(),
            run_task_exit_code: 0,
        });
        let provider = MockSchemaProvider {
            schema_spec: Some(SchemaExtractionSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: "postgres:latest".into(),
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/tmp"),
                    host_data_dir: None,
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: "echo test".into(),
            }),
        };
        let registry = Arc::new(MockSchemaRegistry {
            provider: Some(Arc::new(provider)),
        });

        let use_case = ExtractSchemaUseCase::new(compute, registry);
        let result = use_case.run(&path).await;

        let output = result.expect("extract should succeed");
        assert_eq!(output.metadata.version, "PostgreSQL 16.0");
        assert_eq!(output.metadata.driver, "mock-schema");
        assert_eq!(output.metadata.schemas.len(), 1);
        assert_eq!(output.metadata.schemas[0].name, "public");
        assert_eq!(output.metadata.tables.len(), 1);
        assert_eq!(output.metadata.tables[0].name, "users");
        assert_eq!(output.metadata.columns.len(), 1);
        assert_eq!(output.metadata.columns[0].name, "id");
        assert_eq!(output.metadata.columns[0].table, "users");
        // Regression: the DDL must be captured from the sidecar STDOUT, not a
        // host file. On Kubernetes the sidecar pod and the repository live on
        // different nodes, so a mounted file is never readable by gfs — only
        // stdout crosses. A file-based capture would leave this empty.
        assert_eq!(
            output.schema_sql,
            "CREATE TABLE public.users (\n    id integer NOT NULL\n);"
        );
    }

    #[tokio::test]
    async fn test_extract_schema_succeeds_without_ddl_section() {
        // A provider (e.g. clickhouse) or a degraded dump (pg_dump failed but the
        // metadata queries succeeded, so the task still exited 0 thanks to
        // `|| true`) emits NO `GFS_SCHEMA_DDL` section. Extraction must still
        // succeed with full metadata and an empty DDL — the commit path then
        // stores a schema object whose hash powers `schema diff` regardless. If
        // this returned Err, the commit would record no schema (the original
        // bug).
        let (_temp, path) = existing_repo_path();
        write_config(
            &path,
            Some(EnvironmentConfig {
                database_provider: "mock-schema".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "gfs-postgres-123".into(),
            }),
        );

        let sample_stdout = r#"GFS_SCHEMA_VERSION
PostgreSQL 16.0
GFS_SCHEMA_SCHEMAS
[{"id":1,"name":"public","owner":"postgres"}]
GFS_SCHEMA_TABLES
[]
GFS_SCHEMA_COLUMNS
[]"#;

        let compute = Arc::new(SchemaExtractMockCompute {
            run_task_stdout: sample_stdout.into(),
            run_task_exit_code: 0,
        });
        let provider = MockSchemaProvider {
            schema_spec: Some(SchemaExtractionSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: "postgres:latest".into(),
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/tmp"),
                    host_data_dir: None,
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: "echo test".into(),
            }),
        };
        let registry = Arc::new(MockSchemaRegistry {
            provider: Some(Arc::new(provider)),
        });

        let output = ExtractSchemaUseCase::new(compute, registry)
            .run(&path)
            .await
            .expect("extraction must succeed even without a DDL section");
        assert_eq!(output.metadata.version, "PostgreSQL 16.0");
        assert_eq!(output.metadata.schemas.len(), 1);
        assert!(
            output.schema_sql.is_empty(),
            "missing DDL section yields empty DDL, not an error"
        );
    }

    #[tokio::test]
    async fn test_extract_schema_query_failed() {
        let (_temp, path) = existing_repo_path();
        write_config(
            &path,
            Some(EnvironmentConfig {
                database_provider: "mock-schema".into(),
                database_version: "17".into(),
                database_port: None,
                display_name: None,
            }),
            Some(RuntimeConfig {
                runtime_provider: "docker".into(),
                runtime_version: "24".into(),
                container_name: "gfs-postgres-123".into(),
            }),
        );

        let compute = Arc::new(SchemaExtractMockCompute {
            run_task_stdout: String::new(),
            run_task_exit_code: 1,
        });
        let provider = MockSchemaProvider {
            schema_spec: Some(SchemaExtractionSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: "postgres:latest".into(),
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/tmp"),
                    host_data_dir: None,
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: "echo test".into(),
            }),
        };
        let registry = Arc::new(MockSchemaRegistry {
            provider: Some(Arc::new(provider)),
        });

        let use_case = ExtractSchemaUseCase::new(compute, registry);
        let result = use_case.run(&path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("QueryFailed") || err.to_string().contains("exit"),
            "expected QueryFailed, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_extract_schema_config_error() {
        let temp = TempDir::new().expect("tempdir");
        let path = temp.path(); // No .gfs directory

        let compute = Arc::new(SchemaExtractMockCompute::default());
        let registry = Arc::new(MockSchemaRegistry { provider: None });

        let use_case = ExtractSchemaUseCase::new(compute, registry);
        let result = use_case.run(path).await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("Config") || err.to_string().contains("config"),
            "expected Config error, got: {err}"
        );
    }
}
