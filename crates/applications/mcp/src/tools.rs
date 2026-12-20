//! MCP tool implementations: thin adapter over domain use cases.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gfs_compute_docker::DockerCompute;
use gfs_compute_kubernetes::KubernetesCompute;
use gfs_db_providers as containers;
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::model::config::{GfsConfig, RuntimeConfig};
use gfs_domain::model::datasource::diff::compute_schema_diff;
use gfs_domain::model::datasource::diff_formatter::JsonFormatter;
use gfs_domain::ports::compute::{
    Compute, InstanceId, InstanceState, InstanceStatus, LogsOptions, NoopCompute, RuntimeDescriptor,
};
use gfs_domain::ports::database_provider::{
    ConnectionParams, DatabaseProviderRegistry, InMemoryDatabaseProviderRegistry,
    embedded_provider_name, run_with_stdin,
};
use gfs_domain::ports::repository::{LogOptions, Repository};
use gfs_domain::repo_utils::repo_layout;
use gfs_domain::usecases::repository::{
    checkout_repo_usecase::CheckoutRepoUseCase,
    commit_repo_usecase::CommitRepoUseCase,
    execute_query_usecase::{ExecuteQueryError, ExecuteQueryUseCase},
    export_repo_usecase::ExportRepoUseCase,
    extract_schema_usecase::ExtractSchemaUseCase,
    import_repo_usecase::ImportRepoUseCase,
    init_repo_usecase::{DatabaseCredentials, InitRepositoryUseCase},
    log_repo_usecase::LogRepoUseCase,
    status_repo_usecase::StatusRepoUseCase,
};
#[cfg(unix)]
use gfs_domain::utils::current_user;
use gfs_domain::utils::data_dir;
use gfs_telemetry::TelemetryClient;
use rmcp::{
    ErrorData as McpError, Peer, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, Content, Implementation, Meta, ProgressNotificationParam,
        ServerCapabilities, ServerInfo,
    },
    schemars, tool, tool_handler, tool_router,
};
use serde_json::json;

fn to_error_data(msg: impl Into<std::borrow::Cow<'static, str>>) -> McpError {
    McpError::internal_error(msg, None)
}

/// Build the compute backend for Kubernetes or Docker.
async fn compute_for_runtime(kubernetes: bool) -> Result<Arc<dyn Compute>, McpError> {
    if kubernetes {
        Ok(Arc::new(
            KubernetesCompute::new(None)
                .await
                .map_err(|e| to_error_data(e.to_string()))?,
        ))
    } else {
        Ok(Arc::new(
            DockerCompute::new().map_err(|e| to_error_data(e.to_string()))?,
        ))
    }
}

/// Build the compute backend for a repository `init` is about to create. It
/// has no configuration yet, so, as for `gfs init`, `GFS_RUNTIME_PROVIDER`
/// chooses (`kubernetes`/`k8s`/`k3s` → Kubernetes, else Docker).
async fn runtime_compute() -> Result<Arc<dyn Compute>, McpError> {
    let kubernetes = std::env::var("GFS_RUNTIME_PROVIDER")
        .is_ok_and(|v| gfs_domain::model::config::is_kubernetes_provider(&v));
    compute_for_runtime(kubernetes).await
}

/// Whether the repository at `repo_path` records its instance on Kubernetes,
/// or `None` when it records no instance at all.
///
/// The repository's own configuration decides, as in the CLI: a Kubernetes
/// repository opened from a shell without `GFS_RUNTIME_PROVIDER` used to be
/// looked up in Docker, and a Docker one from a shell with it set, in the
/// cluster.
fn recorded_runtime_is_kubernetes(repo_path: &Path) -> Option<bool> {
    GfsConfig::load(repo_path)
        .ok()
        .and_then(|config| config.runtime)
        .filter(|runtime| !runtime.container_name.trim().is_empty())
        .map(|runtime| gfs_domain::model::config::is_kubernetes_provider(&runtime.runtime_provider))
}

/// Build the compute backend for the repository at `repo_path`, or a stub if it
/// has no runtime.
///
/// A repository configured with an embedded provider such as SQLite has no
/// container: nothing to connect to, and `DockerCompute::new()` fails at
/// construction. That failure used to reach every tool in this file, because
/// each one built a compute backend before deciding whether it needed one — so
/// with no reachable daemon, even `init --database-provider sqlite` failed,
/// having never intended to start a container. The CLI closed this in
/// `compute_for_repo`; this is the same rule for MCP.
///
/// The stub is not a silent fallback: every compute call on it reports that the
/// repository has no runtime, at the point a runtime is genuinely required.
async fn runtime_compute_for_repo(repo_path: &Path) -> Result<Arc<dyn Compute>, McpError> {
    let compute = runtime_compute_to_inspect(repo_path).await?;
    gfs_domain::usecases::repository::instance_ownership::refuse_instance_of_another_repo(
        &*compute, repo_path,
    )
    .await
    .map_err(|e| to_error_data(e.to_string()))?;
    Ok(compute)
}

async fn runtime_compute_to_inspect(repo_path: &Path) -> Result<Arc<dyn Compute>, McpError> {
    match recorded_runtime_is_kubernetes(repo_path) {
        Some(kubernetes) => compute_for_runtime(kubernetes).await,
        None => Ok(Arc::new(NoopCompute)),
    }
}

/// Default repo path: env GFS_REPO_PATH or current directory.
fn default_repo_path() -> PathBuf {
    std::env::var("GFS_REPO_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().expect("current directory not available"))
}

fn repo_path_from_value(value: &serde_json::Value) -> PathBuf {
    value
        .as_object()
        .and_then(|o| o.get("path"))
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(default_repo_path)
}

fn json_ok(value: serde_json::Value) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::success(vec![Content::text(
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
    )]))
}

/// Report a failure of the tool's WORK as a tool result the model can read.
///
/// The distinction from [`to_error_data`] is deliberate and is the one MCP
/// draws: a JSON-RPC error means the request could not be processed at all —
/// a missing or malformed argument — while a result carrying `isError` means
/// the tool ran and the operation failed, which is something a model can read
/// and act on.
///
/// The server used to mix these for one class of failure: a missing `message`
/// on `commit` came back as a JSON-RPC error (rmcp's own schema validation),
/// while a missing `revision` on `checkout` came back as an `isError` result.
/// Same kind of mistake, two shapes, and a client had to handle both. Every
/// argument check now takes the JSON-RPC path, which is what rmcp already does
/// for the ones declared in the schema.
fn json_err(message: &str, code: Option<&str>) -> Result<CallToolResult, McpError> {
    let mut obj = json!({ "message": message });
    if let Some(c) = code {
        obj["code"] = json!(c);
    }
    Ok(CallToolResult::error(vec![Content::text(
        serde_json::to_string(&obj).unwrap_or_else(|_| message.to_string()),
    )]))
}

