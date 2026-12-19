//! MySQL provider: compute definition, connection string, and related behaviour.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gfs_domain::ports::compute::{ComputeDefinition, ComputeResources, EnvVar, PortMapping};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DataFormat, DatabaseProvider, DatabaseProviderArg,
    DatabaseProviderRegistry, ExportSpec, FailedImport, ImportSpec, InInstanceExport,
    InInstanceImport, ProviderError, Result, RoleLogin, SIGTERM, SchemaExtractionSpec,
    StdinCommand, SupportedFeature,
};
use gfs_domain::utils::shell::shell_single_quote;

const NAME: &str = "mysql";

/// Default MySQL image (official image).
const DEFAULT_IMAGE: &str = "mysql:latest";

/// mysqldump writes extended INSERTs of up to 1 MB, and the server above runs
/// with max_allowed_packet=256K, so its own dumps could not be loaded back
/// (ERROR 1153 on any table of more than about 256 KB). Statements of at most
/// 64 KB always fit; a single row larger than the limit could not have been
/// inserted in the first place.
const DUMP_FITS_SERVER: &str = "--net-buffer-length=64K";

/// Path inside the container where MySQL stores data.
const CONTAINER_DATA_DIR: &str = "/var/lib/mysql";

const ENV_ROOT_PASSWORD: &str = "MYSQL_ROOT_PASSWORD";
const ENV_DATABASE: &str = "MYSQL_DATABASE";

const DEFAULT_ROOT_PASSWORD: &str = "mysql";
const DEFAULT_DB: &str = "mysql";

/// A client run inside the database's own container: the root password from
/// that container's environment, as `query_in_instance_command` takes it.
const IN_INSTANCE_CLIENT: &str = r#"MYSQL_PWD="${MYSQL_ROOT_PASSWORD:-mysql}""#;
const IN_INSTANCE_TARGET: &str = r#"-h 127.0.0.1 -u root "${MYSQL_DATABASE:-mysql}""#;

