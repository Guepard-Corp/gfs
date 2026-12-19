//! Registry of database **providers**. Each provider supplies a
//! [`ComputeDefinition`] and provider-specific behaviour (connection string,
//! name, version extraction, etc.).
//!
//! Use [`DatabaseProviderRegistry::register`] to add a provider, and
//! [`DatabaseProviderRegistry::get`] / [`DatabaseProviderRegistry::list`] to look them up.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, RwLock};

use crate::model::db_user::{DeployEnvSpec, GrantSpec, RevokeSpec, RolePreset, RoleSpec};
use crate::ports::compute::{ComputeDefinition, ComputeResources};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("definition already registered: '{0}'")]
    AlreadyRegistered(String),

    #[error("definition not found: '{0}'")]
    NotFound(String),

    #[error("internal error: {0}")]
    Internal(String),
}

/// A database role's own login, for running a query as that role.
#[derive(Clone, Copy)]
pub struct RoleLogin<'a> {
    pub username: &'a str,
    pub password: &'a str,
}

impl<'a> RoleLogin<'a> {
    /// The username, trimmed; an empty one is refused.
    pub fn validated_username(&self) -> std::result::Result<&'a str, ProviderError> {
        let username = self.username.trim();
        if username.is_empty() {
            return Err(ProviderError::InvalidParams(
                "a query run as a role needs a role name".into(),
            ));
        }
        Ok(username)
    }

    /// The validated username, single-quoted for a `sh -c` command line. The
    /// password never goes on a command line: see [`Self::stdin_with`].
    pub fn shell_quoted_username(&self) -> std::result::Result<String, ProviderError> {
        Ok(crate::utils::shell::shell_single_quote(
            self.validated_username()?,
        ))
    }

    /// The stdin of a role-scoped query command: the password on the first
    /// line, which the command reads into its client's password variable,
    /// then `sql` for the client to read. A password the first line cannot
    /// carry (a line break, or a NUL no shell variable can hold) is refused.
    pub fn stdin_with(&self, sql: &str) -> std::result::Result<String, ProviderError> {
        if self.password.contains(['\n', '\r', '\0']) {
            return Err(ProviderError::InvalidParams(
                "a role's password cannot contain a line break or a NUL".into(),
            ));
        }
        if sql.trim().is_empty() {
            return Err(ProviderError::InvalidParams("empty SQL".into()));
        }
        Ok(format!("{}\n{sql}", self.password))
    }
}

impl std::fmt::Debug for RoleLogin<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoleLogin")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("missing required env var for connection string: '{0}'")]
    MissingEnvVar(String),

    #[error("invalid connection params: {0}")]
    InvalidParams(String),

    #[error("unsupported format: '{0}'")]
    UnsupportedFormat(String),

    /// The database is held by another writer and could not be quiesced.
    ///
    /// Kept distinct from [`ProviderError::InvalidParams`] because callers may
    /// reasonably choose to proceed without quiescing when a database is merely
    /// *busy* — but must never make that choice when the database could not be
    /// opened or read at all, where proceeding would snapshot something
    /// unusable.
    #[error("database is busy: {0}")]
    Busy(String),
}

pub type Result<T> = std::result::Result<T, RegistryError>;

// ---------------------------------------------------------------------------
// Connection params
// ---------------------------------------------------------------------------

/// Parameters used by a provider to build a client connection string.
/// `env` typically holds container environment (e.g. POSTGRES_USER, POSTGRES_PASSWORD).
#[derive(Debug, Clone, Default)]
pub struct ConnectionParams {
    pub host: String,
    pub port: u16,
    /// Environment variables (e.g. from the running container) for user, password, db name.
    pub env: Vec<(String, String)>,
}