// --- Request structs for each tool ---

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct ListProvidersRequest {}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct StatusRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct CommitRequest {
    #[schemars(description = "commit message")]
    pub message: String,
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    pub author: Option<String>,
    pub author_email: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct LogRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(description = "max number of commits")]
    pub max_count: Option<u64>,
    #[schemars(description = "from revision")]
    pub from: Option<String>,
    #[schemars(description = "until revision")]
    pub until: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct CheckoutRequest {
    #[schemars(description = "branch or 64-char commit hash")]
    pub revision: Option<String>,
    #[schemars(description = "new branch name when creating")]
    pub create_branch: Option<String>,
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct InitRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(
        description = "database provider e.g. postgres, mysql, clickhouse, sqlite, duckdb-server"
    )]
    pub database_provider: Option<String>,
    #[schemars(
        description = "database version e.g. 17 for postgres, 8.0 for mysql, 24.8.14.39 for clickhouse; required when database_provider is set"
    )]
    pub database_version: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ComputeRequest {
    #[schemars(description = "action: status, start, stop, restart, pause, unpause, logs")]
    pub action: String,
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(description = "container id override")]
    pub id: Option<String>,
    pub logs_tail: Option<u64>,
    pub logs_since: Option<String>,
    pub logs_no_stdout: Option<bool>,
    pub logs_no_stderr: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ExportRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(description = "host directory where the export file will be written")]
    pub output_dir: Option<String>,
    #[schemars(description = "export format: sql or custom")]
    pub format: String,
    #[schemars(description = "container id override")]
    pub id: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ImportRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(description = "absolute path to the dump file to import")]
    pub file: String,
    #[schemars(
        description = "import format: sql or custom; inferred from file extension when omitted"
    )]
    pub format: Option<String>,
    #[schemars(description = "container id override")]
    pub id: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct QueryRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(description = "database name to query (overrides default from container config)")]
    pub database: Option<String>,
    #[schemars(
        description = "SQL query to execute. Omit to return connection info for interactive use."
    )]
    pub query: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct UserRequest {
    #[schemars(
        description = "action: create | list | drop | set_password | apply_preset | grant | revoke | list_privs"
    )]
    pub action: String,
    #[schemars(description = "username (required for every action except list)")]
    pub username: Option<String>,
    #[schemars(description = "role preset for create: readonly | readwrite | admin")]
    pub preset: Option<String>,
    #[schemars(description = "password (optional; generated and returned once if omitted)")]
    pub password: Option<String>,
    #[schemars(
        description = "grant/revoke target object, JSON {type: database|schema|table|all_tables_in_schema|sequence|all_sequences_in_schema, schema?, name?}"
    )]
    pub object: Option<serde_json::Value>,
    #[schemars(
        description = "grant/revoke privileges: array or CSV, e.g. [\"SELECT\",\"INSERT\"] or \"ALL\""
    )]
    pub privileges: Option<serde_json::Value>,
    #[schemars(description = "grant: allow the grantee to re-grant (WITH GRANT OPTION)")]
    pub with_grant_option: Option<bool>,
    #[schemars(
        description = "grant: also cover future objects created by this grantor role (all-in-schema scopes only)"
    )]
    pub apply_to_future: Option<String>,
    #[schemars(description = "revoke: cascade to dependent grants (default RESTRICT)")]
    pub cascade: Option<bool>,
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
pub struct ExtractSchemaRequest {
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct ShowSchemaRequest {
    #[schemars(description = "commit hash or reference (HEAD, main, etc.)")]
    pub commit: String,
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
    #[schemars(description = "return only metadata (JSON), not DDL")]
    pub metadata_only: Option<bool>,
    #[schemars(description = "return only DDL (SQL), not metadata")]
    pub ddl_only: Option<bool>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct DiffSchemaRequest {
    #[schemars(description = "first commit hash or reference")]
    pub commit1: String,
    #[schemars(description = "second commit hash or reference")]
    pub commit2: String,
    #[schemars(description = "repo root path")]
    pub path: Option<String>,
}

// --- Telemetry source for MCP: detect cursor/claude_code/ci, fallback to "mcp" ---
fn mcp_source() -> &'static str {
    let s = gfs_telemetry::detect_source();
    if s == "cli" { "mcp" } else { s }
}

// --- Handler ---

#[derive(Debug, Clone)]
pub struct GfsMcpHandler {
    tool_router: ToolRouter<Self>,
    telemetry: TelemetryClient,
}

impl Default for GfsMcpHandler {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl GfsMcpHandler {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
            telemetry: TelemetryClient::new(),
        }
    }

    #[tool(
        description = "List supported database providers (e.g. postgres, mysql, clickhouse, sqlite, duckdb-server) and their versions and features. Use when choosing or checking which databases this GFS server can run. Equivalent to gfs providers."
    )]
    async fn list_providers(
        &self,
        _: Parameters<ListProvidersRequest>,
    ) -> Result<CallToolResult, McpError> {
        let result = do_list_providers().await;
        self.track_mcp("list_providers", &result);
        result
    }

    #[tool(
        description = "Return the current state of the GFS repository and its compute instance (database container). Includes repository branch/HEAD and database container status, connection string when running. Optional: path (string) - repo root. Equivalent to gfs status."
    )]
    async fn status(
        &self,
        Parameters(req): Parameters<StatusRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "path": req.path,
        });
        let result = do_status(&args).await;
        self.track_mcp("status", &result);
        result
    }

    #[tool(
        description = "Create a new commit in the database-backed repository. Required: message (string). Optional: path, author, author_email. Equivalent to gfs commit -m <message>."
    )]
    async fn commit(
        &self,
        meta: Meta,
        client: Peer<RoleServer>,
        Parameters(req): Parameters<CommitRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "message": req.message,
            "path": req.path,
            "author": req.author,
            "author_email": req.author_email,
        });

        let progress_token = meta.get_progress_token();
        let send_progress = |step: f64, total: f64, msg: &str| {
            let client = client.clone();
            let token = progress_token.clone();
            let msg = msg.to_string();
            async move {
                if let Some(token) = token {
                    let _ = client
                        .notify_progress(ProgressNotificationParam {
                            progress_token: token,
                            progress: step,
                            total: Some(total),
                            message: Some(msg),
                        })
                        .await;
                }
            }
        };

        send_progress(1.0, 4.0, "Extracting database schema...").await;
        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
        send_progress(2.0, 4.0, "Pausing container for consistent snapshot...").await;
        tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;

        let result = do_commit(&args).await;

        match &result {
            Ok(_) => {
                send_progress(3.0, 4.0, "Snapshot complete, resuming container...").await;
                tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
                send_progress(4.0, 4.0, "Commit saved successfully ✓").await;
            }
            Err(e) => {
                send_progress(4.0, 4.0, &format!("Commit failed: {}", e)).await;
            }
        }

        self.track_mcp("commit", &result);
        result
    }

    #[tool(
        description = "Return commit history from the repository (database-backed). Optional: path, max_count (number), from (revision), until (revision). Equivalent to gfs log."
    )]
    async fn log(
        &self,
        Parameters(req): Parameters<LogRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "path": req.path,
            "max_count": req.max_count,
            "from": req.from,
            "until": req.until,
        });
        let result = do_log(&args).await;
        self.track_mcp("log", &result);
        result
    }

    #[tool(
        description = "Switch branch or checkout commit in the database-backed repository. Required: revision (branch or 64-char hash). Optional: path, create_branch (new branch name). Equivalent to gfs checkout."
    )]
    async fn checkout(
        &self,
        Parameters(req): Parameters<CheckoutRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "revision": req.revision,
            "create_branch": req.create_branch,
            "path": req.path,
        });
        let result = do_checkout(&args).await;
        self.track_mcp("checkout", &result);
        result
    }

    #[tool(
        description = "Initialize a new GFS repository backed by a database. Optional: path. If database_provider is set (e.g. postgres, mysql, clickhouse, sqlite, duckdb-server), database_version is required (e.g. 17 for postgres, 3 for sqlite, 1.5 or 2.0 for duckdb, 2.0 for duckdb-server, 24.8.14.39 for clickhouse). Creates repo metadata and, for a container-backed provider, can start the database container; sqlite and duckdb are files and start nothing. Equivalent to gfs init."
    )]
    async fn init(
        &self,
        Parameters(req): Parameters<InitRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "path": req.path,
            "database_provider": req.database_provider,
            "database_version": req.database_version,
        });
        let result = do_init(&args).await;
        self.track_mcp("init", &result);
        result
    }

    #[tool(
        description = "Database compute lifecycle: status, start, stop, restart, pause, unpause, logs for the database container. Required: action (string). Optional: path, id (container), logs_tail, logs_since, logs_no_stdout, logs_no_stderr. Equivalent to gfs compute <action>."
    )]
    async fn compute(
        &self,
        Parameters(req): Parameters<ComputeRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "action": req.action,
            "path": req.path,
            "id": req.id,
            "logs_tail": req.logs_tail,
            "logs_since": req.logs_since,
            "logs_no_stdout": req.logs_no_stdout,
            "logs_no_stderr": req.logs_no_stderr,
        });
        let result = do_compute(&args).await;
        self.track_mcp("compute", &result);
        result
    }

    #[tool(
        description = "Export data from the running database instance to a file on the host. Required: format (sql or custom). Optional: path (repo root), output_dir (defaults to current directory), id (container override). Returns the path of the exported file. Equivalent to gfs export."
    )]
    async fn export_database(
        &self,
        Parameters(req): Parameters<ExportRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "path": req.path,
            "output_dir": req.output_dir,
            "format": req.format,
            "id": req.id,
        });
        let result = do_export(&args).await;
        self.track_mcp("export", &result);
        result
    }

    #[tool(
        description = "Import data into the running database instance from a file on the host. Supports multiple formats including SQL dumps, CSV, JSON, and custom database-specific formats. Required: file (path to data file). Optional: path (repo root), format (sql, csv, json, custom, etc.; inferred from extension when omitted), id (container override). Equivalent to gfs import."
    )]
    async fn import_database(
        &self,
        Parameters(req): Parameters<ImportRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "path": req.path,
            "file": req.file,
            "format": req.format,
            "id": req.id,
        });
        let result = do_import(&args).await;
        self.track_mcp("import", &result);
        result
    }

    #[tool(
        description = "Execute a SQL query against the running database instance. Returns query results as text output. Optional: path (repo root), database (name to query), query (SQL statement; if omitted, returns connection info). Note: interactive terminal mode is not supported via MCP. Equivalent to gfs query \"<sql>\"."
    )]
    async fn query(
        &self,
        Parameters(req): Parameters<QueryRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "path": req.path,
            "database": req.database,
            "query": req.query,
        });
        let result = do_query(&args).await;
        self.track_mcp("query", &result);
        result
    }

    #[tool(
        description = "Manage database users/roles inside the running instance. action = create | list | drop | set_password | apply_preset | grant | revoke | list_privs. create and set_password return the password once. Params: action (required); username (all except list); preset (create: readonly|readwrite|admin); password (optional, generated once if omitted); object (grant/revoke: JSON {type: database|schema|table|all_tables_in_schema|sequence|all_sequences_in_schema, schema?, name?}); privileges (grant/revoke: array or CSV, e.g. [\"SELECT\",\"INSERT\"] or \"ALL\"); with_grant_option, apply_to_future (grant); cascade (revoke); path (repo root). Equivalent to gfs user."
    )]
    async fn user(
        &self,
        Parameters(req): Parameters<UserRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "action": req.action,
            "username": req.username,
            "preset": req.preset,
            "password": req.password,
            "object": req.object,
            "privileges": req.privileges,
            "with_grant_option": req.with_grant_option,
            "apply_to_future": req.apply_to_future,
            "cascade": req.cascade,
            "path": req.path,
        });
        let result = do_user(&args).await;
        self.track_mcp("user", &result);
        result
    }

    #[tool(
        description = "Extract database schema metadata from the running database instance. Returns complete schema including schemas, tables, columns, constraints, and relationships as structured JSON. Use this to understand the database structure before writing queries or making changes. Optional: path (repo root). Equivalent to gfs schema extract."
    )]
    async fn extract_schema(
        &self,
        Parameters(req): Parameters<ExtractSchemaRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({ "path": req.path });
        let result = do_extract_schema(&args).await;
        self.track_mcp("extract_schema", &result);
        result
    }

    #[tool(
        description = "Show schema from a specific commit. View the database schema as it existed at any point in history. Returns both structured metadata (JSON) and native DDL (SQL). Use metadata_only or ddl_only flags to filter output. Required: commit (hash or ref like HEAD, main). Optional: path, metadata_only, ddl_only. Equivalent to gfs schema show."
    )]
    async fn show_schema(
        &self,
        Parameters(req): Parameters<ShowSchemaRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "commit": req.commit,
            "path": req.path,
            "metadata_only": req.metadata_only,
            "ddl_only": req.ddl_only,
        });
        let result = do_show_schema(&args).await;
        self.track_mcp("show_schema", &result);
        result
    }

    #[tool(
        description = "Compare schemas between two commits. Track schema evolution by comparing table counts, column counts, and DDL changes. Returns schema hashes, difference summary, and change counts. Required: commit1, commit2 (hashes or refs). Optional: path. Use this before merging branches to review schema changes. Equivalent to gfs schema diff."
    )]
    async fn diff_schema(
        &self,
        Parameters(req): Parameters<DiffSchemaRequest>,
    ) -> Result<CallToolResult, McpError> {
        let args = json!({
            "commit1": req.commit1,
            "commit2": req.commit2,
            "path": req.path,
        });
        let result = do_diff_schema(&args).await;
        self.track_mcp("diff_schema", &result);
        result
    }
}

