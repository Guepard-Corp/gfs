use std::path::PathBuf;
use std::sync::Arc;

use gfs_domain::ports::compute::{
    ComputeDefinition, EnvVar, InstanceProfile, InstanceUser, PortMapping,
};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DataFormat, DatabaseProvider, DatabaseProviderArg,
    DatabaseProviderRegistry, ExportSpec, FailedImport, ImportSpec, InInstanceExport,
    InInstanceImport, ProviderError, Result, SIGTERM, SchemaExtractionSpec, StdinCommand,
    SupportedFeature,
};
use gfs_domain::utils::shell::shell_single_quote;

use crate::uri::percent_encode;

const NAME: &str = "elasticsearch";
const DEFAULT_IMAGE: &str = "docker.elastic.co/elasticsearch/elasticsearch:8.15.3";
const DEFAULT_PORT: u16 = 9200;
const CONTAINER_DATA_DIR: &str = "/usr/share/elasticsearch/data";

const ENV_PASSWORD: &str = "ELASTIC_PASSWORD";
const ENV_JAVA_OPTS: &str = "ES_JAVA_OPTS";
/// Heap when nothing is declared, kept as it always was.
const DEFAULT_HEAP_MB: u32 = 512;
/// Above ~32 GiB the JVM loses compressed object pointers.
const MAX_HEAP_MB: u32 = 31 * 1024;
/// What the node needs beside its heap at idle, measured under a no-swap
/// limit: heap plus 520-580 MiB, rounded up for load.
const OFF_HEAP_MB: u32 = 800;
const MIN_HEAP_MB: u32 = 256;
/// Below this no heap left the node enough to boot under a no-swap limit.
const MIN_MEMORY_MB: u32 = 1024;
const USER: &str = "elastic";
const NAME_PREFIX: &str = "gfs-elasticsearch";
const ELASTICSEARCH_UID: i64 = 1000;
const ROOT_GROUP: i64 = 0;

const BULK_FORMAT: &str = "ndjson";
/// Bytes per bulk request on import: half of Elasticsearch's default
/// http.max_content_length (100mb), which refuses a larger request whole.
const BULK_REQUEST_BYTES: usize = 50_000_000;
const DUMP_FILENAME: &str = "dump.ndjson.gz";

const STARTUP_PROBE_ATTEMPTS: u32 = 480;

const ALLOWED_METHODS: [&str; 4] = ["GET", "POST", "PUT", "DELETE"];

const BODY_DELIMITER: &str = "GFS_ELASTICSEARCH_BODY_EOF";
const IN_INSTANCE_BASE_URL: &str = "http://127.0.0.1:9200";

const CLUSTER_HEALTH_PROBE: &str = "curl -sf -m 30 -u \"elastic:$ELASTIC_PASSWORD\" \
     'http://127.0.0.1:9200/_cluster/health?wait_for_status=yellow&timeout=25s' >/dev/null";

const READINESS_PROBE: &str = "curl -sf -m 3 -u \"elastic:$ELASTIC_PASSWORD\" \
     'http://127.0.0.1:9200/_cluster/health?wait_for_status=yellow&timeout=2s' >/dev/null";

const FLUSH_BEFORE_SNAPSHOT: &str = "curl -sf -m 60 -X POST -u \"elastic:$ELASTIC_PASSWORD\" \
     'http://127.0.0.1:9200/_flush?wait_if_ongoing=true' >/dev/null";

const SCHEMA_SCRIPT: &str = include_str!("scripts/elasticsearch_schema.sh");
const COMMON_AWK: &str = include_str!("scripts/elasticsearch_common.awk");
const TABLES_AWK: &str = include_str!("scripts/elasticsearch_tables.awk");
const COLUMNS_AWK: &str = include_str!("scripts/elasticsearch_columns.awk");
const FIELDS_AWK: &str = include_str!("scripts/elasticsearch_fields.awk");
const EXPORT_SCRIPT: &str = include_str!("scripts/elasticsearch_export.sh");
const IMPORT_SCRIPT: &str = include_str!("scripts/elasticsearch_import.sh");
const HITS_AWK: &str = include_str!("scripts/elasticsearch_hits.awk");
const BULK_AWK: &str = include_str!("scripts/elasticsearch_bulk.awk");

#[derive(Debug)]
pub struct ElasticsearchProvider;

#[derive(Debug, PartialEq, Eq)]
struct HttpRequest {
    method: String,
    path: String,
    body: String,
}

impl ElasticsearchProvider {
    pub fn new() -> Self {
        Self
    }

