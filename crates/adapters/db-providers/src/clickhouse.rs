//! ClickHouse provider: compute definition, connection string, and related behaviour.

use std::path::PathBuf;
use std::sync::Arc;

use gfs_domain::ports::compute::{ComputeDefinition, EnvVar, PortMapping};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DataFormat, DatabaseProvider, DatabaseProviderArg,
    DatabaseProviderRegistry, ExportSpec, ImportSpec, InInstanceExport, InInstanceImport,
    ProviderError, Result, RoleLogin, SIGTERM, SchemaExtractionSpec, StdinCommand,
    SupportedFeature,
};

const NAME: &str = "clickhouse";

/// Default ClickHouse image blessed by DevOps.
const DEFAULT_IMAGE: &str = "clickhouse:24.8.14.39";

/// A client run inside the database's own container, with that container's
/// credentials, as `query_in_instance_command` connects.
const IN_INSTANCE_CLIENT: &str = r#"clickhouse-client --host 127.0.0.1 --user "${CLICKHOUSE_USER:-default}" --password "${CLICKHOUSE_PASSWORD:-clickhouse}" --database "${CLICKHOUSE_DB:-default}""#;

/// Path inside the container where ClickHouse stores data.
const CONTAINER_DATA_DIR: &str = "/var/lib/clickhouse";

const ENV_DB: &str = "CLICKHOUSE_DB";
const ENV_USER: &str = "CLICKHOUSE_USER";
const ENV_PASSWORD: &str = "CLICKHOUSE_PASSWORD";
const ENV_ACCESS_MANAGEMENT: &str = "CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT";

const DEFAULT_DB: &str = "default";
const DEFAULT_USER: &str = "default";
const DEFAULT_PASSWORD: &str = "clickhouse";

const SERVER_LOG_ON_STDOUT: &str = "printf '<clickhouse><logger><console>1</console></logger></clickhouse>\\n' \
     > /etc/clickhouse-server/config.d/gfs-console-log.xml && exec /entrypoint.sh";

#[derive(Debug)]
pub struct ClickhouseProvider;

impl ClickhouseProvider {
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
                    name: ENV_DB.to_string(),
                    default: Some(DEFAULT_DB.to_string()),
                },
                EnvVar {
                    name: ENV_USER.to_string(),
                    default: Some(DEFAULT_USER.to_string()),
                },
                EnvVar {
                    name: ENV_PASSWORD.to_string(),
                    default: Some(DEFAULT_PASSWORD.to_string()),
                },
                EnvVar {
                    name: ENV_ACCESS_MANAGEMENT.to_string(),
                    default: Some("1".to_string()),
                },
            ],
            ports: vec![
                PortMapping {
                    compute_port: 9000,
                    host_port: None,
                },
                PortMapping {
                    compute_port: 8123,
                    host_port: None,
                },
            ],
            data_dir: PathBuf::from(CONTAINER_DATA_DIR),
            host_data_dir: None,
            user: None,
            logs_dir: None,
            conf_dir: None,
            args: vec![
                "sh".to_string(),
                "-c".to_string(),
                SERVER_LOG_ON_STDOUT.to_string(),
            ],
        }
    }

    fn user(params: &ConnectionParams) -> &str {
        params.get_env(ENV_USER).unwrap_or(DEFAULT_USER)
    }

    fn password(params: &ConnectionParams) -> &str {
        params.get_env(ENV_PASSWORD).unwrap_or(DEFAULT_PASSWORD)
    }

    fn database(params: &ConnectionParams) -> &str {
        params.get_env(ENV_DB).unwrap_or(DEFAULT_DB)
    }

    fn import_table_name(input_filename: &str) -> String {
        let mut stem = input_filename;
        if let Some(stripped) = stem.strip_suffix(".gz") {
            stem = stripped;
        }
        if let Some(stripped) = stem.strip_suffix(".csv") {
            stem = stripped;
        } else if let Some(stripped) = stem.strip_suffix(".sql") {
            stem = stripped;
        }

        let mut table = String::new();
        let mut previous_was_underscore = false;
        for ch in stem.chars() {
            let mapped = if ch.is_ascii_alphanumeric() || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '_'
            };

            if mapped == '_' {
                if !table.is_empty() && !previous_was_underscore {
                    table.push('_');
                }
                previous_was_underscore = true;
            } else {
                table.push(mapped);
                previous_was_underscore = false;
            }
        }

        let table = table.trim_matches('_');
        if table.is_empty() {
            return "import_data".to_string();
        }

        if table
            .as_bytes()
            .first()
            .is_some_and(|first| first.is_ascii_digit())
        {
            return format!("import_{table}");
        }

        table.to_string()
    }
}