impl GfsMcpHandler {
    /// Track a tool invocation. Uses `"mcp"` as source (or `"cursor"`/`"claude_code"` if detected).
    fn track_mcp(&self, command: &'static str, result: &Result<CallToolResult, McpError>) {
        let source = mcp_source();
        let version = env!("CARGO_PKG_VERSION");
        let os = std::env::consts::OS;
        match result {
            Ok(_) => {
                self.telemetry.track(
                    "command_executed",
                    vec![
                        ("command", json!(command)),
                        ("source", json!(source)),
                        ("version", json!(version)),
                        ("os", json!(os)),
                    ],
                );
            }
            Err(_) => {
                self.telemetry.track(
                    "command_failed",
                    vec![
                        ("command", json!(command)),
                        ("source", json!(source)),
                        ("version", json!(version)),
                        ("os", json!(os)),
                        ("error_category", json!("McpError")),
                    ],
                );
            }
        }
    }
}

#[tool_handler]
impl ServerHandler for GfsMcpHandler {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            instructions: Some(
                "GFS MCP server. Tools: list_providers, status, commit, log, checkout, init, compute, user, export_database, import_database, query, extract_schema, show_schema, diff_schema. \
                 Schema versioning: commits automatically capture database schemas. Use show_schema to view schema at any commit, diff_schema to compare schema evolution. \
                 Database users/roles: use the user tool (actions create, list, drop, set_password, grant, revoke, list_privs, apply_preset) to manage least-privilege login roles and presets. \
                 Use path to target a repo or set GFS_REPO_PATH."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            server_info: Implementation {
                name: "gfs-mcp".into(),
                version: env!("CARGO_PKG_VERSION").into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }
}

// --- Internal helpers (same logic as before) ---

async fn do_list_providers() -> Result<CallToolResult, McpError> {
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("failed to register database providers: {e}")))?;

    let names = registry.list();
    let providers: Vec<serde_json::Value> = names
        .into_iter()
        .filter_map(|name| {
            let provider = registry.get(&name)?;
            let versions = provider.supported_versions();
            let features: Vec<String> = provider
                .supported_features()
                .iter()
                .map(|f| f.id.clone())
                .collect();
            Some(json!({
                "database_provider": name,
                "versions": versions,
                "features": features,
            }))
        })
        .collect();

    json_ok(json!({ "providers": providers }))
}

async fn do_status(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);

    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let compute = runtime_compute_to_inspect(&repo_path).await?;
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;

    let use_case = StatusRepoUseCase::new(repository.clone(), compute, registry.clone());
    let status = use_case
        .run(&repo_path)
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    // The whole response, not two hand-picked fields. The skill file promises
    // "current branch, HEAD commit, and connection information"; this used to
    // return the branch and a null compute section, which is less than the
    // CLI's own `--json status`, and an agent following that description got
    // two of five fields with nothing saying the rest were missing.
    let mut payload = serde_json::to_value(&status)
        .map_err(|e| to_error_data(format!("serialize status: {e}")))?;

    // An embedded provider has no compute section to carry its connection
    // string, so it had nowhere to appear at all.
    if let Ok(config) = GfsConfig::load(&repo_path)
        && let Some(name) = embedded_provider_name(&config, registry.as_ref())
        && let Some(provider) = registry.get(&name)
        && let Ok(params) = repo_layout::local_connection_params(&repo_path)
        && let Ok(connection_string) = provider.connection_string(&params)
    {
        payload["connection_string"] = json!(connection_string);
    }

    json_ok(payload)
}