    fn definition_impl() -> ComputeDefinition {
        let env = |name: &str, value: &str| EnvVar {
            name: name.to_string(),
            default: Some(value.to_string()),
        };
        let generated_at_init = EnvVar {
            name: ENV_PASSWORD.to_string(),
            default: None,
        };
        ComputeDefinition {
            resources: None,
            labels: Default::default(),
            image: DEFAULT_IMAGE.to_string(),
            env: vec![
                generated_at_init,
                env("xpack.security.enabled", "true"),
                env("xpack.security.http.ssl.enabled", "false"),
                env("discovery.type", "single-node"),
                env(ENV_JAVA_OPTS, &heap_opts(DEFAULT_HEAP_MB)),
            ],
            ports: vec![PortMapping {
                compute_port: DEFAULT_PORT,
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
                run_as: Some(InstanceUser {
                    uid: ELASTICSEARCH_UID,
                    fs_group: ELASTICSEARCH_UID,
                }),
                readiness_command: Some(READINESS_PROBE.to_string()),
                host_user_group: Some(ROOT_GROUP),
                ..InstanceProfile::default()
            },
        }
    }

    fn password(params: &ConnectionParams) -> std::result::Result<&str, ProviderError> {
        params
            .get_env(ENV_PASSWORD)
            .filter(|password| !password.is_empty())
            .ok_or_else(|| ProviderError::MissingEnvVar(ENV_PASSWORD.to_string()))
    }

    fn base_url(params: &ConnectionParams) -> String {
        shell_single_quote(&format!("http://{}:{}", params.host, params.port))
    }

    fn require_bulk_format(format: &str) -> std::result::Result<(), ProviderError> {
        if format == BULK_FORMAT {
            Ok(())
        } else {
            Err(ProviderError::UnsupportedFormat(format.to_string()))
        }
    }

    fn tool_sidecar(
        params: &ConnectionParams,
    ) -> std::result::Result<ComputeDefinition, ProviderError> {
        Ok(ComputeDefinition {
            env: vec![EnvVar {
                name: ENV_PASSWORD.to_string(),
                default: Some(Self::password(params)?.to_string()),
            }],
            ports: vec![],
            data_dir: PathBuf::from("/data"),
            profile: InstanceProfile::default(),
            ..Self::definition_impl()
        })
    }

    fn parse_request(query: &str) -> std::result::Result<HttpRequest, ProviderError> {
        let trimmed = query.trim_start();
        let (request_line, body) = trimmed.split_once('\n').unwrap_or((trimmed, ""));
        let mut words = request_line.split_whitespace();
        let first = words.next().unwrap_or_default();
        let (method, path) = if first.starts_with('/') {
            ("GET".to_string(), first.to_string())
        } else {
            (
                first.to_ascii_uppercase(),
                words.next().unwrap_or_default().to_string(),
            )
        };
        if !ALLOWED_METHODS.contains(&method.as_str()) {
            return Err(ProviderError::InvalidParams(format!(
                "unsupported HTTP method '{method}'; expected a request like 'GET /_cat/indices'"
            )));
        }
        if !path.starts_with('/') {
            return Err(ProviderError::InvalidParams(
                "the request path must start with '/', e.g. 'GET /_cat/indices'".into(),
            ));
        }
        if words.next().is_some() {
            return Err(ProviderError::InvalidParams(
                "put the JSON body on the lines after the request line".into(),
            ));
        }
        let body = match body.trim() {
            "" => String::new(),
            content => format!("{content}\n"),
        };
        Ok(HttpRequest { method, path, body })
    }

    fn in_instance_curl(request: &HttpRequest) -> String {
        let body_flag = if request.body.is_empty() {
            ""
        } else {
            " --data-binary @-"
        };
        format!(
            "out=\"$(mktemp)\"; \
             status=\"$(curl -sS -m 120 -o \"$out\" -w '%{{http_code}}' \
             -u \"elastic:$ELASTIC_PASSWORD\" -H 'Content-Type: application/json' \
             -X {method}{body_flag} {url})\" || {{ rm -f \"$out\"; exit 2; }}; \
             cat \"$out\"; rm -f \"$out\"; [ \"$status\" -lt 400 ]",
            method = request.method,
            url = shell_single_quote(&format!("{IN_INSTANCE_BASE_URL}{}", request.path)),
        )
    }

    fn schema_command() -> String {
        let script = SCHEMA_SCRIPT
            .replace("@COMMON@", COMMON_AWK.trim_end())
            .replace("@TABLES@", TABLES_AWK.trim_end())
            .replace("@COLUMNS@", COLUMNS_AWK.trim_end())
            .replace("@FIELDS@", FIELDS_AWK.trim_end());
        format!("sh <<'GFS_ELASTICSEARCH_SCHEMA_EOF'\n{script}\nGFS_ELASTICSEARCH_SCHEMA_EOF")
    }
}

impl Default for ElasticsearchProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseProvider for ElasticsearchProvider {
    fn name(&self) -> &str {
        NAME
    }

    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        Ok(format!(
            "http://{USER}:{}@{}:{}",
            percent_encode(Self::password(params)?),
            params.host,
            params.port
        ))
    }

    fn supported_versions(&self) -> Vec<String> {
        vec!["8.15.3".into()]
    }

    fn supported_features(&self) -> Vec<SupportedFeature> {
        vec![
            SupportedFeature {
                id: "schema".into(),
                description: "Indices and mapped field paths, schema-aware history.".into(),
            },
            SupportedFeature {
                id: "import".into(),
                description: "Load indices and documents from an exported bulk file.".into(),
            },
            SupportedFeature {
                id: "export".into(),
                description: "Dump every open index with its mappings to a bulk file.".into(),
            },
        ]
    }

    fn supported_export_formats(&self) -> Vec<DataFormat> {
        vec![DataFormat {
            id: BULK_FORMAT.into(),
            description: "Gzip-compressed bulk file: mappings, then the documents of each index."
                .into(),
            file_extension: ".ndjson.gz".into(),
        }]
    }

    fn supported_import_formats(&self) -> Vec<DataFormat> {
        vec![DataFormat {
            id: BULK_FORMAT.into(),
            description: "Bulk file written by an export, gzip-compressed when it ends in .gz."
                .into(),
            file_extension: ".ndjson".into(),
        }]
    }

    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        let query = query.ok_or_else(|| {
            ProviderError::InvalidParams(
                "Elasticsearch has no interactive shell; pass a request like 'GET /_cat/indices'"
                    .into(),
            )
        })?;
        let request = Self::parse_request(query)?;
        let mut command = std::process::Command::new("curl");
        command
            .args(["-sS", "-m", "120", "-X", &request.method])
            .args(["-u", &format!("{USER}:{}", Self::password(params)?)])
            .args(["-H", "Content-Type: application/json"]);
        if !request.body.is_empty() {
            command.args(["--data-binary", &request.body]);
        }
        command.arg(format!(
            "http://{}:{}{}",
            params.host, params.port, request.path
        ));
        Ok(command)
    }

    fn container(&self) -> Option<&dyn ContainerProvider> {
        Some(self)
    }
}