impl ConnectionParams {
    /// Look up an env var by name (case-sensitive).
    pub fn get_env(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

// ---------------------------------------------------------------------------
// Supported feature
// ---------------------------------------------------------------------------

/// A supported feature with an identifier and human-readable description.
/// Used for discovery/listing (e.g. `gfs providers`).
#[derive(Debug, Clone)]
pub struct SupportedFeature {
    /// Feature identifier (e.g. `"tls"`, `"schema"`, `"backup"`).
    pub id: String,
    /// Short human-readable description of the feature.
    pub description: String,
}

/// A database provider argument.
#[derive(Debug, Clone)]
pub struct DatabaseProviderArg {
    /// Argument name (e.g. `"tls"`, `"schema"`, `"backup"`).
    pub name: String,
    /// Argument value.
    pub value: String,
}

// ---------------------------------------------------------------------------
// Import / Export types
// ---------------------------------------------------------------------------

/// A data format supported by a provider for import/export.
#[derive(Debug, Clone)]
pub struct DataFormat {
    /// Format identifier (e.g. `"sql"`, `"custom"`, `"directory"`).
    pub id: String,
    /// Human-readable description of the format.
    pub description: String,
    /// Default file extension (e.g. `".sql"`, `".dump"`).
    pub file_extension: String,
}

/// Sidecar spec for exporting data from a database.
///
/// The provider returns a [`ComputeDefinition`] for an ephemeral tool instance
/// (e.g. a postgres image that ships `pg_dump`) together with the shell command
/// to run inside it. The orchestrator sets `definition.host_data_dir` to the
/// host directory where the exported file should land.
#[derive(Debug, Clone)]
pub struct ExportSpec {
    /// Compute definition for the tool sidecar.
    /// `data_dir` = path inside the sidecar where the output file is written.
    /// `host_data_dir` = set by the orchestrator to the host output directory.
    pub definition: ComputeDefinition,
    /// Shell command to execute in the sidecar.
    pub command: String,
    /// Name of the output file inside `definition.data_dir`.
    pub output_filename: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedImport {
    AppliesNothing,
    AppliesWhatTheScriptCommitted,
    KeepsWhatWasLoaded,
    DeletesWhatItCreated,
}

impl FailedImport {
    pub fn describe(self) -> &'static str {
        match self {
            Self::AppliesNothing => {
                "The import runs as one transaction, so none of the file was applied."
            }
            Self::AppliesWhatTheScriptCommitted => {
                "The import runs as one transaction, so none of the file was applied, unless the \
                 file has a COMMIT of its own: what ran up to its last COMMIT remains, and so \
                 does each statement after it that succeeded."
            }
            Self::KeepsWhatWasLoaded => {
                "What the import loaded before it stopped was applied and remains: this \
                 database cannot load a file as one transaction."
            }
            Self::DeletesWhatItCreated => {
                "Any index this import created was deleted again, except those named above as \
                 not deleted."
            }
        }
    }
}

/// A command that loads data inside the database's own container, reading the
/// file from standard input.
#[derive(Debug, Clone)]
pub struct InInstanceImport {
    pub command: String,
    pub on_failure: FailedImport,
}

/// A command that dumps data inside the database's own container, writing the
/// dump to standard output and nothing else there.
#[derive(Debug, Clone)]
pub struct InInstanceExport {
    pub command: String,
    /// Name of the file the dump is saved as.
    pub output_filename: String,
}

/// Sidecar spec for importing data into a database.
///
/// The provider returns a [`ComputeDefinition`] for an ephemeral tool instance
/// together with the shell command to run inside it. The orchestrator sets
/// `definition.host_data_dir` to the host directory that contains the file to
/// import.
#[derive(Debug, Clone)]
pub struct ImportSpec {
    /// Compute definition for the tool sidecar.
    /// `data_dir` = path inside the sidecar where the input file is available.
    /// `host_data_dir` = set by the orchestrator to the host directory containing the file.
    pub definition: ComputeDefinition,
    /// Shell command to execute in the sidecar.
    pub command: String,
    /// Expected name of the input file inside `definition.data_dir`.
    pub input_filename: String,
    pub on_failure: FailedImport,
}

/// Sidecar spec for extracting schema metadata from a database.
///
/// The provider returns a [`ComputeDefinition`] for an ephemeral tool instance
/// (e.g. postgres image with psql) and a shell command that runs schema
/// extraction queries and outputs results to stdout. The orchestrator runs
/// the task linked to the database container and parses the output.
#[derive(Debug, Clone)]
pub struct SchemaExtractionSpec {
    /// Compute definition for the tool sidecar.
    pub definition: ComputeDefinition,
    /// Shell command to execute in the sidecar. Output must use delimiters
    /// `GFS_SCHEMA_VERSION`, `GFS_SCHEMA_SCHEMAS`, `GFS_SCHEMA_TABLES`, `GFS_SCHEMA_COLUMNS`.
    ///
    /// The command MAY additionally emit a `GFS_SCHEMA_DDL` section carrying the
    /// schema-only DDL dump. Emitting the DDL through stdout (rather than a
    /// mounted file) is the only channel that survives runtimes where the task
    /// sidecar runs on a different host than the gfs process (e.g. Kubernetes,
    /// where the task pod and the repository live on separate nodes). When the
    /// section is absent the stored schema object simply carries an empty DDL.
    pub command: String,
}

// ---------------------------------------------------------------------------
// Lazy clone
// ---------------------------------------------------------------------------

/// A read-only remote database to lazily clone from (copy-on-read).
///
/// Only `SELECT` access is assumed; nothing is created on the remote.
#[derive(Debug, Clone)]
pub struct RemoteSource {
    pub host: String,
    pub port: u16,
    pub dbname: String,
    pub user: String,
    pub password: String,
    /// Remote schemas to mirror (e.g. `["public"]`). Empty means "all
    /// non-system schemas", discovered at bootstrap time.
    pub schemas: Vec<String>,
    /// libpq `sslmode` for remote connections (`require`, `verify-full`, …).
    pub sslmode: Option<String>,
}

/// Sidecar spec that bootstraps a lazy clone inside the local GFS database.
///
/// The provider returns a [`ComputeDefinition`] for an ephemeral tool instance
/// (a database image shipping the client, e.g. `psql`) and a shell command that
/// connects to the **local** GFS database and sets up the foreign-data-wrapper
/// link, the mixed-partition tables, and the sync catalog. No data is copied at
/// bootstrap time — data is hydrated on first read.
#[derive(Debug, Clone)]
pub struct CloneSpec {
    /// Compute definition for the tool sidecar.
    pub definition: ComputeDefinition,
    /// Shell command to execute against the local database.
    pub command: String,
    /// Directory on the instance's own data volume where the bootstrap keeps its
    /// dump, its log and its exit-code sentinel. The caller launches `command`
    /// detached, polls the sentinel here, and removes the directory once it has
    /// read the outcome -- so a caller that dies mid-bootstrap leaves the evidence
    /// in place instead of losing it with the connection.
    pub scratch_dir: String,
}

/// Signal number for graceful shutdown. On Unix, 15 = SIGTERM.
pub const SIGTERM: u32 = 15;

// ---------------------------------------------------------------------------
// Embedded engines
// ---------------------------------------------------------------------------

/// Key under which [`ConnectionParams::env`] carries the absolute path of the
/// active workspace's data directory, for providers with a [`LocalEngine`].
///
/// The container path passes credentials and a host/port because it is talking
/// to a server. An embedded engine instead needs to know where the workspace
/// lives, and derives its own file layout from that directory. Passing the
/// directory rather than a file path is deliberate: it keeps every filename a
/// provider chooses inside that provider, so the orchestration layers never
/// name another engine's files.
pub const LOCAL_DATA_DIR_ENV: &str = "GFS_LOCAL_DATA_DIR";

/// In-process database operations for providers that have no compute instance.
///
/// The rest of this port describes work as commands for a runtime to execute
/// inside a running database instance. That shape assumes a server. An embedded
/// engine — SQLite, or a future DuckDB-style provider — has no server: the
/// database is a file, and the library that reads it is linked into this
/// binary. Such a provider returns an engine from
/// [`DatabaseProvider::local_engine`], and the orchestration layers call it
/// instead of provisioning a container.
///
/// Implementations should link the engine rather than shell out to a client
/// binary. Schema extraction records the engine version into commit metadata,
/// so depending on whatever client happens to be installed would make the same
/// schema produce different metadata on different machines.
pub trait LocalEngine: Send + Sync {
    /// Extract schema metadata, returning the same delimiter-separated payload
    /// that a [`SchemaExtractionSpec`] command writes to stdout
    /// (`GFS_SCHEMA_VERSION`, `GFS_SCHEMA_SCHEMAS`, `GFS_SCHEMA_TABLES`,
    /// `GFS_SCHEMA_COLUMNS`, and optionally `GFS_SCHEMA_DDL`).
    ///
    /// Returning the same format as the container path means both feed one
    /// parser, rather than each assembling metadata its own way.
    fn extract_schema(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError>;

    /// One-time setup at `gfs init`, before the user's process has opened the
    /// database.
    ///
    /// Most embedded engines create their own file on first write, so there is
    /// nothing to do here — hence the no-op default, which leaves SQLite and
    /// every other provider untouched. The exception is a file-format property
    /// that is fixed when the file is created and immutable afterwards (DuckDB's
    /// `block_size`): GFS cannot apply it to a file the user's application will
    /// write later, so when the caller has asked for one the engine lays down an
    /// empty file carrying it. Implementations must be idempotent and must never
    /// touch a file that already exists — the user may be bringing their own.
    fn initialize(&self, params: &ConnectionParams) -> std::result::Result<(), ProviderError> {
        let _ = params;
        Ok(())
    }

    /// Quiesce the database and hold it quiescent until the returned guard is
    /// dropped.
    ///
    /// The counterpart to [`DatabaseProvider::prepare_for_snapshot`], whose
    /// commands a runtime executes inside an instance before pausing it. An
    /// embedded engine has no instance to pause, and — more importantly — the
    /// process writing the database is the user's own application, which no
    /// container could freeze either. So the engine must exclude writers itself,
    /// using whatever locking it provides, and keep them excluded while the
    /// storage layer copies the files.
    ///
    /// The caller holds the guard across `snapshot()` and drops it afterwards.
    /// Returning `Ok(None)` means there was nothing to quiesce — a repository
    /// initialised but never written to has no database yet, and that must not
    /// fail the commit.
    ///
    /// Implementations should fail rather than block indefinitely when another
    /// writer holds the database: the caller decides whether an unquiesced
    /// snapshot is acceptable.
    fn prepare_for_snapshot(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Option<Box<dyn SnapshotGuard>>, ProviderError>;

    /// Write the database to `destination` in `format`.
    ///
    /// The container path builds an [`ExportSpec`] for a sidecar to run; an
    /// embedded engine has no sidecar, so it writes the file itself. The
    /// caller has already decided where the file goes.
    ///
    /// Default: the provider advertises no export formats.
    fn export(
        &self,
        params: &ConnectionParams,
        format: &str,
        destination: &Path,
    ) -> std::result::Result<(), ProviderError> {
        let _ = (params, destination);
        Err(ProviderError::UnsupportedFormat(format.to_string()))
    }

    /// Replay `source` into the database.
    ///
    /// Default: the provider advertises no import formats.
    fn import(
        &self,
        params: &ConnectionParams,
        format: &str,
        source: &Path,
    ) -> std::result::Result<(), ProviderError> {
        let _ = (params, source);
        Err(ProviderError::UnsupportedFormat(format.to_string()))
    }
}

/// Holds an embedded database quiescent for the lifetime of the value.
///
/// Dropping it releases whatever lock the engine took, so the caller keeps it
/// alive for exactly as long as the storage snapshot is in progress.
pub trait SnapshotGuard: Send {
    /// What is being held, for diagnostics (e.g. `"sqlite write lock"`).
    fn describe(&self) -> String;
}

// ---------------------------------------------------------------------------
// Provider port
// ---------------------------------------------------------------------------

/// A database provider: supplies a definition and provider-specific behaviour.
/// Implementations (e.g. postgresql, mysql) are registered in a [`DatabaseProviderRegistry`].
pub trait DatabaseProvider: Send + Sync {
    /// Display name used to register and look up this provider (e.g. `"postgresql"`).
    fn name(&self) -> &str;

    /// Whether this provider needs a running compute instance (container or VM).
    ///
    /// Client/server engines need one: the database is a process that must be
    /// provisioned, started, paused and connected to over a port. Embedded
    /// engines such as SQLite do not — the database is a file, opened
    /// in-process by whichever program uses it, so there is nothing to
    /// provision and nothing to connect to.
    ///
    /// Derived from [`DatabaseProvider::local_engine`] rather than declared
    /// separately, so a provider cannot claim to need no compute while offering
    /// no way to run without it. Do not override.
    /// Paths inside the data directory that the engine maintains for itself,
    /// relative to that directory.
    ///
    /// These are not user data: the engine writes them on its own schedule --
    /// notably while shutting down -- and regenerates or replaces them on the
    /// next start. A workspace whose only differences are here holds no work a
    /// checkout could destroy, so the dirty check ignores them. Everything else
    /// is treated as the user's until proven otherwise, which is the safe
    /// direction: a needless refusal is an inconvenience, and a missed one loses
    /// data.
    ///
    /// Empty by default, so a provider that has not been audited keeps the
    /// conservative behaviour.
    fn engine_owned_paths(&self) -> &'static [&'static str] {
        &[]
    }

    /// Whether `current` holds the same data as `committed`, the copy of the same
    /// file (`relative_path` in the data directory) in a commit's snapshot.
    ///
    /// For engines that rewrite a file's bytes on a plain read, so a difference
    /// alone does not mean anyone wrote to the database. Answer `true` only when
    /// every difference is of that kind; a file that cannot be read is `false`.
    ///
    /// `false` by default: any difference is the user's work.
    fn holds_same_data(&self, _relative_path: &str, _committed: &Path, _current: &Path) -> bool {
        false
    }

    fn requires_compute(&self) -> bool {
        self.container().is_some()
    }

    /// Build a client connection string from host, port, and optional env (credentials, db name).
    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError>;

    /// List of supported version tags (e.g. `"16"`, `"8.0"`). Used for discovery/listing (e.g. `gfs providers`).
    fn supported_versions(&self) -> Vec<String>;

    /// List of supported features with id and description. Used for discovery/listing (e.g. `gfs providers`).
    fn supported_features(&self) -> Vec<SupportedFeature>;

    /// Return the description for a feature by id. Returns `None` if the feature is not supported.
    fn feature_description(&self, feature_id: &str) -> Option<String> {
        self.supported_features()
            .into_iter()
            .find(|f| f.id == feature_id)
            .map(|f| f.description)
    }

    // -----------------------------------------------------------------------
    // Import / Export
    // -----------------------------------------------------------------------

    /// List of formats this provider supports for exporting data.
    /// Default: empty (provider does not advertise export support).
    fn supported_export_formats(&self) -> Vec<DataFormat> {
        vec![]
    }

    /// List of formats this provider supports for importing data.
    /// Default: empty (provider does not advertise import support).
    fn supported_import_formats(&self) -> Vec<DataFormat> {
        vec![]
    }

    // -----------------------------------------------------------------------
    // Query / Interactive Terminal
    // -----------------------------------------------------------------------

    /// Build a command that runs the native database client (e.g. psql, mysql)
    /// against the database instance specified by `params`.
    ///
    /// Neither the password nor `query` is ever an argument of the command:
    /// any local user can read a process's arguments. The password goes in the
    /// client's environment. With `query`, the command reads a script on its
    /// stdin and stops at the first statement that fails; the caller writes
    /// `query` there with [`run_with_stdin`]. Without it, the command opens an
    /// interactive terminal session.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let sql = "SELECT * FROM users";
    /// let mut cmd = provider.query_client_command(&params, Some(sql))?;
    /// let output = run_with_stdin(cmd.stdout(Stdio::piped()), sql)?;
    /// println!("{}", String::from_utf8_lossy(&output.stdout));
    /// ```
    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError>;

    fn confined_query_client_command(
        &self,
        params: &ConnectionParams,
        query: &str,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        let _ = (params, query);
        Err(ProviderError::UnsupportedFormat(
            "a query through a client on this host".into(),
        ))
    }

    // -----------------------------------------------------------------------
    // User / role management (`gfs user`)
    // -----------------------------------------------------------------------
    //
    // Each returns a full shell command to run **inside** the instance via
    // [`crate::ports::compute::Compute::exec`] (loopback client, container admin
    // env creds) — the same shape as `query_in_instance_command`. The password
    // and identifiers must be validated + quoted by the implementation. Default
    // impls report the feature as unsupported so non-implementing providers cost
    // nothing.

    /// In-instance command that creates a login role from `spec`.
    fn create_role_command(
        &self,
        spec: &RoleSpec,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let _ = spec;
        Err(ProviderError::UnsupportedFormat("create_role".into()))
    }

    /// In-instance command that sets/rotates `username`'s password.
    fn alter_password_command(
        &self,
        username: &str,
        password: &str,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let _ = (username, password);
        Err(ProviderError::UnsupportedFormat("alter_password".into()))
    }

    /// In-instance command that drops `username`, reassigning any objects it owns
    /// to `reassign_owned_to` (the deploy owner) when set, else to `CURRENT_USER`.
    fn drop_role_command(
        &self,
        username: &str,
        reassign_owned_to: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let _ = (username, reassign_owned_to);
        Err(ProviderError::UnsupportedFormat("drop_role".into()))
    }

    /// In-instance command that **neutralizes** `username` without dropping it:
    /// disable login and overwrite its password with `new_password`. Used as the
    /// reconcile fallback when a surplus role cannot be dropped (it owns objects in
    /// the restored older data version) — access is removed by disabling the role
    /// (a cheap, dependency-free op) rather than by mutating customer data, and the
    /// fresh password destroys the resurrected snapshot credential.
    fn quarantine_role_command(
        &self,
        username: &str,
        new_password: &str,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let _ = (username, new_password);
        Err(ProviderError::UnsupportedFormat("quarantine_role".into()))
    }

    /// In-instance command that lists login roles as JSON (parsed into
    /// [`crate::model::db_user::RoleInfo`]). Never includes a password.
    fn list_roles_command(&self) -> std::result::Result<String, ProviderError> {
        Err(ProviderError::UnsupportedFormat("list_roles".into()))
    }

    /// In-instance command that prints `username`'s stored password verifier on
    /// stdout (empty when the role is absent or has no password). It is what the
    /// durability store keeps at rest instead of the plaintext, and re-key compares
    /// it by value to detect credential drift. With the default SCRAM-SHA-256
    /// encryption this verifier is one-way (a store compromise does not yield a
    /// reusable credential); under the deprecated `password_encryption = md5` the
    /// stored hash is auth-equivalent, so that at-rest property assumes SCRAM.
    fn user_verifier_command(&self, username: &str) -> std::result::Result<String, ProviderError> {
        let _ = username;
        Err(ProviderError::UnsupportedFormat("user_verifier".into()))
    }

    /// In-instance command that terminates every live backend belonging to
    /// `username` except the caller's own, printing the count terminated on stdout.
    /// Makes an access change (drop / password rotation) take effect on open
    /// sessions immediately instead of only when they next disconnect.
    fn terminate_user_sessions_command(
        &self,
        username: &str,
    ) -> std::result::Result<String, ProviderError> {
        let _ = username;
        Err(ProviderError::UnsupportedFormat(
            "terminate_user_sessions".into(),
        ))
    }

    /// In-instance command that disables `username`'s ability to open NEW sessions
    /// (`ALTER ROLE … NOLOGIN`), committed immediately. Used before a drop to close
    /// the reconnect window while the role's live backends are terminated.
    fn disable_login_command(&self, username: &str) -> std::result::Result<String, ProviderError> {
        let _ = username;
        Err(ProviderError::UnsupportedFormat("disable_login".into()))
    }

    /// In-instance command that applies `preset`'s privilege bundle to `username`.
    ///
    /// `default_privileges_owner`, when set, is the role whose FUTURE objects the
    /// preset's `ALTER DEFAULT PRIVILEGES` should cover (the customer's `owner`
    /// role in a deploy) so a preset user sees tables the owner creates later.
    fn apply_preset_command(
        &self,
        username: &str,
        preset: RolePreset,
        default_privileges_owner: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let _ = (username, preset, default_privileges_owner);
        Err(ProviderError::UnsupportedFormat("apply_preset".into()))
    }

    fn share_reads_command(
        &self,
        username: &str,
        readers: &[String],
    ) -> std::result::Result<String, ProviderError> {
        let _ = (username, readers);
        Err(ProviderError::UnsupportedFormat("share_reads".into()))
    }

    /// Build the in-instance command that bootstraps a database's deploy
    /// environment: create the `NOLOGIN` group + the least-privileged
    /// `owner` login, grant the owner `CONNECT` + `USAGE,CREATE ON SCHEMA public`
    /// and group membership, and set role-scoped default privileges so future
    /// owner objects flow to the group — all in one transaction. Emits nothing
    /// that makes the owner a superuser or the database owner. Optional-defaulted
    /// so non-Postgres providers cost nothing until phase 2.
    fn bootstrap_deploy_env_command(
        &self,
        spec: &DeployEnvSpec,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let _ = spec;
        Err(ProviderError::UnsupportedFormat(
            "bootstrap_deploy_env".into(),
        ))
    }

    /// In-instance command that grants `spec.privileges` on `spec.object` to
    /// `spec.role` (optionally `WITH GRANT OPTION` and role-scoped default
    /// privileges for future objects). Identifiers must be validated + quoted
    /// and every privilege re-checked against the object type by the
    /// implementation; the whole grant runs in one transaction. Optional-
    /// defaulted so non-Postgres providers cost nothing until their phase.
    fn grant_command(&self, spec: &GrantSpec) -> std::result::Result<String, ProviderError> {
        let _ = spec;
        Err(ProviderError::UnsupportedFormat("grant".into()))
    }

    /// In-instance command that revokes `spec.privileges` on `spec.object` from
    /// `spec.role` (default `RESTRICT`, or `CASCADE` when `spec.cascade`). Same
    /// validation/quoting/transaction contract as [`Self::grant_command`].
    fn revoke_command(&self, spec: &RevokeSpec) -> std::result::Result<String, ProviderError> {
        let _ = spec;
        Err(ProviderError::UnsupportedFormat("revoke".into()))
    }

    /// In-instance command that lists `role`'s effective object privileges as
    /// JSON (parsed into [`crate::model::db_user::ObjectPrivilege`]), read live
    /// from the engine catalog. Never includes a secret.
    fn list_privileges_command(&self, role: &str) -> std::result::Result<String, ProviderError> {
        let _ = role;
        Err(ProviderError::UnsupportedFormat("list_privileges".into()))
    }

    // -----------------------------------------------------------------------
    // Schema Extraction
    // -----------------------------------------------------------------------

    /// Returns SQL queries for extracting schema metadata.
    ///
    /// Each query should return JSON output that can be deserialized into
    /// the corresponding field of [`DatasourceMetadata`](crate::model::datasource::DatasourceMetadata).
    ///
    /// Standard query keys:
    /// - `"version"`: Database version string
    /// - `"schemas"`: List of schemas/namespaces
    /// - `"tables"`: List of tables with metadata
    /// - `"columns"`: List of columns with full metadata
    /// - `"relationships"`: List of foreign key relationships
    ///
    /// Default implementation returns empty map (provider doesn't support schema extraction).
    ///
    /// # Example
    ///
    /// ```ignore
    /// let queries = provider.schema_extraction_queries();
    /// if let Some(version_query) = queries.get("version") {
    ///     // Execute query and parse JSON result
    /// }
    /// ```
    fn schema_extraction_queries(&self) -> HashMap<String, String> {
        HashMap::new()
    }

    // -----------------------------------------------------------------------
    // In-process execution
    // -----------------------------------------------------------------------

    /// The in-process engine backing this provider, if it has one.
    ///
    /// Returning `Some` is what makes a provider embedded: every operation the
    /// container path performs by executing a command inside an instance, an
    /// embedded provider performs here instead. See [`LocalEngine`].
    ///
    /// Default: `None` — the provider is a client/server database and needs a
    /// compute instance.
    fn local_engine(&self) -> Option<&dyn LocalEngine> {
        None
    }

    /// The container-backed half of this provider, if it has one.
    ///
    /// Exactly one of this and [`DatabaseProvider::local_engine`] returns
    /// `Some`: a database either runs as a server GFS provisions, or is a file
    /// GFS opens in this process.
    fn container(&self) -> Option<&dyn ContainerProvider> {
        None
    }
}

/// Everything a provider can only mean when its database runs as a server in a
/// compute instance.
///
/// A client/server engine (postgres, mysql, clickhouse) returns one of these
/// from [`DatabaseProvider::container`]. An embedded engine — SQLite, or a
/// future DuckDB-style provider — does not, because it has no image to
/// provision, no port to publish, and no instance to exec commands inside.
/// Keeping these methods off [`DatabaseProvider`] is what makes a fabricated
/// `ComputeDefinition` unrepresentable rather than merely discouraged.
impl dyn DatabaseProvider + '_ {
    /// The container half, or an error naming the provider that lacks one.
    ///
    /// Call sites that provision, pause, or exec inside an instance need this.
    /// An embedded provider returns `None`, and the error says so plainly rather
    /// than letting a caller proceed with a placeholder definition.
    pub fn require_container(&self) -> std::result::Result<&dyn ContainerProvider, ProviderError> {
        self.container().ok_or_else(|| {
            ProviderError::InvalidParams(format!(
                "provider '{}' runs in this process and has no compute instance",
                self.name()
            ))
        })
    }
}

pub trait ContainerProvider: Send + Sync {
    /// Extract version string from the definition's image (e.g. `postgres:16` → `"16"`).
    fn version_from_image(&self, definition: &ComputeDefinition) -> String {
        let without_digest = definition.image.split('@').next().unwrap_or_default();
        let last_component = without_digest.rsplit('/').next().unwrap_or_default();
        last_component
            .split_once(':')
            .map_or("latest", |(_, tag)| tag)
            .to_string()
    }

    /// Shell command to run **inside** the running database instance (via [`Compute::exec`]).
    ///
    /// Uses container env vars and loopback — no host-side client binaries. Interactive
    /// sessions are not supported; `sql` must be non-empty.
    /// When `database` is `Some`, the query targets that database; otherwise it
    /// uses the instance's configured default (e.g. `$POSTGRES_DB`).
    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let _ = (sql, database);
        Err(ProviderError::UnsupportedFormat("query_in_instance".into()))
    }

    fn query_in_instance_stdin_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let _ = (sql, database);
        Err(ProviderError::UnsupportedFormat("query_in_instance".into()))
    }

