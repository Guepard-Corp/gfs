//! MySQL provider: compute definition, connection string, and related behaviour.

use std::path::PathBuf;
use std::sync::Arc;

use gfs_domain::ports::compute::{ComputeDefinition, EnvVar, PortMapping};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DataFormat, DatabaseProvider, DatabaseProviderArg,
    DatabaseProviderRegistry, ExportSpec, ImportSpec, ProviderError, Result, SIGTERM,
    SchemaExtractionSpec, SupportedFeature,
};

const NAME: &str = "mysql";

/// Default MySQL image (official image).
const DEFAULT_IMAGE: &str = "mysql:latest";

/// Path inside the container where MySQL stores data.
const CONTAINER_DATA_DIR: &str = "/var/lib/mysql";

const ENV_ROOT_PASSWORD: &str = "MYSQL_ROOT_PASSWORD";
const ENV_DATABASE: &str = "MYSQL_DATABASE";

const DEFAULT_ROOT_PASSWORD: &str = "mysql";
const DEFAULT_DB: &str = "mysql";

/// MySQL compute definition provider. Supplies the definition and
/// provider-specific behaviour (connection string, name, default port).
#[derive(Debug)]
pub struct MysqlProvider;

impl MysqlProvider {
    pub fn new() -> Self {
        Self
    }

    fn definition_impl() -> ComputeDefinition {
        ComputeDefinition {
            profile: Default::default(),
            resources: None,
            labels: Default::default(),
            image: DEFAULT_IMAGE.to_string(),
            env: vec![
                EnvVar {
                    name: ENV_ROOT_PASSWORD.to_string(),
                    default: Some(DEFAULT_ROOT_PASSWORD.to_string()),
                },
                EnvVar {
                    name: ENV_DATABASE.to_string(),
                    default: Some(DEFAULT_DB.to_string()),
                },
            ],
            ports: vec![PortMapping {
                compute_port: 3306,
                host_port: None,
            }],
            data_dir: PathBuf::from(CONTAINER_DATA_DIR),
            host_data_dir: None, // set by caller at provision time
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
        }
    }
}

impl Default for MysqlProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseProvider for MysqlProvider {
    fn name(&self) -> &str {
        NAME
    }

