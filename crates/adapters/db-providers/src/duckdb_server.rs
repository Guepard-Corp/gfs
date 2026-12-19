//! DuckDB server provider: DuckDB 2.0 serving one database over its Quack
//! protocol, in a container GFS provisions like any client/server engine.
//!
//! The embedded `duckdb` provider versions a file the user's own
//! process opens. This one is for DuckDB used as a server (new and stable in
//! 2.0): clients attach with `ATTACH 'quack:host:port' (TOKEN ...)`, and the
//! server process holds the database file's write lock for its whole life. So
//! nothing outside the container can open the file, and every operation GFS
//! performs goes through the server, inside the container, by `exec`.
//!
//! **2.0 only, deliberately.** Quack is stable from 2.0. The `quack` builds for
//! 1.4.x-1.5.1 have no protocol at all (no `quack_serve`), and 1.5.2-1.5.6 speak
//! one 2.0 cannot read and vice versa (measured: "Failed to deserialize" one
//! way, HTTP 500 the other).
//!
//! The image is GFS's own (`crates/extensions/duckdb-server`), because the
//! official one has no shell to `exec` into and downloads `quack` on first use.
//!
//! Snapshots are taken the container way: a `CHECKPOINT` through the server
//! folds the WAL into the file, then the runtime pauses the container (Docker)
//! or takes an atomic volume snapshot (Kubernetes). Either way the file and
//! its WAL are captured at one instant, which DuckDB recovers from like a
//! crash; the checkpoint just means there is usually no WAL to replay.

use std::path::PathBuf;
use std::sync::Arc;

use gfs_domain::ports::compute::{
    ComputeDefinition, EnvVar, InstanceProfile, PortMapping, PublishedImage,
};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DatabaseFile, DatabaseProvider, DatabaseProviderArg,
    DatabaseProviderRegistry, ProviderError, Result, SIGTERM, SchemaExtractionSpec, StdinCommand,
    SupportedFeature,
};
use gfs_domain::utils::shell::{shell_single_quote, sql_heredoc_body};

const NAME: &str = "duckdb-server";

/// Built from `crates/extensions/duckdb-server`; the tag is the version label.
const DEFAULT_IMAGE: &str = "gfs-duckdb-server:2.0";

const PUBLISHED_IMAGE_REPOSITORY: &str = "ghcr.io/guepard-corp/gfs-duckdb-server";

/// Where the served database lives inside the container (`$DUCKDB_DATABASE`
/// defaults to `db.duckdb` in here).
const CONTAINER_DATA_DIR: &str = "/var/lib/duckdb";

/// Quack's default port.
const PORT: u16 = 9494;

/// The Quack access token, under a name GFS's credential handling recognises:
/// `gfs init --database-password` fills every env var whose name contains
/// `PASSWORD`, and the Kubernetes runtime keeps exactly those in the
/// instance's Secret, so a checkout reprovision cannot reset it to the
/// default. The name must NOT contain `USER`, `DB` or `DATABASE`, which
/// `--database-user` and `--database-name` overwrite; `DUCKDB_TOKEN` failed
/// both ways, since `DUCKDB` contains `DB`.
const ENV_TOKEN: &str = "QUACK_PASSWORD";

/// What the host client reads the token from. The token reaches DuckDB as
/// `getenv(...)` inside the `ATTACH`, so it is never a process argument.
const ENV_CLIENT_TOKEN: &str = "GFS_QUACK_TOKEN";

/// Runs SQL against the local server inside the container; see
/// `crates/extensions/duckdb-server/gfs-duckdb-sql`.
const SQL_CLIENT: &str = "gfs-duckdb-sql";

/// Container name prefix on every runtime (`gfs-duckdb-<n>`).
const NAME_PREFIX: &str = "gfs-duckdb";

#[derive(Debug, Default)]
pub struct DuckdbServerProvider;

impl DuckdbServerProvider {
    pub fn new() -> Self {
        Self
    }