async fn do_commit(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if !args.is_object() {
        return Err(to_error_data("missing required argument: message"));
    } else {
        args
    };
    let message = args
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if message.is_empty() {
        return Err(to_error_data("invalid argument: message must be non-empty"));
    }
    let repo_path = repo_path_from_value(args);
    let author = args
        .get("author")
        .and_then(|v| v.as_str())
        .map(String::from);
    let author_email = args
        .get("author_email")
        .and_then(|v| v.as_str())
        .map(String::from);

    #[cfg(target_os = "macos")]
    {
        use gfs_domain::ports::storage::StoragePort;
        let storage: Arc<dyn StoragePort> = Arc::new(gfs_storage_apfs::ApfsStorage::new());
        let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
        let compute: Arc<dyn Compute> = runtime_compute_for_repo(&repo_path).await?;
        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        containers::register_all(registry.as_ref())
            .map_err(|e| to_error_data(format!("register providers: {e}")))?;
        let use_case = CommitRepoUseCase::new(repository.clone(), compute, storage, registry);
        let branch = repository
            .get_current_branch(&repo_path)
            .await
            .unwrap_or_else(|_| "HEAD".to_string());
        let commit_hash = use_case
            .run(
                repo_path,
                message.to_string(),
                author,
                author_email,
                None,
                None,
            )
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        json_ok(json!({
            "branch": branch,
            "commit_id": commit_hash,
            "message": message,
        }))
    }

    #[cfg(target_os = "linux")]
    {
        use gfs_domain::model::layout::GFS_DIR;
        use gfs_domain::ports::storage::StoragePort;

        let gfs_dir = repo_path.join(GFS_DIR);
        let storage: Arc<dyn StoragePort> =
            if let Some(zfs) = gfs_storage_zfs::ZfsStorage::for_repo(&repo_path).await {
                Arc::new(zfs)
            } else if gfs_storage_btrfs::is_btrfs(&gfs_dir) {
                Arc::new(gfs_storage_btrfs::BtrfsStorage::from_repo(&repo_path))
            } else {
                Arc::new(gfs_storage_file::FileStorage::new())
            };
        let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
        let compute: Arc<dyn Compute> = runtime_compute_for_repo(&repo_path).await?;
        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        containers::register_all(registry.as_ref())
            .map_err(|e| to_error_data(format!("register providers: {e}")))?;
        let use_case = CommitRepoUseCase::new(repository.clone(), compute, storage, registry);
        let branch = repository
            .get_current_branch(&repo_path)
            .await
            .unwrap_or_else(|_| "HEAD".to_string());
        let commit_hash = use_case
            .run(
                repo_path,
                message.to_string(),
                author,
                author_email,
                None,
                None,
            )
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        json_ok(json!({
            "branch": branch,
            "commit_id": commit_hash,
            "message": message,
        }))
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "linux")))]
    {
        use gfs_domain::ports::storage::StoragePort;
        let storage: Arc<dyn StoragePort> = Arc::new(gfs_storage_file::FileStorage::new());
        let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
        let compute: Arc<dyn Compute> = runtime_compute_for_repo(&repo_path).await?;
        let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
        containers::register_all(registry.as_ref())
            .map_err(|e| to_error_data(format!("register providers: {e}")))?;
        let use_case = CommitRepoUseCase::new(repository.clone(), compute, storage, registry);
        let branch = repository
            .get_current_branch(&repo_path)
            .await
            .unwrap_or_else(|_| "HEAD".to_string());
        let commit_hash = use_case
            .run(
                repo_path,
                message.to_string(),
                author,
                author_email,
                None,
                None,
            )
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        json_ok(json!({
            "branch": branch,
            "commit_id": commit_hash,
            "message": message,
        }))
    }
}

async fn do_log(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);
    let max_count = args
        .get("max_count")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let from = args.get("from").and_then(|v| v.as_str()).map(String::from);
    let until = args.get("until").and_then(|v| v.as_str()).map(String::from);

    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let use_case = LogRepoUseCase::new(repository);
    let options = LogOptions {
        from,
        until,
        limit: max_count,
    };
    let commits = use_case
        .run(repo_path, options)
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    let list: Vec<serde_json::Value> = commits
        .iter()
        .map(|cwr| {
            let c = &cwr.commit;
            json!({
                "id": c.hash,
                "message": c.message,
                "author": c.author,
                "author_email": c.author_email,
                "author_date": c.author_date.to_rfc3339(),
                "refs": cwr.refs,
            })
        })
        .collect();
    json_ok(json!({ "commits": list }))
}

async fn do_checkout(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let revision: Option<String> = args
        .get("revision")
        .and_then(|v| v.as_str())
        .map(String::from);
    let create_branch: Option<String> = args
        .get("create_branch")
        .and_then(|v| v.as_str())
        .map(String::from);

    let (revision, create_branch): (String, Option<String>) = match (&revision, &create_branch) {
        (Some(r), None) => (r.clone(), None),
        (None, Some(b)) => (String::new(), Some(b.clone())),
        (Some(r), Some(b)) => (r.clone(), Some(b.clone())),
        (None, None) => {
            return Err(to_error_data(
                "missing required argument: revision (or create_branch to make one)",
            ));
        }
    };

    let repo_path = repo_path_from_value(args);
    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let compute: Arc<dyn Compute> = runtime_compute_for_repo(&repo_path).await?;
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;
    let use_case = CheckoutRepoUseCase::new(repository, compute, registry);
    let commit_hash = use_case
        .run(repo_path, revision.clone(), create_branch.clone())
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    json_ok(json!({
        "revision": revision.trim(),
        "create_branch": create_branch,
        "commit_id": commit_hash,
    }))
}

async fn do_init(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);
    let database_provider = args
        .get("database_provider")
        .and_then(|v| v.as_str())
        .map(String::from);
    let database_version = args
        .get("database_version")
        .and_then(|v| v.as_str())
        .map(String::from);

    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;

    // The repo does not exist yet, so there is no runtime config to consult:
    // whether a container is needed follows from the provider being asked for.
    // An embedded provider has nothing to provision, and reaching for a
    // container runtime here is what made `init --database-provider sqlite`
    // fail without Docker. Mirrors cmd_init.rs.
    let resolved = database_provider.as_deref().and_then(|name| {
        registry
            .list()
            .iter()
            .find(|n| n.eq_ignore_ascii_case(name))
            .cloned()
            .and_then(|n| registry.get(&n))
    });

    // An unknown name must report the name, not a Docker failure. The use case
    // refuses it too — that is the guarantee — but only after a compute client
    // has been built, and building one is what turned `--database-provider
    // sqlite3`, a plausible typo, into a page of daemon troubleshooting for a
    // database that needs no daemon.
    if let Some(name) = database_provider.as_deref()
        && resolved.is_none()
    {
        return Err(to_error_data(format!(
            "unknown database provider '{name}'. Available: {}",
            registry.list().join(", ")
        )));
    }

    let embedded = resolved.is_some_and(|p| !p.requires_compute());

    let compute: Option<Arc<dyn Compute>> = if database_provider.is_some() && !embedded {
        Some(runtime_compute().await?)
    } else {
        None
    };

    let use_case = InitRepositoryUseCase::new(repository, compute, registry);
    use_case
        .run(
            repo_path.clone(),
            None,
            database_provider.clone(),
            database_version.clone(),
            None,
            DatabaseCredentials::default(),
            None,
            None,
            Default::default(),
        )
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    json_ok(json!({
        "path": repo_path.display().to_string(),
        "database_provider": database_provider,
        "database_version": database_version,
    }))
}