    /// Like [`Self::query_in_instance_stdin_command`], but logged in as `login`
    /// rather than the instance's administrative user: a host that hands
    /// people a least-privilege role runs their SQL as that role, so what it
    /// creates belongs to them and it cannot use administrative privileges.
    /// It authenticates the way a client session does, with the role's own
    /// username and password, so it does not depend on how the instance's
    /// host-based auth treats local connections. The password and the SQL
    /// reach the command on stdin ([`RoleLogin::stdin_with`]), never in its
    /// arguments.
    ///
    /// The default refuses. A provider must never satisfy this by running as
    /// its administrative user, which is the thing the caller is avoiding.
    fn query_in_instance_stdin_command_as(
        &self,
        sql: &str,
        database: Option<&str>,
        login: &RoleLogin<'_>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let _ = (sql, database, login);
        Err(ProviderError::UnsupportedFormat(
            "query_in_instance as a role".into(),
        ))
    }

    /// Compute definition used for provisioning (image, env, ports, data dir, etc.).
    fn definition(&self) -> ComputeDefinition;

    /// Default container port for this database (e.g. 5432 for PostgreSQL).
    fn default_port(&self) -> u16;

    /// Default arguments for this database provider.
    fn default_args(&self) -> Vec<DatabaseProviderArg>;