/// Flushes every dirty page and waits for a checkpoint at the end of the redo
/// log; see [`ContainerProvider::prepare_for_snapshot`]. `settled` prints that
/// log sequence number when the engine has settled.
const FLUSH_SCRIPT: &str = r#"s() { MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -h 127.0.0.1 -u root -N -r -e "$1"; }
settled() { s "SHOW ENGINE INNODB STATUS" | awk '/^Log sequence number/ { lsn = $4 } /^Last checkpoint at/ { checkpoint = $4 } /^Modified db pages/ && $4 != 0 { dirty = 1 } END { if (lsn != "" && lsn == checkpoint && !dirty) print lsn; else exit 1 }'; }
set -- $(s "SELECT @@GLOBAL.innodb_max_dirty_pages_pct, @@GLOBAL.innodb_max_dirty_pages_pct_lwm") && [ $# -eq 2 ] || exit 1
s "SET GLOBAL innodb_max_dirty_pages_pct = 0" || exit 1
i=0
until settled >/dev/null || [ $i -ge 50 ]; do sleep 0.1; i=$((i + 1)); done
s "SET GLOBAL innodb_max_dirty_pages_pct = $1, innodb_max_dirty_pages_pct_lwm = $2" || exit 1"#;

/// File next to `mysql.ibd` holding `lsn <n>` and `catalog <sha256>`: a digest
/// of everything the data dictionary and the `mysql` schema hold for the user,
/// taken once every page up to log sequence number `n` was on disk.
///
/// Every start of the server rewrites rows of `mysql.ibd` (character sets,
/// collations, tablespace files, privilege tables) without changing what they
/// say, so after a start the file never matches its commit. Comparing this
/// digest instead tells a start from a change. It only describes the file while
/// no page of the file is newer than `n`: a later start, or a change made after
/// the digest, writes newer pages, and the file is then compared as it is.
const CATALOG_FILE: &str = "gfs-catalog";

/// Writes [`CATALOG_FILE`] after [`FLUSH_SCRIPT`]. It never fails the caller:
/// when the engine has not settled, a transaction holds uncommitted changes, or
/// a query fails, it writes `unsettled`, which matches nothing.
///
/// Left out of the digest, because the server rewrites them with no user
/// action and they hold no object a user defines: the persistent statistics
/// (`innodb_table_stats`, `innodb_index_stats`, recomputed in the background
/// after writes), `gtid_executed` (one entry per transaction when GTIDs are on)
/// and the `general_log` and `slow_log` tables. The last two are not even
/// opened: opening a CSV table rewrites its `.CSM` file, which the dirty check
/// would then report. Rows written to user tables are in their own `.ibd`
/// files, which are compared byte for byte.
///
/// The `AUTO_INCREMENT=` clause of `SHOW CREATE TABLE` is dropped too: it shows
/// the counter in memory, which a multi-row insert or a rolled-back one moves
/// past what InnoDB persists, so a restart or a restored snapshot reports a
/// lower value with no user action. An `ALTER TABLE ... AUTO_INCREMENT` still
/// rewrites the table's `.ibd` (its serialized definition), where it is caught.
const CATALOG_SCRIPT: &str = r#"q() { MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -h 127.0.0.1 -u root -N -B -r --init-command="SET SESSION information_schema_stats_expiry = 0" "$@"; }
catalog() {
  q -e "SELECT * FROM information_schema.SCHEMATA ORDER BY SCHEMA_NAME" &&
  q -e "SELECT CONCAT('SHOW CREATE TABLE \`', REPLACE(TABLE_SCHEMA, '\`', '\`\`'), '\`.\`', REPLACE(TABLE_NAME, '\`', '\`\`'), '\`;') FROM information_schema.TABLES WHERE TABLE_TYPE = 'BASE TABLE' AND TABLE_SCHEMA NOT IN ('information_schema', 'performance_schema') AND NOT (TABLE_SCHEMA = 'mysql' AND TABLE_NAME IN ('general_log', 'slow_log')) ORDER BY TABLE_SCHEMA, TABLE_NAME" > "$work/sql" &&
  q < "$work/sql" > "$work/tables" &&
  sed 's/ AUTO_INCREMENT=[0-9]*//' "$work/tables" &&
  q -e "SELECT CONCAT('SELECT * FROM \`mysql\`.\`', TABLE_NAME, '\`;') FROM information_schema.TABLES WHERE TABLE_SCHEMA = 'mysql' AND TABLE_TYPE = 'BASE TABLE' AND TABLE_NAME NOT IN ('innodb_table_stats', 'innodb_index_stats', 'gtid_executed', 'general_log', 'slow_log') ORDER BY TABLE_NAME" > "$work/sql" &&
  q < "$work/sql" &&
  q -e "SELECT * FROM information_schema.VIEWS ORDER BY TABLE_SCHEMA, TABLE_NAME" &&
  q -e "SELECT * FROM information_schema.ROUTINES ORDER BY ROUTINE_SCHEMA, ROUTINE_NAME, ROUTINE_TYPE" &&
  q -e "SELECT * FROM information_schema.PARAMETERS ORDER BY SPECIFIC_SCHEMA, SPECIFIC_NAME, ROUTINE_TYPE, ORDINAL_POSITION" &&
  q -e "SELECT * FROM information_schema.TRIGGERS ORDER BY TRIGGER_SCHEMA, TRIGGER_NAME" &&
  q -e "SELECT * FROM information_schema.EVENTS ORDER BY EVENT_SCHEMA, EVENT_NAME" &&
  q -e "SELECT * FROM information_schema.COLUMN_STATISTICS ORDER BY SCHEMA_NAME, TABLE_NAME, COLUMN_NAME" &&
  q -e "SELECT * FROM information_schema.RESOURCE_GROUPS ORDER BY RESOURCE_GROUP_NAME" &&
  q -e "SELECT * FROM information_schema.ST_SPATIAL_REFERENCE_SYSTEMS ORDER BY SRS_ID"
}
dir=$(q -e "SELECT @@GLOBAL.datadir") && [ -n "$dir" ] || exit 0
record=unsettled
rm -f /tmp/gfs-catalog.sql /tmp/gfs-catalog.tables /tmp/gfs-catalog.out
trap 'rm -rf "$work"' EXIT
work=$(mktemp -d) && lsn=$(settled) &&
[ "$(q -e "SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_rows_modified > 0")" = 0 ] &&
catalog > "$work/out" &&
record="lsn $lsn
catalog $(sha256sum < "$work/out" | cut -d ' ' -f 1)"
printf '%s\n' "$record" > "$dir/gfs-catalog" && chown --reference="$dir/mysql.ibd" "$dir/gfs-catalog"
exit 0"#;

/// The catalog digest recorded next to `ibd`, if no page of `ibd` is newer
/// than it; see [`CATALOG_FILE`].
fn catalog_digest(ibd: &Path) -> Option<String> {
    let record = std::fs::read_to_string(ibd.with_file_name(CATALOG_FILE)).ok()?;
    let mut lines = record.lines();
    let lsn: u64 = lines.next()?.strip_prefix("lsn ")?.parse().ok()?;
    let digest = lines.next()?.strip_prefix("catalog ")?;
    let is_sha256 = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
    (is_sha256 && newest_page_lsn(ibd)? <= lsn).then(|| digest.to_string())
}

/// The highest log sequence number stamped on any page of an InnoDB
/// tablespace: the last change that reached the file.
fn newest_page_lsn(ibd: &Path) -> Option<u64> {
    use std::io::Read;
    let mut file = std::fs::File::open(ibd).ok()?;
    // Page 0 holds the tablespace flags; bits 6-9 give the page size, 0 being
    // the 16 KiB default.
    let mut header = [0u8; 58];
    file.read_exact(&mut header).ok()?;
    let page_size_shift = (u32::from_be_bytes(header[54..58].try_into().ok()?) >> 6) & 0xF;
    let page_size = if page_size_shift == 0 {
        16384
    } else {
        512 << page_size_shift
    };
    let mut file = std::fs::File::open(ibd).ok()?;
    // A partial page is a file being written, not one to vouch for.
    let pages = file.metadata().ok()?.len() / page_size as u64;
    if pages * page_size as u64 != file.metadata().ok()?.len() {
        return None;
    }
    let mut page = vec![0u8; page_size];
    let mut newest = 0;
    for _ in 0..pages {
        file.read_exact(&mut page).ok()?;
        newest = newest.max(u64::from_be_bytes(page[16..24].try_into().ok()?));
    }
    Some(newest)
}

/// MySQL compute definition provider. Supplies the definition and
/// provider-specific behaviour (connection string, name, default port).
#[derive(Debug)]
pub struct MysqlProvider;

impl MysqlProvider {
    pub fn new() -> Self {
        Self
    }

    fn tool_sidecar(&self, params: &ConnectionParams, data_dir: &str) -> ComputeDefinition {
        let password = params
            .get_env(ENV_ROOT_PASSWORD)
            .unwrap_or(DEFAULT_ROOT_PASSWORD);
        ComputeDefinition {
            profile: Default::default(),
            resources: None,
            labels: Default::default(),
            image: self.definition().image,
            env: vec![EnvVar {
                name: "MYSQL_PWD".into(),
                default: Some(password.to_string()),
            }],
            ports: vec![],
            data_dir: PathBuf::from(data_dir),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
        }
    }

    fn sidecar_target(params: &ConnectionParams) -> String {
        let db = params.get_env(ENV_DATABASE).unwrap_or(DEFAULT_DB);
        format!(
            "-h {} -P {} -u root {}",
            shell_single_quote(&params.host),
            params.port,
            shell_single_quote(db)
        )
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
    /// routines and views) are not here, so changes to them are still refused;
    /// `mysql.ibd` goes through `holds_same_data` instead. The snapshot preparation flushes dirty pages first, which is what keeps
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
            // Written by the snapshot preparation, not by the server; read by
            // `holds_same_data`.
            CATALOG_FILE,
        ]
    }

    /// `mysql.ibd` holds the same data when the catalog recorded with the
    /// commit and the one recorded in the workspace are equal and both still
    /// describe their file; see [`CATALOG_FILE`].
    fn holds_same_data(&self, relative_path: &str, committed: &Path, current: &Path) -> bool {
        relative_path == "mysql.ibd"
            && matches!(
                (catalog_digest(committed), catalog_digest(current)),
                (Some(a), Some(b)) if a == b
            )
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

        // A script on stdin runs in batch mode and stops at the first failing
        // statement, so `query` needs no flag of its own, beyond the output
        // format below.
        let mut cmd = std::process::Command::new("mysql");
        cmd.env("MYSQL_PWD", password);
        cmd.arg("-h").arg(&params.host);
        cmd.arg("-P").arg(params.port.to_string());
        cmd.arg("-u").arg("root");
        cmd.args(table_output_flag(query, std::io::stdout().is_terminal()));
        cmd.arg(db);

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

/// `mysql -e` printed a table on a terminal and tab-separated rows when piped.
/// A script on stdin always runs in batch mode, which is tab-separated, so ask
/// for the table wherever `-e` gave one.
fn table_output_flag(query: Option<&str>, stdout_is_terminal: bool) -> Option<&'static str> {
    (query.is_some() && stdout_is_terminal).then_some("-t")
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

    // No --max_connections here: the engine default (151) applies, and a
    // database that needs another ceiling sets it through `[compute.params]`.
    fn default_args(&self) -> Vec<DatabaseProviderArg> {
        vec![
            DatabaseProviderArg {
                name: "--skip-name-resolve".into(),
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

    /// One connection per 64 MiB of the class. Measured on a 1 GiB cap with
    /// concurrent GROUP BYs: 150 sessions OOM-killed mysqld (which then stays
    /// down), 32 left it holding 883 MiB it never returns, 16 held 494 MiB.
    /// The floor keeps a 10-connection pool usable on any declaration.
    fn params_for_resources(
        &self,
        resources: &ComputeResources,
    ) -> std::collections::BTreeMap<String, String> {
        let max_connections = (resources.memory_mb / 64).max(10);
        [("max_connections".to_string(), max_connections.to_string())].into()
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
    ///
    /// Then it records the catalog next to `mysql.ibd`; see [`CATALOG_FILE`].
    /// The checkout runs this before it compares a workspace and before it
    /// stops the server, so the workspace a checkout leaves carries a catalog
    /// that describes it.
    fn prepare_for_snapshot(&self, _params: &ConnectionParams) -> Result<Vec<String>> {
        Ok(vec![format!("{FLUSH_SCRIPT}\n{CATALOG_SCRIPT}")])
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
        let target = Self::sidecar_target(params);

        match format {
            "sql" => Ok(ExportSpec {
                definition: self.tool_sidecar(params, "/data"),
                command: format!("mysqldump {DUMP_FITS_SERVER} {target} > /data/export.sql"),
                output_filename: "export.sql".into(),
            }),
            "schema" => Ok(ExportSpec {
                definition: self.tool_sidecar(params, "/data"),
                command: format!("mysqldump --no-data {target} > /data/schema.sql"),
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
        let target = Self::sidecar_target(params);

        match format {
            "sql" => Ok(ImportSpec {
                definition: self.tool_sidecar(params, "/data"),
                command: format!(
                    "mysql --binary-mode {target} < {}",
                    shell_single_quote(&format!("/data/{input_filename}"))
                ),
                input_filename: input_filename.to_string(),
                on_failure: FailedImport::KeepsWhatWasLoaded,
            }),
            other => Err(ProviderError::UnsupportedFormat(other.to_string())),
        }
    }

    fn import_in_instance(
        &self,
        format: &str,
        _input_filename: &str,
    ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
        // The same client and semantics as the sidecar, the file on stdin.
        match format {
            "sql" => Ok(Some(InInstanceImport {
                command: format!("{IN_INSTANCE_CLIENT} mysql --binary-mode {IN_INSTANCE_TARGET}"),
                on_failure: FailedImport::KeepsWhatWasLoaded,
            })),
            other => Err(ProviderError::UnsupportedFormat(other.to_string())),
        }
    }

    fn export_in_instance(
        &self,
        format: &str,
    ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
        let (flags, filename) = match format {
            "sql" => (format!(" {DUMP_FITS_SERVER}"), "export.sql"),
            "schema" => (" --no-data".to_string(), "schema.sql"),
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };
        Ok(Some(InInstanceExport {
            command: format!("{IN_INSTANCE_CLIENT} mysqldump{flags} {IN_INSTANCE_TARGET}"),
            output_filename: filename.to_string(),
        }))
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let (body, db) = query_body_and_database(sql, database)?;
        Ok(format!(
            r#"MYSQL_PWD="${{MYSQL_ROOT_PASSWORD:-mysql}}" mysql -h 127.0.0.1 -u root {db} -e "{body}""#
        ))
    }

    fn query_in_instance_stdin_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        if sql.trim().is_empty() {
            return Err(ProviderError::InvalidParams("empty SQL".into()));
        }
        let db = match database.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => shell_single_quote(name),
            None => r#""${MYSQL_DATABASE:-mysql}""#.to_string(),
        };
        Ok(StdinCommand {
            command: format!(
                r#"MYSQL_PWD="${{MYSQL_ROOT_PASSWORD:-mysql}}" mysql -h 127.0.0.1 -u root --database={db}"#
            ),
            stdin: sql.to_string(),
        })
    }

    /// The administrative command with the account's own login in place of
    /// root's, on stdin: the first line is the password, read into
    /// `MYSQL_PWD` as root's is set, and the client reads the SQL from the
    /// rest. Neither is ever an argument of the exec.
    fn query_in_instance_stdin_command_as(
        &self,
        sql: &str,
        database: Option<&str>,
        login: &RoleLogin<'_>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let username = login.shell_quoted_username()?;
        let stdin = login.stdin_with(sql)?;
        let db = instance_database_argument(database);
        Ok(StdinCommand {
            command: format!(
                r#"IFS= read -r MYSQL_PWD && export MYSQL_PWD && mysql --binary-mode --local-infile=0 -h 127.0.0.1 -u {username} --database={db}"#
            ),
            stdin,
        })
    }

    fn schema_extraction_spec(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        let target = Self::sidecar_target(params);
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

        // `set -e`: a query that fails ends the script with the server's error
        // and a non-zero exit, instead of an empty section that reads as a
        // database with no tables. The DDL dump stays best effort (`|| true`).
        let command = format!(
            r#"set -e
export MYSQL_PWD="${{MYSQL_ROOT_PASSWORD:-$MYSQL_PWD}}"
echo "GFS_SCHEMA_VERSION"
mysql -N -e "SELECT version();" {target}
echo "GFS_SCHEMA_SCHEMAS"
mysql {target} -N -e "$(cat <<'SCHEMAS_EOF'
{schemas_query}
SCHEMAS_EOF
)"
echo "GFS_SCHEMA_TABLES"
mysql {target} -N -e "$(cat <<'TABLES_EOF'
{tables_query}
TABLES_EOF
)"
echo "GFS_SCHEMA_COLUMNS"
mysql {target} -N -e "$(cat <<'COLUMNS_EOF'
{columns_query}
COLUMNS_EOF
)"
echo "GFS_SCHEMA_DDL"
mysqldump --no-data --skip-comments --skip-dump-date {target} || true"#,
            schemas_query = schemas_q,
            tables_query = tables_q,
            columns_query = columns_q,
        );

        Ok(Some(SchemaExtractionSpec {
            definition: self.tool_sidecar(params, "/tmp"),
            command,
        }))
    }
}

/// Registers the MySQL provider in `registry` under the name `"mysql"`.
pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(MysqlProvider::new()))
}

/// The query body and database argument of the administrative in-instance
/// query command.
fn query_body_and_database(
    sql: &str,
    database: Option<&str>,
) -> std::result::Result<(String, String), ProviderError> {
    const DELIM: &str = "GFS_SQL_EOF";
    let body = gfs_domain::utils::shell::sql_heredoc_body(DELIM, sql)?;
    Ok((body, instance_database_argument(database)))
}

/// The database argument of the in-instance query commands: `database` when
/// given, else the container's `MYSQL_DATABASE`.
fn instance_database_argument(database: Option<&str>) -> String {
    match database.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => shell_single_quote(name),
        None => r#""${MYSQL_DATABASE:-mysql}""#.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inside the database's container: loopback, the file on stdin and the
    /// dump on stdout.
    #[test]
    fn in_instance_commands_use_loopback_and_the_standard_streams() {
        let p = MysqlProvider::new();
        let import = p.import_in_instance("sql", "seed.sql").unwrap().unwrap();
        assert!(
            import
                .command
                .contains("mysql --binary-mode -h 127.0.0.1 -u root"),
            "{}",
            import.command
        );
        assert!(!import.command.contains("/data/"), "{}", import.command);
        let sql = p.export_in_instance("sql").unwrap().unwrap();
        assert!(
            sql.command
                .contains("mysqldump --net-buffer-length=64K -h 127.0.0.1"),
            "{}",
            sql.command
        );
        assert!(!sql.command.contains('>'), "writes stdout: {}", sql.command);
        assert_eq!(sql.output_filename, "export.sql");
        let schema = p.export_in_instance("schema").unwrap().unwrap();
        assert!(
            schema.command.contains("mysqldump --no-data"),
            "{}",
            schema.command
        );
        assert_eq!(schema.output_filename, "schema.sql");
        assert!(p.import_in_instance("csv", "x.csv").is_err());
    }

    const OWNER: RoleLogin<'static> = RoleLogin {
        username: "owner",
        password: "s3cret",
    };

    #[test]
    fn standalone_query_runs_as_the_administrative_user() {
        let command = MysqlProvider::new()
            .query_in_instance_command("select 1", None)
            .expect("command");
        for mark in [r#"MYSQL_PWD="${MYSQL_ROOT_PASSWORD:-mysql}""#, "-u root"] {
            assert!(command.contains(mark), "missing {mark}: {command}");
        }
    }

    #[test]
    fn query_as_a_role_logs_in_with_that_roles_own_login_read_from_stdin() {
        let command = MysqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", None, &OWNER)
            .expect("command");
        assert!(
            command.command.starts_with(
                "IFS= read -r MYSQL_PWD && export MYSQL_PWD && mysql --binary-mode --local-infile=0 -h 127.0.0.1 -u 'owner' --database="
            ),
            "{command:?}"
        );
        assert_eq!(command.stdin, "s3cret\nselect 1");
        for leaked in ["s3cret", "select 1"] {
            assert!(
                !command.command.contains(leaked),
                "{leaked} is in the exec arguments: {command:?}"
            );
        }
        for admin in ["MYSQL_ROOT_PASSWORD", "-u root"] {
            assert!(
                !command.command.contains(admin),
                "never the admin ({admin}): {command:?}"
            );
        }
    }

    #[test]
    fn query_as_a_role_quotes_the_login_and_targets_the_given_database() {
        let login = RoleLogin {
            username: "o'wner",
            password: "pa'ss",
        };
        let command = MysqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", Some("app"), &login)
            .expect("command");
        assert!(command.command.contains(r#"'o'\''wner'"#), "{command:?}");
        assert!(
            command.command.ends_with(" --database='app'"),
            "{command:?}"
        );
        assert_eq!(command.stdin, "pa'ss\nselect 1");
    }

    #[test]
    fn query_as_a_role_keeps_client_commands_off_whatever_the_database_is_called() {
        let command = MysqlProvider::new()
            .query_in_instance_stdin_command_as("\\! id", Some("--skip-binary-mode"), &OWNER)
            .expect("command")
            .command;
        assert!(
            command.contains("mysql --binary-mode --local-infile=0 "),
            "{command}"
        );
        assert!(
            command.ends_with(" --database='--skip-binary-mode'"),
            "{command}"
        );
    }

    #[test]
    fn query_as_a_role_refuses_an_empty_role() {
        let login = RoleLogin {
            username: " ",
            password: "x",
        };
        let error = MysqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", None, &login)
            .expect_err("an empty role is refused");
        assert!(matches!(error, ProviderError::InvalidParams(_)), "{error}");
    }

    #[test]
    fn a_query_is_passed_on_stdin_never_in_the_command() {
        let provider = MysqlProvider::new();
        let sql = "SELECT 'secret-value' AS probe;";
        let command = provider
            .query_in_instance_stdin_command(sql, Some("catalog"))
            .expect("stdin command");
        assert_eq!(command.stdin, sql);
        assert!(
            command
                .command
                .contains("mysql -h 127.0.0.1 -u root --database='catalog'")
        );
        assert!(!command.command.contains("secret-value"));
    }

    #[test]
    fn a_query_without_database_reads_the_default_database() {
        let provider = MysqlProvider::new();
        let command = provider
            .query_in_instance_stdin_command("SELECT 1", None)
            .expect("stdin command");
        assert!(
            command
                .command
                .contains(r#"--database="${MYSQL_DATABASE:-mysql}""#)
        );
    }

    #[test]
    fn a_database_name_starting_with_a_dash_stays_the_database_value() {
        let provider = MysqlProvider::new();
        let command = provider
            .query_in_instance_stdin_command("SELECT 1", Some("--host=elsewhere"))
            .expect("stdin command");
        assert!(command.command.ends_with("--database='--host=elsewhere'"));
    }

    #[test]
    fn an_empty_query_is_refused() {
        let provider = MysqlProvider::new();
        assert!(
            provider
                .query_in_instance_stdin_command("  ", None)
                .is_err()
        );
    }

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
        assert!(script.contains("until settled >/dev/null || [ $i -ge 50 ]; do sleep 0.1;"));
        assert!(script.contains(
            "SET GLOBAL innodb_max_dirty_pages_pct = $1, innodb_max_dirty_pages_pct_lwm = $2"
        ));
    }

    /// The catalog is recorded only from a settled engine with no uncommitted
    /// changes, after the flush, and covers what a user can define.
    #[test]
    fn prepare_for_snapshot_records_the_catalog_of_a_settled_engine() {
        let script = &MysqlProvider::new()
            .prepare_for_snapshot(&ConnectionParams::default())
            .unwrap()[0];
        let flushed = script.find("innodb_max_dirty_pages_pct_lwm = $2").unwrap();
        let recorded = script.find("lsn=$(settled) &&").unwrap();
        assert!(flushed < recorded);
        assert!(script.contains("WHERE trx_rows_modified > 0\")\" = 0 ] &&"));
        for source in [
            "SHOW CREATE TABLE",
            "information_schema.SCHEMATA",
            "SELECT * FROM \\`mysql\\`.",
            "information_schema.VIEWS",
            "information_schema.ROUTINES",
            "information_schema.PARAMETERS",
            "information_schema.TRIGGERS",
            "information_schema.EVENTS",
        ] {
            assert!(script.contains(source), "{source}");
        }
        assert!(script.contains("sed 's/ AUTO_INCREMENT=[0-9]*//'"));
        assert!(script.contains("> \"$dir/gfs-catalog\""));
        assert!(script.ends_with("exit 0"));
    }

    #[cfg(unix)]
    #[test]
    fn the_catalog_leaves_no_copy_of_the_password_hashes_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (bin, tmp, data) = (
            dir.path().join("bin"),
            dir.path().join("tmp"),
            dir.path().join("data"),
        );
        for d in [&bin, &tmp, &data] {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(data.join("mysql.ibd"), "").unwrap();
        std::fs::write(tmp.join("gfs-catalog.out"), "left by an earlier version").unwrap();
        let mysql = bin.join("mysql");
        std::fs::write(
            &mysql,
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *datadir*) echo \"$DATA\";;\n\
             *INNODB_TRX*) echo 0;;\n\
             *) echo hash;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&mysql, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = format!("settled() {{ echo 7; }}\n{CATALOG_SCRIPT}")
            .replace("/tmp/", &format!("{}/", tmp.display()));
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("DATA", &data)
            .env("TMPDIR", &tmp)
            .env("MYSQL_ROOT_PASSWORD", "pw")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .status()
            .unwrap();
        assert!(status.success());
        let record = std::fs::read_to_string(data.join(CATALOG_FILE)).unwrap();
        assert!(record.starts_with("lsn 7\ncatalog "), "{record}");
        assert_eq!(
            std::fs::read_dir(&tmp).unwrap().count(),
            0,
            "nothing may stay in /tmp"
        );
    }

    /// Writes an InnoDB-shaped file: 16 KiB pages, each stamped with an LSN.
    fn tablespace(path: &std::path::Path, page_lsns: &[u64]) {
        let mut bytes = Vec::new();
        for lsn in page_lsns {
            let mut page = vec![0u8; 16384];
            page[16..24].copy_from_slice(&lsn.to_be_bytes());
            bytes.extend(page);
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn catalog(dir: &std::path::Path, lsn: u64, digest: char) {
        std::fs::write(
            dir.join(CATALOG_FILE),
            format!("lsn {lsn}\ncatalog {}\n", digest.to_string().repeat(64)),
        )
        .unwrap();
    }

    /// `mysql.ibd` rewritten by a start compares equal through its catalog,
    /// and only while the catalog still describes the file.
    #[test]
    fn mysql_ibd_holds_the_same_data_only_with_equal_and_current_catalogs() {
        let provider = MysqlProvider::new();
        let committed = tempfile::tempdir().unwrap();
        let current = tempfile::tempdir().unwrap();
        let (c, w) = (
            committed.path().join("mysql.ibd"),
            current.path().join("mysql.ibd"),
        );
        tablespace(&c, &[100, 90]);
        tablespace(&w, &[100, 200]);
        let same = |p: &MysqlProvider| p.holds_same_data("mysql.ibd", &c, &w);

        assert!(!same(&provider), "no catalog recorded");
        catalog(committed.path(), 100, 'a');
        catalog(current.path(), 200, 'a');
        assert!(same(&provider));
        assert!(
            !provider.holds_same_data("shop/t.ibd", &c, &w),
            "only mysql.ibd is compared this way"
        );

        catalog(current.path(), 200, 'b');
        assert!(!same(&provider), "a change to the catalog");

        catalog(current.path(), 199, 'a');
        assert!(!same(&provider), "a page written after the catalog");

        catalog(current.path(), 200, 'a');
        tablespace(&c, &[100, 101]);
        assert!(!same(&provider), "the commit's own catalog is stale");

        tablespace(&c, &[100, 90]);
        std::fs::write(current.path().join(CATALOG_FILE), "unsettled\n").unwrap();
        assert!(!same(&provider), "recorded while the engine was busy");

        std::fs::write(current.path().join(CATALOG_FILE), "lsn 200\ncatalog \n").unwrap();
        std::fs::write(committed.path().join(CATALOG_FILE), "lsn 100\ncatalog \n").unwrap();
        assert!(!same(&provider), "an empty digest proves nothing");

        catalog(committed.path(), 100, 'a');
        catalog(current.path(), 200, 'a');
        std::fs::write(&w, vec![0u8; 16384 + 100]).unwrap();
        assert!(!same(&provider), "a partial page");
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
            "gfs-catalog",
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
    fn max_connections_follows_the_class_memory() {
        let p = MysqlProvider::new();
        let at = |mb| {
            p.params_for_resources(&ComputeResources::try_new(250, mb).unwrap())
                .get("max_connections")
                .cloned()
        };
        assert_eq!(at(1024).as_deref(), Some("16"), "small-1gb");
        assert_eq!(at(4096).as_deref(), Some("64"), "large-4gb");
        assert_eq!(at(512).as_deref(), Some("10"), "floor");
    }

    #[test]
    fn default_args_leave_max_connections_to_the_engine() {
        let def = MysqlProvider::new().definition();
        assert!(
            !def.args.iter().any(|a| a.starts_with("--max_connections=")),
            "a pinned ceiling applies to every class: {:?}",
            def.args
        );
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
        // The override flag is appended last, and mysqld honours the last occurrence.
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
        assert!(spec.command.contains("-h '172.17.0.3'"));
        assert!(spec.command.contains("-u root 'mydb' -N -e"));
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
        // Statements small enough for the server's 256K max_allowed_packet.
        assert!(
            spec.command.contains("--net-buffer-length=64K"),
            "{}",
            spec.command
        );
        assert!(spec.command.contains("mysqldump"));
        assert!(spec.command.contains("-h '172.17.0.3'"));
        assert!(spec.command.contains("-P 3306"));
        assert!(!spec.command.contains("secret"), "{}", spec.command);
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
        assert!(spec.command.contains("< '/data/import.sql'"));
        assert_eq!(spec.input_filename, "import.sql");
    }

    #[cfg(unix)]
    #[test]
    fn schema_extraction_logs_in_with_the_password_of_the_container_it_runs_in() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        for tool in ["mysql", "mysqldump"] {
            let path = bin.path().join(tool);
            std::fs::write(&path, "#!/bin/sh\necho \"login:$MYSQL_PWD\"\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let params = ConnectionParams {
            host: "127.0.0.1".into(),
            port: 3306,
            env: vec![("MYSQL_ROOT_PASSWORD".into(), "pw".into())],
        };
        let spec = MysqlProvider::new()
            .schema_extraction_spec(&params)
            .unwrap()
            .unwrap();
        for variable in ["MYSQL_ROOT_PASSWORD", "MYSQL_PWD"] {
            let out = std::process::Command::new("sh")
                .args(["-c", &spec.command])
                .env_remove("MYSQL_PWD")
                .env_remove("MYSQL_ROOT_PASSWORD")
                .env(variable, "pw")
                .env(
                    "PATH",
                    format!(
                        "{}:{}",
                        bin.path().display(),
                        std::env::var("PATH").unwrap_or_default()
                    ),
                )
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!(
                stdout.matches("login:pw").count(),
                5,
                "{variable}: {stdout}"
            );
        }
    }

    #[test]
    fn an_imported_dump_cannot_run_client_commands() {
        let provider = MysqlProvider::new();
        let params = ConnectionParams {
            host: "h".into(),
            port: 3306,
            env: vec![],
        };
        let sidecar = provider.import_spec(&params, "sql", "a.sql").unwrap();
        let in_instance = provider
            .import_in_instance("sql", "a.sql")
            .unwrap()
            .unwrap();
        for command in [sidecar.command, in_instance.command] {
            assert!(command.contains("mysql --binary-mode "), "{command}");
        }
    }

    #[test]
    fn sidecars_quote_the_file_name_and_keep_the_password_off_the_command_line() {
        let provider = MysqlProvider::new();
        let password = "p'w; touch PWNED; '";
        let params = ConnectionParams {
            host: "172.17.0.3".into(),
            port: 3306,
            env: vec![("MYSQL_ROOT_PASSWORD".into(), password.into())],
        };
        let import = provider
            .import_spec(&params, "sql", "a b; touch PWNED; 'c'.sql")
            .unwrap();
        assert!(
            import
                .command
                .ends_with(r"< '/data/a b; touch PWNED; '\''c'\''.sql'"),
            "{}",
            import.command
        );
        let sql = provider.export_spec(&params, "sql").unwrap();
        let ddl = provider.export_spec(&params, "schema").unwrap();
        let schema = provider.schema_extraction_spec(&params).unwrap().unwrap();
        for (command, definition) in [
            (import.command, import.definition),
            (sql.command, sql.definition),
            (ddl.command, ddl.definition),
            (schema.command, schema.definition),
        ] {
            assert!(!command.contains("p'w"), "{command}");
            assert_eq!(definition.env[0].name, "MYSQL_PWD");
            assert_eq!(definition.env[0].default.as_deref(), Some(password));
        }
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

    #[test]
    fn a_script_on_stdin_prints_a_table_on_a_terminal_as_dash_e_did() {
        assert_eq!(table_output_flag(Some("select 1"), true), Some("-t"));
        // Piped, `-e` printed tab-separated rows, and so does a script.
        assert_eq!(table_output_flag(Some("select 1"), false), None);
        // An interactive session formats its own output.
        assert_eq!(table_output_flag(None, true), None);
    }

    #[test]
    fn query_client_command_keeps_the_password_and_sql_off_the_command_line() {
        let params = ConnectionParams {
            host: "127.0.0.1".to_string(),
            port: 3306,
            env: vec![(ENV_ROOT_PASSWORD.to_string(), "pw-on-argv".to_string())],
        };
        for query in [Some("SELECT 'sql-on-argv'"), None] {
            let cmd = MysqlProvider::new()
                .query_client_command(&params, query)
                .unwrap();
            let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
            assert_eq!(cmd.get_program(), "mysql");
            assert!(!args.iter().any(|a| a.contains("pw-on-argv")), "{args:?}");
            assert!(!args.iter().any(|a| a.contains("sql-on-argv")), "{args:?}");
            assert!(
                !args.iter().any(|a| a.starts_with("-p") || a == "-e"),
                "{args:?}"
            );
            assert_eq!(
                cmd.get_envs()
                    .find(|(k, _)| *k == "MYSQL_PWD")
                    .and_then(|(_, v)| v)
                    .map(|v| v.to_string_lossy().into_owned()),
                Some("pw-on-argv".to_string())
            );
        }
    }
}