async fn do_compute(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| to_error_data("missing argument: action required"))?;
    let repo_path = repo_path_from_value(args);
    let id_override = args.get("id").and_then(|v| v.as_str()).map(String::from);

    let id = match id_override {
        Some(id) => id,
        None => {
            let config = GfsConfig::load(&repo_path)
                .map_err(|e| to_error_data(format!("not a GFS repository: {e}")))?;
            let registry = InMemoryDatabaseProviderRegistry::new();
            containers::register_all(&registry)
                .map_err(|e| to_error_data(format!("register providers: {e}")))?;
            if let Some(provider) = embedded_provider_name(&config, &registry) {
                return Err(to_error_data(format!(
                    "'{provider}' is an embedded database — a file this process opens, not a \
                     server. There is no container to start, stop or inspect, and nothing to \
                     connect to: the commit, checkout and query tools work directly on the file"
                )));
            }

            let name = config
                .runtime
                .as_ref()
                .map(|r| r.container_name.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    to_error_data(
                        "no container_name in repo config (set runtime.container_name or pass id)",
                    )
                })?;
            name.to_string()
        }
    };

    let compute = runtime_compute_for_repo(&repo_path).await?;
    let instance_id = InstanceId(id);

    let result = match action {
        "status" => {
            let status = compute
                .status(&instance_id)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            json!({
                "id": status.id.0,
                "state": format_instance_state(&status.state),
                "pid": status.pid,
                "started_at": status.started_at.map(|t| t.to_rfc3339()),
                "exit_code": status.exit_code,
            })
        }
        "start" => {
            let (id, status) = start_or_restart(&compute, &instance_id, &repo_path, false).await?;
            wait_until_answering(&compute, &id, &repo_path).await?;
            json!({
                "id": status.id.0,
                "state": format_instance_state(&status.state),
            })
        }
        "stop" => {
            let status = compute
                .stop(&instance_id)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            json!({
                "id": status.id.0,
                "state": format_instance_state(&status.state),
            })
        }
        "restart" => {
            let (id, status) = start_or_restart(&compute, &instance_id, &repo_path, true).await?;
            wait_until_answering(&compute, &id, &repo_path).await?;
            json!({
                "id": status.id.0,
                "state": format_instance_state(&status.state),
            })
        }
        "pause" => {
            let status = compute
                .pause(&instance_id)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            json!({
                "id": status.id.0,
                "state": format_instance_state(&status.state),
            })
        }
        "unpause" => {
            let status = compute
                .unpause(&instance_id)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            json!({
                "id": status.id.0,
                "state": format_instance_state(&status.state),
            })
        }
        "logs" => {
            let tail = args
                .get("logs_tail")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize);
            let since_str = args.get("logs_since").and_then(|v| v.as_str());
            let since = since_str
                .map(|s| {
                    chrono::DateTime::parse_from_rfc3339(s)
                        .map(|dt| dt.with_timezone(&chrono::Utc))
                        .map_err(|e| to_error_data(format!("invalid logs_since: {e}")))
                })
                .transpose()?;
            let stdout = args
                .get("logs_no_stdout")
                .and_then(|v| v.as_bool())
                .map(|b| !b)
                .unwrap_or(true);
            let stderr = args
                .get("logs_no_stderr")
                .and_then(|v| v.as_bool())
                .map(|b| !b)
                .unwrap_or(true);
            let options = LogsOptions {
                tail,
                since,
                stdout,
                stderr,
            };
            let entries = compute
                .logs(&instance_id, options)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            let lines: Vec<serde_json::Value> = entries
                .iter()
                .map(|e| {
                    json!({
                        "timestamp": e.timestamp.to_rfc3339(),
                        "stream": format!("{:?}", e.stream).to_lowercase(),
                        "message": e.message.trim_end(),
                    })
                })
                .collect();
            json!({ "entries": lines })
        }
        _ => {
            return Err(to_error_data(format!(
                "invalid argument: unknown action '{action}' \
                 (use status, start, stop, restart, pause, unpause, logs)"
            )));
        }
    };

    json_ok(result)
}

fn format_instance_state(s: &InstanceState) -> &'static str {
    match s {
        InstanceState::Starting => "starting",
        InstanceState::Running => "running",
        InstanceState::Paused => "paused",
        InstanceState::Stopping => "stopping",
        InstanceState::Stopped => "stopped",
        InstanceState::Restarting => "restarting",
        InstanceState::Failed => "failed",
        InstanceState::Unknown => "unknown",
    }
}

/// Started is not ready: return only once the repository's database answers its
/// provider's startup probes, so the agent's next call does not meet it starting up.
async fn wait_until_answering(
    compute: &Arc<dyn Compute>,
    instance_id: &InstanceId,
    repo_path: &Path,
) -> Result<(), McpError> {
    let registry = InMemoryDatabaseProviderRegistry::new();
    containers::register_all(&registry).map_err(|e| to_error_data(e.to_string()))?;
    gfs_domain::usecases::repository::startup_probes::wait_until_repo_database_answers(
        compute.as_ref(),
        instance_id,
        repo_path,
        &registry,
    )
    .await
    .map_err(|e| to_error_data(e.to_string()))
}

async fn start_or_restart(
    compute: &Arc<dyn Compute>,
    instance_id: &InstanceId,
    repo_path: &std::path::Path,
    restart: bool,
) -> Result<(InstanceId, InstanceStatus), McpError> {
    if restart
        && let Some(rebuilt) = rebuild_on_recorded_port(compute, instance_id, repo_path).await?
    {
        let status = compute
            .status(&rebuilt)
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        return Ok((rebuilt, status));
    }
    let active = match repo_layout::get_active_workspace_data_dir(repo_path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => return just_start_or_restart(compute, instance_id, restart).await,
    };
    let config = match GfsConfig::load(repo_path) {
        Ok(c) => c,
        Err(_) => return just_start_or_restart(compute, instance_id, restart).await,
    };
    let provider_name = match &config.environment {
        Some(e) if !e.database_provider.is_empty() => e.database_provider.as_str(),
        _ => return just_start_or_restart(compute, instance_id, restart).await,
    };
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;
    let provider = registry
        .get(provider_name)
        .ok_or_else(|| to_error_data(format!("unknown database provider: {}", provider_name)))?;
    let compute_data_path = provider
        .require_container()
        .map_err(|e| to_error_data(e.to_string()))?
        .definition()
        .data_dir
        .to_string_lossy()
        .into_owned();
    let current_bind = match compute
        .get_instance_data_mount_host_path(instance_id, &compute_data_path)
        .await
    {
        Ok(Some(p)) => p.to_string_lossy().into_owned(),
        _ => return just_start_or_restart(compute, instance_id, restart).await,
    };
    if paths_differ(&active, &current_bind) {
        compute
            .stop(instance_id)
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        compute
            .remove_instance(instance_id)
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        let mut definition =
            gfs_domain::usecases::repository::instance_definition::rebuilt_instance_definition(
                provider
                    .require_container()
                    .map_err(|e| to_error_data(e.to_string()))?,
                &config,
                &gfs_domain::model::config::RepoCredentials::load(repo_path),
            );
        data_dir::prepare_for_database_provider(provider.name(), std::path::Path::new(&active))
            .map_err(|e| to_error_data(format!("failed to prepare data dir '{active}': {e}")))?;
        definition.host_data_dir = Some(std::path::PathBuf::from(&active));
        #[cfg(unix)]
        {
            match current_user::current_user_uid_gid() {
                Some(uid_gid) => definition.user = Some(uid_gid),
                None => tracing::warn!(
                    "could not determine host uid:gid; container will run as its default user — \
                     workspace files may be unreadable by the host user during snapshot"
                ),
            }
        }
        let new_id = compute
            .provision(&definition)
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        let status = compute
            .start(&new_id, Default::default())
            .await
            .map_err(|e| to_error_data(e.to_string()))?;
        let runtime = compute
            .describe_runtime()
            .await
            .unwrap_or(RuntimeDescriptor {
                provider: "docker".to_string(),
                version: "24".to_string(),
            });
        repo_layout::update_runtime_config(
            repo_path,
            RuntimeConfig {
                runtime_provider: runtime.provider,
                runtime_version: runtime.version,
                container_name: new_id.0.clone(),
            },
        )
        .map_err(|e| to_error_data(e.to_string()))?;
        return Ok((new_id, status));
    }
    just_start_or_restart(compute, instance_id, restart).await
}

async fn rebuild_on_recorded_port(
    compute: &Arc<dyn Compute>,
    instance_id: &InstanceId,
    repo_path: &Path,
) -> Result<Option<InstanceId>, McpError> {
    let is_recorded_instance = GfsConfig::load(repo_path)
        .ok()
        .and_then(|config| config.runtime)
        .is_some_and(|runtime| runtime.container_name == instance_id.0);
    if !is_recorded_instance {
        return Ok(None);
    }
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref()).map_err(|e| to_error_data(e.to_string()))?;
    CheckoutRepoUseCase::new(Arc::new(GfsRepository::new()), compute.clone(), registry)
        .rebuild_on_recorded_port(repo_path)
        .await
        .map_err(|e| to_error_data(e.to_string()))
}

async fn just_start_or_restart(
    compute: &Arc<dyn Compute>,
    instance_id: &InstanceId,
    restart: bool,
) -> Result<(InstanceId, InstanceStatus), McpError> {
    let status = if restart {
        compute
            .restart(instance_id)
            .await
            .map_err(|e| to_error_data(e.to_string()))?
    } else {
        compute
            .start(instance_id, Default::default())
            .await
            .map_err(|e| to_error_data(e.to_string()))?
    };
    Ok((instance_id.clone(), status))
}

fn paths_differ(a: &str, b: &str) -> bool {
    let a = std::path::Path::new(a);
    let b = std::path::Path::new(b);
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a != b,
        _ => a != b,
    }
}