    /// Render user-supplied container parameter overrides (from
    /// `[compute.params]`) into this provider's native argument syntax.
    ///
    /// Keys are logical setting names; the provider maps each into its own form
    /// (e.g. PostgreSQL `-c name=value`, MySQL `--name=value`). The returned
    /// args are appended *after* [`default_args`](Self::default_args), so for
    /// engines where the last occurrence wins they override the defaults.
    ///
    /// Default: returns nothing (provider does not support overrides).
    fn render_param_overrides(
        &self,
        params: &BTreeMap<String, String>,
    ) -> Vec<DatabaseProviderArg> {
        let _ = params;
        Vec::new()
    }

    /// Engine settings derived from the resources a database is provisioned
    /// with (its performance class). Explicit `[compute.params]` override them.
    ///
    /// Default: nothing (the engine's own defaults apply).
    fn params_for_resources(&self, resources: &ComputeResources) -> BTreeMap<String, String> {
        let _ = resources;
        BTreeMap::new()
    }

    /// [`definition`](Self::definition) with `params` rendered and appended to
    /// `args`. Provisioning sites use this so container tuning from
    /// `[compute.params]` is (re-)applied on every init/checkout/restart.
    fn definition_with_overrides(&self, params: &BTreeMap<String, String>) -> ComputeDefinition {
        let mut def = self.definition();
        def.args.extend(
            self.render_param_overrides(params)
                .into_iter()
                .flat_map(|a| {
                    if a.value.is_empty() {
                        vec![a.name]
                    } else {
                        vec![a.name, a.value]
                    }
                }),
        );
        def
    }