    /// Files the server rewrites on its own after a commit, found by committing,
    /// switching branches, and comparing each workspace with its snapshot with
    /// no user work done. User tables (`<database>/*.ibd`) and the data
    /// dictionary (`mysql.ibd`, which holds table definitions, users, grants,
    /// routines and views) are not here, so changes to them are still refused.
    /// The snapshot preparation flushes dirty pages first, which is what keeps
    /// those files equal to the commit when nobody wrote to them.
    fn engine_owned_paths(&self) -> &'static [&'static str] {
        &[
            // Doublewrite buffer: a scratch copy of pages on their way to their
            // tablespaces, only read during crash recovery. One pair per buffer
            // pool instance at the default 16 KiB page size; a server configured
            // with more instances has more files and is refused conservatively.
            "#ib_16384_0.dblwr",
            "#ib_16384_1.dblwr",
            // Redo log, rewritten at every checkpoint and at shutdown. A change
            // committed after the snapshot is also written to its table's .ibd,
            // by the flush before the comparison or by the shutdown, where it
            // is caught.
            "#innodb_redo/",
            // Temporary tablespaces, emptied or recreated at every start.
            "#innodb_temp/",
            "ibtmp1",
            // Undo tablespaces: old row versions kept for rollback and
            // consistent reads, purged in the background.
            "undo_001",
            "undo_002",
            // System tablespace: transaction-system header, rollback segments
            // and the change buffer, all rewritten by the server. The provider
            // starts the server with innodb_file_per_table, so user tables live
            // in their own .ibd files unless created with TABLESPACE
            // innodb_system, which this check does not see.
            "ibdata1",
            // List of cached page numbers dumped at shutdown to warm the buffer
            // pool on the next start; no data.
            "ib_buffer_pool",
            // Symlink to the server's socket, recreated by the official image's
            // entrypoint at every start; no data.
            "mysql.sock",
        ]
    }

    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        let user = "root";
        let password = params
            .get_env(ENV_ROOT_PASSWORD)
            .unwrap_or(DEFAULT_ROOT_PASSWORD);
        let db = params.get_env(ENV_DATABASE).unwrap_or(DEFAULT_DB);
        Ok(format!(
            "mysql://{}:{}@{}:{}/{}",
            user, password, params.host, params.port, db
        ))
    }

    fn supported_versions(&self) -> Vec<String> {
        vec!["8.0".into(), "8.1".into()]
    }

    fn supported_features(&self) -> Vec<SupportedFeature> {
        vec![
            SupportedFeature {
                id: "tls".into(),
                description: "TLS/SSL encryption for connections.".into(),
            },
            SupportedFeature {
                id: "schema".into(),
                description: "Schema and DDL management.".into(),
            },
            SupportedFeature {
                id: "masking".into(),
                description: "Data masking and redaction.".into(),
            },
            SupportedFeature {
                id: "backup".into(),
                description: "Backup and restore.".into(),
            },
            SupportedFeature {
                id: "import".into(),
                description: "Data import from external sources.".into(),
            },
        ]
    }

    // -----------------------------------------------------------------------
    // Import / Export
    // -----------------------------------------------------------------------

    fn supported_export_formats(&self) -> Vec<DataFormat> {
        vec![
            DataFormat {
                id: "sql".into(),
                description: "Plain-text SQL dump (mysqldump).".into(),
                file_extension: ".sql".into(),
            },
            DataFormat {
                id: "schema".into(),
                description: "Schema-only DDL dump (mysqldump --no-data).".into(),
                file_extension: ".sql".into(),
            },
        ]
    }

    fn supported_import_formats(&self) -> Vec<DataFormat> {
        vec![DataFormat {
            id: "sql".into(),
            description: "Plain-text SQL file (loaded via mysql client).".into(),
            file_extension: ".sql".into(),
        }]
    }

    // -----------------------------------------------------------------------
    // Query / Interactive Terminal
    // -----------------------------------------------------------------------

    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        let password = params
            .get_env(ENV_ROOT_PASSWORD)
            .unwrap_or(DEFAULT_ROOT_PASSWORD);
        let db = params.get_env(ENV_DATABASE).unwrap_or(DEFAULT_DB);

        // Build mysql command with connection parameters
        let mut cmd = std::process::Command::new("mysql");
        cmd.arg("-h").arg(&params.host);
        cmd.arg("-P").arg(params.port.to_string());
        cmd.arg("-u").arg("root");
        cmd.arg(format!("-p{}", password));
        cmd.arg(db);

        // If a query is provided, execute it with -e; otherwise open interactive terminal
        if let Some(q) = query {
            cmd.arg("-e").arg(q);
        }

        Ok(cmd)
    }

    // -----------------------------------------------------------------------
    // Schema Extraction
    // -----------------------------------------------------------------------

    fn schema_extraction_queries(&self) -> std::collections::HashMap<String, String> {
        let mut queries = std::collections::HashMap::new();

        // Version query - returns database version string
        queries.insert("version".to_string(), "SELECT version();".to_string());

        // Schemas query - returns JSON array of schemas
        queries.insert(
            "schemas".to_string(),
            "SELECT COALESCE(
                JSON_ARRAYAGG(
                    JSON_OBJECT(
                        'id', 0,
                        'name', SCHEMA_NAME,
                        'owner', ''
                    )
                ),
                JSON_ARRAY()
            ) as result
            FROM information_schema.SCHEMATA
            WHERE SCHEMA_NAME NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys')
            ORDER BY SCHEMA_NAME;"
                .to_string(),
        );

        // Tables query - returns JSON array of tables with metadata
        queries.insert(
            "tables".to_string(),
            "SELECT COALESCE(
                JSON_ARRAYAGG(
                    JSON_OBJECT(
                        'id', 0,
                        'schema', TABLE_SCHEMA,
                        'name', TABLE_NAME,
                        'rls_enabled', CAST('false' AS JSON),
                        'rls_forced', CAST('false' AS JSON),
                        'bytes', COALESCE(DATA_LENGTH + INDEX_LENGTH, 0),
                        'size', CONCAT(ROUND((DATA_LENGTH + INDEX_LENGTH) / 1024, 2), ' KB'),
                        'live_rows_estimate', COALESCE(TABLE_ROWS, 0),
                        'dead_rows_estimate', 0,
                        'comment', TABLE_COMMENT,
                        'primary_keys', JSON_ARRAY(),
                        'relationships', JSON_ARRAY()
                    )
                ),
                JSON_ARRAY()
            ) as result
            FROM information_schema.TABLES
            WHERE TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys')
                AND TABLE_TYPE = 'BASE TABLE'
            ORDER BY TABLE_SCHEMA, TABLE_NAME;"
                .to_string(),
        );

        // Columns query - returns JSON array of columns with full metadata
        queries.insert(
            "columns".to_string(),
            "SELECT COALESCE(
                JSON_ARRAYAGG(
                    JSON_OBJECT(
                        'id', CONCAT(TABLE_SCHEMA, '.', TABLE_NAME, '.', COLUMN_NAME),
                        'table_id', 0,
                        'schema', TABLE_SCHEMA,
                        'table', TABLE_NAME,
                        'name', COLUMN_NAME,
                        'ordinal_position', ORDINAL_POSITION,
                        'data_type', DATA_TYPE,
                        'format', DATA_TYPE,
                        'is_identity', IF(EXTRA LIKE '%auto_increment%', CAST('true' AS JSON), CAST('false' AS JSON)),
                        'identity_generation', NULL,
                        'is_generated', IF(EXTRA LIKE '%GENERATED%', CAST('true' AS JSON), CAST('false' AS JSON)),
                        'is_nullable', IF(IS_NULLABLE = 'YES', CAST('true' AS JSON), CAST('false' AS JSON)),
                        'is_updatable', CAST('true' AS JSON),
                        'is_unique', IF(COLUMN_KEY = 'PRI' OR COLUMN_KEY = 'UNI', CAST('true' AS JSON), CAST('false' AS JSON)),
                        'check', NULL,
                        'default_value', COLUMN_DEFAULT,
                        'enums', JSON_ARRAY(),
                        'comment', COLUMN_COMMENT
                    )
                ),
                JSON_ARRAY()
            ) as result
            FROM information_schema.COLUMNS
            WHERE TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys')
            ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION;"
                .to_string(),
        );

        queries
    }

    fn container(&self) -> Option<&dyn ContainerProvider> {
        Some(self)
    }
}