async fn do_export(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);

    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if format.is_empty() {
        return Err(to_error_data(
            "missing required argument: format (e.g. sql, custom)",
        ));
    }

    // Left unset, this defaults to the repository being exported — not to
    // `default_repo_path()`, which reads GFS_REPO_PATH or the server's own
    // working directory. Those are the same only when the client never passes
    // `path`; when it does, defaulting to the process's cwd made every export
    // fail with "output directory must be within repository", naming a
    // directory the caller never mentioned.
    let output_dir = args
        .get("output_dir")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let compute = runtime_compute_for_repo(&repo_path).await?;
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;

    let use_case = ExportRepoUseCase::new(compute, registry);
    let output = use_case
        .run(&repo_path, output_dir, format)
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    json_ok(json!({
        "file_path": output.file_path.display().to_string(),
        "format": output.format,
        "stdout": output.stdout,
    }))
}

async fn do_import(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);

    let file_str = args
        .get("file")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| to_error_data("file is required"))?;

    let input_file = PathBuf::from(file_str);
    let format = args
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let compute = runtime_compute_for_repo(&repo_path).await?;
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;

    let use_case = ImportRepoUseCase::new(compute, registry);
    let output = use_case
        .run(&repo_path, input_file, &format)
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    json_ok(json!({
        "imported_from": output.imported_from.display().to_string(),
        "format": output.format,
        "stdout": output.stdout,
    }))
}

/// Parse the `object` arg into a [`GrantableObject`] (internally-tagged JSON,
/// e.g. `{"type":"table","schema":"public","name":"t"}`).
fn parse_grant_object(
    args: &serde_json::Value,
) -> Result<gfs_domain::model::db_user::GrantableObject, McpError> {
    match args.get("object") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            to_error_data(format!(
                "invalid 'object' (expected {{type, schema?, name?}}): {e}"
            ))
        }),
        None => Err(to_error_data(
            "action requires 'object', e.g. {\"type\":\"table\",\"schema\":\"public\",\"name\":\"t\"}"
                .to_string(),
        )),
    }
}

/// Parse the `privileges` arg (JSON array or comma-separated string), case-insensitive.
fn parse_grant_privileges(
    args: &serde_json::Value,
) -> Result<Vec<gfs_domain::model::db_user::Privilege>, McpError> {
    use gfs_domain::model::db_user::Privilege;
    let raw: Vec<String> = match args.get("privileges") {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(String::from))
            .collect(),
        Some(serde_json::Value::String(s)) => s
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    if raw.is_empty() {
        return Err(to_error_data(
            "action requires 'privileges' (array or comma-separated string)".to_string(),
        ));
    }
    raw.iter()
        .map(|p| {
            Privilege::parse(&p.to_lowercase())
                .ok_or_else(|| to_error_data(format!("unknown privilege '{p}'")))
        })
        .collect()
}

async fn do_user(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    use gfs_domain::model::db_user::{GrantSpec, RevokeSpec, RolePreset, RoleSpec};
    use gfs_domain::usecases::repository::manage_users_usecase::ManageUsersUseCase;

    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);
    let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let username = args
        .get("username")
        .and_then(|v| v.as_str())
        .map(String::from);
    let password = args
        .get("password")
        .and_then(|v| v.as_str())
        .map(String::from);

    GfsConfig::load(&repo_path).map_err(|e| to_error_data(format!("not a GFS repository: {e}")))?;

    let compute = runtime_compute_for_repo(&repo_path).await?;
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;
    let use_case = ManageUsersUseCase::new(compute, registry);

    let gen_password = || uuid::Uuid::new_v4().simple().to_string();
    let require_username = || {
        username
            .clone()
            .ok_or_else(|| to_error_data(format!("action '{action}' requires 'username'")))
    };

    match action {
        "create" => {
            let username = require_username()?;
            let preset = match args.get("preset").and_then(|v| v.as_str()) {
                Some(p) => Some(
                    RolePreset::parse(p)
                        .ok_or_else(|| to_error_data(format!("unknown preset '{p}'")))?,
                ),
                None => None,
            };
            let password = password.unwrap_or_else(gen_password);
            // Scope a preset's default privileges to the deploy owner (the role that
            // creates the customer's future tables), not the connecting admin, so a
            // preset user isn't blind to owner's later tables.
            let default_privileges_owner = if preset.is_some() {
                use_case.detect_deploy_owner(&repo_path).await
            } else {
                None
            };
            use_case
                .create_role(
                    &repo_path,
                    &RoleSpec {
                        username: username.clone(),
                        password: password.clone(),
                        preset,
                        default_privileges_owner,
                    },
                )
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                json!({ "username": username, "password": password }).to_string(),
            )]))
        }
        "list" => {
            let roles = use_case
                .list_roles(&repo_path)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                serde_json::to_string(&roles).unwrap_or_default(),
            )]))
        }
        "drop" => {
            let username = require_username()?;
            use_case
                .drop_role(&repo_path, &username)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                json!({ "username": username, "dropped": true }).to_string(),
            )]))
        }
        "set_password" => {
            let username = require_username()?;
            let password = password.unwrap_or_else(gen_password);
            use_case
                .set_password(&repo_path, &username, &password)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                json!({ "username": username, "password": password }).to_string(),
            )]))
        }
        "apply_preset" => {
            let username = require_username()?;
            let preset = args
                .get("preset")
                .and_then(|v| v.as_str())
                .ok_or_else(|| to_error_data("action 'apply_preset' requires 'preset'"))?;
            let preset = RolePreset::parse(preset)
                .ok_or_else(|| to_error_data(format!("unknown preset '{preset}'")))?;
            // Scope defaults to the deploy owner's future objects (same as create).
            let owner = use_case.detect_deploy_owner(&repo_path).await;
            use_case
                .apply_preset(&repo_path, &username, preset, owner.as_deref())
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                json!({ "username": username, "preset_applied": true }).to_string(),
            )]))
        }
        "grant" => {
            let username = require_username()?;
            let object = parse_grant_object(args)?;
            let privileges = parse_grant_privileges(args)?;
            let with_grant_option = args
                .get("with_grant_option")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let apply_to_future = args
                .get("apply_to_future")
                .and_then(|v| v.as_str())
                .map(String::from);
            use_case
                .grant(
                    &repo_path,
                    &GrantSpec {
                        role: username.clone(),
                        object,
                        privileges,
                        with_grant_option,
                        apply_to_future,
                    },
                )
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                json!({ "username": username, "granted": true }).to_string(),
            )]))
        }
        "revoke" => {
            let username = require_username()?;
            let object = parse_grant_object(args)?;
            let privileges = parse_grant_privileges(args)?;
            let cascade = args
                .get("cascade")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            use_case
                .revoke(
                    &repo_path,
                    &RevokeSpec {
                        role: username.clone(),
                        object,
                        privileges,
                        cascade,
                    },
                )
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                json!({ "username": username, "revoked": true }).to_string(),
            )]))
        }
        "list_privs" => {
            let username = require_username()?;
            let privileges = use_case
                .list_privileges(&repo_path, &username)
                .await
                .map_err(|e| to_error_data(e.to_string()))?;
            Ok(CallToolResult::success(vec![Content::text(
                serde_json::to_string(&privileges).unwrap_or_default(),
            )]))
        }
        other => Err(to_error_data(format!(
            "unknown user action '{other}' \
             (create|list|drop|set_password|grant|revoke|list_privs)"
        ))),
    }
}

