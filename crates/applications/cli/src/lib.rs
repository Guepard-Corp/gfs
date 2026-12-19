//! `gfs` – GFS command-line interface library.
//!
//! Provides a programmatic interface to run the CLI. Use `run()` for testing or embedding.

mod cli_utils;
/// Command implementations, exported so other crates (e.g. the console) can run
/// GFS operations in-process instead of shelling out to the `gfs` binary.
pub mod commands;
pub mod output;

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::Result;
use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use gfs_domain::ports::storage::{CloneOptions, SnapshotId, SnapshotOptions, VolumeId};
use gfs_telemetry::TelemetryClient;
use serde_json::json;

use crate::output::ColorMode;

// ---------------------------------------------------------------------------
// Schema subcommands (used by commands)
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum SchemaAction {
    /// Extract schema from the running database (default action)
    Extract {
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        compact: bool,
    },
    /// Show schema from a specific commit
    Show {
        commit: String,
        #[arg(long)]
        path: Option<PathBuf>,
        #[arg(long)]
        metadata_only: bool,
        #[arg(long)]
        ddl_only: bool,
    },
    /// Compare schemas between two commits
    Diff {
        commit1: String,
        commit2: String,
        #[arg(long)]
        path: Option<PathBuf>,

        /// Use human-readable pretty format with colors and visual tree
        #[arg(long)]
        pretty: bool,

        /// Output structured JSON format (cannot be used with --pretty)
        #[arg(long)]
        json: bool,

        /// Disable color output (also respects NO_COLOR env var)
        #[arg(long)]
        no_color: bool,
    },
}

