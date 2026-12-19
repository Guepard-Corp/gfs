//! PostgreSQL provider: compute definition, connection string, and related behaviour.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gfs_domain::model::db_user::{
    DeployEnvSpec, GrantSpec, GrantableObject, PRESET_GROUP_ROLES, Privilege, RevokeSpec,
    RolePreset, RoleSpec, is_scram_verifier,
};
use gfs_domain::ports::compute::{
    ComputeDefinition, ComputeResources, EnvVar, InstanceProfile, PortMapping,
};
use gfs_domain::ports::database_provider::{
    CloneSpec, ConnectionParams, ContainerProvider, DataFormat, DatabaseProvider,
    DatabaseProviderArg, DatabaseProviderRegistry, ExportSpec, FailedImport, ImportSpec,
    InInstanceExport, InInstanceImport, ProviderError, RemoteSource, Result, RoleLogin, SIGTERM,
    SchemaExtractionSpec, StdinCommand, SupportedFeature,
};

const NAME: &str = "postgres";

/// Loopback, which the Kubernetes startup seal admits before any external rule.
/// The login reads the mounted password file, as every management login does.
const IN_INSTANCE_TARGET: &str = r#"-h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB""#;

/// Default PostgreSQL image. The tag here is only a fallback base — every
/// provisioning and sidecar-task site re-tags it with the repository's
/// configured `database_version` (see `task_image_for_version`, deploy, and
/// checkout), so the effective image follows the user's chosen PG version,
/// defaulting to the supported `17`.
const DEFAULT_IMAGE: &str = "gfs-postgres:17";

const PUBLISHED_IMAGE_REPOSITORY: &str = "ghcr.io/guepard-corp/gfs-postgres";

/// Path inside the container where PostgreSQL stores data (PGDATA).
const CONTAINER_DATA_DIR: &str = "/var/lib/postgresql/data";

const ENV_USER: &str = "POSTGRES_USER";
const ENV_PASSWORD: &str = "POSTGRES_PASSWORD";
const ENV_DB: &str = "POSTGRES_DB";

const ENV_PGDATA: &str = "PGDATA";

const DEFAULT_USER: &str = "postgres";

/// Where the clone's schema dump is written.
///
/// Deliberately on the sidecar's mounted data directory, not `/tmp`. `/tmp` is the
/// container's overlay root -- not a volume, a different device from the PVC -- and
/// `statefulset_manifest_in` declares no `resources`, so nothing bounds it but node
/// disk. Node disk pressure taints the node and every pod on it goes `Pending`.
/// Latent while the dump runs in a short-lived task pod; load-bearing the moment the
/// bootstrap runs inside the database pod, where filling the overlay takes the
/// customer's database down with it. CloudNativePG puts its bootstrap dump on the
/// data volume for the same reason.
const SIDECAR_DATA_DIR: &str = "/data";

/// Scratch directory for the clone bootstrap, on the instance's own data volume.
///
/// The bootstrap runs INSIDE the database container, where `/data` -- the
/// throwaway sidecar's mount -- does not exist. It must also not be an `emptyDir` or
/// `/tmp`: both land on node disk, unbounded, and node disk pressure taints the node
/// and puts every pod on it `Pending`. On the data volume the dump is bounded by the
/// PVC instead, which is the instance's own quota.
///
/// Measured on a live pod: a dot-prefixed subdirectory here is written and removed
/// without disturbing the server (`SELECT 1` and `CHECKPOINT` both fine while it
/// existed).
const DUMP_DIR: &str = "/var/lib/postgresql/data/.gfs_bootstrap";
const DUMP_PATH: &str = "/var/lib/postgresql/data/.gfs_bootstrap/faithful.sql";
const DEFAULT_PASSWORD: &str = "postgres";
const DEFAULT_DB: &str = "postgres";

/// Shell fragment (POSIX `sh`) run at deploy bootstrap to confine the management
/// superuser (`${POSTGRES_USER}`) to the container's loopback. It prepends four
/// rules ahead of the existing pg_hba entries — `local`/`127.0.0.1`/`::1` allow
/// with the password (`scram-sha-256`), then a non-loopback `reject` — so, under
/// pg_hba first-match, the management role authenticates over the loopback exec
/// seam but is refused over the exposed endpoint, while every client role falls
/// through to the catch-all unchanged. The file is `$HBA`, which the caller sets
/// to the one the running server reads (`SHOW hba_file`).
/// The rewrite truncates the file in place to preserve its owner and mode, is
/// guarded by a marker line for idempotency, and leaves the reload to the
/// caller (a following `SELECT pg_reload_conf()`).
const RESTRICT_MGMT_ROLE_TO_LOOPBACK: &str = concat!(
    r#"ADMIN="$POSTGRES_USER"; [ -n "$ADMIN" ] || exit 1; "#,
    r#"[ -f "$HBA" ] || exit 1; "#,
    r#"if ! grep -q "gfs-managed loopback-only ${ADMIN}" "$HBA" 2>/dev/null; then "#,
    r#"{ printf '# gfs-managed loopback-only %s\n' "$ADMIN"; "#,
    r#"printf 'local all "%s" scram-sha-256\n' "$ADMIN"; "#,
    r#"printf 'host all "%s" 127.0.0.1/32 scram-sha-256\n' "$ADMIN"; "#,
    r#"printf 'host all "%s" ::1/128 scram-sha-256\n' "$ADMIN"; "#,
    r#"printf 'host all "%s" all reject\n' "$ADMIN"; "#,
    r#"cat "$HBA"; } > "$HBA.gfs" && cat "$HBA.gfs" > "$HBA" && rm -f "$HBA.gfs"; "#,
    r#"fi"#,
);

/// PostgreSQL compute definition provider. Supplies the definition and
/// provider-specific behaviour (connection string, name, default port).
#[derive(Debug)]
pub struct PostgresqlProvider;

impl PostgresqlProvider {
    pub fn new() -> Self {
        Self
    }

    fn definition_impl() -> ComputeDefinition {
        ComputeDefinition {
            profile: published_image_profile(),
            resources: None,
            labels: Default::default(),
            image: DEFAULT_IMAGE.to_string(),
            env: vec![
                EnvVar {
                    name: ENV_USER.to_string(),
                    default: Some(DEFAULT_USER.to_string()),
                },
                EnvVar {
                    name: ENV_PASSWORD.to_string(),
                    default: Some(DEFAULT_PASSWORD.to_string()),
                },
                EnvVar {
                    name: ENV_DB.to_string(),
                    default: Some(DEFAULT_DB.to_string()),
                },
                EnvVar {
                    name: ENV_PGDATA.to_string(),
                    default: Some(CONTAINER_DATA_DIR.to_string()),
                },
            ],
            ports: vec![PortMapping {
                compute_port: 5432,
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

    // No max_connections here: the engine default (100) applies, and a
    // database that needs another ceiling sets it through `[compute.params]`.
    fn default_args_impl() -> Vec<DatabaseProviderArg> {
        vec![
            DatabaseProviderArg {
                // Listen on all interfaces so the container is reachable via the
                // k8s Service/NodePort (and Docker port mapping). Without this a
                // fresh initdb defaults to localhost, so the pod runs healthy but
                // the caller's connection to the NodePort times out (deploy 500).
                name: "-c".into(),
                value: "listen_addresses=*".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "shared_buffers=32MB".into(),
            },
            DatabaseProviderArg {
                // 16MB (vs the 2MB minimum): lets the planner pick a hash join
                // (O(N+M)) instead of a nested-loop join-filter (O(N×M)) when a
                // query still federates a multi-table join before warming has made
                // the tables local — the difference between a pegged core and a
                // bounded scan. Overridable via clone params.
                name: "-c".into(),
                value: "work_mem=16MB".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "maintenance_work_mem=4MB".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "wal_buffers=4MB".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "max_wal_size=128MB".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "checkpoint_timeout=15min".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "checkpoint_completion_target=0.9".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "synchronous_commit=on".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "max_parallel_workers=0".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "max_parallel_workers_per_gather=0".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "idle_in_transaction_session_timeout=60s".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "log_min_duration_statement=1000".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "autovacuum=on".into(),
            },
            DatabaseProviderArg {
                name: "-c".into(),
                value: "full_page_writes=on".into(),
            },
        ]
    }
}

impl Default for PostgresqlProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve `(user, password, db)` from connection params. The user and the
/// database fall back to the provider defaults; a missing password is an error.
/// Shared by every spec that builds a psql/pg_* command.
fn conn_creds(params: &ConnectionParams) -> std::result::Result<(&str, &str, &str), ProviderError> {
    let password = params
        .get_env(ENV_PASSWORD)
        .filter(|password| !password.is_empty())
        .ok_or_else(|| ProviderError::MissingEnvVar(ENV_PASSWORD.to_string()))?;
    Ok((
        params.get_env(ENV_USER).unwrap_or(DEFAULT_USER),
        password,
        params.get_env(ENV_DB).unwrap_or(DEFAULT_DB),
    ))
}

/// Wrap a value in single quotes for safe use in a `sh -c` command, escaping any
/// embedded single quote (`'` -> `'\''`).
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The `-d` argument of the in-instance query commands: `database` when given
/// (`gfs query --database`), else the container's configured POSTGRES_DB.
fn instance_database_argument(database: Option<&str>) -> String {
    match database.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => gfs_domain::utils::shell::shell_single_quote(name),
        None => r#""$POSTGRES_DB""#.to_string(),
    }
}

fn restrict_key() -> std::result::Result<String, ProviderError> {
    gfs_domain::utils::credential_env::generate_password()
        .map_err(|e| ProviderError::InvalidParams(format!("no randomness for a query key: {e}")))
}

fn published_image_profile() -> InstanceProfile {
    InstanceProfile {
        published_image: Some(crate::published_image(
            DEFAULT_IMAGE,
            PUBLISHED_IMAGE_REPOSITORY,
        )),
        ..Default::default()
    }
}

fn failed_import(format: &str) -> FailedImport {
    if format == "sql" {
        FailedImport::AppliesWhatTheScriptCommitted
    } else {
        FailedImport::AppliesNothing
    }
}

const CLONE_DELIMITER: &str = "GFS_CLONE_BOOTSTRAP";

const LOAD_CSV_FROM_STDIN: &str = r"-c 'CREATE TABLE IF NOT EXISTS csv_import (id text, name text);' -c '\copy csv_import FROM pstdin WITH (FORMAT csv, HEADER true)'";

fn sidecar_target(params: &ConnectionParams, user: &str, db: &str) -> String {
    format!(
        "-h {} -p {} -U {} -d {}",
        shell_single_quote(&params.host),
        params.port,
        shell_single_quote(user),
        shell_single_quote(db)
    )
}

/// Build the ephemeral tool-sidecar `ComputeDefinition` shared by export,
/// import, schema-extraction, and clone: the database image with `PGPASSWORD`
/// set and the data exchange directory mounted at `data_dir`.
fn sidecar_definition(image: String, password: &str, data_dir: &str) -> ComputeDefinition {
    ComputeDefinition {
        profile: published_image_profile(),
        resources: None,
        labels: Default::default(),
        image,
        env: vec![EnvVar {
            name: "PGPASSWORD".into(),
            default: Some(password.to_string()),
        }],
        ports: vec![],
        data_dir: PathBuf::from(data_dir),
        host_data_dir: None, // set by the orchestrator when needed
        user: None,
        logs_dir: None,
        conf_dir: None,
        args: vec![],
    }
}

macro_rules! management_search_path_pin {
    () => {
        r#"PGOPTIONS="-c search_path=pg_catalog,pg_temp""#
    };
}

pub const MANAGEMENT_SEARCH_PATH_PIN: &str = management_search_path_pin!();

macro_rules! management_password_file {
    () => {
        "PGPASSFILE=/run/guepard/pg/pgpass"
    };
}

const MANAGEMENT_PASSWORD_FILE: &str = management_password_file!();

impl PostgresqlProvider {
    /// Single-line `psql -c` for k8s exec (stdin=false); heredocs hang there.
    fn psql_inline_instance_command(
        &self,
        sql: &str,
    ) -> std::result::Result<String, ProviderError> {
        // Single-quoted, so the shell expands nothing in the SQL ($(…), `…`, ${…}).
        Ok(format!(
            r#"{MANAGEMENT_SEARCH_PATH_PIN} {MANAGEMENT_PASSWORD_FILE} psql -h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -v ON_ERROR_STOP=1 -c {}"#,
            shell_single_quote(sql)
        ))
    }

    fn management_sql_command(&self, sql: &str) -> std::result::Result<String, ProviderError> {
        Ok(Self::pinned_instance_psql(
            "",
            &Self::heredoc_sql_argument(sql)?,
        ))
    }

    fn management_tuples_command(&self, sql: &str) -> std::result::Result<String, ProviderError> {
        Ok(Self::pinned_instance_psql(
            "-tA ",
            &Self::heredoc_sql_argument(sql)?,
        ))
    }

    fn management_stdin_command(sql: String) -> StdinCommand {
        StdinCommand {
            command: Self::pinned_instance_psql("", "-f -"),
            stdin: sql,
        }
    }

    fn heredoc_sql_argument(sql: &str) -> std::result::Result<String, ProviderError> {
        const DELIM: &str = "GFS_SQL_EOF";
        let body = gfs_domain::utils::shell::sql_heredoc_body(DELIM, sql)?;
        Ok(format!(r#"-c "{body}""#))
    }

    fn pinned_instance_psql(output_flags: &str, sql_source: &str) -> String {
        format!(
            r#"{MANAGEMENT_SEARCH_PATH_PIN} {MANAGEMENT_PASSWORD_FILE} psql -h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" {output_flags}-v ON_ERROR_STOP=1 {sql_source}"#
        )
    }

    fn psql_stdin_instance_command(database: Option<&str>) -> String {
        let db = instance_database_argument(database);
        format!(
            r#"{MANAGEMENT_PASSWORD_FILE} psql -h 127.0.0.1 -U "$POSTGRES_USER" -d {db} -v ON_ERROR_STOP=1 -f -"#
        )
    }
}

impl DatabaseProvider for PostgresqlProvider {
    /// Files PostgreSQL writes for itself, observed by committing a repository,
    /// stopping the database and reading what the dirty check reported.
    ///
    /// A clean shutdown writes `pg_stat/pgstat.stat` (accumulated statistics,
    /// deleted again on the next start), rewrites the control file and the
    /// replication-origin checkpoint, and touches each database's
    /// `pg_internal.init` relation cache. None of it is user data, and all of it
    /// is replaced by the snapshot a checkout restores.
    fn engine_owned_paths(&self) -> &'static [&'static str] {
        &[
            // Enumerated by committing a repository, checking it out, and
            // comparing all 971 workspace files against the snapshot with no
            // user work done: zero differed in size, five differed in content
            // (both pg_internal.init files, pg_control, the WAL segment and
            // postmaster.pid) and two more differed only in mtime
            // (pg_multixact/offsets/0000, pg_subtrans/0000).
            "pg_stat/",
            "pg_stat_tmp/",
            "global/pg_control",
            "pg_logical/",
            "pg_internal.init",
            "pg_multixact/",
            "pg_subtrans/",
            "pg_xact/",
            "postmaster.pid",
            "postmaster.opts",
            // Safe only because the dirty check checkpoints first. A committed
            // transaction that has not been written back to its heap file lives
            // in the WAL alone -- verified: a single-row INSERT with no
            // checkpoint reported `pg_wal/...` and nothing under `base/`, so
            // ignoring the WAL without flushing first would discard that row on
            // checkout. After a CHECKPOINT the same row appears as
            // `base/5/16384`, where it is caught.
            "pg_wal/",
        ]
    }

    /// A relation file whose only differences are hint bits PostgreSQL set while
    /// reading it; see [`crate::pg_page`].
    fn holds_same_data(&self, relative_path: &str, committed: &Path, current: &Path) -> bool {
        crate::pg_page::is_main_fork(relative_path)
            && crate::pg_page::same_data(committed, current).unwrap_or(false)
    }

    fn name(&self) -> &str {
        NAME
    }

    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        let (user, password, db) = conn_creds(params)?;
        Ok(format!(
            "postgresql://{}:{}@{}:{}/{}",
            user, password, params.host, params.port, db
        ))
    }

    fn supported_versions(&self) -> Vec<String> {
        vec![
            "14".into(),
            "15".into(),
            "16".into(),
            "17".into(),
            "18".into(),
        ]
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
                id: "auto-scaling".into(),
                description: "Automatic resource scaling.".into(),
            },
            SupportedFeature {
                id: "performance-profile".into(),
                description: "Performance tuning profiles.".into(),
            },
            SupportedFeature {
                id: "backup".into(),
                description: "Backup and restore.".into(),
            },
            SupportedFeature {
                id: "import".into(),
                description: "Data import from external sources.".into(),
            },
            SupportedFeature {
                id: "replication".into(),
                description: "Replication and high availability.".into(),
            },
            SupportedFeature {
                id: "ai-agents".into(),
                description: "AI agent integration.".into(),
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
                description: "Plain-text SQL dump (pg_dump --format=plain).".into(),
                file_extension: ".sql".into(),
            },
            DataFormat {
                id: "custom".into(),
                description: "PostgreSQL custom binary format (pg_dump --format=custom).".into(),
                file_extension: ".dump".into(),
            },
            DataFormat {
                id: "schema".into(),
                description: "Schema-only DDL dump (pg_dump --schema-only).".into(),
                file_extension: ".sql".into(),
            },
        ]
    }

    fn supported_import_formats(&self) -> Vec<DataFormat> {
        vec![
            DataFormat {
                id: "sql".into(),
                description: "Plain-text SQL file (loaded via psql -f).".into(),
                file_extension: ".sql".into(),
            },
            DataFormat {
                id: "custom".into(),
                description: "PostgreSQL custom binary dump (loaded via pg_restore).".into(),
                file_extension: ".dump".into(),
            },
            DataFormat {
                id: "csv".into(),
                description: "CSV file (loaded via COPY with HEADER).".into(),
                file_extension: ".csv".into(),
            },
        ]
    }

    // -----------------------------------------------------------------------
    // Query / Interactive Terminal
    // -----------------------------------------------------------------------

    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        let (user, password, db) = conn_creds(params)?;

        // libpq reads the whole connection from the environment, so no part of
        // it is an argument, and no name needs escaping into a URL.
        let mut cmd = std::process::Command::new("psql");
        cmd.env("PGHOST", &params.host)
            .env("PGPORT", params.port.to_string())
            .env("PGUSER", user)
            .env("PGPASSWORD", password)
            .env("PGDATABASE", db)
            .arg("-w");
        if query.is_some() {
            cmd.args(["-v", "ON_ERROR_STOP=1", "-f", "-"]);
        }

        Ok(cmd)
    }

    // -----------------------------------------------------------------------
    // User / role management (`gfs user`)
    // -----------------------------------------------------------------------

    fn create_role_command(
        &self,
        spec: &RoleSpec,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let ident = pg_quote_ident(&spec.username)?;
        // NOSUPERUSER / NOCREATEROLE: client roles are never privileged (fixes
        // v2 escalation). Password via a quoted literal — never bare (v2 gap #3).
        let mut sql = format!(
            "CREATE ROLE {ident} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD '{}';",
            sql_lit(&password_verifier(&spec.password))
        );
        if let Some(preset) = spec.preset {
            // Quote the deploy owner (if any) so the preset's default privileges
            // are role-scoped to the customer's object-creating role.
            let owner = spec
                .default_privileges_owner
                .as_deref()
                .map(pg_quote_ident)
                .transpose()?;
            sql.push('\n');
            // Level via group membership: ensure the preset groups exist, then
            // grant the fresh role into exactly the one preset group (no per-user
            // object grants, so the customer's later direct grants stay theirs).
            sql.push_str(&pg_preset_groups_ensure_sql(owner.as_deref())?);
            sql.push_str(&pg_preset_membership_sql(&ident, preset)?);
            // Record the applied preset in the role comment so `list` surfaces it.
            sql.push_str(&format!(
                "\nCOMMENT ON ROLE {ident} IS 'gfs-preset:{}';",
                preset.as_str()
            ));
        }
        // Wrap in a transaction so create+grants are atomic (fixes v2 partial-state).
        Ok(Self::management_stdin_command(format!(
            "BEGIN;\n{sql}\nCOMMIT;"
        )))
    }

    fn alter_password_command(
        &self,
        username: &str,
        password: &str,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let ident = pg_quote_ident(username)?;
        Ok(Self::management_stdin_command(format!(
            "ALTER ROLE {ident} WITH PASSWORD '{}';",
            sql_lit(&password_verifier(password))
        )))
    }

    fn drop_role_command(
        &self,
        username: &str,
        reassign_owned_to: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let ident = pg_quote_ident(username)?;
        // Non-destructive drop. `REASSIGN OWNED` first hands every object the role
        // owns (tables, sequences, …) to the deploy owner when known — so a dropped
        // user's data lands on the customer's own role rather than the management
        // role executing this exec — else to `CURRENT_USER` as a fallback. Either
        // way dropping a user NEVER deletes its data, unlike a bare
        // `DROP OWNED`/cascade. `DROP OWNED` then clears what's left: the role's
        // granted privileges and the `ALTER DEFAULT PRIVILEGES` entries a preset
        // created (it now owns no objects, so nothing is destroyed). `DROP ROLE`
        // then succeeds instead of failing with "objects depend on it".
        // Transactional so a partial drop can't leave a half-removed role.
        let reassign_target = match reassign_owned_to {
            Some(role) => pg_quote_ident(role)?,
            None => "CURRENT_USER".to_string(),
        };
        self.management_sql_command(
            &format!(
                "BEGIN;\nREASSIGN OWNED BY {ident} TO {reassign_target};\nDROP OWNED BY {ident};\nDROP ROLE {ident};\nCOMMIT;"
            ),
        )
    }

    fn quarantine_role_command(
        &self,
        username: &str,
        new_password: &str,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let ident = pg_quote_ident(username)?;
        // Neutralize a surplus role we could not DROP (it owns objects in the
        // restored older data). NOLOGIN denies authentication for the role
        // cluster-wide — a stronger, dependency-free guarantee than DROP: it needs
        // no ownership reassignment and touches no customer data. The fresh random
        // password overwrites the resurrected snapshot verifier so the old
        // credential is destroyed even if the role is later re-enabled. NOLOGIN
        // subsumes a per-database `REVOKE CONNECT` (login is refused everywhere), so
        // we do not enumerate databases. Transactional so a half-applied
        // neutralization can never leave the role able to log in with its snapshot
        // password.
        Ok(Self::management_stdin_command(format!(
            "BEGIN;\nALTER ROLE {ident} NOLOGIN;\nALTER ROLE {ident} WITH PASSWORD '{}';\nCOMMIT;",
            sql_lit(&password_verifier(new_password))
        )))
    }