async fn do_query(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);
    let query = args.get("query").and_then(|v| v.as_str()).map(String::from);
    let database = args
        .get("database")
        .and_then(|v| v.as_str())
        .map(String::from);

    // Load config to get provider name and container name
    let config = GfsConfig::load(&repo_path)
        .map_err(|e| to_error_data(format!("not a GFS repository: {e}")))?;

    let environment = config.environment.as_ref().ok_or_else(|| {
        to_error_data("no database configured (run init with --database-provider)")
    })?;

    let provider_name = &environment.database_provider;

    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;

    // Get the provider
    let provider = registry
        .get(provider_name)
        .ok_or_else(|| to_error_data(format!("unknown database provider: {}", provider_name)))?;

    // An embedded provider opens a file: there is no container to look up, no
    // connection info to fetch, and no runtime to require. Resolving the runtime
    // first is what made this tool report "no runtime configured" for a
    // perfectly working SQLite repository. Mirrors cmd_query.rs.
    if provider.local_engine().is_some() {
        // The file *is* the database, so there is nothing for `database` to
        // select. Say so rather than accepting the argument and ignoring it.
        if database.is_some() {
            return Err(to_error_data(format!(
                "'database' does not apply to the '{provider_name}' provider: an embedded \
                 database is a single file, and query always uses the one in the active \
                 workspace"
            )));
        }
        let params = repo_layout::local_connection_params(&repo_path)
            .map_err(|e| to_error_data(format!("failed to resolve the active workspace: {e}")))?;
        return run_query_client(&*provider, provider_name, &params, None, query.as_deref());
    }

    let runtime = config
        .runtime
        .as_ref()
        .ok_or_else(|| to_error_data("no runtime configured"))?;

    let container_name = &runtime.container_name;

    // Set up compute
    let compute = runtime_compute_for_repo(&repo_path).await?;

    let container = provider
        .require_container()
        .map_err(|e| to_error_data(e.to_string()))?;

    // A client on this host would run psql's \! or a mongosh script here, as this server's user.
    if let Some(sql) = query.as_deref() {
        return match ExecuteQueryUseCase::new(compute, registry.clone())
            .run(&repo_path, sql, database.as_deref())
            .await
        {
            Ok(out) => json_ok(json!({
                "success": true,
                "stdout": out.stdout,
                "stderr": out.stderr,
                "exit_code": 0,
            })),
            Err(ExecuteQueryError::QueryFailed { exit_code, message }) => json_err(
                &format!("Query failed with exit code {exit_code}: {message}"),
                Some("QUERY_FAILED"),
            ),
            Err(e @ ExecuteQueryError::Compute(_)) => Err(to_error_data(format!(
                "failed to execute query (is the database running?): {e}"
            ))),
            Err(e) => Err(to_error_data(e.to_string())),
        };
    }

    // Get connection info from the running container
    let instance_id = InstanceId(container_name.clone());
    let default_port = container.default_port();

    let conn_info = compute
        .get_connection_info(&instance_id, default_port)
        .await
        .map_err(|e| {
            to_error_data(format!(
                "failed to get connection info (is the database running?): {e}"
            ))
        })?;

    // Override database name if provided
    let mut env = conn_info.env.clone();
    if let Some(db_name) = database.clone() {
        // Determine the database environment variable based on provider
        let db_env_var = match provider_name.as_str() {
            "postgres" => "POSTGRES_DB",
            "mysql" => "MYSQL_DATABASE",
            "clickhouse" => "CLICKHOUSE_DB",
            "mongodb" => "MONGO_INITDB_DATABASE",
            _ => "DATABASE", // fallback for future providers
        };

        // Remove existing database env var and add the override
        env.retain(|(k, _)| k != db_env_var);
        env.push((db_env_var.to_string(), db_name));
    }

    let params = ConnectionParams {
        host: conn_info.host.clone(),
        port: conn_info.port,
        env,
    };

    run_query_client(
        &*provider,
        provider_name,
        &params,
        Some((conn_info.host.as_str(), conn_info.port)),
        query.as_deref(),
    )
}

/// Run `query` on an embedded database with its own client, confined to that
/// database, and capture the result, or describe the connection when there is
/// no query.
///
/// `endpoint` is the host and port for a provider that has one. An embedded
/// provider does not: its `ConnectionParams` carry a data directory rather than
/// an address, so reporting `""`/`0` would be worse than reporting nothing.
fn run_query_client(
    provider: &dyn gfs_domain::ports::database_provider::DatabaseProvider,
    provider_name: &str,
    params: &ConnectionParams,
    endpoint: Option<(&str, u16)>,
    query: Option<&str>,
) -> Result<CallToolResult, McpError> {
    // If no query provided, return connection info for the client
    let Some(query) = query else {
        let connection_string = provider
            .connection_string(params)
            .map_err(|e| to_error_data(format!("failed to build connection string: {e}")))?;
        let mut info = json!({
            "provider": provider_name,
            "connection_string": connection_string,
        });
        if let Some((host, port)) = endpoint {
            info["host"] = json!(host);
            info["port"] = json!(port);
        }
        return json_ok(json!({
            "connection_info": info,
            "note": "No query provided. Use the connection info above to connect, or provide a query parameter to execute SQL."
        }));
    };

    // Build the query command
    let mut cmd = provider
        .confined_query_client_command(params, query)
        .map_err(|e| to_error_data(format!("failed to build query command: {e}")))?;

    // Execute the command with the SQL on its stdin and capture its output:
    // this server's own stdout carries the MCP protocol.
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = run_with_stdin(&mut cmd, query).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            let client_name = cmd.get_program().to_string_lossy();
            to_error_data(format!(
                "database client '{}' not found on the MCP server host. \
                 Install it to use query via MCP.",
                client_name
            ))
        } else {
            to_error_data(format!("failed to execute query: {e}"))
        }
    })?;

    // Return results
    if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        json_ok(json!({
            "success": true,
            "stdout": stdout,
            "stderr": stderr,
            "exit_code": output.status.code().unwrap_or(0),
        }))
    } else {
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        json_err(
            &format!(
                "Query failed with exit code {}: {}",
                output.status.code().unwrap_or(-1),
                if !stderr.is_empty() { &stderr } else { &stdout }
            ),
            Some("QUERY_FAILED"),
        )
    }
}

async fn do_extract_schema(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);

    let compute = runtime_compute_for_repo(&repo_path).await?;
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    containers::register_all(registry.as_ref())
        .map_err(|e| to_error_data(format!("register providers: {e}")))?;

    let use_case = ExtractSchemaUseCase::new(compute, registry);
    let result = use_case
        .run(&repo_path)
        .await
        .map_err(|e| to_error_data(e.to_string()))?;

    // Return the schema metadata as JSON
    json_ok(serde_json::to_value(&result.metadata).unwrap_or_else(|e| {
        json!({
            "error": format!("failed to serialize schema metadata: {e}"),
        })
    }))
}