    /// The token init generated (or the caller gave) for this repository.
    /// There is no default: a server reachable with a well-known token is open.
    fn token(params: &ConnectionParams) -> std::result::Result<&str, ProviderError> {
        params
            .get_env(ENV_TOKEN)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ProviderError::MissingEnvVar(ENV_TOKEN.to_string()))
    }

    /// The statement a DuckDB client runs to reach this server; `token` is the
    /// SQL expression that yields the token.
    fn attach_sql(params: &ConnectionParams, token: &str) -> String {
        format!(
            "ATTACH {} AS gfs (TOKEN {token}, DISABLE_SSL true)",
            sql_quote(&format!("quack:{}:{}", params.host, params.port)),
        )
    }

    fn published_image() -> PublishedImage {
        crate::published_image(DEFAULT_IMAGE, PUBLISHED_IMAGE_REPOSITORY)
    }

    /// One server, one database: there is nothing to select.
    fn refuse_database(database: Option<&str>) -> std::result::Result<(), ProviderError> {
        match database.map(str::trim).filter(|s| !s.is_empty()) {
            Some(db) => Err(ProviderError::InvalidParams(format!(
                "a DuckDB server serves a single database; --database {} does not apply",
                shell_single_quote(db)
            ))),
            None => Ok(()),
        }
    }

    /// `sql` run through the in-container client, printing bare values.
    fn in_instance(sql: &str) -> std::result::Result<String, ProviderError> {
        Ok(format!(
            "{SQL_CLIENT} -list -noheader -c \"{}\"",
            sql_heredoc_body("GFS_SQL_EOF", sql)?
        ))
    }
}

impl DatabaseProvider for DuckdbServerProvider {
    fn name(&self) -> &str {
        NAME
    }

    /// Only DuckDB speaks Quack, so the connection string is the `ATTACH`
    /// statement a DuckDB client (CLI, Python, Rust, ...) runs, followed by
    /// `CONNECT gfs;` or queries against `gfs.<table>`.
    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        Ok(Self::attach_sql(params, &sql_quote(Self::token(params)?)))
    }

    fn supported_versions(&self) -> Vec<String> {
        vec!["2.0".into()]
    }

    fn supported_features(&self) -> Vec<SupportedFeature> {
        vec![SupportedFeature {
            id: "schema".into(),
            description: "Schema and DDL inspection".into(),
        }]
    }

    /// A host DuckDB 2.0 CLI attached to the server. It installs `quack` on
    /// first use; a 1.x CLI cannot talk to a 2.0 server.
    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        let mut cmd = std::process::Command::new("duckdb");
        cmd.env(ENV_CLIENT_TOKEN, Self::token(params)?);
        let token = format!("getenv({})", sql_quote(ENV_CLIENT_TOKEN));
        cmd.arg("-cmd").arg(format!(
            "{}; CONNECT gfs;",
            Self::attach_sql(params, &token)
        ));
        // A script on stdin otherwise runs on past a failing statement.
        if query.is_some() {
            cmd.arg("-bail");
        }
        Ok(cmd)
    }

    fn schema_extraction_queries(&self) -> std::collections::HashMap<String, String> {
        crate::duckdb_schema::schema_queries()
    }

    fn container(&self) -> Option<&dyn ContainerProvider> {
        Some(self)
    }
}

impl ContainerProvider for DuckdbServerProvider {
    fn database_file(&self) -> Option<DatabaseFile> {
        Some(DatabaseFile {
            engine: "DuckDB",
            name: "db.duckdb",
            magic_offset: 8,
            magic: b"DUCK",
            log_suffix: ".wal",
            flush_command: "gfs-duckdb-sql -c CHECKPOINT >/dev/null",
        })
    }

    fn definition(&self) -> ComputeDefinition {
        ComputeDefinition {
            resources: None,
            labels: Default::default(),
            image: DEFAULT_IMAGE.to_string(),
            // No default: init generates one per repository, as for any
            // provider that declares a password variable without a value.
            env: vec![EnvVar {
                name: ENV_TOKEN.to_string(),
                default: None,
            }],
            ports: vec![PortMapping {
                compute_port: PORT,
                host_port: None,
            }],
            data_dir: PathBuf::from(CONTAINER_DATA_DIR),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
            profile: InstanceProfile {
                name_prefix: Some(NAME_PREFIX.to_string()),
                published_image: Some(Self::published_image()),
                ..Default::default()
            },
        }
    }