impl Default for ClickhouseProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseProvider for ClickhouseProvider {
    fn name(&self) -> &str {
        NAME
    }

    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        Ok(format!(
            "clickhouse://{}:{}@{}:{}/{}",
            Self::user(params),
            Self::password(params),
            params.host,
            params.port,
            Self::database(params)
        ))
    }

    fn supported_versions(&self) -> Vec<String> {
        vec!["24.8.14.39".into()]
    }

    fn supported_features(&self) -> Vec<SupportedFeature> {
        vec![
            SupportedFeature {
                id: "schema".into(),
                description: "Schema extraction and schema-aware history.".into(),
            },
            SupportedFeature {
                id: "import".into(),
                description: "Import SQL, CSV, and CSV.GZ files into ClickHouse.".into(),
            },
        ]
    }

    fn supported_export_formats(&self) -> Vec<DataFormat> {
        vec![DataFormat {
            id: "schema".into(),
            description: "Schema-only DDL export from system catalogs.".into(),
            file_extension: ".sql".into(),
        }]
    }

    fn supported_import_formats(&self) -> Vec<DataFormat> {
        vec![
            DataFormat {
                id: "sql".into(),
                description: "Plain-text SQL file (loaded via clickhouse-client).".into(),
                file_extension: ".sql".into(),
            },
            DataFormat {
                id: "csv".into(),
                description: "CSV or CSV.GZ file with header row (loaded into a table derived from the filename).".into(),
                file_extension: ".csv".into(),
            },
        ]
    }

    fn query_client_command(
        &self,
        params: &ConnectionParams,
        _query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        // Without `--query`, clickhouse-client runs the script on its stdin and
        // stops at the first failing statement, so `query` needs no flag.
        let mut cmd = std::process::Command::new("clickhouse-client");
        cmd.env("CLICKHOUSE_PASSWORD", Self::password(params));
        cmd.arg("--host").arg(&params.host);
        cmd.arg("--port").arg(params.port.to_string());
        cmd.arg("--user").arg(Self::user(params));
        cmd.arg("--database").arg(Self::database(params));

        Ok(cmd)
    }

    fn schema_extraction_queries(&self) -> std::collections::HashMap<String, String> {
        let mut queries = std::collections::HashMap::new();

        queries.insert("version".to_string(), "SELECT version();".to_string());

        queries.insert(
            "schemas".to_string(),
            "SELECT
                toInt64(cityHash64(name) % 9223372036854775807) AS id,
                name,
                engine AS owner
            FROM system.databases
            WHERE name NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA')
            ORDER BY name"
                .to_string(),
        );

        queries.insert(
            "tables".to_string(),
            "SELECT
                toInt64(cityHash64(concat(database, '.', name)) % 9223372036854775807) AS id,
                database AS schema,
                name,
                CAST(false AS Bool) AS rls_enabled,
                CAST(false AS Bool) AS rls_forced,
                toInt64(ifNull(total_bytes, 0)) AS bytes,
                concat(toString(ifNull(total_bytes, 0)), ' bytes') AS size,
                toInt64(ifNull(total_rows, 0)) AS live_rows_estimate,
                0 AS dead_rows_estimate,
                nullIf(comment, '') AS comment,
                [] AS primary_keys,
                [] AS relationships
            FROM system.tables
            WHERE database NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA')
                AND is_temporary = 0
            ORDER BY database, name"
                .to_string(),
        );

        queries.insert(
            "columns".to_string(),
            "SELECT
                concat(database, '.', table, '.', name) AS id,
                toInt64(cityHash64(concat(database, '.', table)) % 9223372036854775807) AS table_id,
                database AS schema,
                table AS `table`,
                name,
                position AS ordinal_position,
                type AS data_type,
                type AS format,
                CAST(false AS Bool) AS is_identity,
                CAST(NULL AS Nullable(String)) AS identity_generation,
                CAST(default_kind != '' AS Bool) AS is_generated,
                CAST(startsWith(type, 'Nullable(') AS Bool) AS is_nullable,
                CAST(default_kind != 'ALIAS' AS Bool) AS is_updatable,
                CAST(false AS Bool) AS is_unique,
                CAST(NULL AS Nullable(String)) AS `check`,
                nullIf(default_expression, '') AS default_value,
                [] AS enums,
                nullIf(comment, '') AS comment
            FROM system.columns
            WHERE database NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA')
            ORDER BY database, table, position"
                .to_string(),
        );

        queries
    }

    fn container(&self) -> Option<&dyn ContainerProvider> {
        Some(self)
    }
}