// ---------------------------------------------------------------------------
// User subcommands (`gfs user`)
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum UserAction {
    /// Create a login user, optionally with a role preset
    Create {
        /// Username (letters, digits, underscore; up to 63 chars)
        username: String,
        /// Role preset: readonly | readwrite | admin
        #[arg(long)]
        preset: Option<String>,
        /// Password (a strong one is generated and shown once if omitted)
        #[arg(long)]
        password: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// List database users
    List {
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Drop a user
    Drop {
        username: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Set / rotate a user's password
    SetPassword {
        username: String,
        #[arg(long)]
        password: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Apply (or change) a role preset on an existing user. A downgrade (e.g.
    /// readwrite → readonly) revokes the privileges the higher preset granted.
    ApplyPreset {
        /// Target username
        username: String,
        /// Role preset: readonly | readwrite | admin
        preset: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Grant object-level privileges to a user
    Grant {
        /// Grantee username
        username: String,
        /// Grant on the whole database
        #[arg(long)]
        on_database: bool,
        /// Grant on a schema
        #[arg(long, value_name = "SCHEMA")]
        on_schema: Option<String>,
        /// Grant on a table (or view): schema.name
        #[arg(long, value_name = "SCHEMA.TABLE")]
        on_table: Option<String>,
        /// Grant on all existing tables in a schema
        #[arg(long, value_name = "SCHEMA")]
        on_all_tables_in_schema: Option<String>,
        /// Grant on a sequence: schema.name
        #[arg(long, value_name = "SCHEMA.SEQUENCE")]
        on_sequence: Option<String>,
        /// Grant on all existing sequences in a schema
        #[arg(long, value_name = "SCHEMA")]
        on_all_sequences_in_schema: Option<String>,
        /// Comma-separated privileges, e.g. SELECT,INSERT (or ALL)
        #[arg(long)]
        privileges: String,
        /// Allow the grantee to re-grant these privileges
        #[arg(long)]
        with_grant_option: bool,
        /// Also cover future objects created by this grantor role (all-in-schema scopes only)
        #[arg(long, value_name = "GRANTOR")]
        apply_to_future: Option<String>,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Revoke object-level privileges from a user
    Revoke {
        /// Target username
        username: String,
        /// Revoke on the whole database
        #[arg(long)]
        on_database: bool,
        /// Revoke on a schema
        #[arg(long, value_name = "SCHEMA")]
        on_schema: Option<String>,
        /// Revoke on a table (or view): schema.name
        #[arg(long, value_name = "SCHEMA.TABLE")]
        on_table: Option<String>,
        /// Revoke on all existing tables in a schema
        #[arg(long, value_name = "SCHEMA")]
        on_all_tables_in_schema: Option<String>,
        /// Revoke on a sequence: schema.name
        #[arg(long, value_name = "SCHEMA.SEQUENCE")]
        on_sequence: Option<String>,
        /// Revoke on all existing sequences in a schema
        #[arg(long, value_name = "SCHEMA")]
        on_all_sequences_in_schema: Option<String>,
        /// Comma-separated privileges, e.g. SELECT,INSERT (or ALL)
        #[arg(long)]
        privileges: String,
        /// Cascade to dependent grants (default RESTRICT)
        #[arg(long)]
        cascade: bool,
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// List a user's effective object privileges
    ListPrivs {
        /// Username
        username: String,
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

// ---------------------------------------------------------------------------
// Compute subcommands (used by commands)
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum ComputeAction {
    Status {
        #[arg(long)]
        id: Option<String>,
    },
    Start {
        #[arg(long)]
        id: Option<String>,
    },
    Stop {
        #[arg(long)]
        id: Option<String>,
    },
    Restart {
        #[arg(long)]
        id: Option<String>,
    },
    Pause {
        #[arg(long)]
        id: Option<String>,
    },
    Unpause {
        #[arg(long)]
        id: Option<String>,
    },
    Logs {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        tail: Option<usize>,
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_missing_value = "true", num_args = 0..=1)]
        stdout: Option<bool>,
        #[arg(long, default_missing_value = "true", num_args = 0..=1)]
        stderr: Option<bool>,
    },
    /// Read or write a compute config value (e.g. db.port)
    Config {
        /// Config key (currently only `db.port` is supported)
        key: String,
        /// Value to set
        value: String,
    },
    /// Bring back a database whose container was lost, on its existing data
    Reprovision,
}

// ---------------------------------------------------------------------------
// MCP daemon subcommands (used by commands)
// ---------------------------------------------------------------------------

#[derive(Subcommand)]
pub enum McpAction {
    Start,
    Stop,
    Restart,
    Status,
    Stdio,
    Web {
        #[arg(long, default_value = "3000")]
        port: u16,
    },
    Version,
}

// ---------------------------------------------------------------------------
// Proxy daemon subcommands (used by commands)
// ---------------------------------------------------------------------------

/// Shared flags for `gfs proxy start` and `gfs proxy run` (foreground). Defaults
/// favour the common case: auto-discover GFS clones from Docker labels, warming
/// on, cache-coverage metrics on.
#[derive(clap::Args, Clone, Debug)]
pub struct ProxyStartOpts {
    /// Pin a single backend (`host:port`). Omit for Docker auto-discovery.
    #[arg(long)]
    pub backend: Option<String>,

    /// First listen port assigned to auto-discovered clones (discovery only).
    #[arg(long, default_value_t = 55500)]
    pub listen_base: u16,

    /// Address for the proxy's HTTP server (serves `/metrics` and `/clones`).
    #[arg(long, default_value = "127.0.0.1:9090")]
    pub metrics: String,

    /// Disable in-DB cache warming (on by default).
    #[arg(long)]
    pub no_warm: bool,

    /// Disable periodic in-DB cache-coverage scraping (on by default).
    #[arg(long)]
    pub no_cache_metrics: bool,

    /// Extra flags forwarded verbatim to `guepard-proxy-v2`
    /// (e.g. `gfs proxy start -- --refresh-interval 5 --backend-tls`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub extra: Vec<String>,
}

#[derive(Subcommand)]
pub enum ProxyAction {
    /// Start the proxy as a background daemon (writes ~/.gfs/proxy.pid).
    Start(ProxyStartOpts),
    /// Stop the proxy daemon.
    Stop,
    /// Stop and start the daemon, replaying the previous start arguments.
    Restart,
    /// Show daemon status + the live clone→listener map (from `GET /clones`).
    Status,
    /// Tail the proxy log file (~/.gfs/proxy.log).
    Logs {
        /// Follow new output (like `tail -f`).
        #[arg(short = 'f', long)]
        follow: bool,
        /// Number of last lines to print.
        #[arg(short = 'n', long, default_value_t = 100)]
        tail: usize,
    },
    /// Run the proxy in the foreground (no detach) — for debugging / systemd.
    Run(ProxyStartOpts),
}

// ---------------------------------------------------------------------------
// CLI definition
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "gfs",
    about = "Git For database Systems CLI",
    version,
    propagate_version = true
)]
struct Cli {
    /// When to use colors: always, auto (default), or never
    #[arg(long, global = true, default_value_t = ColorMode::Auto, value_enum)]
    color: ColorMode,

    /// Output machine-readable JSON instead of styled text (for agent/script consumption)
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: TopLevel,
}

#[derive(Subcommand)]
enum TopLevel {
    /// Initialize a new GFS environment at the given path
    Init {
        /// Path where to initialize the .gfs repo (default: current directory)
        path: Option<PathBuf>,

        /// Database provider to deploy (e.g. postgres). If set, the repo is initialized and the database is provisioned and started. Requires --database-version.
        #[arg(long)]
        database_provider: Option<String>,

        /// Database version (e.g. 17 for postgres). Required when --database-provider is set.
        #[arg(long)]
        database_version: Option<String>,

        /// Host port to bind for the database container (e.g. 5432). Default: Docker auto-assigns.
        #[arg(long)]
        port: Option<u16>,

        /// Database user (if provider is set)
        #[arg(long)]
        database_user: Option<String>,

        /// Database password (if provider is set)
        #[arg(long)]
        database_password: Option<String>,

        /// Database name (if provider is set)
        #[arg(long)]
        database_name: Option<String>,

        /// Advanced: create-time block size for an embedded DuckDB database.
        /// DuckDB fixes this when the file is created and cannot change it
        /// later, so it is laid down at init. Must be a power
        /// of two and at least 16384 (DuckDB's default is 262144); invalid
        /// values are rejected by DuckDB. Ignored for other providers.
        #[arg(long)]
        duckdb_block_size: Option<u64>,
        /// Size of the database's data volume on the Kubernetes runtime (e.g.
        /// 20Gi). Default: GFS_K8S_PVC_SIZE_GI. It can be raised later with
        /// `gfs storage set-quota`.
        #[arg(long, value_parser = parse_quota_size)]
        size: Option<u64>,
        /// Engine setting in effect from first boot, as NAME=VALUE (repeatable),
        /// e.g. --param max_connections=200. Recorded in [compute.params], so
        /// every later rebuild re-applies it.
        #[arg(long = "param", value_name = "NAME=VALUE", value_parser = parse_param)]
        params: Vec<(String, String)>,
    },

    /// Copy a database from one of its snapshots into a new, independent database
    Clone {
        /// The database to copy (path to its repository)
        source: Option<PathBuf>,

        /// Where to create the copy
        target: Option<PathBuf>,

        /// Snapshot to copy: an id from `gfs log`, full or short. Default: the latest.
        /// With --from it takes no id and means `gfs lazy clone --freeze`
        #[arg(long, num_args = 0..=1, default_missing_value = "", conflicts_with = "branch")]
        snapshot: Option<String>,

        /// Copy the latest snapshot on this branch instead
        #[arg(long)]
        branch: Option<String>,

        /// Host port to bind for the new database
        #[arg(long)]
        port: Option<u16>,

        /// Container image to use instead of the source's
        #[arg(long)]
        image: Option<String>,

        /// Platform for the container (e.g. linux/amd64)
        #[arg(long)]
        platform: Option<String>,

        /// Lazily clone this external database instead: same as
        /// `gfs lazy clone <URL> [TARGET]`
        #[arg(long = "from", value_name = "URL")]
        from: Option<String>,

        /// With --from: version of the local database (default: the source's)
        #[arg(long)]
        database_version: Option<String>,

        /// With --from --snapshot: copy budget in bytes (default 1 GiB)
        #[arg(long = "max-bytes")]
        max_bytes: Option<u64>,

        /// With --from --snapshot: copy regardless of the estimated size
        #[arg(long)]
        force: bool,
    },

    /// Same as `gfs lazy status`
    Fetch(LazyStatusArgs),

    /// Same as `gfs lazy pull`
    Pull(LazyPullArgs),

    /// Same as `gfs lazy source`
    Remote(LazySourceArgs),

    /// Same as `gfs lazy freeze`
    Freeze(LazyFreezeArgs),

    /// Lazy clones: copy-on-read copies of an external database (clone, status, pull, source, freeze)
    Lazy {
        #[command(subcommand)]
        action: LazyAction,
    },

    /// Record a commit of the current repository state
    Commit {
        /// Commit message (required)
        #[arg(short = 'm', long)]
        message: String,

        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Override the author name (falls back to user.name in repo config)
        #[arg(long)]
        author: Option<String>,

        /// Override the author e-mail (falls back to user.email in repo config)
        #[arg(long)]
        author_email: Option<String>,
    },

    /// Read or write repository or global config (e.g. user.name, user.email)
    Config {
        /// Apply to global config (~/.gfs/config.toml) instead of repo-local .gfs/config.toml
        #[arg(long, short = 'g')]
        global: bool,

        /// Path to the GFS repository root (default: current directory); ignored with --global
        #[arg(long)]
        path: Option<PathBuf>,

        /// Config key (e.g. user.name, user.email)
        key: String,

        /// Value to set; omit to read
        value: Option<String>,
    },

    /// Switch branch or checkout a commit (detached HEAD). Use -b to create a new branch.
    Checkout {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Create a new branch and switch to it (optional start revision defaults to HEAD)
        #[arg(short = 'b', long = "branch")]
        create_branch: Option<String>,

        /// Branch name or full 64-char commit hash; or start revision when using -b
        revision: Option<String>,

        /// Discard uncommitted changes in the workspace instead of refusing
        #[arg(long)]
        force: bool,
    },

    /// Tear down the compute instance and remove the repository's .gfs store
    Destroy {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// List, create, or delete branches
    Branch {
        /// Name of the branch to create (omit to list all branches)
        name: Option<String>,

        /// Commit or branch to start the new branch from (default: HEAD)
        start_point: Option<String>,

        /// Delete the named branch
        #[arg(short = 'd', long, conflicts_with_all = ["deleted", "restore"])]
        delete: Option<String>,

        /// Switch to the new branch after creating it (like checkout -b)
        #[arg(short = 'c', long, conflicts_with_all = ["deleted", "restore", "delete"])]
        checkout: bool,

        /// List deleted branches that can still be restored
        #[arg(long, conflicts_with_all = ["name", "start_point", "restore"])]
        deleted: bool,

        /// Restore a deleted branch by name
        #[arg(long, value_name = "NAME", conflicts_with_all = ["name", "start_point"])]
        restore: Option<String>,

        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,
    },

    /// Check repository integrity: report unreachable and dangling objects
    Fsck {
        /// Record the marked set under .gfs/gc/<id>/ for a later `gfs gc`
        #[arg(long)]
        plan: bool,

        /// Seconds an entry must have existed before it can be called garbage
        /// (default 86400). A commit writes its snapshot before the object that
        /// references it, so anything recent may belong to a running operation.
        /// Values below the one-hour floor need
        /// `--disable-grace-period-check`.
        #[arg(long, value_name = "SECONDS")]
        grace: Option<u64>,

        /// Allow a grace below the one-hour floor, including zero. Named for what
        /// it disables on purpose: without the grace period a commit still in
        /// flight can be reported as garbage, and a plan written from such a run
        /// records live data for a later collector to act on.
        #[arg(long)]
        disable_grace_period_check: bool,

        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,
    },

    /// Export data from the running database instance to a file
    Export {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Directory where the export file will be written (created if absent)
        /// Defaults to .gfs/exports/ if not provided
        #[arg(long)]
        output_dir: Option<PathBuf>,

        /// Export format (e.g. sql, custom)
        #[arg(long)]
        format: String,

        /// Container name or id override (defaults to repo runtime.container_name)
        #[arg(long)]
        id: Option<String>,
    },

    /// Import data into the running database instance from a file
    Import {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Path to the dump file to import
        #[arg(long)]
        file: PathBuf,

        /// Import format (e.g. sql, custom); inferred from file extension when omitted
        #[arg(long)]
        format: Option<String>,

        /// Container name or id override (defaults to repo runtime.container_name)
        #[arg(long)]
        id: Option<String>,
    },

    /// List database providers and their supported versions. Pass a provider name for details.
    Providers {
        /// Provider name to show details for (e.g. postgres). Omit to list all providers.
        #[arg()]
        provider: Option<String>,
    },

    /// Display commit history
    Log {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Limit the number of commits to display
        #[arg(short = 'n', long)]
        max_count: Option<usize>,

        /// Start traversal at this revision (branch name or full hash)
        #[arg(long)]
        from: Option<String>,

        /// Stop before this revision (exclusive)
        #[arg(long)]
        until: Option<String>,

        /// Show full 64-character commit hashes
        #[arg(long)]
        full_hash: bool,

        /// Draw a text-based graph of the branch topology
        #[arg(long)]
        graph: bool,

        /// Show commits from all branches (implies --graph)
        #[arg(long)]
        all: bool,
    },

    /// Show repository and compute status (current branch, container state, connection string)
    Status {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Output format: table (default) or json. Overrides the global --json flag.
        #[arg(long, value_parser = ["table", "json"])]
        output: Option<String>,
    },

    /// Storage operations (mount, unmount, snapshot, clone, status, quota, reclaim)
    Storage {
        #[command(subcommand)]
        action: StorageAction,
    },

    /// Compute instance lifecycle (start/stop/restart) for the active runtime (Docker or Kubernetes)
    Compute {
        /// Path to the GFS repository root (default: current directory). When set, --id may be omitted and the container name is read from .gfs/config.toml (runtime.container_name).
        #[arg(long)]
        path: Option<PathBuf>,

        #[command(subcommand)]
        action: ComputeAction,
    },

    /// MCP server (start stdio, daemon, or utilities). Defaults to stdio if no subcommand given.
    Mcp {
        /// Path to the GFS repository root (default: current directory). The daemon will use this repo.
        #[arg(long)]
        path: Option<PathBuf>,

        #[command(subcommand)]
        action: Option<McpAction>,
    },

    /// Manage the guepard-proxy-v2 daemon (auto-discovers GFS clones by default).
    Proxy {
        #[command(subcommand)]
        action: ProxyAction,
    },

    /// Execute a SQL query or open an interactive database terminal
    Query {
        /// Path to the GFS repository root (default: current directory)
        #[arg(long)]
        path: Option<PathBuf>,

        /// Database name to query (overrides the default from container config)
        #[arg(long)]
        database: Option<String>,

        /// SQL query to execute (omit to open interactive terminal)
        query: Option<String>,
    },

    /// Database schema operations (extract, show, diff)
    Schema {
        #[command(subcommand)]
        action: SchemaAction,
    },

    /// Manage database users/roles (create, list, drop, set-password)
    User {
        #[command(subcommand)]
        action: UserAction,
    },

    /// Print the CLI version
    Version,
}

// ---------------------------------------------------------------------------
// Storage subcommands
// ---------------------------------------------------------------------------

/// Options a lazy clone takes whichever spelling started it.
#[derive(clap::Args)]
struct LazyCloneOptions {
    /// Version for the local database container (e.g. 17). Omit to match the remote's version.
    #[arg(long)]
    database_version: Option<String>,

    /// Override the local container image (e.g. pgvector/pgvector:pg16). Use
    /// when the source relies on an extension the default image lacks; pins
    /// its own version (overrides --database-version).
    #[arg(long)]
    image: Option<String>,

    /// Platform for the local container (e.g. linux/amd64). Use to run an
    /// image that lacks a manifest for your architecture (via emulation).
    #[arg(long)]
    platform: Option<String>,

    /// Host port to bind for the local database container
    #[arg(long)]
    port: Option<u16>,

    /// Copy budget in bytes for the freeze copy (default 1073741824 = 1 GiB);
    /// the freeze is refused above it and the clone stays lazy
    #[arg(long = "max-bytes")]
    max_bytes: Option<u64>,

    /// Take the freeze copy regardless of its estimated size
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct LazyCloneArgs {
    /// Source URL, e.g. postgres://user:password@host:5432/dbname
    url: String,

    /// Path where to initialize the clone (default: current directory)
    target: Option<PathBuf>,

    #[command(flatten)]
    options: LazyCloneOptions,

    /// Freeze right after cloning: copy EVERY table from one source instant
    /// and detach (a true point-in-time snapshot; pays the full copy -- see
    /// --max-bytes)
    #[arg(long)]
    freeze: bool,
}

#[derive(clap::Args)]
struct LazyStatusArgs {
    /// Path to the GFS repository root (default: current directory)
    #[arg(long)]
    path: Option<PathBuf>,

    /// Probe the source now instead of using the last cached verdict
    #[arg(long)]
    check: bool,
}

#[derive(clap::Args)]
struct LazyPullArgs {
    /// Path to the GFS repository root (default: current directory)
    #[arg(long)]
    path: Option<PathBuf>,

    /// Also reset tables you have written to, discarding those local changes
    #[arg(long)]
    force: bool,

    /// Turn automatic pulling on or off instead of pulling now (on|off)
    #[arg(long)]
    auto: Option<String>,

    /// Turn automatic SCHEMA repair on or off instead of pulling now (on|off)
    #[arg(long = "auto-schema")]
    auto_schema: Option<String>,
}

#[derive(clap::Args)]
struct LazySourceArgs {
    /// Path to the GFS repository root (default: current directory)
    #[arg(long)]
    path: Option<PathBuf>,
}

#[derive(clap::Args)]
struct LazyFreezeArgs {
    /// Path to the GFS repository root (default: current directory)
    #[arg(long)]
    path: Option<PathBuf>,

    /// Copy budget in bytes (default 1073741824 = 1 GiB); the freeze is
    /// refused above it, because freezing copies EVERYTHING
    #[arg(long = "max-bytes")]
    max_bytes: Option<u64>,

    /// Freeze regardless of the estimated copy size
    #[arg(long)]
    force: bool,
}

#[derive(Subcommand)]
enum LazyAction {
    /// Lazily clone an external database (copy-on-read; data fetched on first read)
    Clone(LazyCloneArgs),
    /// Show what has changed on the source (read-only; never modifies the clone)
    Status(LazyStatusArgs),
    /// Put tables the source has changed back on the lazy path so reads are local again
    Pull(LazyPullArgs),
    /// Show the source this clone reads from (fetch-only: the source is never written to)
    Source(LazySourceArgs),
    /// Freeze into a point-in-time snapshot: re-copy every table from ONE source
    /// instant, keep your local writes, then detach for good
    Freeze(LazyFreezeArgs),
}

#[derive(Subcommand)]
enum StorageAction {
    /// Mount a volume at the given path
    Mount {
        #[arg(long)]
        id: String,
        #[arg(long)]
        mount_point: PathBuf,
    },
    Unmount {
        #[arg(long)]
        id: String,
    },
    Snapshot {
        #[arg(long)]
        id: String,
        #[arg(long)]
        label: Option<String>,
    },
    Clone {
        #[arg(long)]
        source: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        from_snapshot: Option<String>,
    },
    Status {
        #[arg(long)]
        id: String,
    },
    Quota {
        #[arg(long)]
        id: String,
    },
    /// Delete the OpenEBS ZFS volumes the driver was asked to delete and never
    /// did (marked for deletion, no PV, no snapshot left), so the data of
    /// databases destroyed earlier leaves the node. Lists them, then asks
    /// before deleting when run at a terminal; elsewhere only --yes deletes.
    Reclaim {
        /// Delete them without asking
        #[arg(short = 'y', long)]
        yes: bool,
        /// Seconds to keep waiting for volumes that are still held, e.g. a
        /// parent whose snapshot a stranded clone keeps alive
        #[arg(long, default_value_t = 120)]
        wait_secs: u64,
        /// Only consider these volumes (repeatable); default: every volume
        /// the driver was asked to delete
        #[arg(long = "volume")]
        volumes: Vec<String>,
    },
    /// Set or raise a volume's disk limit (on Kubernetes the PVC size; it can only grow)
    SetQuota {
        #[arg(long)]
        id: String,
        /// New limit: 2Gi = 2 GiB, 2G = 2,000,000,000 bytes, or plain bytes
        #[arg(long, value_parser = parse_quota_size)]
        size: u64,
    },
    /// Move the repository's active workspace onto its own ZFS dataset, so
    /// its commits become ZFS snapshots instead of full copies. Stop the
    /// database first; the old directory is kept as `data.pre-zfs`.
    ZfsWorkspace {
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

/// Validate `--size` at the CLI boundary: a whole, non-zero byte count.
fn parse_quota_size(s: &str) -> std::result::Result<u64, String> {
    match gfs_storage_kubernetes::parse_quantity_bytes(s)? {
        0 => Err("a quota of 0 bytes would leave the database no room to write".into()),
        n => Ok(n),
    }
}

// ---------------------------------------------------------------------------
// Run entry point
// ---------------------------------------------------------------------------

/// Resolve the output format for commands that support `--output`.
///
/// Precedence: explicit `--output` wins; otherwise falls back to global `--json`;
/// otherwise defaults to `"table"`.
/// Parse an `--param NAME=VALUE` engine setting.
fn parse_param(s: &str) -> std::result::Result<(String, String), String> {
    match s.split_once('=') {
        Some((name, value)) if !name.is_empty() && !value.is_empty() => {
            Ok((name.to_string(), value.to_string()))
        }
        _ => Err(format!("expected NAME=VALUE, got '{s}'")),
    }
}

fn resolve_output_format(cmd_output: Option<String>, json_output: bool) -> String {
    match cmd_output {
        Some(fmt) => fmt,
        None if json_output => "json".to_string(),
        None => "table".to_string(),
    }
}

fn command_name(cmd: &TopLevel) -> &'static str {
    match cmd {
        TopLevel::Init { .. } => "init",
        TopLevel::Clone { .. } => "clone",
        TopLevel::Fetch(_) => "fetch",
        TopLevel::Pull(_) => "pull",
        TopLevel::Remote(_) => "remote",
        TopLevel::Freeze(_) => "freeze",
        TopLevel::Lazy { action } => match action {
            LazyAction::Clone(_) => "lazy clone",
            LazyAction::Status(_) => "lazy status",
            LazyAction::Pull(_) => "lazy pull",
            LazyAction::Source(_) => "lazy source",
            LazyAction::Freeze(_) => "lazy freeze",
        },
        TopLevel::Commit { .. } => "commit",
        TopLevel::Config { .. } => "config",
        TopLevel::Checkout { .. } => "checkout",
        TopLevel::Destroy { .. } => "destroy",
        TopLevel::Branch { .. } => "branch",
        TopLevel::Fsck { .. } => "fsck",
        TopLevel::Export { .. } => "export",
        TopLevel::Import { .. } => "import",
        TopLevel::Providers { .. } => "providers",
        TopLevel::Log { .. } => "log",
        TopLevel::Status { .. } => "status",
        TopLevel::Query { .. } => "query",
        TopLevel::Schema { .. } => "schema",
        TopLevel::User { .. } => "user",
        TopLevel::Storage { .. } => "storage",
        TopLevel::Compute { .. } => "compute",
        TopLevel::Mcp { .. } => "mcp",
        TopLevel::Proxy { .. } => "proxy",
        TopLevel::Version => "version",
    }
}

/// Run the CLI with the given arguments. Returns `Ok(exit_code)` on success (0 for most
/// commands; 1 or 2 for `schema diff` when there are changes). Returns `Err` on failure.
/// Use for programmatic invocation and unit tests.
pub async fn run<I, T>(args: I) -> Result<i32>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args_os: Vec<OsString> = args
        .into_iter()
        .map(|a| OsString::from(a.as_ref().to_string()))
        .collect();

    // Init color early so error messages (e.g. parse errors) can use it
    ColorMode::Auto.init();
    let cli = match Cli::try_parse_from(args_os) {
        Ok(c) => c,
        Err(e) if e.kind() == ErrorKind::DisplayVersion || e.kind() == ErrorKind::DisplayHelp => {
            // A closed reader (`gfs --help | head -1`) is not a failure, as in
            // `println_safe!`; any other write error still is.
            match e.print() {
                Err(err) if err.kind() != std::io::ErrorKind::BrokenPipe => {
                    return Err(err.into());
                }
                _ => return Ok(0),
            }
        }
        Err(e) => return Err(e.into()),
    };
    cli.color.init();

    // Skip telemetry for Version and Mcp (MCP tracks its own events)
    let skip_telemetry = matches!(cli.command, TopLevel::Version | TopLevel::Mcp { .. });
    let cmd_name = command_name(&cli.command);
    let telemetry = TelemetryClient::new();
    let source = gfs_telemetry::detect_source();
    let version = env!("CARGO_PKG_VERSION");
    let os = std::env::consts::OS;

    // Capture flags before moving cli.command
    let color = cli.color;
    let json_output = cli.json;

    let result: Result<i32> = async move {
        match cli.command {
            TopLevel::Init {
                path,
                database_provider,
                database_version,
                port,
                database_user,
                database_password,
                database_name,
                duckdb_block_size,
                size,
                params,
            } => {
                let credentials =
                    gfs_domain::usecases::repository::init_repo_usecase::DatabaseCredentials {
                        user: database_user,
                        password: database_password,
                        name: database_name,
                    };
                commands::cmd_init::init(
                    path,
                    database_provider,
                    database_version,
                    port,
                    credentials,
                    json_output,
                    None,
                    None,
                    Default::default(),
                    duckdb_block_size,
                    size,
                    params.into_iter().collect(),
                )
                .await
                .map_err(|e| anyhow::anyhow!("{}", e))?;
                Ok(0)
            }
            TopLevel::Clone {
                source,
                target,
                snapshot,
                branch,
                port,
                image,
                platform,
                from,
                database_version,
                max_bytes,
                force,
            } => {
                if let Some(url) = from {
                    // `gfs clone --from <url> [PATH] [--snapshot]`: PATH arrives as the
                    // first positional and a bare --snapshot means "freeze".
                    let options = LazyCloneOptions {
                        database_version,
                        image,
                        platform,
                        port,
                        max_bytes,
                        force,
                    };
                    lazy_clone(url, source, options, snapshot.is_some(), json_output).await
                } else {
                    clone_from_snapshot(
                        source,
                        target,
                        snapshot,
                        branch,
                        port,
                        image,
                        platform,
                        database_version.is_some() || max_bytes.is_some() || force,
                        json_output,
                    )
                    .await
                }
            }
            TopLevel::Fetch(args) => lazy_status(args, json_output).await,
            TopLevel::Pull(args) => lazy_pull(args, json_output).await,
            TopLevel::Remote(args) => lazy_source(args, json_output).await,
            TopLevel::Freeze(args) => lazy_freeze(args, json_output).await,
            TopLevel::Lazy { action } => match action {
                LazyAction::Clone(args) => {
                    lazy_clone(
                        args.url,
                        args.target,
                        args.options,
                        args.freeze,
                        json_output,
                    )
                    .await
                }
                LazyAction::Status(args) => lazy_status(args, json_output).await,
                LazyAction::Pull(args) => lazy_pull(args, json_output).await,
                LazyAction::Source(args) => lazy_source(args, json_output).await,
                LazyAction::Freeze(args) => lazy_freeze(args, json_output).await,
            },
            TopLevel::Commit {
                message,
                path,
                author,
                author_email,
            } => {
                commands::cmd_commit::commit(path, message, author, author_email, json_output)
                    .await?;
                Ok(0)
            }
            TopLevel::Config {
                path,
                key,
                value,
                global,
            } => {
                commands::cmd_config::run(path, key, value, global)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                Ok(0)
            }
            TopLevel::Checkout {
                path,
                create_branch,
                revision,
                force,
            } => {
                commands::cmd_checkout::checkout(path, revision, create_branch, force, json_output)
                    .await?;
                Ok(0)
            }
            TopLevel::Destroy { path, yes } => {
                commands::cmd_destroy::destroy(path, yes).await?;
                Ok(0)
            }
            TopLevel::Branch {
                name,
                start_point,
                delete,
                checkout,
                deleted,
                restore,
                path,
            } => {
                commands::cmd_branch::run(
                    path,
                    name,
                    start_point,
                    delete,
                    checkout,
                    deleted,
                    restore,
                    json_output,
                )
                .await?;
                Ok(0)
            }
            TopLevel::Export {
                path,
                output_dir,
                format,
                id,
            } => {
                commands::cmd_export::run(path, output_dir, format, id, json_output).await?;
                Ok(0)
            }
            TopLevel::Import {
                path,
                file,
                format,
                id,
            } => {
                commands::cmd_import::run(path, file, format, id, json_output).await?;
                Ok(0)
            }
            TopLevel::Providers { provider } => {
                commands::cmd_providers::run(provider, json_output)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                Ok(0)
            }
            TopLevel::Log {
                path,
                max_count,
                from,
                until,
                full_hash,
                graph,
                all,
            } => {
                commands::cmd_log::log(commands::cmd_log::LogArgs {
                    path,
                    max_count,
                    from,
                    until,
                    full_hash,
                    graph,
                    all,
                    json_output,
                })
                .await?;
                Ok(0)
            }
            TopLevel::Fsck {
                plan,
                grace,
                disable_grace_period_check,
                path,
            } => {
                commands::cmd_fsck::run(path, plan, grace, disable_grace_period_check, json_output)
                    .await
            }
            TopLevel::Status { path, output } => {
                let output = resolve_output_format(output, json_output);
                let exit_code = commands::cmd_status::run(path, output).await?;
                Ok(exit_code)
            }
            TopLevel::Query {
                path,
                database,
                query,
            } => {
                commands::cmd_query::run(path, database, query, json_output).await?;
                Ok(0)
            }
            TopLevel::Schema { action } => match action {
                SchemaAction::Extract {
                    path,
                    output,
                    compact,
                } => {
                    commands::cmd_schema::run_extract(path, output, compact, json_output).await?;
                    Ok(0)
                }
                SchemaAction::Show {
                    commit,
                    path,
                    metadata_only,
                    ddl_only,
                } => {
                    commands::cmd_schema::run_show(commit, path, metadata_only, ddl_only).await?;
                    Ok(0)
                }
                SchemaAction::Diff {
                    commit1,
                    commit2,
                    path,
                    pretty,
                    json,
                    no_color,
                } => {
                    let no_color = no_color || color == ColorMode::Never;
                    commands::cmd_schema::run_diff(commit1, commit2, path, pretty, json, no_color)
                        .await
                }
            },
            TopLevel::User { action } => match action {
                UserAction::Create {
                    username,
                    preset,
                    password,
                    path,
                } => {
                    commands::cmd_user::run_create(path, username, preset, password, json_output)
                        .await?;
                    Ok(0)
                }
                UserAction::List { path } => {
                    commands::cmd_user::run_list(path, json_output).await?;
                    Ok(0)
                }
                UserAction::Drop { username, path } => {
                    commands::cmd_user::run_drop(path, username, json_output).await?;
                    Ok(0)
                }
                UserAction::SetPassword {
                    username,
                    password,
                    path,
                } => {
                    commands::cmd_user::run_set_password(path, username, password, json_output)
                        .await?;
                    Ok(0)
                }
                UserAction::ApplyPreset {
                    username,
                    preset,
                    path,
                } => {
                    commands::cmd_user::run_apply_preset(path, username, preset, json_output)
                        .await?;
                    Ok(0)
                }
                UserAction::Grant {
                    username,
                    on_database,
                    on_schema,
                    on_table,
                    on_all_tables_in_schema,
                    on_sequence,
                    on_all_sequences_in_schema,
                    privileges,
                    with_grant_option,
                    apply_to_future,
                    path,
                } => {
                    commands::cmd_user::run_grant(
                        path,
                        username,
                        commands::cmd_user::ObjectFlags {
                            on_database,
                            on_schema,
                            on_table,
                            on_all_tables_in_schema,
                            on_sequence,
                            on_all_sequences_in_schema,
                        },
                        privileges,
                        with_grant_option,
                        apply_to_future,
                        json_output,
                    )
                    .await?;
                    Ok(0)
                }
                UserAction::Revoke {
                    username,
                    on_database,
                    on_schema,
                    on_table,
                    on_all_tables_in_schema,
                    on_sequence,
                    on_all_sequences_in_schema,
                    privileges,
                    cascade,
                    path,
                } => {
                    commands::cmd_user::run_revoke(
                        path,
                        username,
                        commands::cmd_user::ObjectFlags {
                            on_database,
                            on_schema,
                            on_table,
                            on_all_tables_in_schema,
                            on_sequence,
                            on_all_sequences_in_schema,
                        },
                        privileges,
                        cascade,
                        json_output,
                    )
                    .await?;
                    Ok(0)
                }
                UserAction::ListPrivs { username, path } => {
                    commands::cmd_user::run_list_privs(path, username, json_output).await?;
                    Ok(0)
                }
            },
            TopLevel::Storage { action } => {
                run_storage(action, json_output).await?;
                Ok(0)
            }
            TopLevel::Compute { path, action } => {
                run_compute(path, action, json_output).await?;
                Ok(0)
            }
            TopLevel::Mcp { path, action } => {
                let action = action.unwrap_or(McpAction::Stdio);
                commands::cmd_mcp::run(path, action).await?;
                Ok(0)
            }
            TopLevel::Proxy { action } => {
                commands::cmd_proxy::run(action).await?;
                Ok(0)
            }
            TopLevel::Version => {
                commands::cmd_version::run()?;
                Ok(0)
            }
        }
    }
    .await;

    if !skip_telemetry {
        if let Err(ref e) = result {
            telemetry.track(
                "command_failed",
                vec![
                    ("command", json!(cmd_name)),
                    ("source", json!(source)),
                    ("version", json!(version)),
                    ("os", json!(os)),
                    ("error_category", json!(gfs_telemetry::error_category(e))),
                ],
            );
        } else {
            telemetry.track(
                "command_executed",
                vec![
                    ("command", json!(cmd_name)),
                    ("source", json!(source)),
                    ("version", json!(version)),
                    ("os", json!(os)),
                ],
            );
        }
    }

    result
}

// ---------------------------------------------------------------------------
// Storage dispatch
// ---------------------------------------------------------------------------

async fn lazy_clone(
    url: String,
    target: Option<PathBuf>,
    options: LazyCloneOptions,
    freeze: bool,
    json_output: bool,
) -> Result<i32> {
    commands::cmd_clone::clone(
        url,
        target,
        options.database_version,
        options.image,
        options.platform,
        options.port,
        freeze,
        options.max_bytes,
        options.force,
        json_output,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{}", e))?;
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
async fn clone_from_snapshot(
    source: Option<PathBuf>,
    target: Option<PathBuf>,
    snapshot: Option<String>,
    branch: Option<String>,
    port: Option<u16>,
    image: Option<String>,
    platform: Option<String>,
    has_lazy_only_flags: bool,
    json_output: bool,
) -> Result<i32> {
    let (Some(source), Some(target)) = (source, target) else {
        return Err(anyhow::anyhow!(
            "usage: gfs clone <source> <target> [--snapshot <id> | --branch <name>]"
        ));
    };
    if snapshot.as_deref() == Some("") {
        return Err(anyhow::anyhow!(
            "--snapshot needs a snapshot id (`gfs log` lists them)"
        ));
    }
    if has_lazy_only_flags {
        return Err(anyhow::anyhow!(
            "--database-version, --max-bytes and --force apply to `gfs lazy clone`; \
             a copy keeps its source's version"
        ));
    }
    commands::cmd_clone_from_snapshot::clone_from_snapshot(
        commands::cmd_clone_from_snapshot::CloneFromSnapshotArgs {
            source,
            target,
            revision: snapshot.or(branch),
            port,
            image,
            platform,
        },
        json_output,
    )
    .await?;
    Ok(0)
}

async fn lazy_status(args: LazyStatusArgs, json_output: bool) -> Result<i32> {
    commands::cmd_source::fetch(args.path, args.check, json_output).await?;
    Ok(0)
}

async fn lazy_pull(args: LazyPullArgs, json_output: bool) -> Result<i32> {
    commands::cmd_source::pull(
        args.path,
        args.force,
        args.auto,
        args.auto_schema,
        json_output,
    )
    .await?;
    Ok(0)
}

async fn lazy_source(args: LazySourceArgs, json_output: bool) -> Result<i32> {
    commands::cmd_source::remote(args.path, json_output).await?;
    Ok(0)
}

async fn lazy_freeze(args: LazyFreezeArgs, json_output: bool) -> Result<i32> {
    commands::cmd_freeze::freeze(args.path, args.max_bytes, args.force, json_output).await?;
    Ok(0)
}

async fn run_storage(action: StorageAction, json_output: bool) -> Result<()> {
    // Reclaim works on the cluster's OpenEBS ZFS volumes, not on a local path,
    // so it does not go through the host's storage adapter.
    if let StorageAction::Reclaim {
        yes,
        wait_secs,
        volumes,
    } = action
    {
        return commands::cmd_storage_reclaim::run(yes, wait_secs, volumes, json_output).await;
    }
    if let StorageAction::ZfsWorkspace { path } = action {
        return commands::cmd_storage_zfs_workspace::run(path).await;
    }

    // In a Kubernetes repository a volume is a PVC, whatever OS gfs runs on.
    if gfs_domain::model::config::GfsConfig::load(&cli_utils::get_repo_dir())
        .ok()
        .and_then(|c| c.runtime)
        .is_some_and(|r| r.runtime_provider.trim().eq_ignore_ascii_case("kubernetes"))
    {
        let storage = gfs_storage_kubernetes::KubernetesStorage::new(None).await?;
        return dispatch_storage(&storage, action, json_output).await;
    }

    #[cfg(target_os = "macos")]
    {
        use gfs_storage_apfs::ApfsStorage;
        let storage = ApfsStorage::new();
        dispatch_storage(&storage, action, json_output).await
    }

    #[cfg(target_os = "linux")]
    {
        let action_path = storage_action_path(&action);
        if let Some(storage) = gfs_storage_zfs::ZfsStorage::for_path(action_path).await {
            dispatch_storage(&storage, action, json_output).await
        } else if gfs_storage_btrfs::is_btrfs(action_path) {
            let storage = gfs_storage_btrfs::BtrfsStorage::new();
            dispatch_storage(&storage, action, json_output).await
        } else {
            use gfs_storage_file::FileStorage;
            let storage = FileStorage::new();
            dispatch_storage(&storage, action, json_output).await
        }
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
    {
        use gfs_storage_file::FileStorage;
        let storage = FileStorage::new();
        dispatch_storage(&storage, action, json_output).await
    }
}

#[cfg(target_os = "linux")]
fn storage_action_path(action: &StorageAction) -> &std::path::Path {
    match action {
        StorageAction::Mount { id, .. }
        | StorageAction::Unmount { id }
        | StorageAction::Snapshot { id, .. }
        | StorageAction::Status { id }
        | StorageAction::Quota { id }
        | StorageAction::SetQuota { id, .. } => std::path::Path::new(id),
        StorageAction::Clone { source, .. } => std::path::Path::new(source),
        StorageAction::Reclaim { .. } | StorageAction::ZfsWorkspace { .. } => {
            std::path::Path::new(".")
        }
    }
}

async fn dispatch_storage(
    storage: &impl gfs_domain::ports::storage::StoragePort,
    action: StorageAction,
    json_output: bool,
) -> Result<()> {
    match action {
        StorageAction::Mount { id, mount_point } => {
            storage
                .mount(&VolumeId(id), &mount_point)
                .await
                .map_err(anyhow::Error::from)?;
            if json_output {
                println_safe!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"status":"mounted"}))?
                )?;
            } else {
                println_safe!("mounted")?;
            }
        }
        StorageAction::Unmount { id } => {
            storage
                .unmount(&VolumeId(id))
                .await
                .map_err(anyhow::Error::from)?;
            if json_output {
                println_safe!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"status":"unmounted"}))?
                )?;
            } else {
                println_safe!("unmounted")?;
            }
        }
        StorageAction::Snapshot { id, label } => {
            let snap = storage
                .snapshot(&VolumeId(id), SnapshotOptions { label })
                .await
                .map_err(anyhow::Error::from)?;
            if json_output {
                println_safe!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "snapshot": {
                            "id": snap.id.to_string(),
                            "volume_id": snap.volume_id.to_string(),
                            "created_at": snap.created_at.to_string(),
                            "label": snap.label,
                        }
                    }))?
                )?;
            } else {
                println_safe!("snapshot id  : {}", snap.id)?;
                println_safe!("volume       : {}", snap.volume_id)?;
                println_safe!("created_at   : {}", snap.created_at)?;
                if let Some(lbl) = &snap.label {
                    println_safe!("label        : {lbl}")?;
                }
            }
        }
        StorageAction::Clone {
            source,
            target,
            from_snapshot,
        } => {
            let opts = CloneOptions {
                from_snapshot: from_snapshot.map(SnapshotId),
            };
            let status = storage
                .clone(&VolumeId(source), VolumeId(target), opts)
                .await
                .map_err(anyhow::Error::from)?;
            print_volume_status(&status, json_output)?;
        }
        StorageAction::Status { id } => {
            let status = storage
                .status(&VolumeId(id))
                .await
                .map_err(anyhow::Error::from)?;
            print_volume_status(&status, json_output)?;
        }
        StorageAction::Quota { id } => {
            let quota = storage
                .quota(&VolumeId(id))
                .await
                .map_err(anyhow::Error::from)?;
            print_quota(&quota, json_output)?;
        }
        StorageAction::SetQuota { id, size } => {
            let quota = storage
                .set_quota(&VolumeId(id), size)
                .await
                .map_err(anyhow::Error::from)?;
            print_quota(&quota, json_output)?;
        }
        StorageAction::Reclaim { .. } | StorageAction::ZfsWorkspace { .. } => {
            anyhow::bail!("this `storage` action is handled before the storage adapter is chosen")
        }
    }
    Ok(())
}