impl ContainerProvider for MysqlProvider {
    fn definition(&self) -> ComputeDefinition {
        let mut def = Self::definition_impl();
        def.args = self
            .default_args()
            .into_iter()
            .flat_map(|a| {
                if a.value.is_empty() {
                    vec![a.name]
                } else {
                    vec![a.name, a.value]
                }
            })
            .collect();
        def
    }

    fn default_port(&self) -> u16 {
        3306
    }

    fn default_args(&self) -> Vec<DatabaseProviderArg> {
        vec![
            DatabaseProviderArg {
                name: "--skip-name-resolve".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--max_connections=5".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--max_connect_errors=100".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--table_open_cache=4".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--thread_cache_size=1".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--max_allowed_packet=256K".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--net_buffer_length=8K".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_buffer_pool_size=4M".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_log_buffer_size=128K".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_flush_method=O_DIRECT".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_flush_log_at_trx_commit=2".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_file_per_table=1".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_read_io_threads=1".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--innodb_write_io_threads=1".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--performance_schema=0".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--thread_stack=192K".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--skip-log-bin".into(),
                value: String::new(),
            },
            DatabaseProviderArg {
                name: "--bind-address=0.0.0.0".into(),
                value: String::new(),
            },
        ]
    }

    /// `mysqld` takes server variables as `--name=value` flags; a later flag
    /// overrides an earlier one, so these (appended after the defaults) win
    /// over `default_args` (e.g. `max_connections=200`).
    fn render_param_overrides(
        &self,
        params: &std::collections::BTreeMap<String, String>,
    ) -> Vec<DatabaseProviderArg> {
        params
            .iter()
            .map(|(k, v)| DatabaseProviderArg {
                name: format!("--{k}={v}"),
                value: String::new(),
            })
            .collect()
    }

    fn default_signal(&self) -> u32 {
        SIGTERM
    }