impl ContainerProvider for ClickhouseProvider {
    fn definition(&self) -> ComputeDefinition {
        Self::definition_impl()
    }

    fn default_port(&self) -> u16 {
        9000
    }

    fn default_args(&self) -> Vec<DatabaseProviderArg> {
        vec![]
    }

    fn default_signal(&self) -> u32 {
        SIGTERM
    }

    fn prepare_for_snapshot(&self, _params: &ConnectionParams) -> Result<Vec<String>> {
        // No pre-snapshot commands, and the reason depends on the runtime: Docker pauses
        // the container around the snapshot, while Kubernetes does not and instead takes an
        // atomic VolumeSnapshot with the database still serving
        // (`db_live_during_snapshot`). Both give a restorable image without ClickHouse's
        // help, so there is nothing to run here. Measured in
        // `docs/findings/live-commit-per-engine.md`: a live commit under continuous inserts
        // restored to the exact row count sampled at the commit instant, with CHECK TABLE
        // clean. Soundness comes from snapshot atomicity, not from this hook.
        Ok(vec![])
    }

    fn data_dir_owner(&self) -> Option<&'static str> {
        Some("clickhouse:clickhouse")
    }

    fn container_startup_probes(&self) -> &'static [&'static str] {
        // Not 127.0.0.1: with CLICKHOUSE_DB set, the image's entrypoint first runs
        // a temporary server listening on loopback only, then stops it and starts
        // the real one. Loopback can answer before clients from outside can.
        &["clickhouse-client --host \"$(hostname)\" --query \"SELECT 1\" >/dev/null"]
    }

    fn export_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
    ) -> std::result::Result<ExportSpec, ProviderError> {
        if format != "schema" {
            return Err(ProviderError::UnsupportedFormat(format.to_string()));
        }

        let user = Self::user(params);
        let password = Self::password(params);
        let db = Self::database(params);

        let command = format!(
            r#"set -eu

clickhouse_query() {{
    format="$1"
    query="$2"
    tries=20
    while [ "$tries" -gt 0 ]; do
        if output="$(CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --format "$format" --query "$query" 2>&1)"; then
            printf '%s\n' "$output"
            return 0
        fi
        tries=$((tries - 1))
        if [ "$tries" -eq 0 ]; then
            printf '%s\n' "$output" >&2
            return 1
        fi
        sleep 1
    done
}}

out=/data/schema.sql
: > "$out"

clickhouse_query TSVRaw "SELECT name FROM system.databases WHERE name NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA') ORDER BY name" |
while IFS= read -r database_name; do
    printf 'CREATE DATABASE IF NOT EXISTS `%s`;\n\n' "$database_name" >> "$out"
done

clickhouse_query TSVRaw "SELECT create_table_query FROM system.tables WHERE database NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA') AND is_temporary = 0 ORDER BY database, name" |
while IFS= read -r ddl; do
    printf '%s;\n\n' "$ddl" >> "$out"
done"#,
            user = user,
            password = password,
            host = params.host,
            port = params.port,
            db = db,
        );

        Ok(ExportSpec {
            definition: ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: self.definition().image,
                env: vec![],
                ports: vec![],
                data_dir: PathBuf::from("/data"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
            },
            command,
            output_filename: "schema.sql".into(),
        })
    }

    fn import_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<ImportSpec, ProviderError> {
        let user = Self::user(params);
        let password = Self::password(params);
        let db = Self::database(params);

        let command = match format {
            "sql" => {
                if input_filename.ends_with(".gz") {
                    format!(
                        r#"set -eu

file="/data/{file}"

wait_for_clickhouse() {{
    tries=20
    while [ "$tries" -gt 0 ]; do
        if CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --query "SELECT 1" >/dev/null 2>&1; then
            return 0
        fi
        tries=$((tries - 1))
        if [ "$tries" -eq 0 ]; then
            printf '%s\n' "ClickHouse was not ready for import" >&2
            return 1
        fi
        sleep 1
    done
}}

wait_for_clickhouse
gzip -dc "$file" | CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --multiquery"#,
                        file = input_filename,
                        user = user,
                        password = password,
                        host = params.host,
                        port = params.port,
                        db = db,
                    )
                } else {
                    format!(
                        r#"set -eu

file="/data/{file}"

wait_for_clickhouse() {{
    tries=20
    while [ "$tries" -gt 0 ]; do
        if CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --query "SELECT 1" >/dev/null 2>&1; then
            return 0
        fi
        tries=$((tries - 1))
        if [ "$tries" -eq 0 ]; then
            printf '%s\n' "ClickHouse was not ready for import" >&2
            return 1
        fi
        sleep 1
    done
}}

wait_for_clickhouse
CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --multiquery < "$file""#,
                        file = input_filename,
                        user = user,
                        password = password,
                        host = params.host,
                        port = params.port,
                        db = db,
                    )
                }
            }
            "csv" => {
                let table = Self::import_table_name(input_filename);
                format!(
                    r#"set -eu

file="/data/{file}"
table="{table}"

wait_for_clickhouse() {{
    tries=20
    while [ "$tries" -gt 0 ]; do
        if CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --query "SELECT 1" >/dev/null 2>&1; then
            return 0
        fi
        tries=$((tries - 1))
        if [ "$tries" -eq 0 ]; then
            printf '%s\n' "ClickHouse was not ready for import" >&2
            return 1
        fi
        sleep 1
    done
}}

wait_for_clickhouse

desc_query="DESCRIBE TABLE file('$file', CSVWithNames)"
schema="$(clickhouse-local --query "$desc_query" | awk -F '\t' 'BEGIN {{ sep="" }} {{ printf "%s`%s` %s", sep, $1, $2; sep=", " }} END {{ print "" }}')"

if [ -z "$schema" ]; then
    printf '%s\n' "failed to infer ClickHouse schema from $file" >&2
    exit 1
fi

CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --query "CREATE TABLE IF NOT EXISTS \`$table\` ($schema) ENGINE = MergeTree ORDER BY tuple()"

if [ "${{file##*.}}" = "gz" ]; then
    gzip -dc "$file" | CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --query "INSERT INTO \`$table\` FORMAT CSVWithNames"
else
    CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --query "INSERT INTO \`$table\` FORMAT CSVWithNames" < "$file"
fi"#,
                    file = input_filename,
                    table = table,
                    user = user,
                    password = password,
                    host = params.host,
                    port = params.port,
                    db = db,
                )
            }
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };

        Ok(ImportSpec {
            definition: ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: self.definition().image,
                env: vec![],
                ports: vec![],
                data_dir: PathBuf::from("/data"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
            },
            command,
            input_filename: input_filename.to_string(),
            atomic: false,
        })
    }

    fn import_in_instance(
        &self,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
        let gz = input_filename.ends_with(".gz");
        let command = match format {
            "sql" if gz => format!("gzip -dc | {IN_INSTANCE_CLIENT} --multiquery"),
            "sql" => format!("{IN_INSTANCE_CLIENT} --multiquery"),
            // The schema is inferred from the file before the rows are read
            // from it, so the input is kept under its own name (which
            // carries the compression) while both run.
            "csv" => {
                let table = Self::import_table_name(input_filename);
                let name = gfs_domain::utils::shell::shell_single_quote(input_filename);
                let insert = if gz {
                    format!(
                        r#"gzip -dc "$file" | {IN_INSTANCE_CLIENT} --query "INSERT INTO \`{table}\` FORMAT CSVWithNames""#
                    )
                } else {
                    format!(
                        r#"{IN_INSTANCE_CLIENT} --query "INSERT INTO \`{table}\` FORMAT CSVWithNames" < "$file""#
                    )
                };
                format!(
                    r#"set -eu
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
file="$dir"/{name}
cat > "$file"
schema="$(clickhouse-local --query "DESCRIBE TABLE file('$file', CSVWithNames)" | awk -F '\t' 'BEGIN {{ sep="" }} {{ printf "%s`%s` %s", sep, $1, $2; sep=", " }} END {{ print "" }}')"
if [ -z "$schema" ]; then
    printf '%s\n' "failed to infer ClickHouse schema from {input_filename}" >&2
    exit 1
fi
{IN_INSTANCE_CLIENT} --query "CREATE TABLE IF NOT EXISTS \`{table}\` ($schema) ENGINE = MergeTree ORDER BY tuple()"
{insert}"#
                )
            }
            other => return Err(ProviderError::UnsupportedFormat(other.to_string())),
        };
        Ok(Some(InInstanceImport {
            command,
            atomic: false,
        }))
    }

    fn export_in_instance(
        &self,
        format: &str,
    ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
        if format != "schema" {
            return Err(ProviderError::UnsupportedFormat(format.to_string()));
        }
        // The sidecar's schema dump, written to standard output.
        let command = format!(
            r#"set -eu
{IN_INSTANCE_CLIENT} --format TSVRaw --query "SELECT name FROM system.databases WHERE name NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA') ORDER BY name" |
while IFS= read -r database_name; do
    printf 'CREATE DATABASE IF NOT EXISTS `%s`;\n\n' "$database_name"
done
{IN_INSTANCE_CLIENT} --format TSVRaw --query "SELECT create_table_query FROM system.tables WHERE database NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA') AND is_temporary = 0 ORDER BY database, name" |
while IFS= read -r ddl; do
    printf '%s;\n\n' "$ddl"
done"#
        );
        Ok(Some(InInstanceExport {
            command,
            output_filename: "schema.sql".to_string(),
        }))
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let (body, db) = query_body_and_database(sql, database)?;
        Ok(format!(
            r#"clickhouse-client --host 127.0.0.1 --user "${{CLICKHOUSE_USER:-default}}" --password "${{CLICKHOUSE_PASSWORD:-clickhouse}}" --database {db} --query "{body}""#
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
            Some(name) => gfs_domain::utils::shell::shell_single_quote(name),
            None => r#""${CLICKHOUSE_DB:-default}""#.to_string(),
        };
        Ok(StdinCommand {
            command: format!(
                r#"CLICKHOUSE_USER="${{CLICKHOUSE_USER:-default}}" CLICKHOUSE_PASSWORD="${{CLICKHOUSE_PASSWORD:-clickhouse}}" clickhouse-client --host 127.0.0.1 --database={db} --multiquery"#
            ),
            stdin: sql.to_string(),
        })
    }

    /// The administrative command with the user's own login in place of the
    /// configured `CLICKHOUSE_USER`'s, on stdin: the first line is the
    /// password, read into `CLICKHOUSE_PASSWORD` (which clickhouse-client
    /// takes as its password), and the client reads the SQL from the rest.
    /// Neither is ever an argument of the exec.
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
                r#"IFS= read -r CLICKHOUSE_PASSWORD && export CLICKHOUSE_PASSWORD && clickhouse-client --host 127.0.0.1 --user {username} --database {db}"#
            ),
            stdin,
        })
    }

    fn schema_extraction_spec(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        let user = Self::user(params);
        let password = Self::password(params);
        let db = Self::database(params);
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
            r#"set -eu

clickhouse_query() {{
    format="$1"
    query="$2"
    tries=20
    while [ "$tries" -gt 0 ]; do
        if output="$(CLICKHOUSE_USER="{user}" CLICKHOUSE_PASSWORD="{password}" clickhouse-client --host {host} --port {port} --database {db} --format "$format" --output_format_json_quote_64bit_integers=0 --query "$query" 2>&1)"; then
            printf '%s\n' "$output"
            return 0
        fi
        tries=$((tries - 1))
        if [ "$tries" -eq 0 ]; then
            printf '%s\n' "$output" >&2
            return 1
        fi
        sleep 1
    done
}}

json_rows_array() {{
    query="$1"
    rows="$(clickhouse_query JSONEachRow "$query")"
    if [ -z "$rows" ]; then
        printf '[]\n'
    else
        printf '['
        printf '%s\n' "$rows" | {{
            first=1
            while IFS= read -r line; do
                if [ "$first" -eq 0 ]; then
                    printf ','
                fi
                first=0
                printf '%s' "$line"
            done
        }}
        printf ']\n'
    fi
}}

echo "GFS_SCHEMA_VERSION"
clickhouse_query TSVRaw "SELECT version();"
echo "GFS_SCHEMA_SCHEMAS"
json_rows_array "$(cat <<'SCHEMAS_EOF'
{schemas_query}
SCHEMAS_EOF
)"
echo "GFS_SCHEMA_TABLES"
json_rows_array "$(cat <<'TABLES_EOF'
{tables_query}
TABLES_EOF
)"
echo "GFS_SCHEMA_COLUMNS"
json_rows_array "$(cat <<'COLUMNS_EOF'
{columns_query}
COLUMNS_EOF
)""#,
            user = user,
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
                env: vec![],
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