async fn run_compute(
    path: Option<PathBuf>,
    action: ComputeAction,
    json_output: bool,
) -> Result<()> {
    commands::cmd_compute::run(path, action, json_output).await
}

fn print_quota(quota: &gfs_domain::ports::storage::Quota, json_output: bool) -> Result<()> {
    if json_output {
        println_safe!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "quota": {
                    "volume_id": quota.volume_id.to_string(),
                    "limit_bytes": quota.limit_bytes,
                    "used_bytes": quota.used_bytes,
                    "free_bytes": quota.free_bytes,
                }
            }))?
        )?;
    } else {
        println_safe!("volume      : {}", quota.volume_id)?;
        println_safe!("limit_bytes : {}", quota.limit_bytes)?;
        println_safe!("used_bytes  : {}", quota.used_bytes)?;
        println_safe!("free_bytes  : {}", quota.free_bytes)?;
    }
    Ok(())
}

fn print_volume_status(
    s: &gfs_domain::ports::storage::VolumeStatus,
    json_output: bool,
) -> Result<()> {
    if json_output {
        println_safe!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "volume": {
                    "id": s.id.to_string(),
                    "mount_point": s.mount_point.as_deref().map(|p| p.display().to_string()),
                    "status": s.status,
                    "size_bytes": s.size_bytes,
                    "used_bytes": s.used_bytes,
                }
            }))?
        )?;
        Ok(())
    } else {
        println_safe!("id          : {}", s.id)?;
        println_safe!(
            "mount_point : {}",
            s.mount_point
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "-".to_owned())
        )?;
        println_safe!("status      : {:?}", s.status)?;
        println_safe!("size_bytes  : {}", s.size_bytes)?;
        println_safe!("used_bytes  : {}", s.used_bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn quota_size_is_validated_at_the_cli() {
        assert_eq!(super::parse_quota_size("2Gi"), Ok(2 << 30));
        assert!(super::parse_quota_size("0").is_err());
        assert!(super::parse_quota_size("0Gi").is_err());
        assert!(super::parse_quota_size("2 GiB").is_err());
    }
    use super::*;

    #[test]
    fn parse_param_splits_on_the_first_equals_and_refuses_a_bare_name() {
        assert_eq!(
            parse_param("max_connections=200"),
            Ok(("max_connections".into(), "200".into()))
        );
        assert_eq!(
            parse_param("search_path=a=b"),
            Ok(("search_path".into(), "a=b".into()))
        );
        assert!(parse_param("max_connections").is_err());
        assert!(parse_param("=200").is_err());
        assert!(parse_param("max_connections=").is_err());
    }

    #[tokio::test]
    async fn run_version_succeeds() {
        let result = run(["gfs", "version"]).await;
        assert!(
            result.is_ok(),
            "gfs version should succeed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn run_providers_succeeds() {
        let result = run(["gfs", "providers"]).await;
        assert!(
            result.is_ok(),
            "gfs providers should succeed: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn run_unknown_command_fails() {
        let result = run(["gfs", "nonexistent-subcommand"]).await;
        assert!(result.is_err(), "unknown command should fail");
    }
}