    /// Writes everything InnoDB holds in memory into its files before the
    /// snapshot, so they match what the server holds afterwards: without it
    /// the server writes them after the commit and the next checkout reports
    /// the tables changed. Waits until no page is dirty and the last checkpoint
    /// has reached the end of the redo log: a checkpoint also saves AUTO_INCREMENT
    /// counters into the data dictionary (`mysql.ibd`), which dirties a page
    /// again. Flushes as hard as it can for at most 50 checks 0.1 s apart (about
    /// five seconds, more when the server is slow to answer them), then puts the
    /// two flushing targets back; writes are never blocked, and a writer that
    /// keeps dirtying pages is captured by the freeze that follows, which crash
    /// recovery replays from the redo log. Lowering the target lowers
    /// `innodb_max_dirty_pages_pct_lwm` with it, hence both are restored.
    fn prepare_for_snapshot(&self, _params: &ConnectionParams) -> Result<Vec<String>> {
        Ok(vec![r#"s() { MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -h 127.0.0.1 -u root -N -r -e "$1"; }
settled() { s "SHOW ENGINE INNODB STATUS" | awk '/^Log sequence number/ { lsn = $4 } /^Last checkpoint at/ { checkpoint = $4 } /^Modified db pages/ && $4 != 0 { dirty = 1 } END { exit !(lsn != "" && lsn == checkpoint && !dirty) }'; }
set -- $(s "SELECT @@GLOBAL.innodb_max_dirty_pages_pct, @@GLOBAL.innodb_max_dirty_pages_pct_lwm") && [ $# -eq 2 ] || exit 1
s "SET GLOBAL innodb_max_dirty_pages_pct = 0" || exit 1
i=0
until settled || [ $i -ge 50 ]; do sleep 0.1; i=$((i + 1)); done
s "SET GLOBAL innodb_max_dirty_pages_pct = $1, innodb_max_dirty_pages_pct_lwm = $2""#
            .to_string()])
    }

    fn data_dir_owner(&self) -> Option<&'static str> {
        // Official MySQL image runs `mysqld` as `mysql`.
        Some("mysql:mysql")
    }