async fn do_show_schema(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);

    let commit = args
        .get("commit")
        .and_then(|v| v.as_str())
        .ok_or_else(|| to_error_data("commit parameter is required"))?;

    let metadata_only = args
        .get("metadata_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let ddl_only = args
        .get("ddl_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Resolve commit hash
    let commit_hash = repo_layout::rev_parse(&repo_path, commit)
        .map_err(|e| to_error_data(format!("failed to resolve commit '{}': {}", commit, e)))?;

    // Load commit
    let commit_obj = repo_layout::get_commit_from_hash(&repo_path, &commit_hash)
        .map_err(|e| to_error_data(format!("failed to load commit {}: {}", commit_hash, e)))?;

    // Get schema hash
    let schema_hash = commit_obj.schema_hash.ok_or_else(|| {
        to_error_data(format!(
            "commit {} has no schema (schema versioning was not enabled)",
            commit_hash
        ))
    })?;

    // Load schema object
    let (metadata, ddl) =
        repo_layout::get_schema_by_hash(&repo_path, &schema_hash).map_err(|e| {
            to_error_data(format!(
                "failed to load schema object {}: {}",
                schema_hash, e
            ))
        })?;

    // Return based on flags
    if ddl_only {
        json_ok(json!({
            "schema_hash": schema_hash,
            "ddl": ddl,
        }))
    } else if metadata_only {
        json_ok(json!({
            "schema_hash": schema_hash,
            "metadata": metadata,
        }))
    } else {
        json_ok(json!({
            "schema_hash": schema_hash,
            "driver": metadata.driver,
            "version": metadata.version,
            "metadata": metadata,
            "ddl": ddl,
        }))
    }
}

async fn do_diff_schema(args: &serde_json::Value) -> Result<CallToolResult, McpError> {
    let args = if args.is_object() { args } else { &json!({}) };
    let repo_path = repo_path_from_value(args);

    let commit1 = args
        .get("commit1")
        .and_then(|v| v.as_str())
        .ok_or_else(|| to_error_data("commit1 parameter is required"))?;

    let commit2 = args
        .get("commit2")
        .and_then(|v| v.as_str())
        .ok_or_else(|| to_error_data("commit2 parameter is required"))?;

    // Resolve commit hashes
    let hash1 = repo_layout::rev_parse(&repo_path, commit1)
        .map_err(|e| to_error_data(format!("failed to resolve commit '{}': {}", commit1, e)))?;
    let hash2 = repo_layout::rev_parse(&repo_path, commit2)
        .map_err(|e| to_error_data(format!("failed to resolve commit '{}': {}", commit2, e)))?;

    // Load commits
    let commit1_obj = repo_layout::get_commit_from_hash(&repo_path, &hash1)
        .map_err(|e| to_error_data(format!("failed to load commit {}: {}", hash1, e)))?;
    let commit2_obj = repo_layout::get_commit_from_hash(&repo_path, &hash2)
        .map_err(|e| to_error_data(format!("failed to load commit {}: {}", hash2, e)))?;

    // Get schema hashes
    let schema_hash1 = commit1_obj
        .schema_hash
        .ok_or_else(|| to_error_data(format!("commit {} has no schema", hash1)))?;
    let schema_hash2 = commit2_obj
        .schema_hash
        .ok_or_else(|| to_error_data(format!("commit {} has no schema", hash2)))?;

    // Load schema objects
    let (metadata1, _ddl1) =
        repo_layout::get_schema_by_hash(&repo_path, &schema_hash1).map_err(|e| {
            to_error_data(format!(
                "failed to load schema object {}: {}",
                schema_hash1, e
            ))
        })?;
    let (metadata2, _ddl2) =
        repo_layout::get_schema_by_hash(&repo_path, &schema_hash2).map_err(|e| {
            to_error_data(format!(
                "failed to load schema object {}: {}",
                schema_hash2, e
            ))
        })?;

    // Compute rich schema diff using domain logic
    let diff = compute_schema_diff(&metadata1, &metadata2, &hash1, &hash2);

    // Format as JSON using JsonFormatter
    let json_string = JsonFormatter::format(&diff)
        .map_err(|e| to_error_data(format!("failed to serialize JSON output: {}", e)))?;

    // Parse back to serde_json::Value for MCP response
    let json_value: serde_json::Value = serde_json::from_str(&json_string)
        .map_err(|e| to_error_data(format!("failed to parse JSON output: {}", e)))?;

    json_ok(json_value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_config_decides_the_runtime_of_its_instance() {
        let with_runtime = |provider: &str, container: &str| {
            let dir = tempfile::tempdir().expect("tempdir");
            std::fs::create_dir_all(dir.path().join(".gfs")).expect("mkdir .gfs");
            GfsConfig {
                mount_point: None,
                version: String::new(),
                description: String::new(),
                user: None,
                environment: None,
                runtime: Some(RuntimeConfig {
                    runtime_provider: provider.into(),
                    runtime_version: "latest".into(),
                    container_name: container.into(),
                }),
                storage: None,
                compute: None,
                deleted_branch_retention_days: None,
            }
            .save(dir.path())
            .expect("save .gfs config");
            recorded_runtime_is_kubernetes(dir.path())
        };

        for spelling in ["kubernetes", "K8s", "k3s"] {
            assert_eq!(with_runtime(spelling, "gfs-pg-1"), Some(true), "{spelling}");
        }
        assert_eq!(with_runtime("docker", "gfs-pg-1"), Some(false));
        assert_eq!(
            with_runtime("kubernetes", "  "),
            None,
            "no instance recorded"
        );
        let empty = tempfile::tempdir().expect("tempdir");
        assert_eq!(recorded_runtime_is_kubernetes(empty.path()), None);
    }

    #[test]
    fn no_server_provider_runs_a_query_through_a_client_on_this_host() {
        let registry = InMemoryDatabaseProviderRegistry::new();
        containers::register_all(&registry).expect("register providers");
        let params = ConnectionParams {
            host: "127.0.0.1".into(),
            port: 1,
            env: vec![],
        };
        for name in registry.list() {
            let provider = registry.get(&name).expect("provider");
            let query = "GET /_cat/indices";
            let Some(container) = provider.container() else {
                continue;
            };
            assert!(
                run_query_client(
                    &*provider,
                    &name,
                    &params,
                    Some(("127.0.0.1", 1)),
                    Some(query)
                )
                .is_err(),
                "{name} reached a host client"
            );
            container
                .query_in_instance_stdin_command(query, None)
                .unwrap_or_else(|e| panic!("{name} cannot run a query in its instance: {e}"));
        }
    }

    #[test]
    fn handler_get_info_returns_expected_server_name() {
        let handler = GfsMcpHandler::new();
        let info = handler.get_info();
        assert_eq!(info.server_info.name, "gfs-mcp");
        assert!(info.capabilities.tools.is_some());
    }

    #[test]
    fn handler_get_info_instructions_mention_list_providers() {
        let handler = GfsMcpHandler::new();
        let info = handler.get_info();
        let instructions = info.instructions.as_deref().unwrap_or("");
        assert!(
            instructions.contains("list_providers"),
            "instructions should mention list_providers"
        );
    }

    // EMPIRICAL (Docker-gated): the MCP `user` tool's grant/revoke actions change
    // real privileges. Drives the actual `do_user` handler (JSON args → parse →
    // ManageUsersUseCase → real DockerCompute) against a live Postgres 17, and
    // verifies with `has_table_privilege`. Skips (does not fail) without Docker.
    // Run: GFS_DOCKER_IT=1 cargo test -p gfs-mcp user_tool_grant_revoke -- --nocapture
    fn mcp_docker_ok() -> bool {
        std::env::var("GFS_DOCKER_IT").ok().as_deref() == Some("1")
            && std::process::Command::new("docker")
                .arg("info")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
    }

    #[tokio::test]
    async fn user_tool_grant_revoke_changes_real_privileges() {
        use gfs_domain::model::config::{EnvironmentConfig, RuntimeConfig};
        if !mcp_docker_ok() {
            eprintln!(
                "SKIP user_tool_grant_revoke_changes_real_privileges: set GFS_DOCKER_IT=1 + docker"
            );
            return;
        }
        let cn = format!("gfs-mcp-it-user-{}", std::process::id());
        let docker = |args: &[&str]| {
            std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker")
        };
        let psql = |sql: &str| {
            let o = std::process::Command::new("docker")
                .args(["exec", &cn, "psql", "-U", "postgres", "-tAc", sql])
                .output()
                .expect("psql");
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };

        let _ = docker(&["rm", "-f", &cn]);
        assert!(
            docker(&[
                "run",
                "-d",
                "--rm",
                "--name",
                &cn,
                "-e",
                "POSTGRES_PASSWORD=postgres",
                "postgres:17",
            ])
            .status
            .success(),
            "docker run postgres:17 failed"
        );
        let mut ready = false;
        for _ in 0..30 {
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
        let _ = psql("CREATE ROLE app_ro; CREATE TABLE public.t(id int)");

        // A .gfs repo pointing at the container (no tempfile dep — manual temp dir).
        let repo = std::env::temp_dir().join(format!("gfs-mcp-it-{}", std::process::id()));
        std::fs::create_dir_all(repo.join(".gfs")).expect("mkdir .gfs");
        GfsConfig {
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
                runtime_version: "latest".into(),
                container_name: cn.clone(),
            }),
            storage: None,
            compute: None,
            deleted_branch_retention_days: None,
        }
        .save(&repo)
        .expect("save .gfs config");
        let repo_str = repo.to_str().unwrap();

        // Drive the ACTUAL MCP handler.
        let grant = do_user(&serde_json::json!({
            "action": "grant", "username": "app_ro",
            "object": {"type": "table", "schema": "public", "name": "t"},
            "privileges": ["SELECT"], "path": repo_str,
        }))
        .await;
        let after_grant = psql("SELECT has_table_privilege('app_ro','public.t','SELECT')");
        let list = do_user(
            &serde_json::json!({"action":"list_privs","username":"app_ro","path": repo_str}),
        )
        .await;
        let revoke = do_user(&serde_json::json!({
            "action": "revoke", "username": "app_ro",
            "object": {"type": "table", "schema": "public", "name": "t"},
            "privileges": ["SELECT"], "path": repo_str,
        }))
        .await;
        let after_revoke = psql("SELECT has_table_privilege('app_ro','public.t','SELECT')");

        // Clean up before asserting so a failed assert never leaks resources.
        let _ = docker(&["rm", "-f", &cn]);
        let _ = std::fs::remove_dir_all(&repo);

        assert!(ready, "postgres never became ready");
        assert!(grant.is_ok(), "MCP grant errored: {:?}", grant.err());
        assert_eq!(after_grant, "t", "MCP user grant must set SELECT");
        assert!(list.is_ok(), "MCP list_privs errored: {:?}", list.err());
        assert!(revoke.is_ok(), "MCP revoke errored: {:?}", revoke.err());
        assert_eq!(after_revoke, "f", "MCP user revoke must remove SELECT");
    }
}