fn heap_opts(heap_mb: u32) -> String {
    format!("-Xms{heap_mb}m -Xmx{heap_mb}m")
}

impl ContainerProvider for ElasticsearchProvider {
    fn definition(&self) -> ComputeDefinition {
        Self::definition_impl()
    }

    fn default_port(&self) -> u16 {
        DEFAULT_PORT
    }

    fn default_args(&self) -> Vec<DatabaseProviderArg> {
        vec![]
    }

    fn default_signal(&self) -> u32 {
        SIGTERM
    }

    fn prepare_for_snapshot(&self, _params: &ConnectionParams) -> Result<Vec<String>> {
        Ok(vec![FLUSH_BEFORE_SNAPSHOT.to_string()])
    }

    fn data_dir_owner(&self) -> Option<&'static str> {
        Some("1000:0")
    }

    /// Heap sized to fit under the container's memory limit: what is left
    /// after the off-heap share, at least 256m, at most half (Elastic's
    /// ceiling). A fixed 512m heap was OOM-killed at boot under a 1 GiB
    /// no-swap limit.
    fn fit_to_resources(&self, definition: &mut ComputeDefinition) {
        let Some(declared) = definition.resources.filter(|r| r.memory_mb > 0) else {
            return;
        };
        let memory = declared.memory_mb;
        let heap = memory
            .saturating_sub(OFF_HEAP_MB)
            .max(MIN_HEAP_MB)
            .min(memory / 2)
            .min(MAX_HEAP_MB);
        let heap = heap_opts(heap);
        for variable in definition
            .env
            .iter_mut()
            .filter(|v| v.name == ENV_JAVA_OPTS)
        {
            variable.default = Some(heap.clone());
        }
    }

    fn minimum_memory_mb(&self) -> Option<u32> {
        Some(MIN_MEMORY_MB)
    }

    fn container_startup_probes(&self) -> &'static [&'static str] {
        &[CLUSTER_HEALTH_PROBE]
    }

    fn container_startup_probe_attempts(&self) -> u32 {
        STARTUP_PROBE_ATTEMPTS
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        _database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        let request = Self::parse_request(sql)?;
        let curl = Self::in_instance_curl(&request);
        if request.body.is_empty() {
            return Ok(curl);
        }
        if request.body.lines().any(|line| line == BODY_DELIMITER) {
            return Err(ProviderError::InvalidParams(format!(
                "the request body cannot hold a line that reads {BODY_DELIMITER}"
            )));
        }
        Ok(format!(
            "{{ {curl}; }} <<'{BODY_DELIMITER}'\n{}{BODY_DELIMITER}",
            request.body
        ))
    }

    fn query_in_instance_stdin_command(
        &self,
        sql: &str,
        _database: Option<&str>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        let request = Self::parse_request(sql)?;
        Ok(StdinCommand {
            command: Self::in_instance_curl(&request),
            stdin: request.body,
        })
    }

    fn export_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
    ) -> std::result::Result<ExportSpec, ProviderError> {
        Self::require_bulk_format(format)?;
        let command = EXPORT_SCRIPT
            .replace("@HITS@", HITS_AWK.trim_end())
            .replace("@BASE_URL@", &Self::base_url(params))
            .replace("@OUTPUT@", &format!("/data/{DUMP_FILENAME}"));
        Ok(ExportSpec {
            definition: Self::tool_sidecar(params)?,
            command,
            output_filename: DUMP_FILENAME.into(),
        })
    }

    fn import_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<ImportSpec, ProviderError> {
        Self::require_bulk_format(format)?;
        let input = shell_single_quote(&format!("/data/{input_filename}"));
        let read_input = if input_filename.ends_with(".gz") {
            format!("gzip -dc {input}")
        } else {
            format!("cat {input}")
        };
        let command = IMPORT_SCRIPT
            .replace("@BULK@", BULK_AWK.trim_end())
            .replace("@BASE_URL@", &Self::base_url(params))
            .replace("@READ_INPUT@", &read_input)
            .replace("@BULK_BYTES@", &BULK_REQUEST_BYTES.to_string());
        Ok(ImportSpec {
            definition: Self::tool_sidecar(params)?,
            command,
            input_filename: input_filename.to_string(),
            on_failure: FailedImport::DeletesWhatItCreated,
        })
    }

    fn import_in_instance(
        &self,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
        Self::require_bulk_format(format)?;
        // The sidecar's script, reading the file from standard input and
        // reaching the node over loopback with the container's own password.
        let read_input = if input_filename.ends_with(".gz") {
            "gzip -dc"
        } else {
            "cat"
        };
        Ok(Some(InInstanceImport {
            on_failure: FailedImport::DeletesWhatItCreated,
            command: IMPORT_SCRIPT
                .replace("@BULK@", BULK_AWK.trim_end())
                .replace("@BASE_URL@", &shell_single_quote(IN_INSTANCE_BASE_URL))
                .replace("@READ_INPUT@", read_input)
                .replace("@BULK_BYTES@", &BULK_REQUEST_BYTES.to_string()),
        }))
    }

    fn export_in_instance(
        &self,
        format: &str,
    ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
        Self::require_bulk_format(format)?;
        Ok(Some(InInstanceExport {
            command: EXPORT_SCRIPT
                .replace("@HITS@", HITS_AWK.trim_end())
                .replace("@BASE_URL@", &shell_single_quote(IN_INSTANCE_BASE_URL))
                .replace("@OUTPUT@", "/dev/stdout"),
            output_filename: DUMP_FILENAME.into(),
        }))
    }

    fn schema_extraction_spec(
        &self,
        _params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        Ok(Some(SchemaExtractionSpec {
            definition: ComputeDefinition {
                data_dir: PathBuf::from("/tmp"),
                env: vec![],
                ports: vec![],
                ..Self::definition_impl()
            },
            command: Self::schema_command(),
        }))
    }
}

pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(ElasticsearchProvider::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> ConnectionParams {
        ConnectionParams {
            host: "db.example.com".to_string(),
            port: 19200,
            env: vec![(ENV_PASSWORD.to_string(), "s3cret".to_string())],
        }
    }

    /// Inside the node's container: loopback, the bulk file on stdin, the dump
    /// on stdout, and nothing of it under /data.
    #[test]
    fn in_instance_commands_use_loopback_and_the_standard_streams() {
        let p = ElasticsearchProvider::new();
        let import = p
            .import_in_instance("ndjson", "dump.ndjson.gz")
            .unwrap()
            .unwrap();
        assert!(
            import.command.contains("base='http://127.0.0.1:9200'"),
            "{}",
            import.command
        );
        assert!(
            import.command.contains("gzip -dc > \"$work/dump.ndjson\""),
            "{}",
            import.command
        );
        assert!(!import.command.contains("/data/"), "{}", import.command);
        let plain = p
            .import_in_instance("ndjson", "dump.ndjson")
            .unwrap()
            .unwrap();
        assert!(plain.command.contains("cat > \"$work/dump.ndjson\""));

        let export = p.export_in_instance("ndjson").unwrap().unwrap();
        assert!(export.command.contains("base='http://127.0.0.1:9200'"));
        assert!(
            export
                .command
                .contains("gzip -c \"$work/dump.ndjson\" > /dev/stdout"),
            "{}",
            export.command
        );
        assert!(!export.command.contains("/data/"), "{}", export.command);
        assert_eq!(export.output_filename, DUMP_FILENAME);
        assert!(p.import_in_instance("csv", "a.csv").is_err());
    }

    #[test]
    fn no_script_keeps_a_placeholder() {
        let p = ElasticsearchProvider::new();
        let import = |name| p.import_in_instance("ndjson", name).unwrap().unwrap();
        for command in [
            p.import_spec(&params(), "ndjson", "a.ndjson")
                .unwrap()
                .command,
            p.export_spec(&params(), "ndjson").unwrap().command,
            import("a.ndjson").command,
            import("a.ndjson.gz").command,
            p.export_in_instance("ndjson").unwrap().unwrap().command,
            p.schema_extraction_spec(&params())
                .unwrap()
                .unwrap()
                .command,
        ] {
            let left: Vec<_> = command
                .split('@')
                .filter(|name| {
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
                })
                .collect();
            assert!(left.is_empty(), "{left:?} left in {command}");
        }
    }

    #[test]
    fn the_definition_matches_the_contract_image_security_and_single_node_settings() {
        let definition = ElasticsearchProvider::new().definition();
        let value_of = |name: &str| {
            definition
                .env
                .iter()
                .find(|variable| variable.name == name)
                .and_then(|variable| variable.default.clone())
        };

        assert_eq!(
            definition.image,
            "docker.elastic.co/elasticsearch/elasticsearch:8.15.3"
        );
        assert_eq!(definition.ports[0].compute_port, 9200);
        assert_eq!(
            definition.data_dir,
            PathBuf::from("/usr/share/elasticsearch/data")
        );
        assert_eq!(value_of("xpack.security.enabled").as_deref(), Some("true"));
        assert_eq!(
            value_of("xpack.security.http.ssl.enabled").as_deref(),
            Some("false")
        );
        assert_eq!(value_of("discovery.type").as_deref(), Some("single-node"));
        assert_eq!(
            value_of("ES_JAVA_OPTS").as_deref(),
            Some("-Xms512m -Xmx512m")
        );
        assert_eq!(value_of("ELASTIC_PASSWORD"), None);
    }

    fn java_opts_for(memory_mb: Option<u32>) -> Option<String> {
        let provider = ElasticsearchProvider::new();
        let mut definition = provider.definition();
        definition.resources = memory_mb
            .map(|mb| gfs_domain::ports::compute::ComputeResources::try_new(250, mb).unwrap());
        provider.fit_to_resources(&mut definition);
        definition
            .env
            .iter()
            .find(|variable| variable.name == "ES_JAVA_OPTS")
            .and_then(|variable| variable.default.clone())
    }

    #[test]
    fn the_heap_leaves_room_off_heap_and_never_exceeds_half() {
        let heap = |mb| java_opts_for(Some(mb));
        assert_eq!(heap(1024).as_deref(), Some("-Xms256m -Xmx256m"));
        assert_eq!(heap(2048).as_deref(), Some("-Xms1024m -Xmx1024m"));
        assert_eq!(heap(4096).as_deref(), Some("-Xms2048m -Xmx2048m"));
        assert_eq!(heap(128 * 1024).as_deref(), Some("-Xms31744m -Xmx31744m"));
    }

    #[test]
    fn without_a_declaration_the_heap_stays_512m() {
        assert_eq!(java_opts_for(None).as_deref(), Some("-Xms512m -Xmx512m"));
    }

    #[test]
    fn the_connection_string_escapes_a_password_the_caller_chose() {
        let params = ConnectionParams {
            host: "db.example.com".to_string(),
            port: 19200,
            env: vec![(ENV_PASSWORD.to_string(), "p@ss/w:rd".to_string())],
        };

        assert_eq!(
            ElasticsearchProvider::new()
                .connection_string(&params)
                .unwrap(),
            "http://elastic:p%40ss%2Fw%3Ard@db.example.com:19200"
        );
    }

    #[test]
    fn on_docker_the_host_user_runs_in_the_root_group_the_image_needs() {
        let profile = ElasticsearchProvider::new().definition().profile;

        assert_eq!(profile.host_user_group, Some(0));
    }

    #[test]
    fn the_pod_runs_as_the_elasticsearch_user_because_the_provider_declares_it() {
        let profile = ElasticsearchProvider::new().definition().profile;

        assert_eq!(
            profile.run_as,
            Some(InstanceUser {
                uid: 1000,
                fs_group: 1000
            })
        );
        assert_eq!(profile.name_prefix.as_deref(), Some("gfs-elasticsearch"));
        let readiness = profile.readiness_command.unwrap();
        assert!(readiness.contains("wait_for_status=yellow"));
        assert!(readiness.contains("-m 3"));
    }

    #[test]
    fn connection_string_uses_the_elastic_user_and_the_container_password() {
        let provider = ElasticsearchProvider::new();

        assert_eq!(
            provider.connection_string(&params()).unwrap(),
            "http://elastic:s3cret@db.example.com:19200"
        );
        assert!(matches!(
            provider.connection_string(&ConnectionParams {
                host: "localhost".into(),
                port: 9200,
                env: vec![]
            }),
            Err(ProviderError::MissingEnvVar(name)) if name == "ELASTIC_PASSWORD"
        ));
    }

    #[test]
    fn name_port_owner_and_versions() {
        let provider = ElasticsearchProvider::new();

        assert_eq!(provider.name(), "elasticsearch");
        assert_eq!(provider.default_port(), 9200);
        assert_eq!(provider.data_dir_owner(), Some("1000:0"));
        assert_eq!(provider.supported_versions(), vec!["8.15.3".to_string()]);
        assert_eq!(provider.supported_export_formats()[0].id, "ndjson");
        assert_eq!(provider.supported_import_formats()[0].id, "ndjson");
    }

    #[test]
    fn the_provider_is_container_backed_and_not_embedded() {
        let provider = ElasticsearchProvider::new();

        assert!(provider.container().is_some());
        assert!(provider.local_engine().is_none());
    }

    #[test]
    fn the_startup_probe_waits_for_a_yellow_cluster_with_the_elastic_credentials() {
        let probes = ElasticsearchProvider::new().container_startup_probes();

        assert_eq!(probes.len(), 1);
        assert!(probes[0].contains("_cluster/health?wait_for_status=yellow"));
        assert!(probes[0].contains("elastic:$ELASTIC_PASSWORD"));
        assert!(probes[0].starts_with("curl -sf"));
    }

    #[test]
    fn the_jvm_gets_four_minutes_to_start_instead_of_the_default_minute() {
        assert_eq!(
            ElasticsearchProvider::new().container_startup_probe_attempts(),
            480
        );
    }

    #[test]
    fn preparing_a_snapshot_flushes_every_index_and_blocks_nothing() {
        let commands = ElasticsearchProvider::new()
            .prepare_for_snapshot(&ConnectionParams::default())
            .unwrap();

        assert_eq!(commands.len(), 1);
        assert!(commands[0].contains("POST"));
        assert!(commands[0].contains("/_flush"));
        assert!(!commands[0].contains("block"));
    }

    #[test]
    fn a_request_line_alone_is_a_request_without_body() {
        let request = ElasticsearchProvider::parse_request("get /_cat/indices?v").unwrap();

        assert_eq!(
            request,
            HttpRequest {
                method: "GET".into(),
                path: "/_cat/indices?v".into(),
                body: String::new()
            }
        );
    }

    #[test]
    fn a_bare_path_defaults_to_get() {
        let request = ElasticsearchProvider::parse_request("/_cluster/health").unwrap();

        assert_eq!(request.method, "GET");
    }

    #[test]
    fn the_lines_after_the_request_line_are_the_body() {
        let request = ElasticsearchProvider::parse_request(
            "POST /tickets/_search\n{\n  \"query\": {\"match_all\": {}}\n}\n",
        )
        .unwrap();

        assert_eq!(request.method, "POST");
        assert_eq!(request.body, "{\n  \"query\": {\"match_all\": {}}\n}\n");
    }

    #[test]
    fn requests_with_an_unknown_method_a_relative_path_or_trailing_words_are_rejected() {
        for query in ["TRACE /x", "GET indices", "GET /x extra", "", "PATCH /x"] {
            assert!(
                ElasticsearchProvider::parse_request(query).is_err(),
                "should reject {query:?}"
            );
        }
    }

    #[test]
    fn in_instance_query_authenticates_from_the_container_env_and_fails_on_http_errors() {
        let command = ElasticsearchProvider::new()
            .query_in_instance_command("GET /_cat/indices?v", None)
            .unwrap();

        assert!(command.contains("-u \"elastic:$ELASTIC_PASSWORD\""));
        assert!(command.contains("-X GET"));
        assert!(command.contains("'http://127.0.0.1:9200/_cat/indices?v'"));
        assert!(command.ends_with("[ \"$status\" -lt 400 ]"));
        assert!(!command.contains("--data-binary"));
    }

    #[test]
    fn in_instance_query_with_a_body_feeds_it_through_a_quoted_heredoc() {
        let command = ElasticsearchProvider::new()
            .query_in_instance_command("POST /t/_search\n{\"size\":1}", None)
            .unwrap();

        assert!(command.contains("--data-binary @-"));
        assert!(command.contains("<<'GFS_ELASTICSEARCH_BODY_EOF'\n{\"size\":1}\n"));
    }

    #[cfg(unix)]
    fn run_with_fake_curl(command: &str, stdin: &str) -> (std::process::Output, String) {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let received = directory.path().join("received");
        let curl = directory.path().join("curl");
        std::fs::write(
            &curl,
            format!("#!/bin/sh\ncat > '{}'\nprintf 200\n", received.display()),
        )
        .unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            directory.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .env("PATH", path)
            .env("ELASTIC_PASSWORD", "s3cret")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let body = std::fs::read_to_string(&received).unwrap_or_default();
        (output, body)
    }

    #[cfg(unix)]
    #[test]
    fn an_in_instance_request_hands_its_body_to_curl() {
        let command = ElasticsearchProvider::new()
            .query_in_instance_command("POST /t/_search\n{\"size\":1}", None)
            .unwrap();

        let (output, body) = run_with_fake_curl(&command, "");

        assert!(output.status.success());
        assert_eq!(body, "{\"size\":1}\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_in_instance_stdin_request_hands_its_body_to_curl() {
        let command = ElasticsearchProvider::new()
            .query_in_instance_stdin_command("POST /t/_search\n{\"size\":1}", None)
            .unwrap();

        let (output, body) = run_with_fake_curl(&command.command, &command.stdin);

        assert!(output.status.success());
        assert_eq!(body, "{\"size\":1}\n");
    }

    #[cfg(unix)]
    struct ImportRun {
        status: std::process::ExitStatus,
        requests: String,
        bulk: String,
        stderr: String,
    }

    #[cfg(unix)]
    fn import_with_fake_curl(dump: &str, env: &[(&str, &str)]) -> ImportRun {
        import_with_fake_curl_and_limit(dump, env, BULK_REQUEST_BYTES)
    }

    #[cfg(unix)]
    fn import_with_fake_curl_and_limit(
        dump: &str,
        env: &[(&str, &str)],
        bytes: usize,
    ) -> ImportRun {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let dump_path = directory.path().join("dump.ndjson");
        std::fs::write(&dump_path, dump).unwrap();
        let curl = directory.path().join("curl");
        std::fs::write(
            &curl,
            r#"#!/bin/sh
method=GET; data=""; head=no; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift ;;
    -I) head=yes ;;
    --data-binary) data="$2"; shift ;;
    -u|-H|-m|-o|-w) shift ;;
    http*) url="$1" ;;
  esac
  shift