    fn container_startup_probes(&self) -> &'static [&'static str] {
        &[
            "MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysqladmin ping -h 127.0.0.1 -u root --silent",
            "MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysql -h 127.0.0.1 -u root -e \"SELECT 1;\" >/dev/null",
        ]
    }

    fn export_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
    ) -> std::result::Result<ExportSpec, ProviderError> {
        let password = params
            .get_env(ENV_ROOT_PASSWORD)
            .unwrap_or(DEFAULT_ROOT_PASSWORD);
        let db = params.get_env(ENV_DATABASE).unwrap_or(DEFAULT_DB);

        match format {
            "sql" => Ok(ExportSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: self.definition().image,
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/data"),
                    host_data_dir: None, // set by orchestrator
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: format!(
                    "mysqldump -h {host} -P {port} -u root -p'{password}' {db} > /data/export.sql",
                    host = params.host,
                    port = params.port,
                    password = password,
                    db = db,
                ),
                output_filename: "export.sql".into(),
            }),
            "schema" => Ok(ExportSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: self.definition().image,
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/data"),
                    host_data_dir: None, // set by orchestrator
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: format!(
                    "mysqldump -h {host} -P {port} -u root -p'{password}' --no-data {db} > /data/schema.sql",
                    host = params.host,
                    port = params.port,
                    password = password,
                    db = db,
                ),
                output_filename: "schema.sql".into(),
            }),
            other => Err(ProviderError::UnsupportedFormat(other.to_string())),
        }
    }

    fn import_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<ImportSpec, ProviderError> {
        let password = params
            .get_env(ENV_ROOT_PASSWORD)
            .unwrap_or(DEFAULT_ROOT_PASSWORD);
        let db = params.get_env(ENV_DATABASE).unwrap_or(DEFAULT_DB);

        match format {
            "sql" => Ok(ImportSpec {
                definition: ComputeDefinition {
                    profile: Default::default(),
                    resources: None,
                    labels: Default::default(),
                    image: self.definition().image,
                    env: vec![],
                    ports: vec![],
                    data_dir: PathBuf::from("/data"),
                    host_data_dir: None, // set by orchestrator
                    user: None,
                    logs_dir: None,
                    conf_dir: None,
                    args: vec![],
                },
                command: format!(
                    "mysql -h {host} -P {port} -u root -p'{password}' {db} < /data/{file}",
                    host = params.host,
                    port = params.port,
                    password = password,
                    db = db,
                    file = input_filename,
                ),
                input_filename: input_filename.to_string(),
            }),
            other => Err(ProviderError::UnsupportedFormat(other.to_string())),
        }
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        const DELIM: &str = "GFS_SQL_EOF";
        let body = gfs_domain::utils::shell::sql_heredoc_body(DELIM, sql)?;
        let db = match database.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => gfs_domain::utils::shell::shell_single_quote(name),
            None => r#""${MYSQL_DATABASE:-mysql}""#.to_string(),
        };
        Ok(format!(
            r#"MYSQL_PWD="${{MYSQL_ROOT_PASSWORD:-mysql}}" mysql -h 127.0.0.1 -u root {db} -e "{body}""#
        ))
    }

    fn schema_extraction_spec(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        let password = params
            .get_env(ENV_ROOT_PASSWORD)
            .unwrap_or(DEFAULT_ROOT_PASSWORD);
        let db = params.get_env(ENV_DATABASE).unwrap_or(DEFAULT_DB);
        let queries = self.schema_extraction_queries();
        let schemas_q = queries
            .get("schemas")
            .ok_or_else(|| ProviderError::InvalidParams("missing schemas query".into()))?;
        let tables_q = queries
            .get("tables")
            .ok_or_else(|| ProviderError::InvalidParams("missing tables query".into()))?;
        let columns_q = queries
            .get("columns")
            .ok_or_else(|| ProviderError::InvalidParams("missing columns query".into()))?;

        let command = format!(
            r#"echo "GFS_SCHEMA_VERSION"
MYSQL_PWD="{password}" mysql -h {host} -P {port} -u root -N -e "SELECT version();"
echo "GFS_SCHEMA_SCHEMAS"
MYSQL_PWD="{password}" mysql -h {host} -P {port} -u root -D {db} -N -e "$(cat <<'SCHEMAS_EOF'
{schemas_query}
SCHEMAS_EOF
)"
echo "GFS_SCHEMA_TABLES"
MYSQL_PWD="{password}" mysql -h {host} -P {port} -u root -D {db} -N -e "$(cat <<'TABLES_EOF'
{tables_query}
TABLES_EOF
)"
echo "GFS_SCHEMA_COLUMNS"
MYSQL_PWD="{password}" mysql -h {host} -P {port} -u root -D {db} -N -e "$(cat <<'COLUMNS_EOF'
{columns_query}
COLUMNS_EOF
)"
echo "GFS_SCHEMA_DDL"
MYSQL_PWD="{password}" mysqldump -h {host} -P {port} -u root --no-data --skip-comments --skip-dump-date {db} || true"#,
            password = password,
            host = params.host,
            port = params.port,
            db = db,
            schemas_query = schemas_q,
            tables_query = tables_q,
            columns_query = columns_q,
        );

        Ok(Some(SchemaExtractionSpec {
            definition: ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: self.definition().image,
                env: vec![EnvVar {
                    name: "MYSQL_PWD".into(),
                    default: Some(password.to_string()),
                }],
                ports: vec![],
                data_dir: PathBuf::from("/tmp"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
            },
            command,
        }))
    }
}