    /// Default signal sent to the database process when stopping (e.g. for graceful shutdown).
    /// Returns the signal number (e.g. [`SIGTERM`] = 15 on Unix). Default implementation returns SIGTERM.
    fn default_signal(&self) -> u32 {
        SIGTERM
    }

    /// Prepare the database provider for snapshotting.
    /// Returns a list of commands to run before taking the snapshot (e.g. `psql -U user -c "CHECKPOINT;"`).
    /// The compute runtime runs these commands in the container before taking the snapshot.
    fn prepare_for_snapshot(&self, params: &ConnectionParams) -> Result<Vec<String>>;

    /// Adjust `definition` to the resources it declares, once
    /// `definition.resources` is set: settings the engine cannot derive from
    /// its cgroup itself, such as a fixed JVM heap. Called wherever a
    /// definition is (re)built, so a rebuild re-derives them from the record.
    ///
    /// Default: nothing.
    fn fit_to_resources(&self, _definition: &mut ComputeDefinition) {}

    /// Least memory, in MiB, this engine can run with under a memory limit.
    /// Init refuses a declaration below it rather than provision a database
    /// that cannot boot.
    ///
    /// Default: `None` (no floor).
    fn minimum_memory_mb(&self) -> Option<u32> {
        None
    }

    /// Return the user/group that should own files under the provider's `definition().data_dir`
    /// inside the container (for example `"postgres:postgres"`).
    ///
    /// This is used for best-effort permission repair after checkout when the workspace
    /// was populated from a snapshot created via container streaming (which intentionally
    /// does not preserve original ownership/mode bits).
    ///
    /// Default: `None` (provider does not declare a canonical owner).
    fn data_dir_owner(&self) -> Option<&'static str> {
        None
    }

    /// Startup probes executed **inside the running database container** after checkout.
    ///
    /// Goal: turn “container is running” into “database is actually usable on this workspace”.
    /// Probes should be:
    /// - fast
    /// - deterministic
    /// - safe (no mutations unless explicitly intended)
    ///
    /// The compute runtime should execute these probes with root privileges when available,
    /// because permission repair may be needed before the container’s default user can read
    /// the mounted data directory.
    ///
    /// Default: empty (no health gate).
    fn container_startup_probes(&self) -> &'static [&'static str] {
        &[]
    }

    /// Probe attempts, 500 ms apart, before startup is reported as failed.
    ///
    /// Default: 360, at least 3 min with each exec. A first start initialises
    /// the data directory before the database listens: MySQL 8.0 took 67-99 s
    /// to accept TCP on a loaded Linux host, and initdb on Windows Docker
    /// Desktop's 9P layer is slow too.
    fn container_startup_probe_attempts(&self) -> u32 {
        360
    }

    /// Describe how to export data in the given format as a sidecar task.
    ///
    /// Returns a [`ComputeDefinition`] for the tool sidecar, the shell command
    /// to run inside it, and the output filename. The orchestrator will set
    /// `definition.host_data_dir` before running the task.
    ///
    /// `params` carries the connection info the sidecar uses to reach the
    /// database instance (host, port, credentials).
    fn export_spec(
        &self,
        _params: &ConnectionParams,
        format: &str,
    ) -> std::result::Result<ExportSpec, ProviderError> {
        Err(ProviderError::UnsupportedFormat(format.to_string()))
    }

    /// Describe how to import data in the given format as a sidecar task.
    ///
    /// Returns a [`ComputeDefinition`] for the tool sidecar, the shell command
    /// to run inside it, and the expected input filename. The orchestrator will
    /// set `definition.host_data_dir` before running the task.
    ///
    /// `params` carries the connection info the sidecar uses to reach the
    /// database instance (host, port, credentials).
    /// `input_filename` is the basename of the file to import (e.g. from the user's `--file` path).
    fn import_spec(
        &self,
        _params: &ConnectionParams,
        format: &str,
        _input_filename: &str,
    ) -> std::result::Result<ImportSpec, ProviderError> {
        Err(ProviderError::UnsupportedFormat(format.to_string()))
    }

    /// Import run inside the database's own container, for a runtime that
    /// cannot hand a file to a task container. `None` when this provider has
    /// no such path, and the sidecar of [`ContainerProvider::import_spec`] is
    /// the only one. `input_filename` is the basename of the user's file, for
    /// providers whose handling depends on it (compression, a table name).
    fn import_in_instance(
        &self,
        _format: &str,
        _input_filename: &str,
    ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
        Ok(None)
    }

    /// Export run inside the database's own container; see
    /// [`ContainerProvider::import_in_instance`].
    fn export_in_instance(
        &self,
        _format: &str,
    ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
        Ok(None)
    }

    /// Return a sidecar spec for schema extraction, or `None` if not supported.
    ///
    /// When provided, schema extraction runs inside a container (no host-side
    /// client tools required). The command must output to stdout with markers:
    /// `GFS_SCHEMA_VERSION`, `GFS_SCHEMA_SCHEMAS`, `GFS_SCHEMA_TABLES`, `GFS_SCHEMA_COLUMNS`.
    fn schema_extraction_spec(
        &self,
        _params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        Ok(None)
    }

    // -----------------------------------------------------------------------
    // Lazy clone
    // -----------------------------------------------------------------------

    /// Whether lazy clone (external read-through) is supported.
    fn supports_lazy_clone(&self) -> bool {
        false
    }

    /// Shell commands run inside the instance via [`Compute::exec`] to detach a
    /// snapshot-seeded lazy clone from its remote source (`fetch_remote_source=false`).
    fn lazy_clone_detach_in_instance_commands(
        &self,
    ) -> std::result::Result<Vec<String>, ProviderError> {
        let _ = self;
        Err(ProviderError::UnsupportedFormat(
            "lazy clone detach not supported by this provider".into(),
        ))
    }

    /// Build a sidecar spec that bootstraps a lazy (copy-on-read) clone of a
    /// read-only `remote` database inside the local GFS database.
    ///
    /// `local` carries the connection info the sidecar uses to reach the local
    /// GFS database. The default implementation reports the feature as
    /// unsupported.
    fn clone_bootstrap_spec(
        &self,
        _local: &ConnectionParams,
        _remote: &RemoteSource,
    ) -> std::result::Result<CloneSpec, ProviderError> {
        Err(ProviderError::UnsupportedFormat(
            "lazy clone not supported by this provider".into(),
        ))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct StdinCommand {
    pub command: String,
    pub stdin: String,
}

/// Spawns `cmd` with `input` written to its stdin, then waits for it.
///
/// The stdout and stderr the caller configured are kept: inherited ones stay
/// on the terminal, piped ones are returned in the [`std::process::Output`].
/// The input is written from its own thread, so a client that answers before
/// it has read everything cannot deadlock against a full output pipe.
pub fn run_with_stdin(
    cmd: &mut std::process::Command,
    input: &str,
) -> std::io::Result<std::process::Output> {
    use std::io::Write;

    let mut child = cmd.stdin(std::process::Stdio::piped()).spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("the client's stdin is not piped"))?;
    let input = input.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child.wait_with_output()?;
    let written = writer
        .join()
        .map_err(|_| std::io::Error::other("writing the client's stdin panicked"))?;
    match written {
        // The client stopped reading, e.g. after a failed login: its exit
        // status already says what went wrong.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(output),
        Err(e) => Err(e),
        Ok(()) => Ok(output),
    }
}