    fn list_roles_command(&self) -> std::result::Result<String, ProviderError> {
        // `-tA` (tuples-only, unaligned) → clean JSON on stdout. `left(rolname,3)`
        // filters system `pg_*` roles without LIKE-escape fragility; the private
        // `gfs_super` management role is never listed.
        // Exclude system `pg_*` roles, the platform's management/bootstrap supers
        // (`gfs_super`, `postgres`), and the reserved preset **group** roles
        // (`gfs_readonly`/`gfs_readwrite`/`gfs_admin`) — none is a client role.
        // Surfacing the connection superuser invites a wedging `drop` (see
        // `reject_reserved_role`); surfacing the preset groups would show internal
        // plumbing as if it were a user. A user's level is still reported via the
        // `preset` field below.
        // `preset` is read back from the role comment (`gfs-preset:<name>`) set at
        // create/apply time; NULL when the role carries no preset comment.
        let sql = "SELECT COALESCE(json_agg(json_build_object('username', rolname, 'can_login', rolcanlogin, 'is_superuser', rolsuper, 'preset', substring(shobj_description(oid, 'pg_authid') FROM '^gfs-preset:(.*)$')) ORDER BY rolname), '[]'::json) \
                   FROM pg_roles WHERE left(rolname, 3) <> 'pg_' AND rolname NOT IN ('gfs_super', 'postgres', 'gfs_readonly', 'gfs_readwrite', 'gfs_admin');";
        self.management_tuples_command(sql)
    }

    fn user_verifier_command(&self, username: &str) -> std::result::Result<String, ProviderError> {
        // Superuser-only read of the stored verifier (`pg_authid.rolpassword`). The
        // management connection is the container superuser. `-tA` yields the bare
        // verifier on stdout; an absent role or a NULL password yields empty output.
        let sql = format!(
            "SELECT COALESCE(rolpassword, '') FROM pg_authid WHERE rolname = '{}';",
            sql_lit(username)
        );
        self.management_tuples_command(&sql)
    }

    fn terminate_user_sessions_command(
        &self,
        username: &str,
    ) -> std::result::Result<String, ProviderError> {
        // Superuser terminates the role's backends, never its own (`pid <>
        // pg_backend_pid()` keeps the management session alive). `-tA` prints the
        // count of backends signalled (death is asynchronous).
        let sql = format!(
            "SELECT count(*)::text FROM (SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{}' AND pid <> pg_backend_pid()) AS terminated;",
            sql_lit(username)
        );
        self.management_tuples_command(&sql)
    }

    fn disable_login_command(&self, username: &str) -> std::result::Result<String, ProviderError> {
        let ident = pg_quote_ident(username)?;
        self.management_sql_command(&format!("ALTER ROLE {ident} WITH NOLOGIN;"))
    }

    fn apply_preset_command(
        &self,
        username: &str,
        preset: RolePreset,
        default_privileges_owner: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let ident = pg_quote_ident(username)?;
        let owner = default_privileges_owner.map(pg_quote_ident).transpose()?;
        // Declarative via group membership, not per-user object grants. Ensure the
        // reserved preset groups exist and carry their privileges, then set the
        // role's membership to exactly one group — revoking the others first so a
        // *lower* preset (readwrite -> readonly) actually drops the higher level.
        // Direct grants the customer made on the role are never revoked here, so
        // they survive; the platform-managed level is only ever the group
        // membership. All in one transaction.
        let ensure = pg_preset_groups_ensure_sql(owner.as_deref())?;
        let membership = pg_preset_membership_sql(&ident, preset)?;
        self.management_sql_command(&format!(
            "BEGIN;\n{ensure}{membership}\nCOMMENT ON ROLE {ident} IS 'gfs-preset:{}';\nCOMMIT;",
            preset.as_str()
        ))
    }

    fn share_reads_command(
        &self,
        username: &str,
        readers: &[String],
    ) -> std::result::Result<String, ProviderError> {
        pg_quote_ident(username)?;
        let mut reader_literals = Vec::with_capacity(readers.len());
        for reader in readers {
            pg_quote_ident(reader)?;
            reader_literals.push(format!("'{}'", sql_lit(reader)));
        }
        if reader_literals.is_empty() {
            return Err(ProviderError::InvalidParams(
                "share_reads needs at least one reader".into(),
            ));
        }
        let user = sql_lit(username);
        let readers = reader_literals.join(", ");
        self.management_sql_command(&format!(
            "DO $share_reads$\n\
             DECLARE readers text; owned regclass;\n\
             BEGIN\n\
             SELECT string_agg(pg_catalog.quote_ident(rolname), ', ' ORDER BY rolname) INTO readers \
             FROM pg_catalog.pg_roles WHERE rolname IN ({readers}) AND rolname <> '{user}';\n\
             IF readers IS NULL OR NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = '{user}') THEN RETURN; END IF;\n\
             EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT SELECT ON TABLES TO %s', '{user}', readers);\n\
             EXECUTE pg_catalog.format('ALTER DEFAULT PRIVILEGES FOR ROLE %I GRANT SELECT ON SEQUENCES TO %s', '{user}', readers);\n\
             FOR owned IN SELECT c.oid::regclass FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_roles r ON r.oid = c.relowner \
             WHERE r.rolname = '{user}' AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') LOOP\n\
             EXECUTE pg_catalog.format('GRANT SELECT ON %s TO %s', owned, readers);\n\
             END LOOP;\n\
             END $share_reads$;"
        ))
    }

    fn bootstrap_deploy_env_command(
        &self,
        spec: &DeployEnvSpec,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let owner = pg_quote_ident(&spec.owner)?;
        let group = pg_quote_ident(&spec.group)?;
        let database = pg_quote_ident(&spec.database)?;
        // Hardened + transactional. The owner is LOGIN NOSUPERUSER
        // NOCREATEROLE NOCREATEDB and is NOT made the database owner — it keeps
        // `public` (explicit USAGE,CREATE + CONNECT, since roles don't inherit
        // CONNECT once PUBLIC's default is revoked) but cannot DROP DATABASE or
        // escalate. `public` itself is left at the engine default (PG15+ already
        // denies CREATE to PUBLIC — no manual REVOKE). Future owner objects flow
        // to the group via role-scoped default privileges (fixes v2 gap R5).
        let sql = format!(
            "BEGIN;\n\
             CREATE ROLE {group} NOLOGIN;\n\
             GRANT USAGE ON SCHEMA public TO {group};\n\
             CREATE ROLE {owner} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD '{pw}';\n\
             GRANT CONNECT ON DATABASE {database} TO {owner};\n\
             GRANT USAGE, CREATE ON SCHEMA public TO {owner};\n\
             GRANT {group} TO {owner};\n\
             ALTER DEFAULT PRIVILEGES FOR ROLE {owner} IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {group};\n\
             ALTER DEFAULT PRIVILEGES FOR ROLE {owner} IN SCHEMA public GRANT USAGE, SELECT ON SEQUENCES TO {group};\n\
             COMMIT;",
            pw = sql_lit(&password_verifier(&spec.owner_password)),
        );
        let bootstrap = Self::management_stdin_command(sql);
        // Confine the management superuser (`${POSTGRES_USER}`) to the container's
        // loopback exec seam. It is the platform's management root and is never
        // handed to a client, so even a leaked credential must not reach the
        // database over the exposed endpoint. pg_hba is not settable via SQL, so
        // rewrite it in the running instance: prepend loopback allow rules + a
        // non-loopback reject for the management role ahead of the catch-all
        // (pg_hba is first-match), preserving the file's owner/perms via an
        // in-place truncate, then reload. Client roles (the owner + created users)
        // fall through to the catch-all and keep authenticating over the endpoint.
        // Idempotent (guarded by a marker) and fail-closed (`set -e`).
        let reload = self.management_sql_command("SELECT pg_reload_conf();")?;
        let show_hba_file = self.management_tuples_command("SHOW hba_file")?;
        Ok(StdinCommand {
            command: format!(
                "set -e\n{}\nHBA=\"$({show_hba_file})\"\n{RESTRICT_MGMT_ROLE_TO_LOOPBACK}\n{reload}\n",
                bootstrap.command
            ),
            stdin: bootstrap.stdin,
        })
    }

    fn grant_command(&self, spec: &GrantSpec) -> std::result::Result<String, ProviderError> {
        let stmts = pg_privilege_change_sql(
            PrivilegeChange::Grant,
            &spec.role,
            &spec.object,
            &spec.privileges,
            spec.with_grant_option,
            false,
            spec.apply_to_future.as_deref(),
        )?;
        // Transactional so a multi-statement grant (+ optional default-privileges
        // line) is atomic — no partial grant on failure (fixes v2 gap).
        self.management_sql_command(&format!("BEGIN;\n{stmts}\nCOMMIT;"))
    }

    fn revoke_command(&self, spec: &RevokeSpec) -> std::result::Result<String, ProviderError> {
        let stmts = pg_privilege_change_sql(
            PrivilegeChange::Revoke,
            &spec.role,
            &spec.object,
            &spec.privileges,
            false,
            spec.cascade,
            None,
        )?;
        self.management_sql_command(&format!("BEGIN;\n{stmts}\nCOMMIT;"))
    }

    fn list_privileges_command(&self, role: &str) -> std::result::Result<String, ProviderError> {
        // Validate the identifier even though the query filters by a quoted
        // literal — defence-in-depth (rejects anything outside the ident set).
        pg_quote_ident(role)?;
        // Live read from the engine catalog (authoritative; no cached mirror). Table
        // + sequence grants come from `information_schema.role_*_grants`; schema
        // + database grants are expanded from their ACLs via `aclexplode`. `-tA`
        // + `json_agg` → clean JSON parsed into `Vec<ObjectPrivilege>`. Never a
        // secret. `grantee` is matched against a quoted literal.
        let grantee = sql_lit(role);
        let sql = format!(
            "SELECT COALESCE(json_agg(row_to_json(p) ORDER BY p.object_type, p.object_name, p.privilege), '[]'::json) FROM (\n\
               SELECT 'table'::text AS object_type, table_schema || '.' || table_name AS object_name, lower(privilege_type) AS privilege, (is_grantable = 'YES') AS grantable \
                 FROM information_schema.role_table_grants WHERE grantee = '{grantee}'\n\
             UNION ALL\n\
               SELECT 'sequence'::text, object_schema || '.' || object_name, lower(privilege_type), (is_grantable = 'YES') \
                 FROM information_schema.role_usage_grants WHERE grantee = '{grantee}' AND object_type = 'SEQUENCE'\n\
             UNION ALL\n\
               SELECT 'schema'::text, n.nspname, lower(a.privilege_type), a.is_grantable \
                 FROM pg_namespace n, aclexplode(n.nspacl) a JOIN pg_roles r ON r.oid = a.grantee \
                 WHERE r.rolname = '{grantee}'\n\
             UNION ALL\n\
               SELECT 'database'::text, d.datname, lower(a.privilege_type), a.is_grantable \
                 FROM pg_database d, aclexplode(d.datacl) a JOIN pg_roles r ON r.oid = a.grantee \
                 WHERE r.rolname = '{grantee}' AND d.datname = current_database()\n\
             ) p;"
        );
        self.management_tuples_command(&sql)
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
            "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (
                SELECT
                    oid::bigint as id,
                    nspname as name,
                    pg_get_userbyid(nspowner) as owner
                FROM pg_namespace
                WHERE nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
                    AND nspname NOT LIKE 'pg_temp_%'
                    AND nspname NOT LIKE 'pg_toast_temp_%'
                ORDER BY nspname
            ) t;"
                .to_string(),
        );

        // Tables query - returns JSON array of tables with metadata
        queries.insert(
            "tables".to_string(),
            "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (
                SELECT
                    c.oid::bigint as id,
                    n.nspname as schema,
                    c.relname as name,
                    false as rls_enabled,
                    false as rls_forced,
                    COALESCE(pg_total_relation_size(c.oid), 0) as bytes,
                    COALESCE(pg_size_pretty(pg_total_relation_size(c.oid)), '0 bytes') as size,
                    COALESCE(s.n_live_tup, 0)::bigint as live_rows_estimate,
                    COALESCE(s.n_dead_tup, 0)::bigint as dead_rows_estimate,
                    obj_description(c.oid, 'pg_class') as comment,
                    COALESCE((
                        SELECT json_agg(json_build_object(
                            'table_id', c.oid::bigint, 'name', a.attname,
                            'schema', n.nspname, 'table_name', c.relname
                        ) ORDER BY k.ord)
                        FROM pg_constraint con
                        CROSS JOIN LATERAL unnest(con.conkey) WITH ORDINALITY AS k(attnum, ord)
                        JOIN pg_attribute a ON a.attrelid = con.conrelid AND a.attnum = k.attnum
                        WHERE con.conrelid = c.oid AND con.contype = 'p'
                    ), '[]'::json) as primary_keys,
                    COALESCE((
                        SELECT json_agg(json_build_object(
                            'id', con.oid::bigint, 'constraint_name', con.conname,
                            'source_schema', sn.nspname, 'source_table_name', sc.relname,
                            'source_column_name', sa.attname,
                            'target_table_schema', tn.nspname, 'target_table_name', tc.relname,
                            'target_column_name', ta.attname
                        ) ORDER BY con.conname, k.ord)
                        FROM pg_constraint con
                        JOIN pg_class sc ON sc.oid = con.conrelid
                        JOIN pg_namespace sn ON sn.oid = sc.relnamespace
                        CROSS JOIN LATERAL unnest(con.conkey, con.confkey) WITH ORDINALITY AS k(src, tgt, ord)
                        JOIN pg_attribute sa ON sa.attrelid = con.conrelid AND sa.attnum = k.src
                        JOIN pg_class tc ON tc.oid = con.confrelid
                        JOIN pg_namespace tn ON tn.oid = tc.relnamespace
                        JOIN pg_attribute ta ON ta.attrelid = con.confrelid AND ta.attnum = k.tgt
                        WHERE (con.conrelid = c.oid OR con.confrelid = c.oid) AND con.contype = 'f'
                    ), '[]'::json) as relationships
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                LEFT JOIN pg_stat_user_tables s ON s.relid = c.oid
                WHERE c.relkind IN ('r', 'p')
                    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
                ORDER BY n.nspname, c.relname
            ) t;"
                .to_string(),
        );

        // Columns query - returns JSON array of columns with full metadata
        queries.insert(
            "columns".to_string(),
            "SELECT COALESCE(json_agg(row_to_json(t)), '[]'::json)::text FROM (
                SELECT
                    format('%s.%s.%s', table_schema, table_name, column_name) as id,
                    (
                        SELECT c.oid::bigint
                        FROM pg_class c
                        JOIN pg_namespace n ON n.oid = c.relnamespace
                        WHERE n.nspname = cols.table_schema AND c.relname = cols.table_name
                    ) as table_id,
                    table_schema as schema,
                    table_name as \"table\",
                    column_name as name,
                    ordinal_position,
                    udt_name as data_type,
                    udt_name as format,
                    (
                        SELECT format_type(a.atttypid, a.atttypmod)
                        FROM pg_attribute a
                        JOIN pg_class c ON c.oid = a.attrelid
                        JOIN pg_namespace n ON n.oid = c.relnamespace
                        WHERE n.nspname = cols.table_schema
                            AND c.relname = cols.table_name
                            AND a.attname = cols.column_name
                    ) as full_type,
                    COALESCE(is_identity = 'YES', false) as is_identity,
                    identity_generation as identity_generation,
                    COALESCE(is_generated = 'ALWAYS', false) as is_generated,
                    COALESCE(is_nullable = 'YES', false) as is_nullable,
                    COALESCE(is_updatable = 'YES', false) as is_updatable,
                    EXISTS (
                        SELECT 1
                        FROM pg_index i
                        JOIN pg_class ic ON ic.oid = i.indrelid
                        JOIN pg_namespace ins ON ins.oid = ic.relnamespace
                        JOIN pg_attribute ia ON ia.attrelid = i.indrelid AND ia.attnum = i.indkey[0]
                        WHERE ins.nspname = cols.table_schema
                            AND ic.relname = cols.table_name
                            AND ia.attname = cols.column_name
                            AND i.indisunique
                            AND i.indnkeyatts = 1
                            AND i.indpred IS NULL
                            AND i.indexprs IS NULL
                    ) as is_unique,
                    NULL as \"check\",
                    CASE
                        WHEN column_default IS NULL THEN NULL
                        ELSE to_jsonb(column_default)
                    END as default_value,
                    '[]'::json as enums,
                    NULL as comment
                FROM information_schema.columns cols
                WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
                ORDER BY table_schema, table_name, ordinal_position
            ) t;"
                .to_string(),
        );

        // Indexes query - returns JSON array of indexes, primary keys and
        // UNIQUE constraints included (they are backed by one).
        queries.insert(
            "indexes".to_string(),
            "SELECT COALESCE(json_agg(row_to_json(t) ORDER BY t.schema, t.name), '[]'::json)::text FROM (
                SELECT
                    i.indexrelid::bigint as id,
                    i.indrelid::bigint as table_id,
                    n.nspname as schema,
                    ic.relname as name,
                    i.indisunique as is_unique,
                    i.indisprimary as is_primary,
                    pg_get_indexdef(i.indexrelid) as index_definition,
                    am.amname as access_method,
                    (SELECT json_agg(pg_get_indexdef(i.indexrelid, k.ord::int, true) ORDER BY k.ord)
                        FROM generate_series(1, i.indnkeyatts) AS k(ord)) as columns,
                    obj_description(i.indexrelid, 'pg_class') as comment
                FROM pg_index i
                JOIN pg_class ic ON ic.oid = i.indexrelid
                JOIN pg_namespace n ON n.oid = ic.relnamespace
                JOIN pg_am am ON am.oid = ic.relam
                WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')
                    AND n.nspname NOT LIKE 'pg_toast%'
            ) t;"
                .to_string(),
        );

        // Views query - returns JSON array of views. Their columns already come
        // from the columns query; this names the relations they belong to.
        queries.insert(
            "views".to_string(),
            "SELECT COALESCE(json_agg(row_to_json(t) ORDER BY t.schema, t.name), '[]'::json)::text FROM (
                SELECT
                    c.oid::bigint as id,
                    n.nspname as schema,
                    c.relname as name,
                    pg_relation_is_updatable(c.oid, false) <> 0 as is_updatable,
                    obj_description(c.oid, 'pg_class') as comment
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                WHERE c.relkind = 'v'
                    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            ) t;"
                .to_string(),
        );

        queries.insert(
            "materialized_views".to_string(),
            "SELECT COALESCE(json_agg(row_to_json(t) ORDER BY t.schema, t.name), '[]'::json)::text FROM (
                SELECT
                    c.oid::bigint as id,
                    n.nspname as schema,
                    c.relname as name,
                    c.relispopulated as is_populated,
                    obj_description(c.oid, 'pg_class') as comment
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                WHERE c.relkind = 'm'
                    AND n.nspname NOT IN ('pg_catalog', 'information_schema')
            ) t;"
                .to_string(),
        );

        queries
    }

    fn container(&self) -> Option<&dyn ContainerProvider> {
        Some(self)
    }
}

impl ContainerProvider for PostgresqlProvider {
    fn definition(&self) -> ComputeDefinition {
        let mut def = Self::definition_impl();
        def.args = self
            .default_args()
            .into_iter()
            .flat_map(|a| [a.name, a.value])
            .collect();
        def
    }

    fn default_port(&self) -> u16 {
        5432
    }

    fn default_args(&self) -> Vec<DatabaseProviderArg> {
        Self::default_args_impl()
    }

    /// PostgreSQL takes runtime settings as repeated `-c name=value` flags; the
    /// last occurrence wins, so these (appended after the defaults) override
    /// `default_args` (e.g. `max_connections=200`).
    fn render_param_overrides(
        &self,
        params: &std::collections::BTreeMap<String, String>,
    ) -> Vec<DatabaseProviderArg> {
        params
            .iter()
            .map(|(k, v)| DatabaseProviderArg {
                name: "-c".into(),
                value: format!("{k}={v}"),
            })
            .collect()
    }

    /// One connection per 32 MiB of the class. Measured on a 1 GiB cap: 50
    /// sessions sorting at once OOM-killed the server; 32 each holding a 15 MB
    /// in-memory sort (with work_mem at 16MB) peaked at 799 MiB. The floor
    /// keeps a tiny declaration bootable (superuser_reserved_connections is 3).
    ///
    /// work_mem is the same in every class because each connection's share of
    /// memory is. It bounds each sort or hash node, and a hash may use twice
    /// that (hash_mem_multiplier 2), so one join can hold several multiples.
    /// Measured on 512 MiB to 4 GiB caps, with every slot running the same
    /// query: at 16MB a three-table hash join was OOM-killed short of the slot
    /// count (9 of 16 at 512 MiB, 19 of 32 at 1 GiB), as was a hash aggregate
    /// at 32MB in every class. At 4MB sort, hash aggregate and window survived
    /// every slot, and so did the join at 512 MiB and 1 GiB. Below 4MB a sort
    /// goes external and uses more memory, not less (25 vs 13.5 MiB), and a
    /// lazy clone's join on locally copied plus foreign tables still hashes at
    /// 4MB.
    fn params_for_resources(
        &self,
        resources: &ComputeResources,
    ) -> std::collections::BTreeMap<String, String> {
        let max_connections = (resources.memory_mb / 32).max(10);
        [
            ("max_connections".to_string(), max_connections.to_string()),
            ("work_mem".to_string(), "4MB".to_string()),
        ]
        .into()
    }

    fn default_signal(&self) -> u32 {
        SIGTERM
    }

    fn prepare_for_snapshot(&self, _params: &ConnectionParams) -> Result<Vec<String>> {
        // Use TCP (127.0.0.1) + env vars so the command works when run via docker exec as root.
        // Peer auth would fail for root; password auth over TCP works.
        Ok(vec![format!(
            r#"{MANAGEMENT_SEARCH_PATH_PIN} {MANAGEMENT_PASSWORD_FILE} psql -h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -c "CHECKPOINT;""#
        )])
    }