/// Registers the ClickHouse provider in `registry` under the name `"clickhouse"`.
pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(ClickhouseProvider::new()))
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
/// given, else the container's `CLICKHOUSE_DB`.
fn instance_database_argument(database: Option<&str>) -> String {
    match database.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => gfs_domain::utils::shell::shell_single_quote(name),
        None => r#""${CLICKHOUSE_DB:-default}""#.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: RoleLogin<'static> = RoleLogin {
        username: "owner",
        password: "s3cret",
    };

    #[test]
    fn standalone_query_runs_as_the_administrative_user() {
        let command = ClickhouseProvider::new()
            .query_in_instance_command("select 1", None)
            .expect("command");
        for mark in [
            r#"--user "${CLICKHOUSE_USER:-default}""#,
            r#"--password "${CLICKHOUSE_PASSWORD:-"#,
        ] {
            assert!(command.contains(mark), "missing {mark}: {command}");
        }
    }

    #[test]
    fn query_as_a_role_logs_in_with_that_roles_own_login_read_from_stdin() {
        let command = ClickhouseProvider::new()
            .query_in_instance_stdin_command_as("select 1", None, &OWNER)
            .expect("command");
        assert!(
            command.command.starts_with(
                "IFS= read -r CLICKHOUSE_PASSWORD && export CLICKHOUSE_PASSWORD && clickhouse-client --host 127.0.0.1 --user 'owner' "
            ),
            "{command:?}"
        );
        assert_eq!(command.stdin, "s3cret\nselect 1");
        for leaked in ["s3cret", "select 1", "--password"] {
            assert!(
                !command.command.contains(leaked),
                "{leaked} is in the exec arguments: {command:?}"
            );
        }
        assert!(
            !command.command.contains("CLICKHOUSE_USER"),
            "never the admin: {command:?}"
        );
    }

    #[test]
    fn query_as_a_role_quotes_the_login_and_targets_the_given_database() {
        let login = RoleLogin {
            username: "o'wner",
            password: "pa'ss",
        };
        let command = ClickhouseProvider::new()
            .query_in_instance_stdin_command_as("select 1", Some("app"), &login)
            .expect("command");
        assert!(
            command.command.contains(r#"--user 'o'\''wner'"#),
            "{command:?}"
        );
        assert!(command.command.ends_with("--database 'app'"), "{command:?}");
        assert_eq!(command.stdin, "pa'ss\nselect 1");
    }

    #[test]
    fn query_as_a_role_refuses_an_empty_role() {
        let login = RoleLogin {
            username: " ",
            password: "x",
        };
        let error = ClickhouseProvider::new()
            .query_in_instance_stdin_command_as("select 1", None, &login)
            .expect_err("an empty role is refused");
        assert!(matches!(error, ProviderError::InvalidParams(_)), "{error}");
    }

    #[test]
    fn a_query_is_passed_on_stdin_never_in_the_command() {
        let provider = ClickhouseProvider::new();
        let sql = "SELECT 'secret-value' AS probe;";
        let command = provider
            .query_in_instance_stdin_command(sql, Some("events"))
            .expect("stdin command");
        assert_eq!(command.stdin, sql);
        assert!(command.command.contains("--database='events' --multiquery"));
        assert!(!command.command.contains("secret-value"));
    }

    #[test]
    fn a_query_without_database_reads_the_default_database() {
        let provider = ClickhouseProvider::new();
        let command = provider
            .query_in_instance_stdin_command("SELECT 1", None)
            .expect("stdin command");
        assert!(command.command.contains(r#""${CLICKHOUSE_DB:-default}""#));
    }

    #[test]
    fn an_empty_query_is_refused() {
        let provider = ClickhouseProvider::new();
        assert!(
            provider
                .query_in_instance_stdin_command("  ", None)
                .is_err()
        );
    }

    #[test]
    fn a_database_name_starting_with_a_dash_stays_the_database_value() {
        let provider = ClickhouseProvider::new();
        let command = provider
            .query_in_instance_stdin_command("SELECT 1", Some("--host=elsewhere"))
            .expect("stdin command");
        assert!(
            command
                .command
                .contains("--database='--host=elsewhere' --multiquery")
        );
    }

    #[test]
    fn a_query_passes_the_credentials_in_the_environment_not_as_arguments() {
        let provider = ClickhouseProvider::new();
        let command = provider
            .query_in_instance_stdin_command("SELECT 1", None)
            .expect("stdin command");
        assert!(!command.command.contains("--password"));
        assert!(!command.command.contains("--user"));
        assert!(command.command.contains(
            r#"CLICKHOUSE_PASSWORD="${CLICKHOUSE_PASSWORD:-clickhouse}" clickhouse-client"#
        ));
    }

    #[test]
    fn the_server_also_logs_to_stdout_so_pod_logs_carry_its_log() {
        let args = ClickhouseProvider::definition_impl().args;

        assert_eq!(&args[..2], ["sh", "-c"]);
        assert!(args[2].contains("<logger><console>1</console></logger>"));
        assert!(args[2].contains("/etc/clickhouse-server/config.d/"));
        assert!(args[2].ends_with("exec /entrypoint.sh"));
    }

    #[test]
    fn connection_string_uses_defaults() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "localhost".to_string(),
            port: 9000,
            env: vec![],
        };
        let s = provider.connection_string(&params).unwrap();
        assert_eq!(s, "clickhouse://default:clickhouse@localhost:9000/default");
    }

    #[test]
    fn connection_string_uses_env_overrides() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db.example.com".to_string(),
            port: 19000,
            env: vec![
                (ENV_USER.to_string(), "analytics".to_string()),
                (ENV_PASSWORD.to_string(), "secret".to_string()),
                (ENV_DB.to_string(), "warehouse".to_string()),
            ],
        };
        let s = provider.connection_string(&params).unwrap();
        assert_eq!(
            s,
            "clickhouse://analytics:secret@db.example.com:19000/warehouse"
        );
    }

    #[test]
    fn name_and_default_port() {
        let provider = ClickhouseProvider::new();
        assert_eq!(provider.name(), "clickhouse");
        assert_eq!(provider.default_port(), 9000);
    }

    #[test]
    fn supported_export_formats_includes_schema() {
        let provider = ClickhouseProvider::new();
        let formats = provider.supported_export_formats();
        assert_eq!(formats.len(), 1);
        assert_eq!(formats[0].id, "schema");
    }

    #[test]
    fn supported_import_formats_include_sql_and_csv() {
        let provider = ClickhouseProvider::new();
        let formats = provider.supported_import_formats();
        assert_eq!(formats.len(), 2);
        assert_eq!(formats[0].id, "sql");
        assert_eq!(formats[1].id, "csv");
    }

    /// Inside the database's container: SQL on stdin (decompressed when the
    /// file is), CSV kept under its own name for schema inference, and the
    /// schema dump on stdout.
    #[test]
    fn in_instance_commands_use_loopback_and_the_standard_streams() {
        let p = ClickhouseProvider::new();
        let plain = p.import_in_instance("sql", "seed.sql").unwrap().unwrap();
        assert!(
            plain
                .command
                .starts_with("clickhouse-client --host 127.0.0.1"),
            "{}",
            plain.command
        );
        assert!(plain.command.ends_with("--multiquery"));
        let gz = p.import_in_instance("sql", "seed.sql.gz").unwrap().unwrap();
        assert!(
            gz.command.starts_with("gzip -dc | clickhouse-client"),
            "{}",
            gz.command
        );
        let csv = p
            .import_in_instance("csv", "My Data.csv.gz")
            .unwrap()
            .unwrap();
        assert!(
            csv.command.contains(r#"file="$dir"/'My Data.csv.gz'"#),
            "{}",
            csv.command
        );
        assert!(csv.command.contains("cat > \"$file\""), "{}", csv.command);
        assert!(
            csv.command
                .contains(r"INSERT INTO \`my_data\` FORMAT CSVWithNames"),
            "{}",
            csv.command
        );
        assert!(
            csv.command.contains("gzip -dc \"$file\""),
            "{}",
            csv.command
        );
        let schema = p.export_in_instance("schema").unwrap().unwrap();
        assert!(!schema.command.contains("/data/"), "{}", schema.command);
        assert_eq!(schema.output_filename, "schema.sql");
        assert!(p.export_in_instance("sql").is_err());
    }

    #[test]
    fn import_table_name_sanitizes_filename() {
        assert_eq!(
            ClickhouseProvider::import_table_name("sample_stories.csv.gz"),
            "sample_stories"
        );
        assert_eq!(
            ClickhouseProvider::import_table_name("2026 stories.csv"),
            "import_2026_stories"
        );
        assert_eq!(
            ClickhouseProvider::import_table_name("---.csv"),
            "import_data"
        );
    }

    #[test]
    fn export_spec_schema_produces_schema_sql() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db".to_string(),
            port: 9000,
            env: vec![],
        };

        let spec = provider.export_spec(&params, "schema").unwrap();
        assert_eq!(spec.output_filename, "schema.sql");
        assert!(spec.command.contains("create_table_query"));
        assert!(spec.command.contains("system.tables"));
    }

    #[test]
    fn export_spec_unsupported_format_returns_error() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db".to_string(),
            port: 9000,
            env: vec![],
        };

        let err = provider.export_spec(&params, "sql").unwrap_err();
        assert!(matches!(err, ProviderError::UnsupportedFormat(_)));
    }

    #[test]
    fn import_spec_sql_reads_file_via_clickhouse_client() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db".to_string(),
            port: 9000,
            env: vec![],
        };

        let spec = provider.import_spec(&params, "sql", "seed.sql").unwrap();
        assert_eq!(spec.input_filename, "seed.sql");
        assert!(spec.command.contains("clickhouse-client"));
        assert!(spec.command.contains("wait_for_clickhouse"));
        assert!(spec.command.contains("file=\"/data/seed.sql\""));
        assert!(spec.command.contains("--multiquery < \"$file\""));
    }

    #[test]
    fn import_spec_csv_uses_schema_inference_and_filename_table() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db".to_string(),
            port: 9000,
            env: vec![],
        };

        let spec = provider
            .import_spec(&params, "csv", "sample_stories.csv.gz")
            .unwrap();
        assert_eq!(spec.input_filename, "sample_stories.csv.gz");
        assert!(spec.command.contains("clickhouse-local"));
        assert!(
            spec.command
                .contains("DESCRIBE TABLE file('$file', CSVWithNames)")
        );
        assert!(
            spec.command
                .contains(r"CREATE TABLE IF NOT EXISTS \`$table\`")
        );
        assert!(
            spec.command
                .contains(r"INSERT INTO \`$table\` FORMAT CSVWithNames")
        );
        assert!(spec.command.contains("table=\"sample_stories\""));
        assert!(spec.command.contains("gzip -dc \"$file\""));
    }

    #[test]
    fn import_spec_unsupported_format_returns_error() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db".to_string(),
            port: 9000,
            env: vec![],
        };

        let err = provider
            .import_spec(&params, "custom", "file.dump")
            .unwrap_err();
        assert!(matches!(err, ProviderError::UnsupportedFormat(_)));
    }

    #[test]
    fn query_client_command_keeps_the_password_and_sql_off_the_command_line() {
        let params = ConnectionParams {
            host: "127.0.0.1".to_string(),
            port: 9000,
            env: vec![
                (ENV_USER.to_string(), "analytics".to_string()),
                (ENV_PASSWORD.to_string(), "pw-on-argv".to_string()),
            ],
        };
        for query in [Some("SELECT 'sql-on-argv'"), None] {
            let cmd = ClickhouseProvider::new()
                .query_client_command(&params, query)
                .unwrap();
            let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
            assert_eq!(cmd.get_program(), "clickhouse-client");
            assert!(!args.iter().any(|a| a.contains("pw-on-argv")), "{args:?}");
            assert!(!args.iter().any(|a| a.contains("sql-on-argv")), "{args:?}");
            assert!(
                !args.iter().any(|a| a == "--query" || a == "--password"),
                "{args:?}"
            );
            assert_eq!(
                cmd.get_envs()
                    .find(|(k, _)| *k == "CLICKHOUSE_PASSWORD")
                    .and_then(|(_, v)| v)
                    .map(|v| v.to_string_lossy().into_owned()),
                Some("pw-on-argv".to_string())
            );
        }
    }

    #[test]
    fn schema_extraction_spec_returns_some_with_delimiters() {
        let provider = ClickhouseProvider::new();
        let params = ConnectionParams {
            host: "db".to_string(),
            port: 9000,
            env: vec![],
        };

        let spec = provider.schema_extraction_spec(&params).unwrap().unwrap();
        assert!(spec.command.contains("GFS_SCHEMA_VERSION"));
        assert!(spec.command.contains("GFS_SCHEMA_SCHEMAS"));
        assert!(spec.command.contains("GFS_SCHEMA_TABLES"));
        assert!(spec.command.contains("GFS_SCHEMA_COLUMNS"));
        assert!(spec.command.contains("JSONEachRow"));
    }
}