impl std::fmt::Debug for StdinCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdinCommand")
            .field("command", &self.command)
            .field("stdin", &"<redacted>")
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Registry port
// ---------------------------------------------------------------------------

/// Port for a registry of database **providers**. Callers register
/// provider implementations and look them up by name for provisioning and
/// provider-specific operations (e.g. connection string).
pub trait DatabaseProviderRegistry: Send + Sync {
    /// Register a provider. Overwrites any existing entry with the same name.
    fn register(&self, provider: Arc<dyn DatabaseProvider>) -> Result<()>;

    /// Return the provider for `name`, if registered.
    fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>>;

    /// Return the compute definition for `name`.
    ///
    /// `None` when the provider is not registered *or* has no container half —
    /// an embedded provider has no definition to give.
    fn get_definition(&self, name: &str) -> Option<ComputeDefinition> {
        self.get(name)
            .and_then(|p| p.container().map(|c| c.definition()))
    }

    /// Return all registered provider names.
    fn list(&self) -> Vec<String>;

    /// Remove the provider for `name`. Returns the removed provider if it existed.
    fn unregister(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>>;
}

// ---------------------------------------------------------------------------
// In-memory implementation
// ---------------------------------------------------------------------------

/// Default in-memory registry. Safe to share via `Arc<InMemoryDatabaseProviderRegistry>`.
#[derive(Default)]
pub struct InMemoryDatabaseProviderRegistry {
    providers: RwLock<HashMap<String, Arc<dyn DatabaseProvider>>>,
}

impl InMemoryDatabaseProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }
}