    fn default_port(&self) -> u16 {
        PORT
    }

    fn default_args(&self) -> Vec<DatabaseProviderArg> {
        vec![]
    }

    /// The image's PID 1 traps SIGTERM, checkpoints and shuts DuckDB down.
    fn default_signal(&self) -> u32 {
        SIGTERM
    }

    /// Fold the WAL into the file through the server, which holds the lock.
    fn prepare_for_snapshot(&self, _params: &ConnectionParams) -> Result<Vec<String>> {
        Ok(vec![format!("{SQL_CLIENT} -c 'CHECKPOINT' >/dev/null")])
    }

    fn container_startup_probes(&self) -> &'static [&'static str] {
        &["gfs-duckdb-sql -c 'SELECT 1' >/dev/null"]
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        Self::refuse_database(database)?;
        Ok(format!(
            "{SQL_CLIENT} -c \"{}\"",
            sql_heredoc_body("GFS_SQL_EOF", sql)?
        ))
    }

    /// `gfs query`: the SQL reaches the in-container client on stdin, never in
    /// the exec arguments.
    fn query_in_instance_stdin_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        Self::refuse_database(database)?;
        if sql.trim().is_empty() {
            return Err(ProviderError::InvalidParams("empty query".into()));
        }
        Ok(StdinCommand {
            command: SQL_CLIENT.to_string(),
            stdin: sql.to_string(),
        })
    }

    /// The shared DuckDB schema queries, run inside the instance through the
    /// server. Each returns one value, so `-list -noheader` prints exactly the
    /// section body the parser expects.
    fn schema_extraction_spec(
        &self,
        _params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        let queries = crate::duckdb_schema::schema_queries();
        let mut command = String::from("set -eu\n");
        for (marker, key) in [
            ("GFS_SCHEMA_VERSION", "version"),
            ("GFS_SCHEMA_SCHEMAS", "schemas"),
            ("GFS_SCHEMA_TABLES", "tables"),
            ("GFS_SCHEMA_COLUMNS", "columns"),
            ("GFS_SCHEMA_DDL", "ddl"),
        ] {
            let sql = queries
                .get(key)
                .ok_or_else(|| ProviderError::InvalidParams(format!("missing {key} query")))?;
            command.push_str(&format!("echo {marker}\n{}\n", Self::in_instance(sql)?));
        }

        Ok(Some(SchemaExtractionSpec {
            definition: ComputeDefinition {
                resources: None,
                labels: Default::default(),
                image: DEFAULT_IMAGE.to_string(),
                env: vec![],
                ports: vec![],
                data_dir: PathBuf::from("/tmp"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
                profile: InstanceProfile {
                    published_image: Some(Self::published_image()),
                    ..Default::default()
                },
            },
            command,
        }))
    }
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Registers the DuckDB server provider under the name `"duckdb-server"`.
pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(DuckdbServerProvider::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(host: &str, port: u16, token: Option<&str>) -> ConnectionParams {
        ConnectionParams {
            host: host.into(),
            port,
            env: token
                .map(|t| vec![(ENV_TOKEN.to_string(), t.to_string())])
                .unwrap_or_default(),
        }
    }

    #[test]
    fn is_container_backed_and_2_0_only() {
        let p = DuckdbServerProvider::new();
        assert_eq!(p.name(), "duckdb-server");
        assert!(p.container().is_some() && p.local_engine().is_none());
        assert!(p.requires_compute());
        assert_eq!(p.supported_versions(), vec!["2.0"]);
        let def = p.definition();
        assert_eq!(
            def.image, "gfs-duckdb-server:2.0",
            "tag must equal the version label"
        );
        assert_eq!(def.ports[0].compute_port, 9494);
        assert_eq!(def.profile.name_prefix.as_deref(), Some("gfs-duckdb"));
    }

    #[test]
    fn a_host_without_the_image_is_sent_to_the_published_one() {
        let p = DuckdbServerProvider::new();
        let schema = p
            .schema_extraction_spec(&params("localhost", 9494, None))
            .unwrap()
            .unwrap();
        for definition in [p.definition(), schema.definition] {
            assert_eq!(
                definition
                    .profile
                    .published_image
                    .and_then(|published| published.reference_for(&definition.image)),
                Some(format!(
                    "ghcr.io/guepard-corp/gfs-duckdb-server:2.0-{}",
                    env!("CARGO_PKG_VERSION")
                ))
            );
        }
    }

    #[test]
    fn there_is_no_default_token() {
        let p = DuckdbServerProvider::new();
        assert_eq!(p.definition().env[0].default, None);
        assert!(matches!(
            p.connection_string(&params("localhost", 9494, None)),
            Err(ProviderError::MissingEnvVar(_))
        ));
        assert!(
            p.query_client_command(&params("localhost", 9494, None), None)
                .is_err()
        );
    }

    #[test]
    fn the_host_client_reads_the_token_from_its_environment_not_its_arguments() {
        let token = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let cmd = DuckdbServerProvider::new()
            .query_client_command(&params("localhost", 9494, Some(token)), Some("SELECT 1"))
            .unwrap();
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().all(|a| !a.contains(token)), "{args:?}");
        assert!(
            args.iter().any(|a| a.contains("getenv('GFS_QUACK_TOKEN')")),
            "{args:?}"
        );
        let env: Vec<_> = cmd.get_envs().collect();
        assert_eq!(
            env,
            [(
                std::ffi::OsStr::new("GFS_QUACK_TOKEN"),
                Some(std::ffi::OsStr::new(token))
            )]
        );
    }

    #[test]
    fn connection_string_is_the_attach_statement_with_a_quoted_token() {
        let p = DuckdbServerProvider::new();
        assert_eq!(
            p.connection_string(&params("localhost", 32768, Some("tok1")))
                .unwrap(),
            "ATTACH 'quack:localhost:32768' AS gfs (TOKEN 'tok1', DISABLE_SSL true)"
        );
        assert_eq!(
            p.connection_string(&params("db", 9494, Some("it's")))
                .unwrap(),
            "ATTACH 'quack:db:9494' AS gfs (TOKEN 'it''s', DISABLE_SSL true)"
        );
    }

    #[test]
    fn schema_command_emits_every_section_marker_in_order() {
        let spec = DuckdbServerProvider::new()
            .schema_extraction_spec(&params("localhost", 9494, None))
            .unwrap()
            .unwrap();
        let markers: Vec<&str> = spec
            .command
            .lines()
            .filter_map(|l| l.strip_prefix("echo "))
            .collect();
        assert_eq!(
            markers,
            [
                "GFS_SCHEMA_VERSION",
                "GFS_SCHEMA_SCHEMAS",
                "GFS_SCHEMA_TABLES",
                "GFS_SCHEMA_COLUMNS",
                "GFS_SCHEMA_DDL"
            ]
        );
    }

    /// `init` routes credentials by substring of the env var name (see
    /// [`ENV_TOKEN`]); the token must be reachable by `--database-password`
    /// and unreachable by `--database-user` / `--database-name`.
    #[test]
    fn the_token_env_var_is_routed_as_a_password_and_nothing_else() {
        let def = DuckdbServerProvider::new().definition();
        let names: Vec<&str> = def.env.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, [ENV_TOKEN]);
        assert!(ENV_TOKEN.contains("PASSWORD"));
        for other in ["USER", "DB", "DATABASE"] {
            assert!(!ENV_TOKEN.contains(other), "{ENV_TOKEN} contains {other}");
        }
    }

    #[test]
    fn a_database_override_is_refused() {
        let p = DuckdbServerProvider::new();
        assert!(
            p.query_in_instance_command("SELECT 1", Some("other"))
                .is_err()
        );
        assert!(p.query_in_instance_command("SELECT 1", None).is_ok());
        assert!(
            p.query_in_instance_stdin_command("SELECT 1", Some("other"))
                .is_err()
        );
    }

    #[test]
    fn gfs_query_sends_the_sql_on_stdin_not_in_the_command() {
        let sql = "SELECT secret literal";
        let command = DuckdbServerProvider::new()
            .query_in_instance_stdin_command(sql, None)
            .unwrap();
        assert_eq!(command.command, "gfs-duckdb-sql");
        assert_eq!(command.stdin, sql);
    }
}