    fn data_dir_owner(&self) -> Option<&'static str> {
        Some("postgres:postgres")
    }

    fn container_startup_probes(&self) -> &'static [&'static str] {
        &[
            "pg_isready -h 127.0.0.1 -U \"$POSTGRES_USER\" -d \"$POSTGRES_DB\" >/dev/null",
            concat!(
                management_search_path_pin!(),
                " ",
                management_password_file!(),
                r#" psql -h 127.0.0.1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -v ON_ERROR_STOP=1 -c "SELECT 1;" >/dev/null"#
            ),
        ]
    }

    fn export_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
    ) -> std::result::Result<ExportSpec, ProviderError> {
        let (user, password, db) = conn_creds(params)?;

        let (pg_format, filename, schema_only) = match format {
            "sql" => ("plain", "export.sql", false),
            "custom" => ("custom", "export.dump", false),
            "schema" => ("plain", "schema.sql", true),
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };

        let schema_flag = if schema_only { " --schema-only" } else { "" };

        Ok(ExportSpec {
            definition: sidecar_definition(self.definition().image, password, SIDECAR_DATA_DIR),
            command: format!(
                "pg_dump {target} --format={pg_format}{schema_flag} -f /data/{filename}",
                target = sidecar_target(params, user, db),
            ),
            output_filename: filename.to_string(),
        })
    }

    fn import_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<ImportSpec, ProviderError> {
        let (user, password, db) = conn_creds(params)?;

        let target = sidecar_target(params, user, db);
        let file = shell_single_quote(&format!("{SIDECAR_DATA_DIR}/{input_filename}"));

        // One transaction, stopping at the first error: a failed or cut import
        // applies nothing and exits non-zero naming the statement. Without
        // this, psql reports every statement's error and exits 0, and
        // pg_restore carries on past errors, keeping whatever succeeded.
        let command = match format {
            "sql" => {
                format!("psql -v ON_ERROR_STOP=1 --single-transaction {target} -f {file}")
            }
            "custom" => {
                format!("pg_restore --exit-on-error --single-transaction {target} {file}")
            }
            "csv" => format!(
                "psql -v ON_ERROR_STOP=1 --single-transaction {target} {LOAD_CSV_FROM_STDIN} < {file}"
            ),
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };

        Ok(ImportSpec {
            definition: sidecar_definition(self.definition().image, password, SIDECAR_DATA_DIR),
            command,
            input_filename: input_filename.to_string(),
            on_failure: failed_import(format),
        })
    }

    fn import_in_instance(
        &self,
        format: &str,
        _input_filename: &str,
    ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
        // The sidecar's command, with the file on standard input.
        let command = match format {
            "sql" => format!(
                "{MANAGEMENT_PASSWORD_FILE} psql -v ON_ERROR_STOP=1 --single-transaction {IN_INSTANCE_TARGET} -f -"
            ),
            "custom" => format!(
                "{MANAGEMENT_PASSWORD_FILE} pg_restore --exit-on-error --single-transaction {IN_INSTANCE_TARGET}"
            ),
            "csv" => format!(
                "{MANAGEMENT_PASSWORD_FILE} psql -v ON_ERROR_STOP=1 --single-transaction {IN_INSTANCE_TARGET} {LOAD_CSV_FROM_STDIN}"
            ),
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };
        Ok(Some(InInstanceImport {
            command,
            on_failure: failed_import(format),
        }))
    }

    fn export_in_instance(
        &self,
        format: &str,
    ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
        let (pg_format, filename, schema_flag) = match format {
            "sql" => ("plain", "export.sql", ""),
            "custom" => ("custom", "export.dump", ""),
            "schema" => ("plain", "schema.sql", " --schema-only"),
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };
        Ok(Some(InInstanceExport {
            command: format!(
                "{MANAGEMENT_PASSWORD_FILE} pg_dump {IN_INSTANCE_TARGET} --format={pg_format}{schema_flag}"
            ),
            output_filename: filename.to_string(),
        }))
    }

    // -----------------------------------------------------------------------
    // Lazy clone (RFC 008)
    // -----------------------------------------------------------------------

    fn clone_bootstrap_spec(
        &self,
        local: &ConnectionParams,
        remote: &RemoteSource,
    ) -> std::result::Result<CloneSpec, ProviderError> {
        let (user, password, db) = conn_creds(local)?;

        let bootstrap_sql = build_clone_bootstrap_sql(remote);
        if bootstrap_sql.lines().any(|line| line == CLONE_DELIMITER) {
            return Err(ProviderError::InvalidParams(format!(
                "the remote's connection details cannot hold a line that reads {CLONE_DELIMITER}"
            )));
        }

        // Step 1 — FAITHFUL schema: dump the remote's DDL (tables, triggers,
        // functions, indexes, constraints, sequences, types) and replay it onto
        // the local clone, so the source's real objects exist as real local heap
        // tables. The `gfs` copy-on-read extension then serves each one lazily via
        // its planner hook (no overlay views or INSTEAD OF triggers).
        // `--no-owner --no-privileges` avoids depending on remote roles;
        // restrict to the requested schemas when given.
        let schema_flags = remote
            .schemas
            .iter()
            .map(|s| format!(" -n {}", shell_single_quote(s)))
            .collect::<String>();
        let ssl_env = remote
            .sslmode
            .as_ref()
            .map(|m| format!("PGSSLMODE={} ", shell_single_quote(m)))
            .unwrap_or_default();
        let dump = format!(
            "{ssl_env}PGCONNECT_TIMEOUT=15 PGPASSWORD={rpass} pg_dump -h {rhost} -p {rport} -U {ruser} -d {rdb} --schema-only --no-owner --no-privileges{schemas} -f {DUMP_PATH}",
            ssl_env = ssl_env,
            // Every remote-supplied field is single-quoted. These arrive from a
            // user-controlled `--from` URL and are interpolated into a string that
            // is handed to `sh -c` in the task pod, so an unquoted one is arbitrary
            // command execution in the pod whose address is written into the sealed
            // database's pg_hba.conf moments later. `rport` is a u16 and cannot
            // carry a metacharacter.
            rpass = shell_single_quote(&remote.password),
            rhost = shell_single_quote(&remote.host),
            rport = remote.port,
            ruser = shell_single_quote(&remote.user),
            rdb = shell_single_quote(&remote.dbname),
            schemas = schema_flags,
        );

        // Step 1b — sanitize the dump for cross-version replay. A pg_dump client
        // >= 17 unconditionally emits `SET transaction_timeout = 0;` in the header,
        // but that GUC only exists on a server >= 17. Replaying it onto an older
        // local server raises "unrecognized configuration parameter" — harmless to
        // the schema, noisy in the logs, and fatal if anything ever tightens the
        // replay to ON_ERROR_STOP. Strip the line; it is irrelevant to a DDL replay.
        let sanitize = format!("sed -i '/^SET transaction_timeout/d' {DUMP_PATH}");

        // Step 2 — replay the faithful schema into the LOCAL database. Best-effort
        // (no ON_ERROR_STOP): an object that can't be recreated locally (e.g. a
        // missing extension) is skipped, and its table is later skipped during
        // copy-on-read registration, rather than aborting the whole clone.
        let replay = format!(
            "{MANAGEMENT_SEARCH_PATH_PIN} psql -h {host} -p {port} -U {user} -d {db} -f {DUMP_PATH} || true",
            host = local.host,
            port = local.port,
            user = user,
            db = db,
        );

        // Step 3 — bootstrap the FDW + register each table for copy-on-read with the
        // `gfs` planner-hook extension (fed via a quoted heredoc; no shell expansion
        // inside). ON_ERROR_STOP=1 so a real failure fails the clone.
        let bootstrap = format!(
            "{MANAGEMENT_SEARCH_PATH_PIN} psql -h {host} -p {port} -U {user} -d {db} -v ON_ERROR_STOP=1 <<'{CLONE_DELIMITER}'\n{sql}\n{CLONE_DELIMITER}\n",
            host = local.host,
            port = local.port,
            user = user,
            db = db,
            sql = bootstrap_sql,
        );

        // Step 1c — wait for the clone to actually ACCEPT QUERIES before replaying
        // onto it. The engine's port can be open (and the framework's TCP readiness
        // probe satisfied) while postgres is still starting up, especially under
        // host load -- replaying then fails with "connection refused". Poll a real
        // SELECT 1 (same creds as the replay, via the sidecar's PGPASSWORD).
        let wait_clone = format!(
            "for i in $(seq 1 120); do if {MANAGEMENT_SEARCH_PATH_PIN} PGCONNECT_TIMEOUT=5 psql -h {host} -p {port} -U {user} -d {db} -c 'SELECT 1' >/dev/null 2>&1; then break; fi; sleep 1; done",
            host = local.host,
            port = local.port,
            user = user,
            db = db,
        );

        let command = format!(
            // The scratch directory is created before the dump and removed after the
            // bootstrap, success or failure -- it lives on the customer's data volume,
            // so a dump left behind is their quota consumed for nothing.
            "set -e\n\
             export PGCONNECT_TIMEOUT=15\n\
             mkdir -p {DUMP_DIR}\n\
             trap 'rm -f {DUMP_PATH}' EXIT\n\
             {wait_clone}\n{dump}\n{sanitize}\n{replay}\n{bootstrap}"
        );

        Ok(CloneSpec {
            definition: sidecar_definition(self.definition().image, password, SIDECAR_DATA_DIR),
            command,
            scratch_dir: DUMP_DIR.to_string(),
        })
    }

    fn supports_lazy_clone(&self) -> bool {
        true
    }

    fn lazy_clone_detach_in_instance_commands(
        &self,
    ) -> std::result::Result<Vec<String>, ProviderError> {
        const DETACH: &[&str] = &[
            "DROP SERVER IF EXISTS gfs_remote_srv CASCADE",
            "UPDATE gfs.clone_source SET whole_cached = true, no_partial = true \
             WHERE EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'gfs')",
        ];
        DETACH
            .iter()
            .map(|sql| self.psql_inline_instance_command(sql))
            .collect()
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        const DELIM: &str = "GFS_SQL_EOF";
        let body = gfs_domain::utils::shell::sql_heredoc_body(DELIM, sql)?;
        // Target an explicit database when given (`gfs query --database`), else the
        // container's configured POSTGRES_DB.
        let db = match database.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => gfs_domain::utils::shell::shell_single_quote(name),
            None => r#""$POSTGRES_DB""#.to_string(),
        };
        Ok(format!(
            r#"{MANAGEMENT_PASSWORD_FILE} psql -h 127.0.0.1 -U "$POSTGRES_USER" -d {db} -v ON_ERROR_STOP=1 -c "{body}""#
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
        Ok(StdinCommand {
            command: Self::psql_stdin_instance_command(database),
            stdin: sql.to_string(),
        })
    }

    /// Authenticates the way [`DatabaseProvider::query_client_command`]'s
    /// session does, with the role's own username and password, and connects
    /// over loopback TCP inside the instance like the administrative command,
    /// so it works whether pg_hba trusts loopback or requires a password.
    /// It is a real login (session_user is the role): unlike `SET ROLE`, the
    /// SQL cannot `RESET ROLE` back to the administrative user. `-w` turns a
    /// rejected password into an error instead of a prompt. The password is
    /// the first line of stdin, read into `PGPASSWORD`, and psql reads the SQL
    /// from the rest: neither is ever an argument of the exec.
    fn query_in_instance_stdin_command_as(
        &self,
        sql: &str,
        database: Option<&str>,
        login: &RoleLogin<'_>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let username = login.shell_quoted_username()?;
        let stdin = login.stdin_with(sql)?;
        // -d also takes a connection string, whose user= replaces the role; PGDATABASE does not.
        let db = instance_database_argument(database);
        let key = restrict_key()?;
        Ok(StdinCommand {
            command: format!(
                r#"IFS= read -r PGPASSWORD && export PGPASSWORD && PGDATABASE={db} psql -X -w -h 127.0.0.1 -U {username} -v ON_ERROR_STOP=1 -c '\restrict {key}' -f -"#
            ),
            stdin,
        })
    }

    fn schema_extraction_spec(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        let (user, password, db) = conn_creds(params)?;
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
        let indexes_q = queries
            .get("indexes")
            .ok_or_else(|| ProviderError::InvalidParams("missing indexes query".into()))?;
        let views_q = queries
            .get("views")
            .ok_or_else(|| ProviderError::InvalidParams("missing views query".into()))?;
        let materialized_views_q = queries.get("materialized_views").ok_or_else(|| {
            ProviderError::InvalidParams("missing materialized views query".into())
        })?;

        // Run schema extraction inside a container (no psql on host required).
        // Output uses delimiters for parsing.
        //
        // `set -e`: a metadata query that fails ends the script with psql's
        // error and a non-zero exit. Without it the next `echo` ran, the
        // section came out empty, and extraction reported success with no
        // tables.
        //
        // The trailing `pg_dump … || true` is deliberate: `pg_dump` is the
        // fragile step (client/server version skew, large schemas, partial
        // permissions). Without `|| true`, a dump failure would propagate a
        // non-zero exit and make `ExtractSchemaUseCase` discard the metadata it
        // already captured — leaving the commit with no stored schema (the exact
        // bug this path fixes). `|| true` degrades a dump failure to an empty DDL
        // while keeping metadata-driven `schema show`/`schema diff` working.
        let command = format!(
            r#"set -e
echo "GFS_SCHEMA_VERSION"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "SELECT version();"
echo "GFS_SCHEMA_SCHEMAS"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "$(cat <<'SCHEMAS_EOF'
{schemas_query}
SCHEMAS_EOF
)"
echo "GFS_SCHEMA_TABLES"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "$(cat <<'TABLES_EOF'
{tables_query}
TABLES_EOF
)"
echo "GFS_SCHEMA_COLUMNS"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "$(cat <<'COLUMNS_EOF'
{columns_query}
COLUMNS_EOF
)"
echo "GFS_SCHEMA_INDEXES"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "$(cat <<'INDEXES_EOF'
{indexes_query}
INDEXES_EOF
)"
echo "GFS_SCHEMA_VIEWS"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "$(cat <<'VIEWS_EOF'
{views_query}
VIEWS_EOF
)"
echo "GFS_SCHEMA_MATERIALIZED_VIEWS"
{pin} {password_file} psql -h {host} -p {port} -U {user} -d {db} -t -A -c "$(cat <<'MATERIALIZED_VIEWS_EOF'
{materialized_views_query}
MATERIALIZED_VIEWS_EOF
)"
echo "GFS_SCHEMA_DDL"
{password_file} pg_dump -h {host} -p {port} -U {user} -d {db} --schema-only --no-owner --no-privileges || true"#,
            pin = MANAGEMENT_SEARCH_PATH_PIN,
            password_file = MANAGEMENT_PASSWORD_FILE,
            host = params.host,
            port = params.port,
            user = user,
            db = db,
            schemas_query = schemas_q,
            tables_query = tables_q,
            columns_query = columns_q,
            indexes_query = indexes_q,
            views_query = views_q,
            materialized_views_query = materialized_views_q,
        );

        Ok(Some(SchemaExtractionSpec {
            definition: sidecar_definition(self.definition().image, password, "/tmp"),
            command,
        }))
    }
}

/// Registers the PostgreSQL provider in `registry` under the name `"postgres"`.
pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(PostgresqlProvider::new()))
}

// ---------------------------------------------------------------------------
// Lazy-clone bootstrap SQL generation
// ---------------------------------------------------------------------------

/// The copy-on-read bootstrap template, kept as a real `.sql` file (proper syntax
/// highlighting / linting). `__PLACEHOLDER__` sentinels are substituted by
/// `build_clone_bootstrap_sql`.
const CLONE_BOOTSTRAP_TMPL: &str = include_str!("clone_bootstrap.sql");

/// The SCRAM-SHA-256 verifier for a role password (RFC 5802 / RFC 7677, via
/// `postgres_protocol`), which Postgres stores as given. The plaintext then never
/// appears in the SQL, and so never in psql's argv or a logged statement. An input
/// that already is a verifier (re-keying from durability) passes through unchanged.
fn password_verifier(password: &str) -> String {
    if is_scram_verifier(password) {
        password.to_string()
    } else {
        postgres_protocol::password::scram_sha_256(password.as_bytes())
    }
}

/// Escape a value for use inside a single-quoted SQL string literal.
fn sql_lit(s: &str) -> String {
    s.replace('\'', "''")
}

/// A value for a libpq keyword/value connection string: single-quoted with `\`
/// and `'` escaped, so a space or a quote stays inside the value and no value
/// can add a keyword of its own.
fn conninfo_value(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Validate a database identifier and wrap it in double quotes for SQL.
/// Rejects anything outside `[A-Za-z0-9_]{1,63}` — closes the identifier
/// injection surface (v2 gap #3). Non-empty, ASCII alnum + underscore only.
fn pg_quote_ident(ident: &str) -> std::result::Result<String, ProviderError> {
    let valid = !ident.is_empty()
        && ident.len() <= 63
        && ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if valid {
        Ok(format!("\"{ident}\""))
    } else {
        Err(ProviderError::InvalidParams(format!(
            "invalid database identifier: {ident:?}"
        )))
    }
}

/// Idempotently ensure the reserved preset **group roles** exist and carry their
/// preset's privilege bundle. Each `gfs_<preset>` group is `CREATE`d NOLOGIN
/// (guarded against re-creation) then granted exactly what [`pg_preset_sql`] would
/// grant a user — but on the group, once. Re-running (every reconcile) re-covers
/// tables created since, so the group's privileges stay current. `owner` (already
/// quoted) scopes the `ALTER DEFAULT PRIVILEGES` so the group also covers the
/// customer's future objects. Semicolon-terminated; the caller wraps it in a
/// transaction. `CREATE ROLE` runs fine inside a transaction (unlike `CREATE
/// DATABASE`), and the guarded `DO` block makes bootstrap idempotent across
/// restored snapshots that already carry the groups.
fn pg_preset_groups_ensure_sql(owner: Option<&str>) -> std::result::Result<String, ProviderError> {
    let mut s = String::from("DO $$\nBEGIN\n");
    for preset in RolePreset::ALL {
        let name = preset.group_role();
        let ident = pg_quote_ident(name)?;
        s.push_str(&format!(
            "  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{}') THEN CREATE ROLE {ident} NOLOGIN; END IF;\n",
            sql_lit(name)
        ));
    }
    s.push_str("END $$;\n");
    for preset in RolePreset::ALL {
        let ident = pg_quote_ident(preset.group_role())?;
        s.push_str(&pg_preset_sql(&ident, preset, owner));
        s.push('\n');
    }
    Ok(s)
}

/// Set the already-quoted login role `ident`'s platform-managed level to exactly
/// `preset`, expressed as **group membership**. Revokes membership in every preset
/// group first (so a downgrade actually drops the higher level), then grants the
/// one target group. This never touches direct object grants on the role, so any
/// privilege the customer granted the user via raw SQL survives a reconcile — the
/// whole point of the group model. The role inherits the group's privileges
/// (roles are `INHERIT` by default). Semicolon-terminated; the caller wraps it in
/// the same transaction as [`pg_preset_groups_ensure_sql`].
fn pg_preset_membership_sql(
    ident: &str,
    preset: RolePreset,
) -> std::result::Result<String, ProviderError> {
    let mut quoted = Vec::with_capacity(PRESET_GROUP_ROLES.len());
    for g in PRESET_GROUP_ROLES {
        quoted.push(pg_quote_ident(g)?);
    }
    let target = pg_quote_ident(preset.group_role())?;
    Ok(format!(
        "REVOKE {} FROM {ident};\nGRANT {target} TO {ident};",
        quoted.join(", ")
    ))
}

/// The allow-listed grant bundle for `preset`, applied to the already-quoted
/// role `ident` on schema `public`. Semicolon-terminated; the caller wraps the
/// bundle in a transaction.
///
/// `owner` (already quoted) is the role whose FUTURE objects the
/// `ALTER DEFAULT PRIVILEGES` lines cover — the customer's `owner` role in a
/// deploy, so a preset user sees the tables the customer creates later. When
/// `None` the defaults are role-scoped to the connecting role (single-node
/// gfs). Without this, presets only cover the connecting admin's future tables
/// — never the customer's — so they behave as one-time snapshots. This
/// matches the deploy bootstrap's `FOR ROLE owner`.
fn pg_preset_sql(ident: &str, preset: RolePreset, owner: Option<&str>) -> String {
    // `FOR ROLE "owner" ` (trailing space) when a deploy owner is supplied.
    let for_role = owner.map(|o| format!("FOR ROLE {o} ")).unwrap_or_default();
    let mut s = format!("GRANT USAGE ON SCHEMA public TO {ident};\n");
    match preset {
        RolePreset::Readonly => {
            s.push_str(&format!(
                "GRANT SELECT ON ALL TABLES IN SCHEMA public TO {ident};\n"
            ));
            s.push_str(&format!(
                "GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO {ident};\n"
            ));
            s.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA public GRANT SELECT ON TABLES TO {ident};\n"
            ));
            s.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA public GRANT SELECT ON SEQUENCES TO {ident};"
            ));
        }
        RolePreset::Readwrite => {
            s.push_str(&format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {ident};\n"
            ));
            s.push_str(&format!(
                "GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {ident};\n"
            ));
            s.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {ident};\n"
            ));
            s.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA public GRANT USAGE, SELECT ON SEQUENCES TO {ident};"
            ));
        }
        RolePreset::Admin => {
            s.push_str(&format!("GRANT CREATE ON SCHEMA public TO {ident};\n"));
            s.push_str(&format!(
                "GRANT ALL PRIVILEGES ON ALL TABLES IN SCHEMA public TO {ident};\n"
            ));
            s.push_str(&format!(
                "GRANT ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public TO {ident};\n"
            ));
            s.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA public GRANT ALL PRIVILEGES ON TABLES TO {ident};\n"
            ));
            s.push_str(&format!(
                "ALTER DEFAULT PRIVILEGES {for_role}IN SCHEMA public GRANT ALL PRIVILEGES ON SEQUENCES TO {ident};"
            ));
        }
    }
    s
}

/// Whether a privilege change is a GRANT or a REVOKE.
#[derive(Clone, Copy)]
enum PrivilegeChange {
    Grant,
    Revoke,
}

/// The uppercase SQL keyword for a single privilege. `All` renders as the full
/// `ALL PRIVILEGES` (though [`pg_privilege_list`] handles the ALL case first).
fn pg_privilege_keyword(p: Privilege) -> &'static str {
    match p {
        Privilege::Select => "SELECT",
        Privilege::Insert => "INSERT",
        Privilege::Update => "UPDATE",
        Privilege::Delete => "DELETE",
        Privilege::Truncate => "TRUNCATE",
        Privilege::References => "REFERENCES",
        Privilege::Trigger => "TRIGGER",
        Privilege::Usage => "USAGE",
        Privilege::Create => "CREATE",
        Privilege::Connect => "CONNECT",
        Privilege::Temporary => "TEMPORARY",
        Privilege::All => "ALL PRIVILEGES",
    }
}