impl DatabaseProviderRegistry for InMemoryDatabaseProviderRegistry {
    fn register(&self, provider: Arc<dyn DatabaseProvider>) -> Result<()> {
        let name = provider.name().to_string();
        self.providers
            .write()
            .map_err(|_| RegistryError::Internal("lock poisoned".to_string()))?
            .insert(name, provider);
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
        self.providers.read().ok()?.get(name).cloned()
    }

    fn list(&self) -> Vec<String> {
        self.providers
            .read()
            .map(|g| g.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    }

    fn unregister(&self, name: &str) -> Option<Arc<dyn DatabaseProvider>> {
        self.providers.write().ok()?.remove(name)
    }
}

/// The name of the repository's provider, when that provider is embedded.
///
/// A repository backed by an embedded provider has no `runtime` section,
/// because there is no container to record. Every caller that requires one is
/// therefore about to report that no container is configured — and, before this
/// existed, to advise `gfs compute start`, which then answered that there is no
/// `container_name` in the repo config. Two commands, neither able to succeed,
/// each pointing at the other.
///
/// Consulting the registry first turns that into a statement of fact.
pub fn embedded_provider_name(
    config: &crate::model::config::GfsConfig,
    registry: &dyn DatabaseProviderRegistry,
) -> Option<String> {
    let name = config
        .environment
        .as_ref()
        .map(|e| e.database_provider.trim())
        .filter(|name| !name.is_empty())?;
    registry
        .get(name)
        .filter(|provider| provider.local_engine().is_some())
        .map(|_| name.to_string())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn run_with_stdin_feeds_the_child_and_survives_input_larger_than_a_pipe() {
        // Far more than a pipe buffer each way: writing it all before reading
        // the echo would block forever.
        let input = "x".repeat(1 << 20);
        let output = super::run_with_stdin(
            std::process::Command::new("cat").stdout(std::process::Stdio::piped()),
            &input,
        )
        .expect("cat runs");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), input.len());
    }

    #[cfg(unix)]
    #[test]
    fn run_with_stdin_reports_the_status_of_a_client_that_stops_reading() {
        let output = super::run_with_stdin(
            std::process::Command::new("sh").args(["-c", "exit 7"]),
            &"x".repeat(1 << 20),
        )
        .expect("a closed stdin is not an error of its own");
        assert_eq!(output.status.code(), Some(7));
    }

    use super::*;

    use std::path::PathBuf;

    use crate::ports::compute::ComputeDefinition;

    struct TestProvider {
        name: String,
    }

    impl DatabaseProvider for TestProvider {
        fn name(&self) -> &str {
            &self.name
        }
        fn connection_string(
            &self,
            _: &ConnectionParams,
        ) -> std::result::Result<String, ProviderError> {
            Ok("test://localhost".into())
        }
        fn supported_versions(&self) -> Vec<String> {
            vec!["latest".into()]
        }
        fn supported_features(&self) -> Vec<SupportedFeature> {
            vec![
                SupportedFeature {
                    id: "tls".into(),
                    description: "TLS support".into(),
                },
                SupportedFeature {
                    id: "schema".into(),
                    description: "Schema extraction".into(),
                },
            ]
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

    impl ContainerProvider for TestProvider {
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: "test:latest".into(),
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
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> Result<Vec<String>> {
            Ok(vec![])
        }
    }

    #[test]
    fn in_memory_registry_register_get_list() {
        let registry = InMemoryDatabaseProviderRegistry::new();
        let provider = Arc::new(TestProvider {
            name: "postgres".into(),
        });
        registry.register(provider).unwrap();
        assert!(registry.get("postgres").is_some());
        assert_eq!(registry.list(), vec!["postgres"]);
    }

    #[test]
    fn in_memory_registry_unregister() {
        let registry = InMemoryDatabaseProviderRegistry::new();
        let provider = Arc::new(TestProvider {
            name: "mysql".into(),
        });
        registry.register(provider).unwrap();
        assert!(registry.get("mysql").is_some());
        let removed = registry.unregister("mysql");
        assert!(removed.is_some());
        assert!(registry.get("mysql").is_none());
        assert!(registry.list().is_empty());
    }

    #[test]
    fn in_memory_registry_empty_list() {
        let registry = InMemoryDatabaseProviderRegistry::new();
        assert!(registry.list().is_empty());
        assert!(registry.get("any").is_none());
    }

    #[test]
    fn connection_params_get_env() {
        let params = ConnectionParams {
            host: "localhost".into(),
            port: 5432,
            env: vec![
                ("USER".into(), "alice".into()),
                ("PASSWORD".into(), "secret".into()),
            ],
        };
        assert_eq!(params.get_env("USER"), Some("alice"));
        assert_eq!(params.get_env("PASSWORD"), Some("secret"));
        assert_eq!(params.get_env("MISSING"), None);
    }

    #[test]
    fn a_provider_that_cannot_run_as_a_role_refuses_instead_of_using_its_admin() {
        let provider = TestProvider {
            name: "test".into(),
        };
        let login = RoleLogin {
            username: "owner",
            password: "s3cret",
        };
        let error = provider
            .query_in_instance_stdin_command_as("select 1", None, &login)
            .expect_err("the default refuses");
        assert!(
            matches!(error, ProviderError::UnsupportedFormat(_)),
            "{error}"
        );
    }

    #[test]
    fn a_role_login_refuses_an_empty_username_and_keeps_its_password_out_of_debug() {
        let empty = RoleLogin {
            username: "  ",
            password: "s3cret",
        };
        assert!(matches!(
            empty.validated_username(),
            Err(ProviderError::InvalidParams(_))
        ));
        let login = RoleLogin {
            username: " owner ",
            password: "s3cret",
        };
        assert_eq!(login.validated_username().unwrap(), "owner");
        assert!(!format!("{login:?}").contains("s3cret"));
    }

    #[test]
    fn a_role_login_puts_its_password_on_the_first_stdin_line_and_quotes_only_the_username() {
        let login = RoleLogin {
            username: "o'wner",
            password: "pa'ss word",
        };
        assert_eq!(
            login.stdin_with("select 1;\nselect 2;").unwrap(),
            "pa'ss word\nselect 1;\nselect 2;"
        );
        assert_eq!(login.shell_quoted_username().unwrap(), r#"'o'\''wner'"#);
    }

    #[test]
    fn a_role_login_refuses_a_password_its_first_stdin_line_cannot_carry() {
        for password in ["two\nlines", "carriage\rreturn", "nul\0byte"] {
            let login = RoleLogin {
                username: "owner",
                password,
            };
            assert!(
                matches!(
                    login.stdin_with("select 1"),
                    Err(ProviderError::InvalidParams(_))
                ),
                "{password:?}"
            );
        }
        let login = RoleLogin {
            username: "owner",
            password: "s3cret",
        };
        assert!(matches!(
            login.stdin_with("  "),
            Err(ProviderError::InvalidParams(_))
        ));
    }

    #[test]
    fn test_provider_version_from_image() {
        let provider = TestProvider {
            name: "test".into(),
        };
        let def = ComputeDefinition {
            profile: Default::default(),
            resources: None,
            labels: Default::default(),
            image: "postgres:16".into(),
            env: vec![],
            ports: vec![],
            data_dir: PathBuf::from("/data"),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
        };
        assert_eq!(provider.version_from_image(&def), "16");
        let def_latest = ComputeDefinition {
            profile: Default::default(),
            resources: None,
            labels: Default::default(),
            image: "postgres".into(),
            env: vec![],
            ports: vec![],
            data_dir: PathBuf::from("/data"),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![],
        };
        assert_eq!(provider.version_from_image(&def_latest), "latest");
    }

    #[test]
    fn the_version_of_a_mirrored_image_is_its_tag_without_registry_port_or_digest() {
        let provider = TestProvider {
            name: "test".into(),
        };
        let with_image = |image: &str| ComputeDefinition {
            image: image.into(),
            ..provider.definition()
        };

        for (image, version) in [
            (
                "ghcr.io/guepard-corp/mongodb:7.0@sha256:41e8195b2791692695e1dc9bd21cd51d0a3af05fff8ace9304a5c1acf94f1ae1",
                "7.0",
            ),
            (
                "mirror.internal:5000/engines/elasticsearch:8.15.3",
                "8.15.3",
            ),
            ("mirror.internal:5000/engines/mongodb", "latest"),
            (
                "mongo@sha256:41e8195b2791692695e1dc9bd21cd51d0a3af05fff8ace9304a5c1acf94f1ae1",
                "latest",
            ),
        ] {
            assert_eq!(
                provider.version_from_image(&with_image(image)),
                version,
                "{image}"
            );
        }
    }

    #[test]
    fn test_provider_default_startup_probe_attempts_is_three_minutes() {
        let provider = TestProvider {
            name: "test".into(),
        };

        assert_eq!(provider.container_startup_probe_attempts(), 360);
    }

    #[test]
    fn test_provider_default_signal() {
        let provider = TestProvider {
            name: "test".into(),
        };
        assert_eq!(provider.default_signal(), SIGTERM);
    }

    #[test]
    fn registry_error_display() {
        assert_eq!(
            RegistryError::AlreadyRegistered("x".into()).to_string(),
            "definition already registered: 'x'"
        );
        assert_eq!(
            RegistryError::NotFound("y".into()).to_string(),
            "definition not found: 'y'"
        );
        assert_eq!(
            RegistryError::Internal("z".into()).to_string(),
            "internal error: z"
        );
    }

    #[test]
    fn test_provider_feature_description() {
        let provider = TestProvider {
            name: "test".into(),
        };
        assert_eq!(
            provider.feature_description("tls"),
            Some("TLS support".into())
        );
        assert_eq!(
            provider.feature_description("schema"),
            Some("Schema extraction".into())
        );
        assert_eq!(provider.feature_description("unknown"), None);
    }

    #[test]
    fn provider_error_display() {
        assert_eq!(
            ProviderError::MissingEnvVar("X".into()).to_string(),
            "missing required env var for connection string: 'X'"
        );
        assert_eq!(
            ProviderError::InvalidParams("bad".into()).to_string(),
            "invalid connection params: bad"
        );
        assert_eq!(
            ProviderError::UnsupportedFormat("xyz".into()).to_string(),
            "unsupported format: 'xyz'"
        );
    }
}