/// Registers the MySQL provider in `registry` under the name `"mysql"`.
pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(MysqlProvider::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_string_uses_defaults() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "localhost".to_string(),
            port: 3306,
            env: vec![],
        };
        let s = provider.connection_string(&params).unwrap();
        assert_eq!(s, "mysql://root:mysql@localhost:3306/mysql");
    }

    #[test]
    fn connection_string_uses_env_overrides() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "db.example.com".to_string(),
            port: 13306,
            env: vec![
                ("MYSQL_ROOT_PASSWORD".to_string(), "secret".to_string()),
                ("MYSQL_DATABASE".to_string(), "mydb".to_string()),
            ],
        };
        let s = provider.connection_string(&params).unwrap();
        assert_eq!(s, "mysql://root:secret@db.example.com:13306/mydb");
    }

    #[test]
    fn name_and_default_port() {
        let provider = MysqlProvider::new();
        assert_eq!(provider.name(), "mysql");
        assert_eq!(provider.default_port(), 3306);
    }

    #[test]
    fn supported_versions_non_empty() {
        let provider = MysqlProvider::new();
        let versions = provider.supported_versions();
        assert!(!versions.is_empty());
        assert!(versions.contains(&"8.0".to_string()));
    }

    #[test]
    fn supported_features_contains_tls_and_schema() {
        let provider = MysqlProvider::new();
        let features = provider.supported_features();
        let ids: Vec<_> = features.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"tls"));
        assert!(ids.contains(&"schema"));
    }

    #[test]
    fn feature_description_returns_some_for_backup() {
        let provider = MysqlProvider::new();
        let desc = provider.feature_description("backup");
        assert!(desc.is_some());
        assert!(desc.unwrap().contains("Backup"));
    }

    #[test]
    fn default_signal_is_sigterm() {
        let provider = MysqlProvider::new();
        assert_eq!(provider.default_signal(), SIGTERM);
    }

    #[test]
    fn prepare_for_snapshot_waits_for_a_settled_engine_for_at_most_fifty_checks() {
        let commands = MysqlProvider::new()
            .prepare_for_snapshot(&ConnectionParams::default())
            .unwrap();
        assert_eq!(commands.len(), 1);
        let script = &commands[0];
        assert!(script.contains("SET GLOBAL innodb_max_dirty_pages_pct = 0"));
        assert!(script.contains("Modified db pages") && script.contains("Last checkpoint at"));
        assert!(script.contains("until settled || [ $i -ge 50 ]; do sleep 0.1;"));
        assert!(script.contains(
            "SET GLOBAL innodb_max_dirty_pages_pct = $1, innodb_max_dirty_pages_pct_lwm = $2"
        ));
    }

    /// The dirty check ignores InnoDB's own files, and nothing else: a user
    /// table, the data dictionary or a new file is still uncommitted work.
    #[test]
    fn only_innodb_files_are_ignored_by_the_dirty_check() {
        use gfs_domain::repo_utils::repo_layout::{collect_file_entries, workspace_changes};

        let workspace = tempfile::tempdir().unwrap();
        let files = [
            "#ib_16384_0.dblwr",
            "#ib_16384_1.dblwr",
            "#innodb_redo/#ib_redo9",
            "#innodb_temp/temp_1.ibt",
            "ibtmp1",
            "undo_001",
            "undo_002",
            "ibdata1",
            "ib_buffer_pool",
            "mysql.sock",
            "mysql.ibd",
            "shop/t.ibd",
            "auto.cnf",
        ];
        for file in files {
            let path = workspace.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "committed").unwrap();
        }
        let baseline = collect_file_entries(workspace.path(), "").unwrap();
        for file in files {
            std::fs::write(workspace.path().join(file), "rewritten after the commit").unwrap();
        }
        std::fs::write(workspace.path().join("shop/new.ibd"), "new table").unwrap();

        let changed = workspace_changes(
            workspace.path(),
            &baseline,
            MysqlProvider::new().engine_owned_paths(),
        )
        .unwrap();
        assert_eq!(
            changed,
            ["auto.cnf", "mysql.ibd", "shop/new.ibd", "shop/t.ibd"]
        );
    }

    #[test]
    fn default_args_non_empty_and_definition_includes_them() {
        let provider = MysqlProvider::new();
        let args = provider.default_args();
        assert!(!args.is_empty());
        assert_eq!(
            args.first().map(|a| a.name.as_str()),
            Some("--skip-name-resolve")
        );
        let def = provider.definition();
        assert_eq!(def.args.len(), args.len());
        assert_eq!(def.args.first(), Some(&"--skip-name-resolve".to_string()));
        assert_eq!(def.args.last(), Some(&"--bind-address=0.0.0.0".to_string()));
    }

    #[test]
    fn render_param_overrides_emits_double_dash_flags() {
        let provider = MysqlProvider::new();
        let mut params = std::collections::BTreeMap::new();
        params.insert("max_connections".to_string(), "200".to_string());
        let args = provider.render_param_overrides(&params);
        assert_eq!(args.len(), 1);
        assert_eq!(args[0].name, "--max_connections=200");
        assert!(args[0].value.is_empty());
    }

    #[test]
    fn definition_with_overrides_appends_flag_after_defaults() {
        let provider = MysqlProvider::new();
        let base_len = provider.definition().args.len();
        let mut params = std::collections::BTreeMap::new();
        params.insert("max_connections".to_string(), "200".to_string());
        let def = provider.definition_with_overrides(&params);
        // Default ships --max_connections=5; the override flag is appended last,
        // and mysqld honours the last occurrence.
        assert_eq!(def.args.len(), base_len + 1);
        assert_eq!(def.args.last(), Some(&"--max_connections=200".to_string()));
    }

    #[test]
    fn supported_export_formats_includes_sql() {
        let provider = MysqlProvider::new();
        let formats = provider.supported_export_formats();
        assert_eq!(formats.len(), 2);
        let ids: Vec<_> = formats.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"sql"));
        assert!(ids.contains(&"schema"));
    }

    #[test]
    fn supported_import_formats_includes_sql() {
        let provider = MysqlProvider::new();
        let formats = provider.supported_import_formats();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].id, "sql");
    }

    #[test]
    fn schema_extraction_spec_returns_some_with_delimiters() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.3".into(),
            port: 3306,
            env: vec![
                ("MYSQL_ROOT_PASSWORD".into(), "secret".into()),
                ("MYSQL_DATABASE".into(), "mydb".into()),
            ],
        };
        let spec = provider.schema_extraction_spec(&params).unwrap();
        let spec = spec.expect("mysql provider supports schema extraction");
        assert_eq!(spec.definition.image, "mysql:latest");
        assert!(spec.command.contains("GFS_SCHEMA_VERSION"));
        assert!(spec.command.contains("GFS_SCHEMA_SCHEMAS"));
        assert!(spec.command.contains("GFS_SCHEMA_TABLES"));
        assert!(spec.command.contains("GFS_SCHEMA_COLUMNS"));
        assert!(spec.command.contains("mysql"));
        assert!(spec.command.contains("-h 172.17.0.3"));
        assert!(spec.command.contains("-D mydb"));
    }

    #[test]
    fn export_spec_sql_produces_mysqldump_command() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.3".into(),
            port: 3306,
            env: vec![
                ("MYSQL_ROOT_PASSWORD".into(), "secret".into()),
                ("MYSQL_DATABASE".into(), "mydb".into()),
            ],
        };
        let spec = provider.export_spec(&params, "sql").unwrap();
        assert!(spec.command.contains("mysqldump"));
        assert!(spec.command.contains("-h 172.17.0.3"));
        assert!(spec.command.contains("-P 3306"));
        assert!(spec.command.contains("-p'secret'"));
        assert!(spec.command.contains("mydb"));
        assert_eq!(spec.output_filename, "export.sql");
    }

    #[test]
    fn import_spec_sql_produces_mysql_command() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.3".into(),
            port: 3306,
            env: vec![
                ("MYSQL_ROOT_PASSWORD".into(), "secret".into()),
                ("MYSQL_DATABASE".into(), "mydb".into()),
            ],
        };
        let spec = provider.import_spec(&params, "sql", "import.sql").unwrap();
        assert!(spec.command.contains("mysql"));
        assert!(!spec.command.contains("mysqldump"));
        assert!(spec.command.contains("< /data/import.sql"));
        assert_eq!(spec.input_filename, "import.sql");
    }

    #[test]
    fn export_spec_unsupported_format_returns_error() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.3".into(),
            port: 3306,
            env: vec![],
        };
        let result = provider.export_spec(&params, "custom");
        assert!(matches!(result, Err(ProviderError::UnsupportedFormat(_))));
    }

    #[test]
    fn export_spec_sidecar_uses_same_image_as_definition() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.3".into(),
            port: 3306,
            env: vec![],
        };
        let spec = provider.export_spec(&params, "sql").unwrap();
        assert_eq!(spec.definition.image, provider.definition().image);
    }
}