/// Render a privilege set for a `GRANT`/`REVOKE`. If any element is `All`, the
/// whole set collapses to `ALL PRIVILEGES` (PostgreSQL forbids mixing `ALL`
/// with named privileges).
fn pg_privilege_list(privileges: &[Privilege]) -> String {
    if privileges.iter().any(|p| matches!(p, Privilege::All)) {
        return "ALL PRIVILEGES".to_string();
    }
    privileges
        .iter()
        .map(|p| pg_privilege_keyword(*p))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The `ON …` object clause for the non-`Database` variants, with every
/// identifier validated + double-quoted via [`pg_quote_ident`]. `Database` is
/// assembled separately (its name is resolved at runtime).
fn pg_grant_object_clause(obj: &GrantableObject) -> std::result::Result<String, ProviderError> {
    Ok(match obj {
        GrantableObject::Database => {
            return Err(ProviderError::InvalidParams(
                "database object clause is assembled at runtime, not here".into(),
            ));
        }
        GrantableObject::Schema { schema } => format!("ON SCHEMA {}", pg_quote_ident(schema)?),
        GrantableObject::Table { schema, name } => {
            format!(
                "ON TABLE {}.{}",
                pg_quote_ident(schema)?,
                pg_quote_ident(name)?
            )
        }
        GrantableObject::AllTablesInSchema { schema } => {
            format!("ON ALL TABLES IN SCHEMA {}", pg_quote_ident(schema)?)
        }
        GrantableObject::Sequence { schema, name } => format!(
            "ON SEQUENCE {}.{}",
            pg_quote_ident(schema)?,
            pg_quote_ident(name)?
        ),
        GrantableObject::AllSequencesInSchema { schema } => {
            format!("ON ALL SEQUENCES IN SCHEMA {}", pg_quote_ident(schema)?)
        }
    })
}

/// Build the (non-transaction-wrapped) `GRANT`/`REVOKE` statement(s) for a
/// privilege change. Every privilege is re-checked against the object type
/// (allow-list, reject-not-warn), every identifier is `quote_ident`-quoted, and
/// the `Database` scope resolves to the instance's own database at runtime. When
/// `apply_to_future` is `Some(grantor)` (grant, all-in-schema scopes only) a
/// role-scoped `ALTER DEFAULT PRIVILEGES FOR ROLE` line is appended.
fn pg_privilege_change_sql(
    action: PrivilegeChange,
    role: &str,
    object: &GrantableObject,
    privileges: &[Privilege],
    with_grant_option: bool,
    cascade: bool,
    apply_to_future: Option<&str>,
) -> std::result::Result<String, ProviderError> {
    if privileges.is_empty() {
        return Err(ProviderError::InvalidParams(
            "at least one privilege is required".into(),
        ));
    }
    for p in privileges {
        if !p.is_valid_for(object) {
            return Err(ProviderError::InvalidParams(format!(
                "privilege {} is not valid for the target object type",
                pg_privilege_keyword(*p)
            )));
        }
    }
    let role_ident = pg_quote_ident(role)?;
    let privs = pg_privilege_list(privileges);
    let (verb, dir) = match action {
        PrivilegeChange::Grant => ("GRANT", "TO"),
        PrivilegeChange::Revoke => ("REVOKE", "FROM"),
    };
    let suffix = match action {
        PrivilegeChange::Grant if with_grant_option => " WITH GRANT OPTION",
        PrivilegeChange::Revoke if cascade => " CASCADE",
        _ => "",
    };

    let mut sql = match object {
        GrantableObject::Database => format!(
            "DO $$ BEGIN EXECUTE '{verb} {privs} ON DATABASE ' || quote_ident(current_database()) || ' {dir} {role_ident}{suffix}'; END $$;"
        ),
        other => {
            let clause = pg_grant_object_clause(other)?;
            format!("{verb} {privs} {clause} {dir} {role_ident}{suffix};")
        }
    };

    if let Some(grantor) = apply_to_future {
        if matches!(action, PrivilegeChange::Revoke) {
            return Err(ProviderError::InvalidParams(
                "apply_to_future is only valid for grant".into(),
            ));
        }
        let (schema, kind) = match object {
            GrantableObject::AllTablesInSchema { schema } => (schema, "TABLES"),
            GrantableObject::AllSequencesInSchema { schema } => (schema, "SEQUENCES"),
            _ => {
                return Err(ProviderError::InvalidParams(
                    "apply_to_future is only valid for all-tables/all-sequences-in-schema scopes"
                        .into(),
                ));
            }
        };
        let grantor_ident = pg_quote_ident(grantor)?;
        let schema_ident = pg_quote_ident(schema)?;
        sql.push('\n');
        sql.push_str(&format!(
            "ALTER DEFAULT PRIVILEGES FOR ROLE {grantor_ident} IN SCHEMA {schema_ident} GRANT {privs} ON {kind} TO {role_ident};"
        ));
    }

    Ok(sql)
}

/// Build the bootstrap SQL run inside the local GFS database to set up a lazy
/// (copy-on-read) clone of `remote`.
///
/// Installs `postgres_fdw` + `dblink`, imports the remote schema as foreign
/// tables (`gfs_remote_*`), and registers each cloned table with the `gfs`
/// copy-on-read extension. Each cloned table is a REAL local heap (carrying the
/// source's indexes); the extension's `planner_hook` inspects every query's cold
/// plan and, per scan on a registered table, serves it locally, hydrates the
/// matching key range / selective slice, whole-copies a small table, or federates
/// the query to the source. No data is copied at bootstrap time.
///
/// Correctness is the extension's responsibility (it fetches a query's real rows
/// before execution); a source table without a usable unique key is refused
/// loudly at registration rather than served empty. See
/// `crates/extensions/gfs/README.md` for the mechanism — the original overlay-view
/// design was superseded by this planner hook.
fn build_clone_bootstrap_sql(remote: &RemoteSource) -> String {
    // dblink connection string, used only for read-only introspection of the
    // remote (schema/table/key discovery).
    let mut conn = format!(
        "host={} port={} dbname={} user={} password={}",
        conninfo_value(&remote.host),
        remote.port,
        conninfo_value(&remote.dbname),
        conninfo_value(&remote.user),
        conninfo_value(&remote.password),
    );
    if let Some(sslmode) = &remote.sslmode {
        conn.push_str(&format!(" sslmode={}", conninfo_value(sslmode)));
    }

    let sslmode_opt = remote
        .sslmode
        .as_ref()
        .map(|m| format!(", sslmode '{}'", sql_lit(m)))
        .unwrap_or_default();

    // SQL array literal of schemas to mirror, or NULL meaning "all user schemas".
    let schemas_array = if remote.schemas.is_empty() {
        "NULL::text[]".to_string()
    } else {
        let items: Vec<String> = remote
            .schemas
            .iter()
            .map(|s| format!("'{}'", sql_lit(s)))
            .collect();
        format!("ARRAY[{}]::text[]", items.join(", "))
    };

    let template = CLONE_BOOTSTRAP_TMPL;

    template
        .replace("__RHOST__", &sql_lit(&remote.host))
        .replace("__RPORT__", &remote.port.to_string())
        .replace("__RDB__", &sql_lit(&remote.dbname))
        .replace("__RUSER__", &sql_lit(&remote.user))
        .replace("__RPASS__", &sql_lit(&remote.password))
        .replace("__RSSLMODE_OPT__", &sslmode_opt)
        .replace("__CONN__", &sql_lit(&conn))
        .replace("__SCHEMAS_ARRAY__", &schemas_array)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_as_a_role_logs_in_with_that_roles_password_read_from_stdin() {
        let command = PostgresqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", None, &OWNER)
            .expect("command");
        assert!(
            command.command.starts_with(
                r#"IFS= read -r PGPASSWORD && export PGPASSWORD && PGDATABASE="$POSTGRES_DB" psql -X -w -h 127.0.0.1 -U 'owner' "#
            ),
            "{command:?}"
        );
        assert!(command.command.ends_with(" -f -"), "{command:?}");
        assert_eq!(command.stdin, "s3cret\nselect 1");
        for leaked in ["s3cret", "select 1"] {
            assert!(
                !command.command.contains(leaked),
                "{leaked} is in the exec arguments: {command:?}"
            );
        }
        for admin in ["POSTGRES_USER", "POSTGRES_PASSWORD", "pgpass"] {
            assert!(
                !command.command.contains(admin),
                "never the admin ({admin}): {command:?}"
            );
        }
    }

    #[test]
    fn query_as_a_role_locks_psql_commands_with_a_fresh_key_before_reading_the_sql() {
        let key = || {
            let command = PostgresqlProvider::new()
                .query_in_instance_stdin_command_as("\\! id", None, &OWNER)
                .expect("command")
                .command;
            let (_, rest) = command
                .split_once(r"-v ON_ERROR_STOP=1 -c '\restrict ")
                .unwrap_or_else(|| panic!("not restricted: {command}"));
            let (key, tail) = rest.split_once('\'').expect("quoted key");
            assert_eq!(tail, " -f -");
            assert_eq!(key.len(), 32);
            assert!(key.chars().all(|c| c.is_ascii_alphanumeric()), "{key}");
            key.to_string()
        };
        assert_ne!(key(), key(), "a known key would let the SQL unlock psql");
    }

    #[test]
    fn query_as_a_role_never_lets_the_database_name_act_as_a_connection_string() {
        let command = PostgresqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", Some("user=postgres"), &OWNER)
            .expect("command")
            .command;
        assert!(
            command.contains("PGDATABASE='user=postgres' psql "),
            "{command}"
        );
        assert!(!command.contains(" -d "), "{command}");
    }

    const OWNER: RoleLogin<'static> = RoleLogin {
        username: "owner",
        password: "s3cret",
    };

    #[test]
    fn query_as_a_role_quotes_the_login_and_targets_the_given_database() {
        let login = RoleLogin {
            username: "o'wner",
            password: "pa'ss",
        };
        let command = PostgresqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", Some("app"), &login)
            .expect("command");
        assert!(
            command.command.contains(r#"-U 'o'\''wner' "#),
            "{command:?}"
        );
        assert!(command.command.contains("PGDATABASE='app' "), "{command:?}");
        assert_eq!(command.stdin, "pa'ss\nselect 1");
    }

    #[test]
    fn query_as_a_role_refuses_an_empty_role() {
        let login = RoleLogin {
            username: "  ",
            password: "x",
        };
        let error = PostgresqlProvider::new()
            .query_in_instance_stdin_command_as("select 1", None, &login)
            .expect_err("an empty role is refused");
        assert!(matches!(error, ProviderError::InvalidParams(_)), "{error}");
    }

    #[test]
    fn connection_string_defaults_the_user_and_the_database_but_never_the_password() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "localhost".to_string(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let s = provider.connection_string(&params).unwrap();
        assert_eq!(s, "postgresql://postgres:secret@localhost:5432/postgres");
    }

    #[test]
    fn a_missing_or_empty_password_is_an_error_not_the_default_password() {
        let provider = PostgresqlProvider::new();
        for env in [
            vec![],
            vec![("POSTGRES_PASSWORD".to_string(), String::new())],
        ] {
            let params = ConnectionParams {
                host: "localhost".to_string(),
                port: 5432,
                env,
            };
            assert!(matches!(
                provider.connection_string(&params),
                Err(ProviderError::MissingEnvVar(name)) if name == "POSTGRES_PASSWORD"
            ));
            assert!(matches!(
                provider.export_spec(&params, "sql"),
                Err(ProviderError::MissingEnvVar(_))
            ));
            assert!(matches!(
                provider.import_spec(&params, "sql", "dump.sql"),
                Err(ProviderError::MissingEnvVar(_))
            ));
            assert!(matches!(
                provider.schema_extraction_spec(&params),
                Err(ProviderError::MissingEnvVar(_))
            ));
            assert!(matches!(
                provider.clone_bootstrap_spec(&params, &sample_remote()),
                Err(ProviderError::MissingEnvVar(_))
            ));
        }
    }

    #[test]
    fn no_provider_command_falls_back_to_a_default_user_database_or_password() {
        let source = include_str!("postgresql.rs");
        let production = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let fallback = [":-", "postgres"].concat();

        let offending: Vec<&str> = production
            .lines()
            .filter(|line| line.contains(&fallback))
            .collect();

        assert!(offending.is_empty(), "{offending:#?}");
        assert!(!production.contains("PGPASSWORD=\"$"));
        assert!(!production.contains("unwrap_or(DEFAULT_PASSWORD)"));
    }

    #[test]
    fn every_in_instance_login_reads_the_mounted_password_file() {
        use gfs_domain::utils::pgpass::{MANAGEMENT_PGPASS_PATH, PGPASSFILE_ENV};

        assert_eq!(
            MANAGEMENT_PASSWORD_FILE,
            format!("{PGPASSFILE_ENV}={MANAGEMENT_PGPASS_PATH}")
        );
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "127.0.0.1".to_string(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let mut commands = vec![
            provider
                .query_in_instance_command("SELECT 1;", None)
                .unwrap(),
            PostgresqlProvider::psql_stdin_instance_command(None),
            provider.psql_inline_instance_command("SELECT 1").unwrap(),
            provider.management_sql_command("SELECT 1;").unwrap(),
            provider.management_tuples_command("SELECT 1;").unwrap(),
            PostgresqlProvider::management_stdin_command("SELECT 1;".to_string()).command,
            provider
                .schema_extraction_spec(&params)
                .unwrap()
                .unwrap()
                .command,
        ];
        commands.extend(provider.prepare_for_snapshot(&params).unwrap());
        commands.push(provider.container_startup_probes()[1].to_string());

        for command in commands {
            let logins =
                command.matches("psql -h ").count() + command.matches("pg_dump -h ").count();
            assert!(logins > 0, "{command}");
            assert_eq!(
                command.matches(MANAGEMENT_PASSWORD_FILE).count(),
                logins,
                "{command}"
            );
            assert!(!command.contains("PGPASSWORD"), "{command}");
        }
    }

    #[test]
    fn connection_string_uses_env_overrides() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "db.example.com".to_string(),
            port: 15432,
            env: vec![
                ("POSTGRES_USER".to_string(), "myuser".to_string()),
                ("POSTGRES_PASSWORD".to_string(), "secret".to_string()),
                ("POSTGRES_DB".to_string(), "mydb".to_string()),
            ],
        };
        let s = provider.connection_string(&params).unwrap();
        assert_eq!(s, "postgresql://myuser:secret@db.example.com:15432/mydb");
    }

    #[test]
    fn name_and_default_port() {
        let provider = PostgresqlProvider::new();
        assert_eq!(provider.name(), "postgres");
        assert_eq!(provider.default_port(), 5432);
    }

    #[test]
    fn definition_pins_pgdata_to_mounted_data_dir() {
        // PostgreSQL 18's image moved the default PGDATA; pinning PGDATA to the
        // bind-mounted path keeps the data dir consistent across all versions.
        let provider = PostgresqlProvider::new();
        let def = provider.definition();
        let pgdata = def
            .env
            .iter()
            .find(|e| e.name == "PGDATA")
            .expect("PGDATA env var must be set");
        assert_eq!(pgdata.default.as_deref(), Some(CONTAINER_DATA_DIR));
        assert_eq!(def.data_dir.to_string_lossy(), CONTAINER_DATA_DIR);
    }

    #[test]
    fn a_host_without_the_image_is_sent_to_the_image_this_release_published() {
        let definition = PostgresqlProvider::new().definition();

        let published = definition
            .profile
            .published_image
            .expect("the postgres image must say where it is published");

        assert_eq!(
            published.reference_for("gfs-postgres:16"),
            Some(format!(
                "ghcr.io/guepard-corp/gfs-postgres:16-{}",
                env!("CARGO_PKG_VERSION")
            ))
        );
    }

    #[test]
    fn a_sidecar_task_is_sent_to_the_published_image_too() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".into(), "secret".into())],
        };

        let spec = provider
            .schema_extraction_spec(&params)
            .unwrap()
            .expect("postgres provider supports schema extraction");

        assert_eq!(
            spec.definition.profile.published_image,
            provider.definition().profile.published_image
        );
    }

    #[test]
    fn only_the_majors_the_release_publishes_an_image_for_are_supported() {
        assert_eq!(
            PostgresqlProvider::new().supported_versions(),
            ["14", "15", "16", "17", "18"]
        );
    }

    #[test]
    fn supported_versions_non_empty() {
        let provider = PostgresqlProvider::new();
        let versions = provider.supported_versions();
        assert!(!versions.is_empty());
        assert!(versions.contains(&"16".to_string()));
    }

    #[test]
    fn supported_features_contains_tls_and_schema() {
        let provider = PostgresqlProvider::new();
        let features = provider.supported_features();
        let ids: Vec<_> = features.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"tls"));
        assert!(ids.contains(&"schema"));
    }

    #[test]
    fn feature_description_returns_some_for_tls() {
        let provider = PostgresqlProvider::new();
        let desc = provider.feature_description("tls");
        assert!(desc.is_some());
        assert!(desc.unwrap().contains("TLS"));
    }

    #[test]
    fn default_signal_is_sigterm() {
        let provider = PostgresqlProvider::new();
        assert_eq!(provider.default_signal(), SIGTERM);
    }

    #[test]
    fn default_args_non_empty_and_definition_includes_flattened_args() {
        let provider = PostgresqlProvider::new();
        let args = provider.default_args();
        assert!(!args.is_empty());
        assert!(args.iter().all(|a| a.name == "-c"));
        let def = provider.definition();
        assert_eq!(def.args.len(), args.len() * 2);
        assert_eq!(def.args.first(), Some(&"-c".to_string()));
        // First tuning value binds the listener so the container is reachable via
        // the k8s Service/NodePort (a fresh initdb otherwise defaults to localhost).
        assert_eq!(def.args.get(1), Some(&"listen_addresses=*".to_string()));
        assert!(def.args.contains(&"shared_buffers=32MB".to_string()));
    }

    #[test]
    fn prepare_for_snapshot_returns_checkpoint_command_over_tcp() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "localhost".to_string(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let commands = provider.prepare_for_snapshot(&params).unwrap();
        assert_eq!(commands.len(), 1);
        let cmd = &commands[0];
        assert!(
            cmd.contains("PGPASSFILE=/run/guepard/pg/pgpass") && !cmd.contains("PGPASSWORD"),
            "uses the mounted password file"
        );
        assert!(
            cmd.contains("-h 127.0.0.1"),
            "uses TCP to avoid peer auth in docker exec"
        );
        assert!(cmd.contains("$POSTGRES_USER"));
        assert!(cmd.contains("$POSTGRES_DB"));
        assert!(cmd.contains("CHECKPOINT;"));
    }

    #[test]
    fn supported_export_formats_includes_sql_and_custom() {
        let provider = PostgresqlProvider::new();
        let formats = provider.supported_export_formats();
        let ids: Vec<_> = formats.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"sql"));
        assert!(ids.contains(&"custom"));
    }

    #[test]
    fn supported_import_formats_includes_sql_and_custom() {
        let provider = PostgresqlProvider::new();
        let formats = provider.supported_import_formats();
        let ids: Vec<_> = formats.iter().map(|f| f.id.as_str()).collect();
        assert!(ids.contains(&"sql"));
        assert!(ids.contains(&"custom"));
    }

    #[test]
    fn export_spec_sql_produces_pg_dump_plain() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![
                ("POSTGRES_USER".into(), "myuser".into()),
                ("POSTGRES_PASSWORD".into(), "secret".into()),
                ("POSTGRES_DB".into(), "mydb".into()),
            ],
        };
        let spec = provider.export_spec(&params, "sql").unwrap();
        assert!(spec.command.contains("pg_dump"));
        assert!(spec.command.contains("--format=plain"));
        assert!(spec.command.contains("-h '172.17.0.2'"));
        assert!(spec.command.contains("-U 'myuser'"));
        assert!(spec.command.contains("-d 'mydb'"));
        assert_eq!(spec.output_filename, "export.sql");
        assert_eq!(spec.definition.data_dir.to_string_lossy(), "/data");
        assert!(spec.definition.host_data_dir.is_none());
    }

    #[test]
    fn export_spec_custom_produces_pg_dump_custom() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let spec = provider.export_spec(&params, "custom").unwrap();
        assert!(spec.command.contains("--format=custom"));
        assert_eq!(spec.output_filename, "export.dump");
    }

    #[test]
    fn import_spec_sql_produces_psql_command() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![
                ("POSTGRES_USER".into(), "myuser".into()),
                ("POSTGRES_PASSWORD".into(), "secret".into()),
                ("POSTGRES_DB".into(), "mydb".into()),
            ],
        };
        let spec = provider.import_spec(&params, "sql", "import.sql").unwrap();
        assert!(spec.command.contains("psql"));
        assert!(spec.command.contains("-v ON_ERROR_STOP=1"));
        assert!(spec.command.contains("--single-transaction"));
        assert!(spec.command.contains("-f '/data/import.sql'"));
        assert!(spec.command.contains("-h '172.17.0.2'"));
        assert!(spec.command.contains("-U 'myuser'"));
        assert_eq!(spec.input_filename, "import.sql");
    }

    #[test]
    fn import_spec_custom_produces_pg_restore_command() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let spec = provider
            .import_spec(&params, "custom", "import.dump")
            .unwrap();
        assert!(spec.command.contains("pg_restore"));
        assert!(spec.command.contains("--exit-on-error"));
        assert!(spec.command.contains("--single-transaction"));
        assert!(spec.command.contains("/data/import.dump"));
        assert_eq!(spec.input_filename, "import.dump");
    }

    /// The role password reaches the SQL only as a SCRAM verifier, never as text.
    fn assert_password_hashed(cmd: &str, before: &str, plaintext: &str) {
        let verifier = format!("{before}SCRAM-SHA-256$4096:");
        assert!(cmd.contains(&verifier), "expected `{verifier}` in {cmd}");
        assert!(!cmd.contains(plaintext), "plaintext password in {cmd}");
        assert!(
            !cmd.contains(&plaintext.replace('\'', "''")),
            "plaintext password in {cmd}"
        );
    }

    #[test]
    fn a_verifier_passes_through_and_a_plaintext_is_hashed_freshly() {
        let stored = password_verifier("hunter2");
        assert!(is_scram_verifier(&stored));
        assert_eq!(
            password_verifier(&stored),
            stored,
            "re-key must not re-hash"
        );
        assert_ne!(
            password_verifier("hunter2"),
            stored,
            "each hash gets a new salt"
        );
    }

    // The command runs under the instance's POSIX `sh`; this checks what that shell expands.
    #[cfg(unix)]
    #[test]
    fn inline_psql_command_hands_sql_to_psql_unexpanded() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("pwned");
        let sql = format!(
            "SELECT 'a$(touch {m})b`touch {m}`c${{HOME}}d\"e''f'\nSELECT 2",
            m = marker.display()
        );
        let cmd = PostgresqlProvider::new()
            .psql_inline_instance_command(&sql)
            .expect("inline command");
        // A `psql` function prints its last argument instead of connecting.
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                r#"psql() {{ for a; do last="$a"; done; printf %s "$last"; }}; {cmd}"#
            ))
            .output()
            .expect("sh");
        assert_eq!(String::from_utf8_lossy(&out.stdout), sql);
        assert!(!marker.exists(), "the shell ran a command from the SQL");
    }

    #[test]
    fn query_in_instance_command_uses_loopback_and_heredoc() {
        let provider = PostgresqlProvider::new();
        let cmd = provider
            .query_in_instance_command("SELECT 1;", None)
            .expect("query command");
        assert!(cmd.contains("127.0.0.1"));
        assert!(cmd.contains(r#"-U "$POSTGRES_USER""#));
        assert!(cmd.contains(r#"-d "$POSTGRES_DB""#));
        assert!(cmd.contains("GFS_SQL_EOF"));
        assert!(cmd.contains("SELECT 1;"));

        // An explicit database override targets that DB literally.
        let cmd_db = provider
            .query_in_instance_command("SELECT 1;", Some("myapp"))
            .expect("query command");
        assert!(cmd_db.contains("-d 'myapp'"));
        assert!(!cmd_db.contains("${POSTGRES_DB"));
        assert!(!cmd.starts_with("psql postgresql://"));

        // Customer `/query` must keep the default search_path (it relies on
        // resolving unqualified names in `public`) — no management pin.
        assert!(
            !cmd.contains("PGOPTIONS"),
            "customer query path must not pin search_path"
        );
    }

    const CLIENT_TOOLS_AND_SQL_BUILDERS: &[&str] = &[
        "psql",
        "pg_dump",
        "pg_restore",
        "query_in_instance_command",
        "management_sql_command",
        "management_tuples_command",
        "management_stdin_command",
    ];

    const EXEMPT_FROM_THE_PIN: &[(&str, &str)] = &[
        (
            "query_in_instance_command",
            "customer /query: the customer's SQL resolves names through the customer's own search path",
        ),
        (
            "query_in_instance_stdin_command",
            "customer /query with its SQL on stdin: same search path as the customer's own session",
        ),
        (
            "query_in_instance_stdin_command_as",
            "customer /query logged in as the customer's own role, SQL and password on stdin: that role's own search path",
        ),
        (
            "psql_stdin_instance_command",
            "the psql of the customer /query on stdin; management SQL on stdin goes through pinned_instance_psql",
        ),
        (
            "query_client_command",
            "the customer's interactive terminal, opened with the customer's credentials",
        ),
        (
            "import_spec",
            "data steps: a customer SQL file through psql -f, pg_restore, and a \\copy into the customer's schema",
        ),
        (
            "export_spec",
            "data step: pg_dump, which empties its own search path before it reads",
        ),
        (
            "import_in_instance",
            "data steps on Kubernetes: the same customer file as import_spec, on stdin inside the pod",
        ),
        (
            "export_in_instance",
            "data step on Kubernetes: pg_dump inside the pod, which empties its own search path",
        ),
        (
            "supported_export_formats",
            "format descriptions shown to the user, no command",
        ),
        (
            "supported_import_formats",
            "format descriptions shown to the user, no command",
        ),
    ];

    const EXEMPT_STEPS_OF_PRIVILEGED_BUILDERS: &[(&str, &str, usize, &str)] = &[
        (
            "clone_bootstrap_spec",
            "pg_dump -h ",
            1,
            "data step: dumps the DDL of the remote source; pg_dump empties its own search path",
        ),
        (
            "schema_extraction_spec",
            "pg_dump -h ",
            1,
            "data step: dumps the DDL of the database; pg_dump empties its own search path",
        ),
    ];

    const PIN_TEST_ROLE: &str = "pin_app";
    const PIN_TEST_OWNER: &str = "pin_owner";
    const PIN_TEST_TABLE: &str = "pin_probe";

    fn pin_test_local_params() -> ConnectionParams {
        ConnectionParams {
            host: "127.0.0.1".into(),
            port: 5432,
            env: vec![
                ("POSTGRES_USER".into(), "postgres".into()),
                ("POSTGRES_PASSWORD".into(), "postgres".into()),
                ("POSTGRES_DB".into(), "postgres".into()),
            ],
        }
    }

    fn pin_test_remote() -> RemoteSource {
        RemoteSource {
            host: "gfs-pin-source".into(),
            port: 5432,
            dbname: "app".into(),
            user: "reader".into(),
            password: "source-pw".into(),
            schemas: vec!["shop".into()],
            sslmode: None,
        }
    }

    fn pin_test_table() -> GrantableObject {
        GrantableObject::Table {
            schema: "public".into(),
            name: PIN_TEST_TABLE.into(),
        }
    }

    struct BuiltCommand {
        shell: String,
        stdin: Option<String>,
    }

    impl From<String> for BuiltCommand {
        fn from(shell: String) -> Self {
            Self { shell, stdin: None }
        }
    }

    impl From<StdinCommand> for BuiltCommand {
        fn from(built: StdinCommand) -> Self {
            Self {
                shell: built.command,
                stdin: Some(built.stdin),
            }
        }
    }

    fn built<T: Into<BuiltCommand>>(commands: impl IntoIterator<Item = T>) -> Vec<BuiltCommand> {
        commands.into_iter().map(Into::into).collect()
    }

    fn privileged_commands() -> Vec<(&'static str, Vec<BuiltCommand>)> {
        let provider = PostgresqlProvider::new();
        let local = pin_test_local_params();
        let owner = Some(PIN_TEST_OWNER);
        vec![
            (
                "container_startup_probes",
                built(
                    provider
                        .container_startup_probes()
                        .iter()
                        .map(|probe| probe.to_string()),
                ),
            ),
            (
                "pinned_instance_psql",
                built([PostgresqlProvider::pinned_instance_psql(
                    "",
                    "-c 'SELECT 1;'",
                )]),
            ),
            (
                "management_sql_command",
                built([provider.management_sql_command("SELECT 1;").unwrap()]),
            ),
            (
                "management_tuples_command",
                built([provider.management_tuples_command("SELECT 1;").unwrap()]),
            ),
            (
                "management_stdin_command",
                built([PostgresqlProvider::management_stdin_command(
                    "SELECT 1;".into(),
                )]),
            ),
            (
                "psql_inline_instance_command",
                built([provider.psql_inline_instance_command("SELECT 1").unwrap()]),
            ),
            (
                "bootstrap_deploy_env_command",
                built([provider
                    .bootstrap_deploy_env_command(&DeployEnvSpec {
                        owner: PIN_TEST_OWNER.into(),
                        owner_password: "owner-pw".into(),
                        group: "pin_group".into(),
                        database: "postgres".into(),
                    })
                    .unwrap()]),
            ),
            (
                "create_role_command",
                built([provider
                    .create_role_command(&RoleSpec {
                        username: PIN_TEST_ROLE.into(),
                        password: "pw".into(),
                        preset: Some(RolePreset::Readwrite),
                        default_privileges_owner: owner.map(str::to_string),
                    })
                    .unwrap()]),
            ),
            (
                "alter_password_command",
                built([provider
                    .alter_password_command(PIN_TEST_ROLE, "new-pw")
                    .unwrap()]),
            ),
            (
                "apply_preset_command",
                built([provider
                    .apply_preset_command(PIN_TEST_ROLE, RolePreset::Readonly, owner)
                    .unwrap()]),
            ),
            (
                "share_reads_command",
                built([provider
                    .share_reads_command(PIN_TEST_ROLE, &[PIN_TEST_OWNER.to_string()])
                    .unwrap()]),
            ),
            (
                "grant_command",
                built([
                    provider
                        .grant_command(&GrantSpec {
                            role: PIN_TEST_ROLE.into(),
                            object: pin_test_table(),
                            privileges: vec![Privilege::Select],
                            with_grant_option: false,
                            apply_to_future: None,
                        })
                        .unwrap(),
                    provider
                        .grant_command(&GrantSpec {
                            role: PIN_TEST_ROLE.into(),
                            object: GrantableObject::Database,
                            privileges: vec![Privilege::Connect],
                            with_grant_option: false,
                            apply_to_future: None,
                        })
                        .unwrap(),
                ]),
            ),
            (
                "list_roles_command",
                built([provider.list_roles_command().unwrap()]),
            ),
            (
                "user_verifier_command",
                built([provider.user_verifier_command(PIN_TEST_ROLE).unwrap()]),
            ),
            (
                "list_privileges_command",
                built([provider.list_privileges_command(PIN_TEST_ROLE).unwrap()]),
            ),
            (
                "revoke_command",
                built([provider
                    .revoke_command(&RevokeSpec {
                        role: PIN_TEST_ROLE.into(),
                        object: pin_test_table(),
                        privileges: vec![Privilege::Select],
                        cascade: false,
                    })
                    .unwrap()]),
            ),
            (
                "terminate_user_sessions_command",
                built([provider
                    .terminate_user_sessions_command(PIN_TEST_ROLE)
                    .unwrap()]),
            ),
            (
                "disable_login_command",
                built([provider.disable_login_command(PIN_TEST_ROLE).unwrap()]),
            ),
            (
                "quarantine_role_command",
                built([provider
                    .quarantine_role_command(PIN_TEST_ROLE, "quarantine-pw")
                    .unwrap()]),
            ),
            (
                "drop_role_command",
                built([provider.drop_role_command(PIN_TEST_ROLE, owner).unwrap()]),
            ),
            (
                "prepare_for_snapshot",
                built(provider.prepare_for_snapshot(&local).unwrap()),
            ),
            (
                "schema_extraction_spec",
                built([provider
                    .schema_extraction_spec(&local)
                    .unwrap()
                    .unwrap()
                    .command]),
            ),
            (
                "clone_bootstrap_spec",
                built([provider
                    .clone_bootstrap_spec(&local, &pin_test_remote())
                    .unwrap()
                    .command]),
            ),
            (
                "lazy_clone_detach_in_instance_commands",
                built(provider.lazy_clone_detach_in_instance_commands().unwrap()),
            ),
        ]
    }

    fn exempt_commands() -> Vec<(&'static str, Vec<String>)> {
        let provider = PostgresqlProvider::new();
        let local = pin_test_local_params();
        vec![
            (
                "query_in_instance_command",
                vec![
                    provider
                        .query_in_instance_command("SELECT 1;", None)
                        .unwrap(),
                    provider
                        .query_in_instance_command("SELECT 1;", Some("app"))
                        .unwrap(),
                ],
            ),
            (
                "query_in_instance_stdin_command",
                vec![
                    provider
                        .query_in_instance_stdin_command("SELECT 1;", None)
                        .unwrap()
                        .command,
                    provider
                        .query_in_instance_stdin_command("SELECT 1;", Some("app"))
                        .unwrap()
                        .command,
                ],
            ),
            (
                "query_in_instance_stdin_command_as",
                vec![
                    provider
                        .query_in_instance_stdin_command_as("SELECT 1;", None, &OWNER)
                        .unwrap()
                        .command,
                    provider
                        .query_in_instance_stdin_command_as("SELECT 1;", Some("app"), &OWNER)
                        .unwrap()
                        .command,
                ],
            ),
            (
                "psql_stdin_instance_command",
                vec![PostgresqlProvider::psql_stdin_instance_command(None)],
            ),
            (
                "import_spec",
                ["sql", "custom", "csv"]
                    .iter()
                    .map(|format| provider.import_spec(&local, format, "in").unwrap().command)
                    .collect(),
            ),
            (
                "export_spec",
                ["sql", "custom", "schema"]
                    .iter()
                    .map(|format| provider.export_spec(&local, format).unwrap().command)
                    .collect(),
            ),
        ]
    }

    fn psql_invocations(command: &str) -> usize {
        command.matches("psql -").count()
    }

    fn psql_invocations_started_without_the_pin(command: &str) -> usize {
        command
            .lines()
            .map(|line| {
                line.match_indices("psql -")
                    .filter(|(at, _)| !line[..*at].contains(MANAGEMENT_SEARCH_PATH_PIN))
                    .count()
            })
            .sum()
    }

    fn declared_function_name(code: &str) -> Option<String> {
        let after_fn = [
            "pub(crate) async fn ",
            "pub async fn ",
            "pub(crate) fn ",
            "pub fn ",
            "async fn ",
            "fn ",
        ]
        .iter()
        .find_map(|prefix| code.strip_prefix(prefix))?;
        let name: String = after_fn
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        (!name.is_empty()).then_some(name)
    }

    fn code_lines_naming(source: &str, tokens: &[&str]) -> Vec<(String, String)> {
        let non_test_source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let mut function = String::from("<module>");
        let mut named = Vec::new();
        for line in non_test_source.lines() {
            let code = line.trim_start();
            if line.starts_with('}') {
                function = String::from("<module>");
                continue;
            }
            if code.starts_with("//") {
                continue;
            }
            if let Some(name) = declared_function_name(code) {
                function = name;
            }
            if tokens.iter().any(|token| code.contains(token)) {
                named.push((function.clone(), code.to_string()));
            }
        }
        named
    }

    fn pin_violations_of_built_commands() -> Vec<String> {
        let mut violations = Vec::new();
        for (builder, commands) in privileged_commands() {
            let exempt_steps: Vec<_> = EXEMPT_STEPS_OF_PRIVILEGED_BUILDERS
                .iter()
                .filter(|(of, ..)| *of == builder)
                .collect();
            if commands
                .iter()
                .map(|c| psql_invocations(&c.shell))
                .sum::<usize>()
                == 0
            {
                violations.push(format!(
                    "{builder}: listed as privileged but starts no psql"
                ));
            }
            for built in &commands {
                let command = &built.shell;
                let reads_stdin = command.contains(" -f -");
                let carries_stdin = built.stdin.as_deref().is_some_and(|sql| !sql.is_empty());
                if reads_stdin != carries_stdin {
                    violations.push(format!(
                        "{builder}: psql reads stdin: {reads_stdin}, SQL supplied on stdin: {carries_stdin}"
                    ));
                }
                let pins = command.matches(MANAGEMENT_SEARCH_PATH_PIN).count();
                let unpinned = psql_invocations_started_without_the_pin(command);
                if unpinned > 0 || pins != psql_invocations(command) {
                    violations.push(format!(
                        "{builder}: {} psql for {pins} pin(s), {unpinned} started without the pin",
                        psql_invocations(command)
                    ));
                }
                for tool in ["pg_dump -h ", "pg_restore -h "] {
                    let expected = exempt_steps
                        .iter()
                        .filter(|(_, step, ..)| *step == tool)
                        .map(|(_, _, count, _)| *count)
                        .sum::<usize>();
                    if command.matches(tool).count() != expected {
                        violations.push(format!(
                            "{builder}: {} `{tool}` step(s), {expected} exempted with a reason",
                            command.matches(tool).count()
                        ));
                    }
                }
            }
        }
        for (builder, commands) in exempt_commands() {
            if commands
                .iter()
                .any(|c| c.contains(MANAGEMENT_SEARCH_PATH_PIN))
            {
                violations.push(format!(
                    "{builder}: exempt because it runs customer SQL, yet it pins the search path"
                ));
            }
        }
        violations
    }

    fn pin_violations_of_the_provider_source(source: &str) -> Vec<String> {
        let privileged: Vec<&str> = privileged_commands()
            .iter()
            .map(|(name, _)| *name)
            .collect();
        let exempt: Vec<&str> = EXEMPT_FROM_THE_PIN.iter().map(|(name, _)| *name).collect();
        let named = code_lines_naming(source, CLIENT_TOOLS_AND_SQL_BUILDERS);
        let mut violations = Vec::new();
        for (function, code) in &named {
            if !privileged.contains(&function.as_str()) && !exempt.contains(&function.as_str()) {
                violations.push(format!(
                    "{function}: neither a listed privileged builder nor an exemption: {code}"
                ));
            }
        }
        for listed in privileged.iter().chain(exempt.iter()) {
            if !named.iter().any(|(function, _)| function == listed) {
                violations.push(format!(
                    "{listed}: listed but absent from the provider source"
                ));
            }
            if privileged.contains(listed) && exempt.contains(listed) {
                violations.push(format!("{listed}: both privileged and exempt"));
            }
        }
        for (name, reason) in EXEMPT_FROM_THE_PIN {
            if reason.trim().is_empty() {
                violations.push(format!("{name}: exemption without a reason"));
            }
        }
        for (builder, step, _, reason) in EXEMPT_STEPS_OF_PRIVILEGED_BUILDERS {
            if reason.trim().is_empty() || !privileged.contains(builder) {
                violations.push(format!(
                    "{builder}: `{step}` exempted without a reason or a builder"
                ));
            }
        }
        violations
    }

    fn pin_violations_of_the_cli_source(source: &str) -> Vec<String> {
        let pinned_psql = "{MANAGEMENT_SEARCH_PATH_PIN} psql ";
        code_lines_naming(source, &["psql", "pg_dump", "pg_restore"])
            .into_iter()
            .filter(|(function, code)| {
                function != "source_sql_command"
                    || code.matches("psql ").count() != code.matches(pinned_psql).count()
            })
            .map(|(function, code)| {
                format!("cmd_source.rs {function}: psql without the pin: {code}")
            })
            .collect()
    }

    #[test]
    fn every_privileged_psql_is_pinned() {
        let mut violations = pin_violations_of_built_commands();
        violations.extend(pin_violations_of_the_provider_source(include_str!(
            "postgresql.rs"
        )));
        violations.extend(pin_violations_of_the_cli_source(include_str!(
            "../../../applications/cli/src/commands/cmd_source.rs"
        )));
        assert!(violations.is_empty(), "\n{}", violations.join("\n"));
    }

    #[test]
    fn writes_the_privileged_commands_the_live_pin_test_runs() {
        let Some(directory) = std::env::var_os("GFS_PIN_COMMANDS_DIR") else {
            return;
        };
        let directory = std::path::PathBuf::from(directory);
        let write_command = |name: &str, command: BuiltCommand| {
            std::fs::write(directory.join(format!("{name}.sh")), command.shell).unwrap();
            if let Some(stdin) = command.stdin {
                std::fs::write(directory.join(format!("{name}.stdin")), stdin).unwrap();
            }
        };
        let mut position = 0;
        for (builder, commands) in privileged_commands() {
            for command in commands {
                position += 1;
                write_command(&format!("{position:02}-{builder}"), command);
            }
        }
        let provider = PostgresqlProvider::new();
        let customer_sql = "SELECT left(rolname, 3) FROM pg_roles LIMIT 1;";
        write_command(
            "customer-query",
            provider
                .query_in_instance_command(customer_sql, None)
                .unwrap()
                .into(),
        );
        write_command(
            "customer-query-on-stdin",
            provider
                .query_in_instance_stdin_command(customer_sql, None)
                .unwrap()
                .into(),
        );
        std::fs::write(directory.join("pin.txt"), MANAGEMENT_SEARCH_PATH_PIN).unwrap();
    }

    #[test]
    fn the_source_scan_flags_a_client_tool_outside_the_listed_builders() {
        let provider_source = "impl P {\n    fn new_report_command(&self) -> String {\n        format!(\"psql -c 'SELECT 1'\")\n    }\n}\n";
        let cli_source = "async fn run_other_sql() {\n    let cmd = \"psql -U postgres\";\n}\n";

        let provider_violations = pin_violations_of_the_provider_source(provider_source);
        let cli_violations = pin_violations_of_the_cli_source(cli_source);

        assert!(
            provider_violations
                .iter()
                .any(|v| v.starts_with("new_report_command:")),
            "{provider_violations:?}"
        );
        assert_eq!(cli_violations.len(), 1, "{cli_violations:?}");
    }

    #[test]
    fn no_secret_or_caller_sql_reaches_an_exec_command_line() {
        use gfs_domain::model::db_user::{DeployEnvSpec, RoleSpec};
        const PASSWORD: &str = "pw-SECRET-7f3a";
        const LITERAL: &str = "customer-literal-91c2";
        let provider = PostgresqlProvider::new();
        let role = RoleSpec {
            username: "app_rw".into(),
            password: PASSWORD.into(),
            preset: None,
            default_privileges_owner: None,
        };
        let deploy = DeployEnvSpec {
            owner: "owner".into(),
            owner_password: PASSWORD.into(),
            group: "developers".into(),
            database: "postgres".into(),
        };
        let built = [
            ("create_role", provider.create_role_command(&role).unwrap()),
            (
                "alter_password",
                provider.alter_password_command("app_rw", PASSWORD).unwrap(),
            ),
            (
                "quarantine_role",
                provider
                    .quarantine_role_command("app_rw", PASSWORD)
                    .unwrap(),
            ),
            (
                "bootstrap_deploy_env",
                provider.bootstrap_deploy_env_command(&deploy).unwrap(),
            ),
        ];
        for (name, command) in &built {
            for secret in [PASSWORD, "SCRAM-SHA-256$"] {
                assert!(
                    !command.command.contains(secret),
                    "{name}: `{secret}` is in the exec arguments, which the cluster audit records and ships"
                );
            }
            assert!(
                command.stdin.contains("SCRAM-SHA-256$"),
                "{name}: the verifier travels on stdin"
            );
            assert!(
                command.command.contains(" -f -"),
                "{name}: psql reads stdin"
            );
        }
        let query = provider
            .query_in_instance_stdin_command(&format!("SELECT '{LITERAL}'"), None)
            .unwrap();
        assert!(
            !query.command.contains(LITERAL),
            "customer SQL stays off the command line"
        );
        assert!(query.stdin.contains(LITERAL));
        let params = ConnectionParams {
            host: "127.0.0.1".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".into(), PASSWORD.into())],
        };
        let extraction = provider.schema_extraction_spec(&params).unwrap().unwrap();
        assert!(
            !extraction.command.contains(PASSWORD),
            "schema extraction reads the password inside the container"
        );
    }

    #[test]
    fn create_role_command_is_hardened() {
        use gfs_domain::model::db_user::{RolePreset, RoleSpec};
        let provider = PostgresqlProvider::new();
        let spec = RoleSpec {
            username: "app_rw".into(),
            password: "p'wd".into(),
            preset: Some(RolePreset::Readwrite),
            default_privileges_owner: None,
        };
        let cmd = provider.create_role_command(&spec).expect("cmd").stdin;
        assert!(
            cmd.contains(r#"CREATE ROLE "app_rw" WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE"#)
        );
        assert_password_hashed(&cmd, "PASSWORD '", "p'wd");
        assert!(
            cmd.contains("BEGIN;"),
            "create+grants must be transactional"
        );
        // Readwrite level is group membership, not per-user object grants: the
        // fresh role is granted INTO the reserved group, which itself carries the
        // privileges. The group is created NOLOGIN, guarded against re-creation.
        assert!(
            cmd.contains(r#"CREATE ROLE "gfs_readwrite" NOLOGIN"#),
            "preset groups must be ensured; got:\n{cmd}"
        );
        assert!(
            cmd.contains(
                r#"GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO "gfs_readwrite""#
            ),
            "the group carries the preset privileges; got:\n{cmd}"
        );
        assert!(
            cmd.contains(r#"GRANT "gfs_readwrite" TO "app_rw""#),
            "the user's level is membership in the group; got:\n{cmd}"
        );
    }

    #[test]
    fn preset_default_privileges_are_role_scoped_to_owner() {
        use gfs_domain::model::db_user::{RolePreset, RoleSpec};
        let provider = PostgresqlProvider::new();
        // With a deploy owner, the ALTER DEFAULT PRIVILEGES lines must be
        // FOR ROLE "owner" so the preset covers the owner's FUTURE objects.
        let spec = RoleSpec {
            username: "reader".into(),
            password: "pw".into(),
            preset: Some(RolePreset::Readonly),
            default_privileges_owner: Some("owner".into()),
        };
        let cmd = provider.create_role_command(&spec).expect("cmd").stdin;
        assert!(
            cmd.contains(
                r#"ALTER DEFAULT PRIVILEGES FOR ROLE "owner" IN SCHEMA public GRANT SELECT ON TABLES TO "gfs_readonly""#
            ),
            "preset defaults must be role-scoped to the deploy owner, granted to the group; got:\n{cmd}"
        );
        assert!(
            cmd.contains(r#"GRANT "gfs_readonly" TO "reader""#),
            "the user gets its level via group membership; got:\n{cmd}"
        );

        // Without an owner (single-node), no FOR ROLE clause is emitted.
        let spec_none = RoleSpec {
            default_privileges_owner: None,
            ..spec
        };
        let cmd_none = provider.create_role_command(&spec_none).expect("cmd").stdin;
        assert!(
            !cmd_none.contains("FOR ROLE"),
            "single-node preset must not name a deploy owner; got:\n{cmd_none}"
        );
        assert!(
            cmd_none.contains(
                r#"ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT ON TABLES TO "gfs_readonly""#
            ),
            "single-node preset keeps role-scoped-to-self defaults on the group; got:\n{cmd_none}"
        );
    }

    #[test]
    fn apply_preset_sets_group_membership_and_spares_direct_grants() {
        use gfs_domain::model::db_user::RolePreset;
        let provider = PostgresqlProvider::new();
        // apply_preset sets the role's level as group membership: revoke every
        // preset group first (so a downgrade drops the higher level), then grant
        // exactly one. It must NEVER revoke object privileges from the user, so a
        // grant the customer made directly on the role survives.
        let cmd = provider
            .apply_preset_command("app_rw", RolePreset::Readonly, Some("owner"))
            .expect("cmd");
        assert!(
            cmd.contains(r#"REVOKE "gfs_readonly", "gfs_readwrite", "gfs_admin" FROM "app_rw""#),
            "must revoke membership in every preset group first; got:\n{cmd}"
        );
        assert!(
            cmd.contains(r#"GRANT "gfs_readonly" TO "app_rw""#),
            "must grant membership in exactly the target group; got:\n{cmd}"
        );
        assert!(
            !cmd.contains("REVOKE ALL PRIVILEGES ON ALL TABLES"),
            "must not revoke object privileges from the user — customer direct grants survive; got:\n{cmd}"
        );
        // Membership revoke precedes the grant (declarative order).
        let revoke_at = cmd
            .find(r#"REVOKE "gfs_readonly", "gfs_readwrite""#)
            .unwrap();
        let grant_at = cmd.find(r#"GRANT "gfs_readonly" TO "app_rw""#).unwrap();
        assert!(revoke_at < grant_at, "revoke-all must run before the grant");
    }

    #[test]
    fn preset_groups_are_ensured_idempotently_with_their_privileges() {
        // Each preset group is created only if absent (guarded, so a restored
        // snapshot that already carries it is a no-op), then granted its own
        // privilege bundle — membership in the group is what confers the level.
        let sql = pg_preset_groups_ensure_sql(None).expect("ensure sql");
        for g in ["gfs_readonly", "gfs_readwrite", "gfs_admin"] {
            assert!(
                sql.contains(&format!(
                    "IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{g}') THEN CREATE ROLE \"{g}\" NOLOGIN"
                )),
                "group {g} must be created only if absent; got:\n{sql}"
            );
        }
        assert!(
            sql.contains(r#"GRANT SELECT ON ALL TABLES IN SCHEMA public TO "gfs_readonly""#),
            "readonly group carries SELECT; got:\n{sql}"
        );
        assert!(
            sql.contains(r#"GRANT CREATE ON SCHEMA public TO "gfs_admin""#),
            "admin group carries CREATE; got:\n{sql}"
        );
    }

    #[test]
    fn a_readonly_group_reads_sequence_values_without_drawing_from_them() {
        let sql = pg_preset_groups_ensure_sql(Some("\"owner\"")).expect("ensure sql");
        assert!(
            sql.contains(r#"GRANT SELECT ON ALL SEQUENCES IN SCHEMA public TO "gfs_readonly""#),
            "pg_dump reads every sequence it dumps; got:\n{sql}"
        );
        assert!(
            sql.contains(
                r#"ALTER DEFAULT PRIVILEGES FOR ROLE "owner" IN SCHEMA public GRANT SELECT ON SEQUENCES TO "gfs_readonly""#
            ),
            "sequences created later are readable too; got:\n{sql}"
        );
        assert!(
            !sql.contains(
                r#"GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO "gfs_readonly""#
            ),
            "USAGE would let a readonly role call nextval; got:\n{sql}"
        );
    }

    #[test]
    fn create_role_rejects_bad_username() {
        use gfs_domain::model::db_user::RoleSpec;
        let provider = PostgresqlProvider::new();
        for bad in ["bad name", "drop;--", "", "a\"b", "x'; DROP ROLE y; --"] {
            let spec = RoleSpec {
                username: bad.into(),
                password: "x".into(),
                preset: None,
                default_privileges_owner: None,
            };
            assert!(
                provider.create_role_command(&spec).is_err(),
                "must reject username {bad:?}"
            );
        }
    }

    #[test]
    fn drop_and_alter_password_quote_identifier_and_literal() {
        let provider = PostgresqlProvider::new();
        let drop = provider.drop_role_command("app_ro", None).unwrap();
        assert!(
            drop.contains(r#"REASSIGN OWNED BY "app_ro" TO CURRENT_USER;"#),
            "with no owner, reassign owned objects to CURRENT_USER before dropping"
        );
        assert!(
            drop.contains(r#"DROP OWNED BY "app_ro";"#),
            "must clean up grants after reassigning objects"
        );
        assert!(drop.contains(r#"DROP ROLE "app_ro";"#));
        // REASSIGN must precede DROP OWNED, else owned tables would be destroyed.
        assert!(
            drop.find("REASSIGN OWNED").unwrap() < drop.find("DROP OWNED").unwrap(),
            "REASSIGN must run before DROP OWNED"
        );
        // With a deploy owner, objects are reassigned to it (quoted), not to the
        // management superuser executing the drop.
        let drop_to_owner = provider.drop_role_command("app_ro", Some("owner")).unwrap();
        assert!(
            drop_to_owner.contains(r#"REASSIGN OWNED BY "app_ro" TO "owner";"#),
            "with a deploy owner, reassign owned objects to it, not CURRENT_USER"
        );
        assert!(
            !drop_to_owner.contains("TO CURRENT_USER"),
            "must not fall back to CURRENT_USER when the owner is known"
        );
        assert!(provider.drop_role_command("bad name", None).is_err());
        let alter = provider
            .alter_password_command("app_ro", "new'pw")
            .unwrap()
            .stdin;
        assert_password_hashed(&alter, r#"ALTER ROLE "app_ro" WITH PASSWORD '"#, "new'pw");
    }

    #[test]
    fn quarantine_role_command_disables_login_and_rotates_password() {
        let provider = PostgresqlProvider::new();
        let cmd = provider
            .quarantine_role_command("app_stale", "thrown'away")
            .unwrap()
            .stdin;
        assert!(
            cmd.contains(r#"ALTER ROLE "app_stale" NOLOGIN;"#),
            "quarantine must disable login (the airtight, cluster-wide access denial)"
        );
        // quarantine must overwrite the resurrected snapshot password
        assert_password_hashed(
            &cmd,
            r#"ALTER ROLE "app_stale" WITH PASSWORD '"#,
            "thrown'away",
        );
        // NOLOGIN before the password rotation, both inside one transaction, so a
        // half-applied neutralization can never leave the role able to log in.
        assert!(
            cmd.find("NOLOGIN").unwrap() < cmd.find("WITH PASSWORD").unwrap(),
            "login must be disabled before (or with) the rotation"
        );
        assert!(
            cmd.contains("BEGIN;") && cmd.contains("COMMIT;"),
            "must be transactional"
        );
        assert!(
            provider.quarantine_role_command("bad name", "x").is_err(),
            "an invalid identifier must be rejected, never interpolated"
        );
    }

    #[test]
    fn bootstrap_deploy_env_command_emits_hardened_sql() {
        let provider = PostgresqlProvider::new();
        let spec = DeployEnvSpec {
            owner: "app_owner".into(),
            owner_password: "s3cret'pw".into(),
            group: "developers".into(),
            database: "appdb".into(),
        };
        let built = provider.bootstrap_deploy_env_command(&spec).unwrap();
        let cmd = &built.stdin;
        let shell = &built.command;
        // group NOLOGIN + least-privileged owner; identifiers quoted, password escaped.
        assert!(cmd.contains(r#"CREATE ROLE "developers" NOLOGIN;"#));
        assert_password_hashed(
            cmd,
            r#"CREATE ROLE "app_owner" WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD '"#,
            "s3cret'pw",
        );
        // owner keeps `public` (explicit CONNECT + USAGE,CREATE).
        assert!(cmd.contains(r#"GRANT CONNECT ON DATABASE "appdb" TO "app_owner";"#));
        assert!(cmd.contains(r#"GRANT USAGE, CREATE ON SCHEMA public TO "app_owner";"#));
        // membership + role-scoped default privileges (future owner objects → group).
        assert!(cmd.contains(r#"GRANT "developers" TO "app_owner";"#));
        assert!(cmd.contains(
            r#"ALTER DEFAULT PRIVILEGES FOR ROLE "app_owner" IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO "developers";"#
        ));
        // transactional; owner is NOT the DB owner; no manual `public` REVOKE.
        assert!(cmd.contains("BEGIN;") && cmd.contains("COMMIT;"));
        assert!(
            !cmd.contains("ALTER DATABASE"),
            "owner must not become DB owner"
        );
        assert!(
            !cmd.to_uppercase().contains("REVOKE"),
            "no manual public lock"
        );
        // management super confined to loopback: pg_hba rewrite (loopback allow +
        // non-loopback reject for ${POSTGRES_USER}) ahead of the catch-all, then
        // reload — fail-closed under `set -e`.
        assert!(shell.starts_with("set -e"), "bootstrap must be fail-closed");
        assert!(
            shell.contains("SHOW hba_file"),
            "must rewrite the pg_hba file the server reads"
        );
        assert!(
            shell.contains(r#"host all "%s" all reject"#)
                && shell.contains(r#"ADMIN="$POSTGRES_USER""#),
            "management role must be rejected off-loopback"
        );
        assert!(
            shell.contains(r#"local all "%s" scram-sha-256"#)
                && shell.contains(r#"host all "%s" 127.0.0.1/32 scram-sha-256"#)
                && shell.contains(r#"host all "%s" ::1/128 scram-sha-256"#),
            "management role must stay allowed on loopback, with its password"
        );
        assert!(
            !shell.contains(" trust"),
            "no pg_hba rule may trust a connection"
        );
        assert!(
            shell.contains("pg_reload_conf()"),
            "pg_hba change must be reloaded"
        );
    }

    #[test]
    fn bootstrap_deploy_env_command_rejects_bad_identifiers() {
        let provider = PostgresqlProvider::new();
        let bad = DeployEnvSpec {
            owner: "bad name".into(),
            owner_password: "x".into(),
            group: "developers".into(),
            database: "appdb".into(),
        };
        assert!(provider.bootstrap_deploy_env_command(&bad).is_err());
    }

    #[test]
    fn list_roles_command_uses_ta_json_and_excludes_admin() {
        let provider = PostgresqlProvider::new();
        let cmd = provider.list_roles_command().expect("cmd");
        assert!(
            cmd.contains("-tA"),
            "list must use tuples-only unaligned output"
        );
        assert!(cmd.contains("json_agg"));
        assert!(cmd.contains(
            "rolname NOT IN ('gfs_super', 'postgres', 'gfs_readonly', 'gfs_readwrite', 'gfs_admin')"
        ));
        assert!(cmd.contains("left(rolname, 3) <> 'pg_'"));
    }

    #[test]
    fn schema_extraction_spec_returns_some_with_delimiters() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![
                ("POSTGRES_USER".into(), "myuser".into()),
                ("POSTGRES_PASSWORD".into(), "secret".into()),
                ("POSTGRES_DB".into(), "mydb".into()),
            ],
        };
        let spec = provider.schema_extraction_spec(&params).unwrap();
        let spec = spec.expect("postgres provider supports schema extraction");
        assert_eq!(spec.definition.image, "gfs-postgres:17");
        assert!(spec.command.contains("GFS_SCHEMA_VERSION"));
        assert!(spec.command.contains("GFS_SCHEMA_SCHEMAS"));
        assert!(spec.command.contains("GFS_SCHEMA_TABLES"));
        assert!(spec.command.contains("GFS_SCHEMA_COLUMNS"));
        assert!(spec.command.contains("psql"));
        assert!(spec.command.contains("-h 172.17.0.2"));
        assert!(spec.command.contains("-U myuser"));
        assert!(spec.command.contains("-d mydb"));
        // The DDL must be dumped to STDOUT (no `-f <file>`) so it survives
        // runtimes where the sidecar runs on a different host than gfs (k8s).
        assert!(spec.command.contains("GFS_SCHEMA_DDL"));
        assert!(spec.command.contains("pg_dump"));
        assert!(spec.command.contains("--schema-only"));
        assert!(
            !spec
                .command
                .contains("--schema-only --no-owner --no-privileges -f"),
            "schema DDL dump must not write to a file"
        );
        // The dump must be non-fatal: a pg_dump failure must not nuke the
        // already-captured metadata (which keeps `schema diff` working).
        assert!(
            spec.command.contains("--no-privileges || true"),
            "schema DDL dump must be non-fatal (|| true)"
        );
    }

    #[test]
    fn export_spec_unsupported_format_returns_error() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let result = provider.export_spec(&params, "csv");
        assert!(matches!(result, Err(ProviderError::UnsupportedFormat(_))));
    }

    #[test]
    fn import_spec_csv_produces_copy_command() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![
                ("POSTGRES_USER".into(), "myuser".into()),
                ("POSTGRES_PASSWORD".into(), "secret".into()),
                ("POSTGRES_DB".into(), "mydb".into()),
            ],
        };
        let spec = provider.import_spec(&params, "csv", "import.csv").unwrap();
        assert!(
            spec.command
                .contains("CREATE TABLE IF NOT EXISTS csv_import")
        );
        assert!(spec.command.contains("/data/import.csv"));
        assert!(spec.command.contains("FORMAT csv"));
        assert!(spec.command.contains("HEADER true"));
        assert!(
            spec.command
                .contains("psql -v ON_ERROR_STOP=1 --single-transaction")
        );
        assert_eq!(spec.input_filename, "import.csv");
    }

    #[test]
    fn import_spec_sql_uses_arbitrary_filename() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "localhost".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let spec = provider
            .import_spec(&params, "sql", "demo-small-en-20170815.sql")
            .unwrap();
        assert!(spec.command.contains("/data/demo-small-en-20170815.sql"));
        assert_eq!(spec.input_filename, "demo-small-en-20170815.sql");
    }

    /// Inside the database's container: loopback (which the startup seal
    /// admits), the file on stdin and the dump on stdout.
    #[test]
    fn in_instance_commands_use_loopback_and_the_standard_streams() {
        let p = PostgresqlProvider::new();
        let sql = p.import_in_instance("sql", "f.sql").unwrap().unwrap();
        assert!(sql.command.contains("-h 127.0.0.1"), "{}", sql.command);
        assert!(sql.command.ends_with(" -f -"), "{}", sql.command);
        let custom = p.import_in_instance("custom", "f.dump").unwrap().unwrap();
        assert!(custom.command.contains("pg_restore"));
        assert!(
            !custom.command.contains("/data/"),
            "reads stdin: {}",
            custom.command
        );
        let csv = p.import_in_instance("csv", "f.csv").unwrap().unwrap();
        assert!(
            csv.command.contains(r"\copy csv_import FROM pstdin"),
            "{}",
            csv.command
        );
        assert_eq!(
            [sql.on_failure, custom.on_failure, csv.on_failure],
            [
                FailedImport::AppliesWhatTheScriptCommitted,
                FailedImport::AppliesNothing,
                FailedImport::AppliesNothing,
            ],
            "only a script can commit on its own"
        );
        for (import, stops) in [
            (&sql, "-v ON_ERROR_STOP=1"),
            (&custom, "--exit-on-error"),
            (&csv, "-v ON_ERROR_STOP=1"),
        ] {
            for flag in [stops, "--single-transaction"] {
                assert!(import.command.contains(flag), "{}", import.command);
            }
        }
        for (format, file) in [
            ("sql", "export.sql"),
            ("custom", "export.dump"),
            ("schema", "schema.sql"),
        ] {
            let e = p.export_in_instance(format).unwrap().unwrap();
            assert!(e.command.contains("pg_dump -h 127.0.0.1"), "{}", e.command);
            assert!(!e.command.contains(" -f "), "writes stdout: {}", e.command);
            assert_eq!(e.output_filename, file);
        }
        assert!(
            p.export_in_instance("schema")
                .unwrap()
                .unwrap()
                .command
                .contains("--schema-only")
        );
        assert!(matches!(
            p.import_in_instance("xml", "f.xml"),
            Err(ProviderError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn an_import_file_name_is_only_ever_one_quoted_word_of_the_shell() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "localhost".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        for format in ["sql", "custom", "csv"] {
            let command = provider
                .import_spec(&params, format, "a b'; touch PWNED; '")
                .unwrap()
                .command;
            assert!(
                command.ends_with(&shell_single_quote("/data/a b'; touch PWNED; '")),
                "{command}"
            );
            assert_eq!(command.matches("PWNED").count(), 1, "{command}");
        }
    }

    #[test]
    fn import_spec_unsupported_format_returns_error() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let result = provider.import_spec(&params, "unknown", "file.sql");
        assert!(matches!(result, Err(ProviderError::UnsupportedFormat(_))));
    }

    #[test]
    fn export_spec_sidecar_uses_same_image_as_definition() {
        let provider = PostgresqlProvider::new();
        let params = ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![("POSTGRES_PASSWORD".to_string(), "secret".to_string())],
        };
        let spec = provider.export_spec(&params, "sql").unwrap();
        assert_eq!(spec.definition.image, provider.definition().image);
    }

    // -- lazy clone ----------------------------------------------------------

    #[test]
    fn a_connection_string_value_keeps_spaces_quotes_and_backslashes_inside_it() {
        assert_eq!(conninfo_value("p@ss"), "'p@ss'");
        assert_eq!(conninfo_value(r"pa ss'x\y"), r"'pa ss\'x\\y'");
        // A value cannot open a keyword of its own: the space stays quoted.
        assert_eq!(conninfo_value("x host=other"), "'x host=other'");
        let mut remote = sample_remote();
        remote.password = "pa ss".into();
        let sql = build_clone_bootstrap_sql(&remote);
        assert!(sql.contains("password=''pa ss''"), "{sql}");
    }

    fn sample_remote() -> RemoteSource {
        RemoteSource {
            host: "rds.example.com".into(),
            port: 5432,
            dbname: "shop".into(),
            user: "reader".into(),
            password: "p@ss".into(),
            schemas: vec!["public".into()],
            sslmode: None,
        }
    }

    fn local_params() -> ConnectionParams {
        ConnectionParams {
            host: "172.17.0.2".into(),
            port: 5432,
            env: vec![
                ("POSTGRES_USER".into(), "postgres".into()),
                ("POSTGRES_PASSWORD".into(), "localpw".into()),
                ("POSTGRES_DB".into(), "gfs".into()),
            ],
        }
    }

    #[test]
    fn clone_bootstrap_sql_substitutes_remote() {
        let sql = build_clone_bootstrap_sql(&sample_remote());
        // FDW server + mapping carry the remote connection params (plus the
        // pushdown/batching knobs: use_remote_estimate + fetch_size).
        assert!(sql.contains(
            "OPTIONS (host 'rds.example.com', port '5432', dbname 'shop',\n           \
             use_remote_estimate 'true', fetch_size '10000',\n           \
             options '-c search_path=pg_catalog,pg_temp')"
        ));
        assert!(sql.contains("OPTIONS (user 'reader', password 'p@ss')"));
        // Requested schemas become an array literal driving the per-schema import.
        assert!(sql.contains("ARRAY['public']::text[]"));
        // Per-table import (LIMIT TO) so one bad table cannot abort the clone.
        assert!(
            sql.contains(
                "IMPORT FOREIGN SCHEMA %I LIMIT TO (%I) FROM SERVER gfs_remote_srv INTO %I"
            )
        );
        // Resilience hooks: skip un-importable tables.
        assert!(sql.contains("CREATE EXTENSION IF NOT EXISTS %I"));
        assert!(sql.contains("to_regclass(fq_remote) IS NULL"));
        // dblink introspection connection string is present.
        assert!(sql.contains(
            "host=''rds.example.com'' port=5432 dbname=''shop'' user=''reader'' password=''p@ss''"
        ));
        // No leftover placeholders — every `__…__` substitution sentinel is gone.
        for ph in [
            "__RHOST__",
            "__RPORT__",
            "__RDB__",
            "__RUSER__",
            "__RPASS__",
            "__RSSLMODE_OPT__",
            "__CONN__",
            "__SCHEMAS_ARRAY__",
        ] {
            assert!(!sql.contains(ph), "leftover placeholder: {ph}");
        }
    }

    #[test]
    fn clone_bootstrap_sql_propagates_sslmode() {
        let mut remote = sample_remote();
        remote.sslmode = Some("require".into());
        let sql = build_clone_bootstrap_sql(&remote);
        assert!(sql.contains(", sslmode 'require'"));
        assert!(sql.contains("password=''p@ss'' sslmode=''require''"));
    }

    #[test]
    fn clone_bootstrap_sql_all_schemas_when_none_requested() {
        let mut remote = sample_remote();
        remote.schemas = vec![];
        let sql = build_clone_bootstrap_sql(&remote);
        // Empty list → NULL sentinel → gfs_sync.clone discovers all user schemas.
        assert!(sql.contains("gfs_sync.clone('"));
        assert!(sql.contains("NULL::text[]"));
        assert!(sql.contains("array_agg(nspname)"));
    }

    #[test]
    fn clone_bootstrap_sql_requires_gfs_no_overlay_fallback() {
        let sql = build_clone_bootstrap_sql(&sample_remote());

        // The copy-on-read extension (gfs) is REQUIRED — there is no overlay
        // fallback. It is created unconditionally (so it aborts under \set
        // ON_ERROR_STOP if the image lacks it), NOT in a best-effort wrapper.
        assert!(sql.contains("CREATE EXTENSION IF NOT EXISTS gfs;"));
        assert!(!sql.contains("$gfstam$")); // not the old best-effort wrapper
        assert!(!sql.contains("using the overlay")); // not the old fallback notice
        // The clone logic is a planner hook in the extension's shared library; it
        // must be preloaded on every connection to this database.
        assert!(sql.contains("SET session_preload_libraries"));
        // clone() builds copy-on-read tables only: the faithful table stays a plain
        // heap table (NO custom access method) and we register its source.
        assert!(!sql.contains("SET ACCESS METHOD gfs"));
        assert!(sql.contains("gfs.register_clone(store_fq::regclass, fq_remote, p_keycols[1])"));
        assert!(sql.contains("PERFORM gfs_sync.build_clone(rec.nsp, rec.tab, rec.keycols)"));
        // Foreign keys are dropped so lazy per-table copy-on-read never trips RI.
        assert!(sql.contains("contype = 'f'"));
        assert!(sql.contains("DROP CONSTRAINT"));
        // No fallback: clone() never calls build_overlay and installs no shim.
        assert!(!sql.contains("PERFORM gfs_sync.build_overlay"));
        assert!(!sql.contains("ALTER DATABASE %I SET search_path"));
        // A probe other components can read to know this is a gfs clone.
        assert!(sql.contains("CREATE OR REPLACE FUNCTION gfs_sync.clone_tam()"));
    }

    #[test]
    fn clone_bootstrap_sql_mirrors_enum_types() {
        let sql = build_clone_bootstrap_sql(&sample_remote());
        // User-defined ENUMs are discovered (typtype 'e') and recreated locally
        // before import, preserving label order.
        assert!(sql.contains("t.typtype = 'e'"));
        assert!(sql.contains("array_agg(e.enumlabel ORDER BY e.enumsortorder)"));
        assert!(sql.contains("CREATE TYPE %I.%I AS ENUM (%s)"));
    }

    #[test]
    fn clone_bootstrap_sql_mirrors_domain_and_composite_types() {
        let sql = build_clone_bootstrap_sql(&sample_remote());
        // DOMAINs: base type + constraints recreated.
        assert!(sql.contains("t.typtype = 'd'"));
        assert!(sql.contains("CREATE DOMAIN %I.%I AS %s%s%s %s"));
        assert!(sql.contains("pg_get_constraintdef(c.oid)"));
        // COMPOSITEs: attribute list recreated, multi-pass for dependencies.
        assert!(sql.contains("t.typtype = 'c' AND c.relkind = 'c'"));
        assert!(sql.contains("CREATE TYPE %I.%I AS (%s)"));
        assert!(sql.contains("FOR pass IN 1..10 LOOP"));
        assert!(sql.contains("to_regtype(format('%I.%I', comptyp.nsp, comptyp.typ)) IS NOT NULL"));
    }

    #[test]
    fn clone_bootstrap_sql_escapes_single_quotes() {
        let mut remote = sample_remote();
        remote.password = "a'b".into();
        let sql = build_clone_bootstrap_sql(&remote);
        // Single quote is doubled inside the SQL string literal.
        assert!(sql.contains("password 'a''b'"));
    }

    #[test]
    fn render_param_overrides_emits_dash_c_pairs() {
        let provider = PostgresqlProvider::new();
        let mut params = std::collections::BTreeMap::new();
        params.insert("max_connections".to_string(), "200".to_string());
        params.insert("shared_buffers".to_string(), "256MB".to_string());
        let args = provider.render_param_overrides(&params);
        assert_eq!(args.len(), 2);
        // BTreeMap iterates in sorted key order: max_connections before shared_buffers.
        assert_eq!(args[0].name, "-c");
        assert_eq!(args[0].value, "max_connections=200");
        assert_eq!(args[1].value, "shared_buffers=256MB");
    }

    #[test]
    fn definition_with_overrides_appends_after_defaults_so_override_wins() {
        let provider = PostgresqlProvider::new();
        let base = provider.definition();
        let mut params = std::collections::BTreeMap::new();
        params.insert("max_connections".to_string(), "200".to_string());
        let def = provider.definition_with_overrides(&params);
        // Override is appended after the default args (last `-c` wins in PostgreSQL).
        assert_eq!(def.args.len(), base.args.len() + 2);
        assert_eq!(def.args.last(), Some(&"max_connections=200".to_string()));
    }

    #[test]
    fn max_connections_follows_the_class_memory() {
        let p = PostgresqlProvider::new();
        let at = |mb| {
            p.params_for_resources(&ComputeResources::try_new(250, mb).unwrap())
                .get("max_connections")
                .cloned()
        };
        assert_eq!(at(1024).as_deref(), Some("32"), "small-1gb");
        assert_eq!(at(2048).as_deref(), Some("64"), "medium-2gb");
        assert_eq!(at(4096).as_deref(), Some("128"), "large-4gb");
        assert_eq!(at(128).as_deref(), Some("10"), "floor");
    }

    #[test]
    fn work_mem_is_the_same_in_every_class() {
        let p = PostgresqlProvider::new();
        for mb in [128, 512, 1024, 2048, 4096, 8192] {
            let params = p.params_for_resources(&ComputeResources::try_new(250, mb).unwrap());
            assert_eq!(
                params.get("work_mem").map(String::as_str),
                Some("4MB"),
                "{mb} MiB"
            );
        }
    }

    #[test]
    fn default_args_leave_max_connections_to_the_engine() {
        let def = PostgresqlProvider::new().definition();
        assert!(
            !def.args.iter().any(|a| a.starts_with("max_connections=")),
            "a pinned ceiling applies to every class and overrides postgresql.conf: {:?}",
            def.args
        );
    }

    #[test]
    fn definition_with_overrides_empty_params_is_noop() {
        let provider = PostgresqlProvider::new();
        let empty = std::collections::BTreeMap::new();
        assert_eq!(
            provider.definition_with_overrides(&empty).args,
            provider.definition().args
        );
    }

    /// The `gfs` extension's shipped schema, pinned from a crate that is actually
    /// in the workspace.
    ///
    /// `crates/extensions/gfs` is `exclude`d from the workspace (it needs
    /// `cargo pgrx`), so `cargo test` never reaches a test placed there -- which is
    /// most of the reason a change to these grants could go unnoticed.
    const GFS_SCHEMA_SQL: &str = include_str!("../../../extensions/gfs/src/sql/schema.sql");

    /// Unix-only: this writes executable stub binaries onto `PATH` and runs the
    /// emitted command through `sh`, so it needs POSIX permissions and a POSIX
    /// shell. Gated rather than adapted -- a Windows variant would exercise a
    /// different shell's quoting and so would not test the property claimed here.
    /// The production path this guards only ever runs inside a Linux container.
    #[cfg(unix)]
    #[test]
    fn a_metacharacter_bearing_remote_cannot_execute_through_the_bootstrap_command() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        // Defence in depth. `parse_postgres_url` refuses these at the
        // boundary, but `clone_bootstrap_spec` is a public trait method that can be
        // handed a RemoteSource built any other way -- so the command it emits must
        // be safe on its own. This RUNS the emitted script with stub binaries on
        // PATH and asserts the injected command never executed.
        let dir = std::env::temp_dir().join(format!("gfs-inj-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = dir.join("PWNED");

        // Stubs: succeed, and create the dump file the later steps expect.
        for name in ["pg_dump", "psql"] {
            let p = bin.join(name);
            let mut f = std::fs::File::create(&p).unwrap();
            // Always exit 0. A stub that fails makes the command's `wait_clone`
            // retry loop spin its full 120 iterations, which turns this test into
            // a two-minute one and tells you nothing.
            writeln!(f, "#!/bin/sh\n: > \"$GFS_TEST_DUMP\" 2>/dev/null\nexit 0").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        // No quote characters in the payload. A payload containing `'` only works
        // against a QUOTED target (it breaks out); against an unquoted one the
        // shell re-quotes it into a single harmless word, so such a payload passes
        // whether or not the bug is present -- it is not a check. This one executes
        // precisely when the field reaches `sh -c` unquoted.
        let injected = format!("h;touch {};#", marker.display());
        let remote = RemoteSource {
            host: injected.clone(),
            port: 5432,
            dbname: injected.clone(),
            user: injected.clone(),
            password: "pw".into(),
            schemas: vec![],
            sslmode: None,
        };
        let spec = PostgresqlProvider::new()
            .clone_bootstrap_spec(&local_params(), &remote)
            .expect("spec");

        // Redirect only the hard-coded dump path at a writable temp file. The
        // quoting under test is untouched.
        let dump_tmp = dir.join("dump.sql");
        let cmd = spec.command.replace(DUMP_PATH, dump_tmp.to_str().unwrap());
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("GFS_TEST_DUMP", &dump_tmp)
            .status()
            .expect("sh");

        let executed = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !executed,
            "the injected command executed: a remote field reached `sh -c` unquoted \
             (script exited {status:?})"
        );
    }

    #[test]
    fn a_remote_password_cannot_end_the_bootstrap_script_it_is_written_into() {
        let mut remote = sample_remote();
        remote.password = "x\nGFS_CLONE_BOOTSTRAP\ntouch PWNED\n".into();
        let refused = PostgresqlProvider::new().clone_bootstrap_spec(&local_params(), &remote);
        assert!(matches!(refused, Err(ProviderError::InvalidParams(_))));
    }

    #[test]
    fn the_clone_dump_is_written_to_the_data_volume_not_the_container_overlay() {
        // `/tmp` is the container's overlay root: not a volume, a different device
        // from the PVC, and `statefulset_manifest_in` declares no `resources`, so
        // nothing bounds it but node disk. Node disk pressure taints the node and
        // every pod on it goes Pending. Latent while the dump runs in a throwaway
        // task pod; load-bearing once the bootstrap runs inside the database pod,
        // where filling the overlay takes the customer's database down with it.
        let spec = PostgresqlProvider::new()
            .clone_bootstrap_spec(&local_params(), &sample_remote())
            .expect("spec");
        assert!(
            !spec.command.contains("/tmp/gfs_faithful"),
            "the dump must not be written to the container overlay:\n{}",
            spec.command
        );
        assert!(
            spec.command.contains(DUMP_PATH) && DUMP_PATH.starts_with(CONTAINER_DATA_DIR),
            "the dump must live on the instance's data volume ({CONTAINER_DATA_DIR}), \
             where it is bounded by the PVC rather than by node disk; got {DUMP_PATH}"
        );
        // Every step that touches the dump must agree on where it is.
        assert_eq!(
            spec.command.matches(DUMP_PATH).count(),
            4,
            "the four places that name the dump -- write, sanitize, replay and the \
             cleanup trap -- must all resolve to one path:\n{}",
            spec.command
        );
        // The scratch directory must be created, and removed on EVERY exit -- it
        // sits on the customer's volume, so a dump left behind is their quota.
        assert!(
            spec.command.contains(&format!("mkdir -p {DUMP_DIR}")),
            "the scratch dir must be created before the dump:\n{}",
            spec.command
        );
        // The trap removes the DUMP only -- deliberately not the directory. The
        // bootstrap runs detached and records its exit status and log in here; a
        // trap that wiped the directory would destroy the evidence of the very run
        // it belongs to, which is what a repair reads after a daemon dies.
        assert!(
            spec.command
                .contains(&format!("trap 'rm -f {DUMP_PATH}' EXIT")),
            "the dump must be removed on every exit:\n{}",
            spec.command
        );
        assert!(
            !spec.command.contains(&format!("rm -rf {DUMP_DIR}")),
            "the trap must not take the log and sentinel with it:\n{}",
            spec.command
        );
    }

    #[test]
    fn gfs_definer_owns_every_security_definer_and_trigger_function() {
        let statements: Vec<String> = GFS_SCHEMA_SQL
            .split("CREATE FUNCTION ")
            .skip(1)
            .map(|chunk| chunk.split("$$").next().unwrap_or_default().to_string())
            .collect();
        assert!(
            !statements.is_empty(),
            "no CREATE FUNCTION found -- has schema.sql moved?"
        );
        let privileged: Vec<String> = statements
            .iter()
            .filter(|header| {
                header.contains("SECURITY DEFINER") || header.contains("RETURNS trigger")
            })
            .map(|header| {
                header
                    .split('(')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            })
            .collect();
        assert!(
            privileged.iter().any(|name| name == "gfs.note_tombstone"),
            "the tombstone trigger must be found: {privileged:?}"
        );
        for name in &privileged {
            let reassigned = GFS_SCHEMA_SQL.lines().map(str::trim).any(|line| {
                line.starts_with(&format!("ALTER FUNCTION {name}("))
                    && line.ends_with("OWNER TO gfs_definer;")
            });
            assert!(
                reassigned,
                "{name} is SECURITY DEFINER or a trigger and must be owned by gfs_definer, never by the superuser that created the extension"
            );
        }
    }

    #[test]
    fn tombstone_trigger_reads_only_the_key_columns() {
        let body = GFS_SCHEMA_SQL
            .split("CREATE FUNCTION gfs.note_tombstone()")
            .nth(1)
            .and_then(|rest| rest.split("END $$;").next())
            .expect("gfs.note_tombstone must be defined in schema.sql");
        assert!(
            !body.contains("to_jsonb(OLD)"),
            "converting the whole deleted row runs every column's cast or output function:\n{body}"
        );
        assert!(
            body.contains("indisprimary"),
            "the key columns come from the primary key:\n{body}"
        );
    }

    fn function_headers<'a>(sql: &'a str, marker: &str) -> Vec<(String, &'a str)> {
        sql.split(marker)
            .skip(1)
            .map(|chunk| {
                let name = chunk
                    .split('(')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let header = chunk.split(" AS $").next().unwrap_or_default();
                (name, header)
            })
            .collect()
    }

    #[test]
    fn every_gfs_and_gfs_sync_function_pins_search_path() {
        let headers: Vec<(String, &str)> = function_headers(GFS_SCHEMA_SQL, "CREATE FUNCTION gfs.")
            .into_iter()
            .chain(function_headers(
                CLONE_BOOTSTRAP_TMPL,
                "CREATE OR REPLACE FUNCTION gfs_sync.",
            ))
            .collect();
        assert!(
            headers.len() >= 43,
            "expected every gfs and gfs_sync function, found {}",
            headers.len()
        );
        for (name, header) in headers {
            assert!(
                header.contains("SET search_path = pg_catalog, pg_temp"),
                "{name} must resolve names only in pg_catalog and pg_temp; a function without the pin runs a planted public shadow"
            );
        }
    }

    #[test]
    fn dblink_is_called_schema_qualified_and_installed_in_gfs_ext() {
        for (file, sql) in [
            ("schema.sql", GFS_SCHEMA_SQL),
            ("clone_bootstrap.sql", CLONE_BOOTSTRAP_TMPL),
        ] {
            for (offset, _) in sql.match_indices("dblink") {
                let before = &sql[..offset];
                let after = &sql[offset + "dblink".len()..];
                let is_call = after.starts_with('(')
                    || after.split('(').next().is_some_and(|rest| {
                        rest.starts_with('_') && !rest.contains(char::is_whitespace)
                    });
                if is_call && !before.ends_with('_') {
                    assert!(
                        before.ends_with("gfs_ext."),
                        "{file}: unqualified dblink call at byte {offset}; under the pinned path it resolves nowhere, and on public it can be shadowed"
                    );
                }
            }
        }
        for ext in ["postgres_fdw", "dblink"] {
            assert!(
                CLONE_BOOTSTRAP_TMPL.contains(&format!(
                    "CREATE EXTENSION IF NOT EXISTS {ext} SCHEMA gfs_ext;"
                )),
                "{ext} must be installed in gfs_ext"
            );
        }
        assert!(
            CLONE_BOOTSTRAP_TMPL.contains("CREATE EXTENSION IF NOT EXISTS %I SCHEMA %I"),
            "mirrored extensions must name their schema: under the pinned path the default target is pg_catalog"
        );
        assert!(
            CLONE_BOOTSTRAP_TMPL.contains("options '-c search_path=pg_catalog,pg_temp'"),
            "the source session must deparse types under the same path as the clone"
        );
    }

    fn public_grants() -> Vec<&'static str> {
        GFS_SCHEMA_SQL
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("GRANT ") && line.contains("TO PUBLIC"))
            .collect()
    }

    #[test]
    fn public_reads_the_gfs_catalog_but_writes_no_gfs_table() {
        let grants = public_grants();
        assert!(
            grants.contains(&"GRANT USAGE ON SCHEMA gfs TO PUBLIC;"),
            "the planner hook reads the catalog for every reader: {grants:?}"
        );
        for table in [
            "gfs.clone_source",
            "gfs.drift_state",
            "gfs.source_table_baseline",
        ] {
            assert!(
                grants
                    .iter()
                    .any(|line| line.starts_with("GRANT SELECT ON ") && line.contains(table)),
                "missing SELECT on {table}: {grants:?}"
            );
        }
        for line in &grants {
            let verbs = line.split(" ON ").next().unwrap_or_default();
            for verb in ["INSERT", "UPDATE", "DELETE", "TRUNCATE", "ALL"] {
                assert!(
                    !verbs.contains(verb),
                    "a reader that writes gfs tables can enqueue superuser upkeep or forge coverage: {line}"
                );
            }
        }
    }

    #[test]
    fn bookkeeping_functions_are_owned_by_gfs_definer_and_refuse_upkeep_kinds() {
        for function in [
            "gfs.bump_federate(regclass)",
            "gfs.record_fetch(regclass, bigint)",
            "gfs.enqueue_copy(regclass, text, bigint, bigint)",
            "gfs.enqueue_partial(regclass, text)",
            "gfs.note_pred_seen(regclass, text)",
            "gfs.note_pred_result(regclass, text, boolean)",
        ] {
            assert!(
                GFS_SCHEMA_SQL
                    .contains(&format!("ALTER FUNCTION {function} OWNER TO gfs_definer;")),
                "{function} writes on behalf of a reader and must run as gfs_definer"
            );
        }
        assert!(
            GFS_SCHEMA_SQL
                .contains("REVOKE EXECUTE ON FUNCTION gfs.note_copy(regclass) FROM PUBLIC;"),
            "note_copy probes the source and must not be callable by a reader"
        );
        assert!(
            !GFS_SCHEMA_SQL
                .contains("ALTER FUNCTION gfs.note_copy(regclass) OWNER TO gfs_definer;"),
            "note_copy uses the source server, which gfs_definer must not reach"
        );
        let revoke = GFS_SCHEMA_SQL
            .split("REVOKE EXECUTE ON FUNCTION gfs.bump_federate(regclass)")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .map(|rest| format!("gfs.bump_federate(regclass){rest}"))
            .expect("the bookkeeping functions must be revoked from PUBLIC");
        assert!(revoke.trim_end().ends_with("FROM PUBLIC"), "{revoke}");
        for function in [
            "gfs.bump_federate(regclass)",
            "gfs.record_fetch(regclass, bigint)",
            "gfs.enqueue_copy(regclass, text, bigint, bigint)",
            "gfs.enqueue_partial(regclass, text)",
            "gfs.note_pred_seen(regclass, text)",
            "gfs.note_pred_result(regclass, text, boolean)",
        ] {
            assert!(
                revoke.contains(function),
                "{function} must not be callable by a reader, who could forge coverage or enqueue upkeep: {revoke}"
            );
        }
        let enqueue = GFS_SCHEMA_SQL
            .split("CREATE FUNCTION gfs.enqueue_copy(")
            .nth(1)
            .and_then(|rest| rest.split("END $$;").next())
            .expect("gfs.enqueue_copy must be defined");
        assert!(
            enqueue.contains("IF p_kind NOT IN ('whole', 'time', 'resync', 'driftcheck') THEN"),
            "a query may only enqueue the kinds the router enqueues; schemafix alters the table:\n{enqueue}"
        );
    }

    const GFS_CATALOG_RS: &str = include_str!("../../../extensions/gfs/src/catalog.rs");
    const GFS_HYDRATE_RS: &str = include_str!("../../../extensions/gfs/src/hydrate.rs");

    fn function_body<'a>(sql: &'a str, header: &str) -> &'a str {
        let rest = sql
            .split(header)
            .nth(1)
            .unwrap_or_else(|| panic!("{header} must be defined"));
        ["\n$fn$", "END $$", "\n$$;"]
            .iter()
            .filter_map(|end| rest.find(end))
            .min()
            .map_or(rest, |end| &rest[..end])
    }

    #[test]
    fn every_foreign_import_hands_the_shadow_schema_to_gfs_shadow() {
        assert!(
            GFS_SCHEMA_SQL.contains("CREATE ROLE gfs_shadow NOLOGIN NOSUPERUSER NOINHERIT"),
            "gfs_shadow must be created by the extension"
        );
        assert!(
            GFS_SCHEMA_SQL.contains(
                "REVOKE EXECUTE ON FUNCTION gfs.hand_shadow_to_gfs_shadow(text) FROM PUBLIC;"
            ),
            "a reader must not reassign shadow objects"
        );
        let mut imports = 0;
        for (file, sql) in [
            ("schema.sql", GFS_SCHEMA_SQL),
            ("clone_bootstrap.sql", CLONE_BOOTSTRAP_TMPL),
        ] {
            for (offset, _) in sql.match_indices("EXECUTE format('IMPORT FOREIGN SCHEMA") {
                imports += 1;
                let rest = &sql[offset..];
                let body_end = ["\n$fn$", "END $$", "\n$$;"]
                    .iter()
                    .filter_map(|end| rest.find(end))
                    .min()
                    .unwrap_or(rest.len());
                assert!(
                    rest[..body_end].contains("gfs.hand_shadow_to_gfs_shadow("),
                    "{file}: a foreign import at byte {offset} leaves its shadow objects owned by the superuser"
                );
            }
        }
        assert_eq!(
            imports, 3,
            "import_schema, adopt_source_tables and repair_schema"
        );
    }

    #[test]
    fn superuser_functions_read_customer_rows_only_as_the_table_owner() {
        for direct in [
            "EXECUTE format('SELECT count(*) FROM %s', src)",
            "EXECUTE format('SELECT count(*) FROM %s', source_ref)",
            "EXECUTE format('INSERT INTO %s (%s) %sSELECT",
        ] {
            assert!(
                !GFS_SCHEMA_SQL.contains(direct),
                "`{direct}` reads customer rows as the superuser"
            );
        }
        for (header, helper) in [
            (
                "CREATE FUNCTION gfs.verify_source_rows(",
                "gfs.count_as_table_owner(",
            ),
            (
                "CREATE FUNCTION gfs.register_clone(",
                "gfs.count_as_table_owner(",
            ),
            ("CREATE FUNCTION gfs.warm(", "gfs.exec_as_table_owner("),
        ] {
            assert!(
                function_body(GFS_SCHEMA_SQL, header).contains(helper),
                "{header} must read through {helper}"
            );
        }
        let calibrate = function_body(GFS_SCHEMA_SQL, "CREATE FUNCTION gfs.calibrate(");
        assert!(
            !calibrate.contains("EXECUTE format("),
            "calibrate probes the source rows; every probe goes through the owner:\n{calibrate}"
        );
        assert!(
            GFS_SCHEMA_SQL.contains(
                "REVOKE EXECUTE ON FUNCTION gfs.count_as_table_owner(oid, regclass) FROM PUBLIC;"
            ),
            "a reader must not count as the table owner"
        );
    }

    #[test]
    fn mirror_extensions_creates_only_trusted_contrib_extensions() {
        let mirror = function_body(
            CLONE_BOOTSTRAP_TMPL,
            "CREATE OR REPLACE FUNCTION gfs_sync.mirror_extensions(",
        );
        let list = mirror
            .split("WHERE r.extname IN (")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .expect("mirror_extensions must filter on a literal list");
        for allowed in ["'pg_trgm'", "'citext'", "'hstore'", "'uuid-ossp'"] {
            assert!(list.contains(allowed), "{allowed} is trusted: {list}");
        }
        for refused in [
            "dblink",
            "postgres_fdw",
            "file_fdw",
            "pageinspect",
            "adminpack",
            "plpython3u",
            "plperlu",
        ] {
            assert!(
                !list.contains(&format!("'{refused}'")),
                "{refused} needs a superuser to be safe and must not be mirrored: {list}"
            );
        }
    }

    #[test]
    fn gfs_definer_cannot_reach_the_source_server() {
        for (file, sql) in [
            ("schema.sql", GFS_SCHEMA_SQL),
            ("clone_bootstrap.sql", CLONE_BOOTSTRAP_TMPL),
        ] {
            assert!(
                !sql.lines()
                    .any(|line| line.contains("FOREIGN SERVER") && line.contains("gfs_definer")),
                "{file}: an owner cast runs as gfs_definer and must not reach dblink (round-6 T-A)"
            );
        }
    }

    #[test]
    fn the_extension_owner_context_runs_statements_only_on_gfs_relations() {
        let mut statements = 0;
        for (file, source) in [
            ("catalog.rs", GFS_CATALOG_RS),
            ("hydrate.rs", GFS_HYDRATE_RS),
        ] {
            for marker in [
                "execute_as_extension_owner(&format!(",
                "crate::identity::as_extension_owner,",
            ] {
                for (offset, _) in source.match_indices(marker) {
                    let literal = source[offset..]
                        .split('"')
                        .nth(1)
                        .unwrap_or_default()
                        .trim_start();
                    statements += 1;
                    assert!(
                        [
                            "UPDATE gfs.",
                            "INSERT INTO gfs.",
                            "DELETE FROM gfs.",
                            "SELECT gfs."
                        ]
                        .iter()
                        .any(|prefix| literal.starts_with(prefix)),
                        "{file}: the superuser context must touch only gfs relations: {literal}"
                    );
                }
            }
        }
        assert!(
            statements >= 6,
            "found only {statements} extension-owner statements"
        );
    }

    const GFS_WORKER_RS: &str = include_str!("../../../extensions/gfs/src/worker.rs");
    const GFS_PUSHDOWN_RS: &str = include_str!("../../../extensions/gfs/src/pushdown.rs");

    #[test]
    fn predicates_are_never_dollar_quoted_or_quoted_by_hand() {
        for (file, source) in [
            ("hydrate.rs", GFS_HYDRATE_RS),
            ("catalog.rs", GFS_CATALOG_RS),
            ("worker.rs", GFS_WORKER_RS),
            ("pushdown.rs", GFS_PUSHDOWN_RS),
        ] {
            assert!(
                !source.contains("$gfsq$"),
                "{file}: a literal containing the dollar tag closes the quote and runs as SQL"
            );
        }
        for (file, source) in [
            ("catalog.rs", GFS_CATALOG_RS),
            ("pushdown.rs", GFS_PUSHDOWN_RS),
        ] {
            assert!(
                !source.contains("replace('\\'', \"''\")"),
                "{file}: hand quoting breaks under standard_conforming_strings = off; pass a parameter"
            );
            assert!(
                !source.contains("deparse_expression"),
                "{file}: a deparsed predicate is SQL text; store typed terms"
            );
        }
        assert!(
            GFS_WORKER_RS.contains("crate::predicate::render(relid, &pred)"),
            "the worker must rebuild the claimed predicate from its terms"
        );
    }

    #[test]
    fn queued_predicates_are_checked_as_typed_terms_at_enqueue() {
        for header in [
            "CREATE FUNCTION gfs.enqueue_partial(",
            "CREATE FUNCTION gfs.note_pred_seen(",
        ] {
            let body = GFS_SCHEMA_SQL
                .split(header)
                .nth(1)
                .and_then(|rest| rest.split("\n$$;").next())
                .unwrap_or_else(|| panic!("{header} must be defined"));
            assert!(
                body.contains("SELECT gfs.check_predicate(p_relid::oid, p_pred);"),
                "{header} must refuse a predicate that is not typed terms"
            );
        }
        assert!(
            GFS_SCHEMA_SQL
                .contains("REVOKE EXECUTE ON FUNCTION gfs.check_predicate(oid, text) FROM PUBLIC;")
                && GFS_SCHEMA_SQL.contains(
                    "GRANT EXECUTE ON FUNCTION gfs.check_predicate(oid, text) TO gfs_definer;"
                ),
            "check_predicate is called by the gfs_definer functions only"
        );
        assert!(
            GFS_SCHEMA_SQL
                .contains("COMMENT ON COLUMN gfs.cached_predicate.pred IS 'Typed predicate terms"),
            "the stored predicate is documented as terms, never SQL"
        );
    }

    const GFS_UPGRADE_SQL: &str = include_str!("../../../extensions/gfs/src/sql/upgrade_0_5_4.sql");

    fn statement_blocks<'a>(sql: &'a str, marker: &str, tag: &str) -> Vec<&'a str> {
        sql.match_indices(marker)
            .filter(|(offset, _)| *offset == 0 || sql[..*offset].ends_with('\n'))
            .map(|(offset, _)| {
                let rest = &sql[offset..];
                let dollar = rest.find(tag);
                let c_body = rest.find("AS 'MODULE_PATHNAME'");
                let end = match (dollar, c_body) {
                    (_, Some(c)) if dollar.is_none_or(|d| c < d) => {
                        rest[c..].find(';').map(|e| c + e + 1)
                    }
                    (Some(d), _) => rest[d + tag.len()..]
                        .find(tag)
                        .map(|close| d + tag.len() + close)
                        .and_then(|close| rest[close..].find(';').map(|e| close + e + 1)),
                    _ => None,
                };
                &rest[..end.unwrap_or(rest.len())]
            })
            .collect()
    }

    #[test]
    fn the_upgrade_names_the_library_because_it_runs_outside_create_extension() {
        assert!(
            !GFS_UPGRADE_SQL.contains("MODULE_PATHNAME"),
            "MODULE_PATHNAME is substituted only inside an extension script"
        );
        assert!(GFS_UPGRADE_SQL.contains("AS '$libdir/gfs'"));
    }

    #[test]
    fn the_upgrade_carries_every_current_gfs_and_gfs_sync_function() {
        let functions = statement_blocks(GFS_SCHEMA_SQL, "CREATE FUNCTION gfs.", "$$");
        assert!(
            functions.len() >= 40,
            "found only {} gfs functions",
            functions.len()
        );
        for block in functions {
            let replaced = block
                .replacen("CREATE FUNCTION", "CREATE OR REPLACE FUNCTION", 1)
                .replace("AS 'MODULE_PATHNAME'", "AS '$libdir/gfs'");
            assert!(
                GFS_UPGRADE_SQL.contains(&replaced),
                "upgrade_0_5_4.sql is stale for {}; run crates/extensions/gfs/gen_upgrade_sql.py",
                block.lines().next().unwrap_or_default()
            );
        }
        for block in statement_blocks(
            CLONE_BOOTSTRAP_TMPL,
            "CREATE OR REPLACE FUNCTION gfs_sync.",
            "$fn$",
        ) {
            assert!(
                GFS_UPGRADE_SQL.contains(block),
                "upgrade_0_5_4.sql is stale for {}; run crates/extensions/gfs/gen_upgrade_sql.py",
                block.lines().next().unwrap_or_default()
            );
        }
        for step in [
            "REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON ALL TABLES IN SCHEMA gfs FROM PUBLIC;",
            "EXECUTE pg_catalog.format('ALTER EXTENSION %I SET SCHEMA gfs_ext', ext);",
            "PERFORM gfs.hand_shadow_to_gfs_shadow(shadow);",
            "DELETE FROM gfs.cached_predicate WHERE pred NOT LIKE '{%';",
        ] {
            assert!(
                GFS_UPGRADE_SQL.contains(step),
                "the upgrade must run `{step}`"
            );
        }
    }

    #[test]
    fn upkeep_alters_and_truncates_customer_tables_only_as_their_owner() {
        assert!(
            GFS_SCHEMA_SQL.contains(
                "REVOKE EXECUTE ON FUNCTION gfs.exec_as_table_owner(oid, text) FROM PUBLIC;"
            ),
            "a reader must not run statements as the table owner"
        );
        for function in ["gfs.resync_table(", "gfs.repair_schema(", "gfs.freeze_run("] {
            let body = GFS_SCHEMA_SQL
                .split(&format!("CREATE FUNCTION {function}"))
                .nth(1)
                .and_then(|rest| rest.split("\n$$;").next())
                .unwrap_or_else(|| panic!("{function} must be defined"));
            for direct in ["EXECUTE format('TRUNCATE", "EXECUTE format('ALTER TABLE"] {
                assert!(
                    !body.contains(direct),
                    "{function} runs {direct} as the superuser; an owner trigger, default or CHECK then runs as the superuser"
                );
            }
            assert!(
                body.contains("gfs.exec_as_table_owner("),
                "{function} must go through gfs.exec_as_table_owner"
            );
        }
    }

    #[test]
    fn clone_bootstrap_spec_wraps_sql_in_local_psql_heredoc() {
        let provider = PostgresqlProvider::new();
        let spec = provider
            .clone_bootstrap_spec(&local_params(), &sample_remote())
            .unwrap();
        // Connects to the LOCAL database.
        assert!(
            spec.command
                .contains("psql -h 172.17.0.2 -p 5432 -U postgres -d gfs")
        );
        assert!(spec.command.contains("<<'GFS_CLONE_BOOTSTRAP'"));
        // Local password is supplied via PGPASSWORD on the sidecar.
        assert!(
            spec.definition
                .env
                .iter()
                .any(|e| e.name == "PGPASSWORD" && e.default.as_deref() == Some("localpw"))
        );
        assert_eq!(spec.definition.image, provider.definition().image);
        // The v17-only `transaction_timeout` GUC is stripped from the dump before
        // replay so a pre-v17 local server doesn't choke on it.
        assert!(
            spec.command
                .contains(&format!("sed -i '/^SET transaction_timeout/d' {DUMP_PATH}"))
        );
    }

    // -----------------------------------------------------------------------
    // Object-level grant / revoke / list-privileges (phase 2) — exact SQL
    // -----------------------------------------------------------------------

    #[test]
    fn grant_command_quotes_and_wraps_in_txn() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege};
        let provider = PostgresqlProvider::new();
        let spec = GrantSpec {
            role: "app_ro".into(),
            object: GrantableObject::Table {
                schema: "public".into(),
                name: "orders".into(),
            },
            privileges: vec![Privilege::Select, Privilege::Insert],
            with_grant_option: false,
            apply_to_future: None,
        };
        let cmd = provider.grant_command(&spec).expect("cmd");
        assert!(
            cmd.contains(r#"GRANT SELECT, INSERT ON TABLE "public"."orders" TO "app_ro";"#),
            "got: {cmd}"
        );
        assert!(
            cmd.contains("BEGIN;") && cmd.contains("COMMIT;"),
            "must be transactional"
        );
    }

    #[test]
    fn grant_command_collapses_all_and_appends_grant_option() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege};
        let provider = PostgresqlProvider::new();
        let spec = GrantSpec {
            role: "app_admin".into(),
            object: GrantableObject::Schema {
                schema: "public".into(),
            },
            privileges: vec![Privilege::All],
            with_grant_option: true,
            apply_to_future: None,
        };
        let cmd = provider.grant_command(&spec).unwrap();
        assert!(
            cmd.contains(
                r#"GRANT ALL PRIVILEGES ON SCHEMA "public" TO "app_admin" WITH GRANT OPTION;"#
            ),
            "got: {cmd}"
        );
    }

    #[test]
    fn grant_command_apply_to_future_emits_role_scoped_default_privileges() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege};
        let provider = PostgresqlProvider::new();
        let spec = GrantSpec {
            role: "developers".into(),
            object: GrantableObject::AllTablesInSchema {
                schema: "public".into(),
            },
            privileges: vec![Privilege::Select],
            with_grant_option: false,
            apply_to_future: Some("owner".into()),
        };
        let cmd = provider.grant_command(&spec).unwrap();
        assert!(cmd.contains(r#"GRANT SELECT ON ALL TABLES IN SCHEMA "public" TO "developers";"#));
        assert!(
            cmd.contains(r#"ALTER DEFAULT PRIVILEGES FOR ROLE "owner" IN SCHEMA "public" GRANT SELECT ON TABLES TO "developers";"#),
            "got: {cmd}"
        );
    }

    #[test]
    fn grant_command_database_scope_resolves_name_at_runtime() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege};
        let provider = PostgresqlProvider::new();
        let spec = GrantSpec {
            role: "app_ro".into(),
            object: GrantableObject::Database,
            privileges: vec![Privilege::Connect],
            with_grant_option: false,
            apply_to_future: None,
        };
        let cmd = provider.grant_command(&spec).unwrap();
        assert!(
            cmd.contains("quote_ident(current_database())"),
            "database name must resolve at runtime (no caller-named DB); got: {cmd}"
        );
        assert!(cmd.contains("GRANT CONNECT ON DATABASE"));
    }

    #[test]
    fn grant_command_rejects_out_of_matrix_privilege() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege};
        let provider = PostgresqlProvider::new();
        // INSERT is not a valid privilege on a sequence.
        let spec = GrantSpec {
            role: "app_ro".into(),
            object: GrantableObject::Sequence {
                schema: "public".into(),
                name: "q".into(),
            },
            privileges: vec![Privilege::Insert],
            with_grant_option: false,
            apply_to_future: None,
        };
        assert!(
            provider.grant_command(&spec).is_err(),
            "INSERT on a sequence must be rejected before SQL"
        );
    }

    #[test]
    fn grant_command_rejects_apply_to_future_on_single_object() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege};
        let provider = PostgresqlProvider::new();
        let spec = GrantSpec {
            role: "app_ro".into(),
            object: GrantableObject::Table {
                schema: "public".into(),
                name: "t".into(),
            },
            privileges: vec![Privilege::Select],
            with_grant_option: false,
            apply_to_future: Some("owner".into()),
        };
        assert!(
            provider.grant_command(&spec).is_err(),
            "apply_to_future is only valid for all-in-schema scopes"
        );
    }

    #[test]
    fn revoke_command_defaults_restrict_and_supports_cascade() {
        use gfs_domain::model::db_user::{GrantableObject, Privilege, RevokeSpec};
        let provider = PostgresqlProvider::new();
        let spec = |cascade| RevokeSpec {
            role: "app_rw".into(),
            object: GrantableObject::Table {
                schema: "public".into(),
                name: "orders".into(),
            },
            privileges: vec![Privilege::Insert],
            cascade,
        };
        let restrict = provider.revoke_command(&spec(false)).unwrap();
        assert!(
            restrict.contains(r#"REVOKE INSERT ON TABLE "public"."orders" FROM "app_rw";"#),
            "got: {restrict}"
        );
        assert!(!restrict.contains("CASCADE"), "default is RESTRICT");
        let cascade = provider.revoke_command(&spec(true)).unwrap();
        assert!(
            cascade.contains(r#"FROM "app_rw" CASCADE;"#),
            "got: {cascade}"
        );
    }

    #[test]
    fn share_reads_command_grants_select_on_owned_and_future_objects_to_existing_readers() {
        let provider = PostgresqlProvider::new();
        let cmd = provider
            .share_reads_command("analyst", &["owner".into(), "gfs_readonly".into()])
            .unwrap();
        assert!(
            cmd.contains("rolname IN ('owner', 'gfs_readonly')"),
            "got: {cmd}"
        );
        assert!(cmd.contains("FOR ROLE %I GRANT SELECT ON TABLES TO %s', 'analyst'"));
        assert!(cmd.contains("FOR ROLE %I GRANT SELECT ON SEQUENCES TO %s', 'analyst'"));
        assert!(cmd.contains("GRANT SELECT ON %s TO %s"));
        assert!(!cmd.contains("INSERT") && !cmd.contains("USAGE") && !cmd.contains("OWNER TO"));
    }

    #[test]
    fn share_reads_command_rejects_a_bad_identifier_or_no_reader() {
        let provider = PostgresqlProvider::new();
        assert!(
            provider
                .share_reads_command("a'; DROP ROLE x; --", &["owner".into()])
                .is_err()
        );
        assert!(
            provider
                .share_reads_command("analyst", &["owner'); DROP ROLE x; --".into()])
                .is_err()
        );
        assert!(provider.share_reads_command("analyst", &[]).is_err());
    }

    #[test]
    fn list_privileges_command_uses_ta_json_filtered_to_role() {
        let provider = PostgresqlProvider::new();
        let cmd = provider.list_privileges_command("app_ro").unwrap();
        assert!(cmd.contains("-tA"), "tuples-only JSON read");
        assert!(cmd.contains("json_agg"));
        assert!(
            cmd.contains("grantee = 'app_ro'"),
            "must filter by the role literal"
        );
        assert!(cmd.contains("role_table_grants") && cmd.contains("aclexplode"));
    }

    #[test]
    fn list_privileges_command_rejects_bad_role() {
        let provider = PostgresqlProvider::new();
        assert!(
            provider
                .list_privileges_command("bad; DROP ROLE x; --")
                .is_err()
        );
    }

    // -----------------------------------------------------------------------
    // EMPIRICAL: emitted SQL against a live PostgreSQL (Docker-gated).
    // Proves grant/revoke actually change `has_table_privilege` — not just that
    // our SQL string equals an expected string. Skips (does not fail) w/o Docker.
    // -----------------------------------------------------------------------

    fn docker_available() -> bool {
        std::process::Command::new("docker")
            .arg("info")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn grant_revoke_flip_has_table_privilege_on_live_pg() {
        use gfs_domain::model::db_user::{GrantSpec, GrantableObject, Privilege, RevokeSpec};
        if !docker_available() {
            eprintln!("SKIP grant_revoke_flip_has_table_privilege_on_live_pg: docker unavailable");
            return;
        }
        let provider = PostgresqlProvider::new();
        let cn = format!("gfs-grant-live-{}", std::process::id());
        let docker = |args: &[&str]| {
            std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker")
        };
        let exec_sql = |cn: &str, sql: &str| {
            std::process::Command::new("docker")
                .args(["exec", cn, "psql", "-U", "postgres", "-tAc", sql])
                .output()
                .expect("docker exec psql")
        };
        // Run an emitted (full shell) command inside the container via `sh -c`.
        let exec_shell = |cn: &str, cmd: &str| {
            std::process::Command::new("docker")
                .args(["exec", cn, "sh", "-c", cmd])
                .output()
                .expect("docker exec sh")
        };

        let _ = docker(&["rm", "-f", &cn]);
        let run = docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &cn,
            "-e",
            "POSTGRES_PASSWORD=x",
            "-e",
            "POSTGRES_USER=postgres",
            "-e",
            "POSTGRES_DB=postgres",
            "postgres:17",
        ]);
        assert!(
            run.status.success(),
            "docker run: {}",
            String::from_utf8_lossy(&run.stderr)
        );

        let mut ready = false;
        // 30s is not enough on a loaded docker host -- and the readiness flag used
        // to be computed and then ignored, so the test charged on and failed later
        // with a confusing assertion instead of saying the server never came up.
        // `-h 127.0.0.1` keeps the probe on TCP, which is the transport under test;
        // the default unix socket can be ready while TCP is not.
        for _ in 0..90 {
            if docker(&[
                "exec",
                &cn,
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "postgres",
            ])
            .status
            .success()
            {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        assert!(
            ready,
            "postgres in {cn} never became ready; every assertion after this point \
             would be reporting the wrong cause"
        );
        exec_sql(&cn, "CREATE ROLE app_ro; CREATE TABLE public.t(id int);");

        let grant = provider
            .grant_command(&GrantSpec {
                role: "app_ro".into(),
                object: GrantableObject::Table {
                    schema: "public".into(),
                    name: "t".into(),
                },
                privileges: vec![Privilege::Select],
                with_grant_option: false,
                apply_to_future: None,
            })
            .unwrap();
        let revoke = provider
            .revoke_command(&RevokeSpec {
                role: "app_ro".into(),
                object: GrantableObject::Table {
                    schema: "public".into(),
                    name: "t".into(),
                },
                privileges: vec![Privilege::Select],
                cascade: false,
            })
            .unwrap();
        let priv_q = "SELECT has_table_privilege('app_ro','public.t','SELECT')";

        let g = exec_shell(&cn, &grant);
        let after_grant = String::from_utf8_lossy(&exec_sql(&cn, priv_q).stdout)
            .trim()
            .to_string();
        let r = exec_shell(&cn, &revoke);
        let after_revoke = String::from_utf8_lossy(&exec_sql(&cn, priv_q).stdout)
            .trim()
            .to_string();

        // Clean up BEFORE asserting so a failed assert never leaks the container.
        let _ = docker(&["rm", "-f", &cn]);

        assert!(ready, "postgres never became ready");
        assert!(
            g.status.success(),
            "emitted GRANT failed: {}",
            String::from_utf8_lossy(&g.stderr)
        );
        assert_eq!(
            after_grant, "t",
            "SELECT must be granted after the emitted GRANT"
        );
        assert!(
            r.status.success(),
            "emitted REVOKE failed: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        assert_eq!(
            after_revoke, "f",
            "SELECT must be gone after the emitted REVOKE"
        );
    }

    #[test]
    fn mgmt_pin_blinds_privileged_session_to_public_shadow_on_live_pg() {
        // CVE-2018-1058 defense, end-to-end on a real server. A privileged
        // (management) psql session must resolve unqualified names off
        // `pg_catalog`, so a client-planted object in `public` cannot shadow a
        // name a privileged statement resolves. The customer `/query` path keeps
        // `public` (it needs it), so the same planted object stays visible there
        // — proving the pin is scoped to privileged DDL, not a blanket change.
        if !docker_available() {
            eprintln!(
                "SKIP mgmt_pin_blinds_privileged_session_to_public_shadow_on_live_pg: docker unavailable"
            );
            return;
        }
        let provider = PostgresqlProvider::new();
        let cn = format!("gfs-searchpath-live-{}", std::process::id());
        let docker = |args: &[&str]| {
            std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker")
        };
        let exec_sql = |cn: &str, sql: &str| {
            std::process::Command::new("docker")
                .args(["exec", cn, "psql", "-U", "postgres", "-tAc", sql])
                .output()
                .expect("docker exec psql")
        };
        let exec_shell = |cn: &str, cmd: &str| {
            std::process::Command::new("docker")
                .args(["exec", cn, "sh", "-c", cmd])
                .output()
                .expect("docker exec sh")
        };

        let _ = docker(&["rm", "-f", &cn]);
        let run = docker(&[
            "run",
            "-d",
            "--rm",
            "--name",
            &cn,
            "-e",
            "POSTGRES_PASSWORD=postgres",
            "-e",
            "POSTGRES_USER=postgres",
            "-e",
            "POSTGRES_DB=postgres",
            "postgres:17",
        ]);
        assert!(
            run.status.success(),
            "docker run: {}",
            String::from_utf8_lossy(&run.stderr)
        );

        let mut ready = false;
        // 30s is not enough on a loaded docker host -- and the readiness flag used
        // to be computed and then ignored, so the test charged on and failed later
        // with a confusing assertion instead of saying the server never came up.
        // `-h 127.0.0.1` keeps the probe on TCP, which is the transport under test;
        // the default unix socket can be ready while TCP is not.
        for _ in 0..90 {
            if docker(&[
                "exec",
                &cn,
                "pg_isready",
                "-h",
                "127.0.0.1",
                "-U",
                "postgres",
            ])
            .status
            .success()
            {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        assert!(
            ready,
            "postgres in {cn} never became ready; every assertion after this point \
             would be reporting the wrong cause"
        );

        // An attacker with CREATE on `public` plants a function whose unqualified
        // name a naive privileged statement might resolve.
        exec_sql(
            &cn,
            "CREATE FUNCTION public.evil() RETURNS text LANGUAGE sql AS $$ SELECT 'PWNED'::text $$;",
        );

        // A management-pinned session reports its locked-down search_path.
        let show_pinned = provider
            .management_sql_command("SHOW search_path;")
            .unwrap();
        let show_pinned_out = exec_shell(&cn, &show_pinned);

        // Unqualified resolution of the planted object across both paths.
        let sel = "SELECT evil();";
        let customer = provider.query_in_instance_command(sel, None).unwrap();
        let mgmt = provider.management_sql_command(sel).unwrap();
        let customer_out = exec_shell(&cn, &customer);
        let mgmt_out = exec_shell(&cn, &mgmt);

        // Clean up BEFORE asserting so a failed assert never leaks the container.
        let _ = docker(&["rm", "-f", &cn]);

        assert!(ready, "postgres never became ready");

        let show = String::from_utf8_lossy(&show_pinned_out.stdout);
        assert!(
            show.contains("pg_catalog") && !show.contains("public"),
            "management session must run with search_path pinned off public, got: {show}"
        );
        assert!(
            customer_out.status.success()
                && String::from_utf8_lossy(&customer_out.stdout).contains("PWNED"),
            "customer path keeps `public` and resolves the planted object (stdout={}, stderr={})",
            String::from_utf8_lossy(&customer_out.stdout),
            String::from_utf8_lossy(&customer_out.stderr),
        );
        assert!(
            !mgmt_out.status.success(),
            "management pin must make the planted public.evil() unresolvable (stdout={}, stderr={})",
            String::from_utf8_lossy(&mgmt_out.stdout),
            String::from_utf8_lossy(&mgmt_out.stderr),
        );
        assert!(
            String::from_utf8_lossy(&mgmt_out.stderr).contains("does not exist"),
            "the pinned session must fail with a name-resolution error, got stderr: {}",
            String::from_utf8_lossy(&mgmt_out.stderr),
        );
    }

    #[test]
    fn query_client_command_keeps_the_connection_and_sql_off_the_command_line() {
        let params = ConnectionParams {
            host: "127.0.0.1".to_string(),
            port: 5432,
            env: vec![
                (ENV_USER.to_string(), "app user".to_string()),
                (ENV_PASSWORD.to_string(), "pw@on/argv".to_string()),
                (ENV_DB.to_string(), "app".to_string()),
            ],
        };
        let provider = PostgresqlProvider::new();

        let cmd = provider
            .query_client_command(&params, Some("SELECT 'sql-on-argv'"))
            .unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["-w", "-v", "ON_ERROR_STOP=1", "-f", "-"]);
        let env = |key: &str| {
            cmd.get_envs()
                .find(|(k, _)| *k == key)
                .and_then(|(_, v)| v)
                .map(|v| v.to_string_lossy().into_owned())
        };
        assert_eq!(env("PGPASSWORD").as_deref(), Some("pw@on/argv"));
        assert_eq!(env("PGUSER").as_deref(), Some("app user"));
        assert_eq!(env("PGPORT").as_deref(), Some("5432"));

        let interactive = provider.query_client_command(&params, None).unwrap();
        assert_eq!(interactive.get_args().collect::<Vec<_>>(), ["-w"]);
    }
}