done
if [ "$head" = yes ]; then
  case " $EXISTING " in *" ${url##*/} "*) printf 200 ;; *) printf "${MISSING_STATUS:-404}" ;; esac
  exit 0
fi
echo "$method ${url#http://db.example.com:19200}" >> "$REQUESTS"
case "$url" in *_bulk*) cat "${data#@}" >> "$BULK" ;; esac
printf '{"errors":%s}' "${BULK_ERRORS:-false}"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let command = ElasticsearchProvider::new()
            .import_spec(&params(), "ndjson", "dump.ndjson")
            .unwrap()
            .command
            .replace("/data/dump.ndjson", &dump_path.display().to_string())
            .replace(
                &format!("-v limit={BULK_REQUEST_BYTES}"),
                &format!("-v limit={bytes}"),
            );
        let requests = directory.path().join("requests");
        let bulk = directory.path().join("bulk");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    directory.path().display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("ELASTIC_PASSWORD", "s3cret")
            .envs(env.iter().copied())
            .env("REQUESTS", &requests)
            .env("BULK", &bulk)
            .output()
            .unwrap();
        ImportRun {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            requests: std::fs::read_to_string(requests).unwrap_or_default(),
            bulk: std::fs::read_to_string(bulk).unwrap_or_default(),
        }
    }

    #[cfg(unix)]
    fn tickets_fresh_and_an_undeclared_index() -> String {
        [
            r#"{"gfs_index":"tickets","mappings":{}}"#,
            r#"{"index":{"_index":"tickets","_id":"t1"}}"#,
            r#"{"subject":"newer in the target"}"#,
            r#"{"gfs_index":"fresh","mappings":{}}"#,
            r#"{"index":{"_index":"fresh","_id":"f1"}}"#,
            r#"{"gfs_index":"looks like a header","n":1}"#,
            r#"{"index":{"_index":"undeclared","_id":"u1"}}"#,
            r#"{"n":2}"#,
            "",
        ]
        .join("\n")
    }

    #[cfg(unix)]
    #[test]
    fn an_import_loads_the_documents_of_the_indices_the_file_declares() {
        let run = import_with_fake_curl(&tickets_fresh_and_an_undeclared_index(), &[]);

        assert!(run.status.success(), "{}", run.stderr);
        assert_eq!(
            run.requests,
            "PUT /tickets\nPUT /fresh\nPOST /_bulk?refresh=wait_for\n"
        );
        assert_eq!(
            run.bulk,
            "{\"index\":{\"_index\":\"tickets\",\"_id\":\"t1\"}}\n{\"subject\":\"newer in the target\"}\n\
             {\"index\":{\"_index\":\"fresh\",\"_id\":\"f1\"}}\n{\"gfs_index\":\"looks like a header\",\"n\":1}\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_import_into_a_cluster_holding_any_of_its_indices_fails_and_loads_nothing() {
        let dump = [
            r#"{"gfs_index":"logs","mappings":{}}"#,
            &tickets_fresh_and_an_undeclared_index(),
        ]
        .join("\n");

        let run = import_with_fake_curl(&dump, &[("EXISTING", "tickets logs")]);

        assert!(!run.status.success());
        assert_eq!(run.requests, "");
        assert_eq!(run.bulk, "");
        assert!(
            run.stderr
                .contains("these indices already exist: logs tickets; nothing was imported"),
            "{}",
            run.stderr
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_import_that_cannot_check_an_index_fails_and_loads_nothing() {
        let run = import_with_fake_curl(
            &tickets_fresh_and_an_undeclared_index(),
            &[("MISSING_STATUS", "401")],
        );

        assert!(!run.status.success());
        assert_eq!(run.requests, "");
        assert!(run.stderr.contains("(HTTP 401)"), "{}", run.stderr);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_bulk_load_deletes_the_indices_the_import_created() {
        let run = import_with_fake_curl(
            &tickets_fresh_and_an_undeclared_index(),
            &[("BULK_ERRORS", "true")],
        );

        assert!(!run.status.success());
        assert_eq!(
            run.requests,
            "PUT /tickets\nPUT /fresh\nPOST /_bulk?refresh=wait_for\nDELETE /tickets\nDELETE /fresh\n"
        );
    }

    /// A request is capped in bytes as well as in documents, and never splits
    /// an action from its document.
    #[cfg(unix)]
    #[test]
    fn an_import_splits_its_bulk_requests_by_size() {
        let mut dump = String::from("{\"gfs_index\":\"big\",\"mappings\":{}}\n");
        let mut pairs = String::new();
        for id in 1..=4 {
            pairs.push_str(&format!(
                "{{\"index\":{{\"_index\":\"big\",\"_id\":\"{id}\"}}}}\n"
            ));
            pairs.push_str(&format!("{{\"s\":\"{}\"}}\n", "x".repeat(150)));
        }
        dump.push_str(&pairs);

        // Two pairs (about 400 bytes) fit under 450; a third does not.
        let run = import_with_fake_curl_and_limit(&dump, &[], 450);

        assert!(run.status.success());
        assert_eq!(
            run.requests,
            "PUT /big\nPOST /_bulk?refresh=wait_for\nPOST /_bulk?refresh=wait_for\n"
        );
        assert_eq!(run.bulk, pairs);
    }

    #[cfg(unix)]
    #[test]
    fn an_import_refuses_an_index_name_that_would_address_another_api_path() {
        let dump = "{\"gfs_index\":\"_security/user/eve\",\"mappings\":{}}\n";

        let run = import_with_fake_curl(dump, &[]);

        assert!(!run.status.success());
        assert_eq!(run.requests, "");
    }

    #[cfg(unix)]
    #[test]
    fn an_import_refuses_a_line_that_is_neither_header_nor_action() {
        let run = import_with_fake_curl("{\"hello\":1}\n", &[]);

        assert!(!run.status.success());
        assert_eq!(run.requests, "");
    }

    #[test]
    fn a_body_that_would_close_the_heredoc_is_refused_instead_of_run_as_shell() {
        let result = ElasticsearchProvider::new().query_in_instance_command(
            "POST /t/_doc\n{\"a\":1}\nGFS_ELASTICSEARCH_BODY_EOF\ntouch /tmp/escaped",
            None,
        );

        assert!(matches!(result, Err(ProviderError::InvalidParams(_))));
    }

    #[test]
    fn in_instance_stdin_query_sends_the_body_on_stdin_and_never_in_the_command() {
        let command = ElasticsearchProvider::new()
            .query_in_instance_stdin_command("POST /t/_search\n{\"size\":1}", None)
            .unwrap();

        assert_eq!(command.stdin, "{\"size\":1}\n");
        assert!(!command.command.contains("size"));
        assert!(command.command.contains("--data-binary @-"));
    }

    #[test]
    fn a_bulk_body_keeps_the_final_newline_elasticsearch_requires() {
        let provider = ElasticsearchProvider::new();
        let bulk = "POST /_bulk\n{\"index\":{\"_index\":\"t\"}}\n{\"a\":1}\n";

        let in_instance = provider
            .query_in_instance_stdin_command(bulk, None)
            .unwrap();
        let client = provider
            .query_client_command(&params(), Some(bulk))
            .unwrap();

        assert_eq!(
            in_instance.stdin,
            "{\"index\":{\"_index\":\"t\"}}\n{\"a\":1}\n"
        );
        let args: Vec<_> = client
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"{\"index\":{\"_index\":\"t\"}}\n{\"a\":1}\n".to_string()));
    }

    #[test]
    fn a_path_cannot_break_out_of_its_shell_quotes() {
        let command = ElasticsearchProvider::new()
            .query_in_instance_command("GET /x';reboot;'", None)
            .unwrap();

        assert!(command.contains("'http://127.0.0.1:9200/x'\\'';reboot"));
    }

    #[test]
    fn query_client_needs_a_request_because_there_is_no_interactive_shell() {
        let result = ElasticsearchProvider::new().query_client_command(&params(), None);

        assert!(matches!(result, Err(ProviderError::InvalidParams(_))));
    }

    #[test]
    fn query_client_builds_an_authenticated_curl_call() {
        let command = ElasticsearchProvider::new()
            .query_client_command(&params(), Some("POST /t/_search\n{\"size\":1}"))
            .unwrap();

        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(command.get_program(), "curl");
        assert!(args.windows(2).any(|pair| pair == ["-X", "POST"]));
        assert!(args.windows(2).any(|pair| pair == ["-u", "elastic:s3cret"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--data-binary", "{\"size\":1}\n"])
        );
        assert_eq!(
            args.last().unwrap(),
            "http://db.example.com:19200/t/_search"
        );
    }

    #[test]
    fn schema_extraction_prints_every_section_and_embeds_its_awk_programs() {
        let spec = ElasticsearchProvider::new()
            .schema_extraction_spec(&ConnectionParams::default())
            .unwrap()
            .expect("elasticsearch extracts its schema");

        for marker in [
            "GFS_SCHEMA_VERSION",
            "GFS_SCHEMA_SCHEMAS",
            "GFS_SCHEMA_TABLES",
            "GFS_SCHEMA_COLUMNS",
            "_mapping",
            "_cat/indices",
        ] {
            assert!(spec.command.contains(marker), "missing {marker}");
        }
        for placeholder in ["@COMMON@", "@TABLES@", "@COLUMNS@", "@FIELDS@"] {
            assert!(!spec.command.contains(placeholder), "left {placeholder}");
        }
    }

    #[test]
    fn export_dumps_mappings_and_documents_through_a_sidecar_holding_the_password() {
        let spec = ElasticsearchProvider::new()
            .export_spec(&params(), "ndjson")
            .unwrap();

        assert_eq!(spec.output_filename, "dump.ndjson.gz");
        assert!(spec.command.contains("base='http://db.example.com:19200'"));
        assert!(spec.command.contains("/_mapping"));
        assert!(spec.command.contains("scroll=2m"));
        for reader in ["sed -n '1{", "awk -v index_name="] {
            assert!(
                spec.command
                    .contains(&format!("fold -b -w 8388608 \"$work/page\" | {reader}")),
                "{reader} reads the page unfolded"
            );
        }
        assert!(
            spec.command
                .contains("gzip -c \"$work/dump.ndjson\" > /data/dump.ndjson.gz")
        );
        for placeholder in ["@BASE_URL@", "@HITS@", "@OUTPUT@"] {
            assert!(!spec.command.contains(placeholder), "left {placeholder}");
        }
        assert!(!spec.command.contains("s3cret"));
        assert_eq!(spec.definition.env[0].default.as_deref(), Some("s3cret"));
        assert_eq!(spec.definition.data_dir, PathBuf::from("/data"));
        assert!(spec.definition.ports.is_empty());
    }

    #[test]
    fn import_decompresses_only_files_named_gz_and_never_replaces_an_existing_index() {
        let provider = ElasticsearchProvider::new();

        let plain = provider
            .import_spec(&params(), "ndjson", "tickets.ndjson")
            .unwrap();
        let compressed = provider
            .import_spec(&params(), "ndjson", "tickets.ndjson.gz")
            .unwrap();

        assert!(plain.command.contains("cat '/data/tickets.ndjson' >"));
        assert!(
            compressed
                .command
                .contains("gzip -dc '/data/tickets.ndjson.gz' >")
        );
        assert!(plain.command.contains("/_bulk?refresh=wait_for"));
        assert!(plain.command.contains("*[!a-z0-9._+-]*"));
        for placeholder in ["@BASE_URL@", "@READ_INPUT@", "@BULK@"] {
            assert!(!plain.command.contains(placeholder), "left {placeholder}");
        }
        assert!(!plain.command.contains("s3cret"));
        assert_eq!(compressed.input_filename, "tickets.ndjson.gz");
    }

    #[test]
    fn export_and_import_refuse_unknown_formats_and_a_missing_password() {
        let provider = ElasticsearchProvider::new();

        assert!(matches!(
            provider.export_spec(&params(), "sql"),
            Err(ProviderError::UnsupportedFormat(_))
        ));
        assert!(matches!(
            provider.import_spec(&params(), "csv", "a.csv"),
            Err(ProviderError::UnsupportedFormat(_))
        ));
        assert!(matches!(
            provider.export_spec(&ConnectionParams::default(), "ndjson"),
            Err(ProviderError::MissingEnvVar(_))
        ));
    }

    #[test]
    fn the_hit_splitter_turns_a_search_page_into_bulk_lines() {
        let page = r#"{"_scroll_id":"a","hits":{"hits":[{"_id":"t\"1","_source":{"a":"x}","b":[1,{"c":2}]}},{"_id":"t2"}]}}"#;
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("hits.awk");
        let input = directory.path().join("page.json");
        std::fs::write(&program, HITS_AWK).unwrap();
        let expected = "{\"index\":{\"_index\":\"tickets\",\"_id\":\"t\\\"1\"}}\n{\"a\":\"x}\",\"b\":[1,{\"c\":2}]}\n";

        // The export folds a page into short lines; wherever they break, the
        // output must be the one of the page read whole.
        let folded: Vec<String> = page
            .as_bytes()
            .chunks(5)
            .map(|chunk| String::from_utf8(chunk.to_vec()).unwrap())
            .collect();
        for input_text in [page.to_string(), folded.join("\n")] {
            std::fs::write(&input, input_text).unwrap();
            let output = std::process::Command::new("awk")
                .args(["-v", "index_name=tickets", "-f"])
                .arg(&program)
                .arg(&input)
                .output()
                .unwrap();

            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        }
    }

    #[test]
    fn register_adds_the_provider_under_its_name() {
        let registry =
            gfs_domain::ports::database_provider::InMemoryDatabaseProviderRegistry::new();

        register(&registry).unwrap();

        assert!(registry.get("elasticsearch").is_some());
    }
}
