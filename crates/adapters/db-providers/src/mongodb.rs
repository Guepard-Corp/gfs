use std::path::PathBuf;
use std::sync::Arc;

use gfs_domain::ports::compute::{ComputeDefinition, EnvVar, InstanceProfile, PortMapping};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DataFormat, DatabaseProvider, DatabaseProviderArg,
    DatabaseProviderRegistry, ExportSpec, FailedImport, ImportSpec, InInstanceExport,
    InInstanceImport, ProviderError, Result, SIGTERM, SchemaExtractionSpec, StdinCommand,
    SupportedFeature,
};
use gfs_domain::utils::shell::shell_single_quote;

use crate::uri::percent_encode;

const NAME: &str = "mongodb";
const DEFAULT_IMAGE: &str = "mongo:7.0";
const DEFAULT_PORT: u16 = 27017;
const CONTAINER_DATA_DIR: &str = "/data/db";

const ENV_USER: &str = "MONGO_INITDB_ROOT_USERNAME";
const ENV_PASSWORD: &str = "MONGO_INITDB_ROOT_PASSWORD";
const ENV_DB: &str = "MONGO_INITDB_DATABASE";

const DEFAULT_USER: &str = "root";
const DEFAULT_DB: &str = "admin";

const ARCHIVE_FORMAT: &str = "archive";
const DUMP_FILENAME: &str = "dump.archive.gz";

const NAME_PREFIX: &str = "gfs-mongodb";

const AUTHENTICATE: &str = "db.getSiblingDB(\"admin\").auth(process.env.MONGO_INITDB_ROOT_USERNAME, \
     process.env.MONGO_INITDB_ROOT_PASSWORD);";

const PING_PROBE: &str = "HOME=\"/tmp/gfs-mongosh-$(id -u)\" mongosh --quiet --host 127.0.0.1 --port 27017 \
     --eval 'db.getSiblingDB(\"admin\").auth(process.env.MONGO_INITDB_ROOT_USERNAME, \
     process.env.MONGO_INITDB_ROOT_PASSWORD); db.adminCommand({ ping: 1 })' >/dev/null";

const SIDECAR_PASSWORD_FILE: &str = r#"config="$(mktemp)"
trap 'rm -f "$config"' EXIT
printf '%s' "$MONGO_INITDB_ROOT_PASSWORD" | sed "s/'/''/g; 1s/^/password: '/; \$s/\$/'/" > "$config"
"#;

const SIDECAR_CREDENTIALS: &str = "--username=\"$MONGO_INITDB_ROOT_USERNAME\" \
     --config=\"$config\" --authenticationDatabase=admin";

/// The database tools inside the database's own container, over loopback, with
/// the sidecar's credentials taken from that container's environment.
const IN_INSTANCE_TOOL_SERVER: &str = "--host=127.0.0.1 --port=27017";

const IN_INSTANCE_MONGOSH: &str =
    "HOME=\"/tmp/gfs-mongosh-$(id -u)\" mongosh --quiet --host 127.0.0.1 --port 27017";

const SCHEMA_SCRIPT: &str = include_str!("scripts/mongodb_schema.js");

#[derive(Debug)]
pub struct MongodbProvider;

impl MongodbProvider {
    pub fn new() -> Self {
        Self
    }

    fn definition_impl() -> ComputeDefinition {
        ComputeDefinition {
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
                    default: None,
                },
                EnvVar {
                    name: ENV_DB.to_string(),
                    default: Some(DEFAULT_DB.to_string()),
                },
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
                run_as: None,
                readiness_command: None,
                host_user_group: None,
                ..InstanceProfile::default()
            },
        }
    }

    fn user(params: &ConnectionParams) -> &str {
        params.get_env(ENV_USER).unwrap_or(DEFAULT_USER)
    }

    fn password(params: &ConnectionParams) -> std::result::Result<&str, ProviderError> {
        params
            .get_env(ENV_PASSWORD)
            .filter(|password| !password.is_empty())
            .ok_or_else(|| ProviderError::MissingEnvVar(ENV_PASSWORD.to_string()))
    }

    fn database(params: &ConnectionParams) -> &str {
        params.get_env(ENV_DB).unwrap_or(DEFAULT_DB)
    }

    fn server_uri(
        params: &ConnectionParams,
        database: &str,
    ) -> std::result::Result<String, ProviderError> {
        Ok(format!(
            "mongodb://{}:{}@{}:{}/{}?authSource=admin",
            percent_encode(Self::user(params)),
            percent_encode(Self::password(params)?),
            params.host,
            params.port,
            database
        ))
    }

    fn in_instance_database_argument(database: Option<&str>) -> String {
        match database.map(str::trim).filter(|name| !name.is_empty()) {
            Some(name) => shell_single_quote(name),
            None => format!("\"${{{ENV_DB}:-{DEFAULT_DB}}}\""),
        }
    }

    fn credentialed_sidecar(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<ComputeDefinition, ProviderError> {
        Ok(ComputeDefinition {
            env: vec![
                EnvVar {
                    name: ENV_USER.to_string(),
                    default: Some(Self::user(params).to_string()),
                },
                EnvVar {
                    name: ENV_PASSWORD.to_string(),
                    default: Some(Self::password(params)?.to_string()),
                },
            ],
            ..self.tool_sidecar()
        })
    }

    fn sidecar_server(params: &ConnectionParams) -> String {
        format!(
            "--host={} --port={} {SIDECAR_CREDENTIALS}",
            shell_single_quote(&params.host),
            params.port
        )
    }

    fn tool_sidecar(&self) -> ComputeDefinition {
        ComputeDefinition {
            profile: Default::default(),
            resources: None,
            labels: Default::default(),
            image: DEFAULT_IMAGE.to_string(),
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

    fn dump_scope(params: &ConnectionParams) -> String {
        match Self::database(params) {
            "admin" => String::new(),
            database => format!(" --db={}", shell_single_quote(database)),
        }
    }

    fn require_archive_format(format: &str) -> std::result::Result<(), ProviderError> {
        if format == ARCHIVE_FORMAT {
            Ok(())
        } else {
            Err(ProviderError::UnsupportedFormat(format.to_string()))
        }
    }
}

fn files_have_same_bytes(left: &std::path::Path, right: &std::path::Path) -> std::io::Result<bool> {
    use std::io::Read;

    let (left_file, right_file) = (std::fs::File::open(left)?, std::fs::File::open(right)?);
    if left_file.metadata()?.len() != right_file.metadata()?.len() {
        return Ok(false);
    }
    let (mut left_reader, mut right_reader) = (
        std::io::BufReader::new(left_file),
        std::io::BufReader::new(right_file),
    );
    let (mut left_chunk, mut right_chunk) = ([0u8; 65536], [0u8; 65536]);
    loop {
        let read = left_reader.read(&mut left_chunk)?;
        if read == 0 {
            return Ok(true);
        }
        right_reader.read_exact(&mut right_chunk[..read])?;
        if left_chunk[..read] != right_chunk[..read] {
            return Ok(false);
        }
    }
}

impl Default for MongodbProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DatabaseProvider for MongodbProvider {
    fn name(&self) -> &str {
        NAME
    }

    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        Self::server_uri(params, Self::database(params))
    }

    fn supported_versions(&self) -> Vec<String> {
        vec!["7.0".into()]
    }

    fn supported_features(&self) -> Vec<SupportedFeature> {
        vec![
            SupportedFeature {
                id: "schema".into(),
                description: "Collections and sampled field paths, schema-aware history.".into(),
            },
            SupportedFeature {
                id: "import".into(),
                description: "Restore a mongodump archive into MongoDB.".into(),
            },
            SupportedFeature {
                id: "export".into(),
                description: "Dump the repository database to a mongodump archive.".into(),
            },
        ]
    }

    fn supported_export_formats(&self) -> Vec<DataFormat> {
        vec![DataFormat {
            id: ARCHIVE_FORMAT.into(),
            description: "Gzip-compressed mongodump archive of the repository database.".into(),
            file_extension: ".archive.gz".into(),
        }]
    }

    fn supported_import_formats(&self) -> Vec<DataFormat> {
        vec![DataFormat {
            id: ARCHIVE_FORMAT.into(),
            description: "mongodump archive, gzip-compressed when the file name ends in .gz."
                .into(),
            file_extension: ".archive".into(),
        }]
    }

    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        let mut command = std::process::Command::new("mongosh");
        command.arg(Self::server_uri(params, Self::database(params))?);
        if let Some(query) = query {
            command.arg("--quiet").arg("--eval").arg(query);
        }
        Ok(command)
    }

    fn engine_owned_paths(&self) -> &'static [&'static str] {
        &[
            "diagnostic.data/",
            "journal/",
            "mongod.lock",
            "WiredTiger.lock",
            "WiredTiger.turtle",
            "WiredTiger.wt",
            "WiredTigerHS.wt",
            "sizeStorer.wt",
        ]
    }

    fn holds_same_data(
        &self,
        _relative_path: &str,
        committed: &std::path::Path,
        current: &std::path::Path,
    ) -> bool {
        files_have_same_bytes(committed, current).unwrap_or(false)
    }

    fn container(&self) -> Option<&dyn ContainerProvider> {
        Some(self)
    }
}

impl ContainerProvider for MongodbProvider {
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
        Ok(vec![format!(
            "{IN_INSTANCE_MONGOSH} --eval {}",
            shell_single_quote(&format!("{AUTHENTICATE} db.adminCommand({{ fsync: 1 }})"))
        )])
    }

    fn data_dir_owner(&self) -> Option<&'static str> {
        Some("mongodb:mongodb")
    }

    fn container_startup_probes(&self) -> &'static [&'static str] {
        &[PING_PROBE]
    }

    fn query_in_instance_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<String, ProviderError> {
        if sql.trim().is_empty() {
            return Err(ProviderError::InvalidParams("empty query".into()));
        }
        Ok(format!(
            "{IN_INSTANCE_MONGOSH} {} --eval {}",
            Self::in_instance_database_argument(database),
            shell_single_quote(&format!("{AUTHENTICATE}\n{sql}"))
        ))
    }

    fn query_in_instance_stdin_command(
        &self,
        sql: &str,
        database: Option<&str>,
    ) -> std::result::Result<StdinCommand, ProviderError> {
        if sql.trim().is_empty() {
            return Err(ProviderError::InvalidParams("empty query".into()));
        }
        Ok(StdinCommand {
            command: format!(
                "{IN_INSTANCE_MONGOSH} {} --eval \"$(cat)\"",
                Self::in_instance_database_argument(database)
            ),
            stdin: format!("{AUTHENTICATE}\n{sql}"),
        })
    }

    fn export_spec(
        &self,
        params: &ConnectionParams,
        format: &str,
    ) -> std::result::Result<ExportSpec, ProviderError> {
        Self::require_archive_format(format)?;
        let server = Self::sidecar_server(params);
        let scope = Self::dump_scope(params);
        let command = format!(
            "set -eu\n{SIDECAR_PASSWORD_FILE}mongodump {server} --archive=/data/{DUMP_FILENAME} --gzip{scope}"
        );
        Ok(ExportSpec {
            definition: self.credentialed_sidecar(params)?,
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
        Self::require_archive_format(format)?;
        let server = Self::sidecar_server(params);
        let archive = shell_single_quote(&format!("/data/{input_filename}"));
        let gzip = if input_filename.ends_with(".gz") {
            " --gzip"
        } else {
            ""
        };
        let command = format!(
            "set -eu\n{SIDECAR_PASSWORD_FILE}mongorestore {server} --archive={archive}{gzip} \
             --stopOnError --nsExclude='admin.*' --nsExclude='config.*' --nsExclude='local.*'"
        );
        Ok(ImportSpec {
            definition: self.credentialed_sidecar(params)?,
            command,
            input_filename: input_filename.to_string(),
            on_failure: FailedImport::KeepsWhatWasLoaded,
        })
    }

    fn import_in_instance(
        &self,
        format: &str,
        input_filename: &str,
    ) -> std::result::Result<Option<InInstanceImport>, ProviderError> {
        Self::require_archive_format(format)?;
        let gzip = if input_filename.ends_with(".gz") {
            " --gzip"
        } else {
            ""
        };
        // `--archive` with no file reads the archive from standard input.
        Ok(Some(InInstanceImport {
            on_failure: FailedImport::KeepsWhatWasLoaded,
            command: format!(
                "{SIDECAR_PASSWORD_FILE}mongorestore {IN_INSTANCE_TOOL_SERVER} {SIDECAR_CREDENTIALS} \
                 --archive{gzip} --stopOnError --nsExclude='admin.*' --nsExclude='config.*' --nsExclude='local.*'"
            ),
        }))
    }

    fn export_in_instance(
        &self,
        format: &str,
    ) -> std::result::Result<Option<InInstanceExport>, ProviderError> {
        Self::require_archive_format(format)?;
        // The sidecar's scope, read from the container's own environment:
        // the whole server for the admin database, else that database.
        // `--archive` with no file writes the archive to standard output.
        Ok(Some(InInstanceExport {
            command: format!(
                "{SIDECAR_PASSWORD_FILE}if [ \"${{{ENV_DB}:-{DEFAULT_DB}}}\" = {DEFAULT_DB} ]; then set --; \
                 else set -- --db=\"${ENV_DB}\"; fi\n\
                 mongodump {IN_INSTANCE_TOOL_SERVER} {SIDECAR_CREDENTIALS} --archive --gzip \"$@\""
            ),
            output_filename: DUMP_FILENAME.into(),
        }))
    }

    fn schema_extraction_spec(
        &self,
        _params: &ConnectionParams,
    ) -> std::result::Result<Option<SchemaExtractionSpec>, ProviderError> {
        let command = format!(
            "{IN_INSTANCE_MONGOSH} --file /dev/stdin <<'GFS_MONGODB_SCHEMA_EOF'\n\
             {AUTHENTICATE}\n{SCHEMA_SCRIPT}\nGFS_MONGODB_SCHEMA_EOF"
        );
        Ok(Some(SchemaExtractionSpec {
            definition: ComputeDefinition {
                data_dir: PathBuf::from("/tmp"),
                ..self.tool_sidecar()
            },
            command,
        }))
    }
}

pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(MongodbProvider::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inside the database's container: loopback, the archive on stdin and
    /// stdout, and the password through a config file, never the command line.
    #[test]
    fn in_instance_commands_use_loopback_and_the_standard_streams() {
        let p = MongodbProvider::new();
        let import = p
            .import_in_instance("archive", "dump.archive.gz")
            .unwrap()
            .unwrap();
        assert!(
            import
                .command
                .contains("mongorestore --host=127.0.0.1 --port=27017"),
            "{}",
            import.command
        );
        assert!(
            import.command.contains(" --archive --gzip "),
            "{}",
            import.command
        );
        assert!(
            import.command.contains(" --stopOnError "),
            "{}",
            import.command
        );
        assert!(!import.command.contains("/data/"), "{}", import.command);
        assert!(!import.command.contains("--password"), "{}", import.command);
        let plain = p
            .import_in_instance("archive", "dump.archive")
            .unwrap()
            .unwrap();
        assert!(!plain.command.contains("--gzip"), "{}", plain.command);

        let export = p.export_in_instance("archive").unwrap().unwrap();
        assert!(
            export
                .command
                .contains("mongodump --host=127.0.0.1 --port=27017"),
            "{}",
            export.command
        );
        assert!(
            export.command.contains("--archive --gzip"),
            "{}",
            export.command
        );
        let dump = export.command.lines().last().unwrap();
        assert!(!dump.contains('>'), "writes stdout: {dump}");
        assert_eq!(export.output_filename, DUMP_FILENAME);
        assert!(p.import_in_instance("sql", "x.sql").is_err());
        assert!(p.export_in_instance("sql").is_err());
    }

    /// The export's scope follows the container's database the way the
    /// sidecar's follows the repository's: everything for admin.
    #[cfg(unix)]
    #[test]
    fn the_in_instance_export_scope_follows_the_container_database() {
        let command = MongodbProvider::new()
            .export_in_instance("archive")
            .unwrap()
            .unwrap()
            .command;
        let scope_of = |database: Option<&str>| {
            let script = command.replace("mongodump ", "printf '%s|' ");
            let mut run = std::process::Command::new("sh");
            run.arg("-c")
                .arg(script)
                .env("MONGO_INITDB_ROOT_PASSWORD", "pw");
            match database {
                Some(name) => run.env(ENV_DB, name),
                None => run.env_remove(ENV_DB),
            };
            let output = run.output().unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        assert!(!scope_of(None).contains("--db="), "{}", scope_of(None));
        assert!(!scope_of(Some("admin")).contains("--db="));
        assert!(
            scope_of(Some("crm")).contains("--db=crm|"),
            "{}",
            scope_of(Some("crm"))
        );
    }

    fn params_with(user: &str, password: &str, database: &str) -> ConnectionParams {
        ConnectionParams {
            host: "db.example.com".to_string(),
            port: 37017,
            env: vec![
                (ENV_USER.to_string(), user.to_string()),
                (ENV_PASSWORD.to_string(), password.to_string()),
                (ENV_DB.to_string(), database.to_string()),
            ],
        }
    }

    #[test]
    fn the_definition_matches_the_contract_image_port_and_data_dir() {
        let definition = MongodbProvider::new().definition();

        assert_eq!(definition.image, "mongo:7.0");
        assert_eq!(definition.ports[0].compute_port, 27017);
        assert_eq!(definition.data_dir, PathBuf::from("/data/db"));
        let names: Vec<_> = definition.env.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"MONGO_INITDB_ROOT_USERNAME"));
        assert!(names.contains(&"MONGO_INITDB_ROOT_PASSWORD"));
    }

    #[test]
    fn the_definition_leaves_the_root_password_to_be_generated_at_init() {
        let definition = MongodbProvider::new().definition();
        let password = definition
            .env
            .iter()
            .find(|variable| variable.name == "MONGO_INITDB_ROOT_PASSWORD")
            .unwrap();

        assert_eq!(password.default, None);
    }

    #[test]
    fn the_pod_profile_is_declared_by_the_provider_and_keeps_the_root_entrypoint() {
        let profile = MongodbProvider::new().definition().profile;

        assert_eq!(profile.name_prefix.as_deref(), Some("gfs-mongodb"));
        assert_eq!(profile.run_as, None);
        assert_eq!(profile.readiness_command, None);
        assert_eq!(profile.host_user_group, None);
    }

    #[test]
    fn connection_string_without_a_password_is_refused() {
        let params = ConnectionParams {
            host: "localhost".to_string(),
            port: 27017,
            env: vec![],
        };

        let result = MongodbProvider::new().connection_string(&params);

        assert!(matches!(
            result,
            Err(ProviderError::MissingEnvVar(name)) if name == "MONGO_INITDB_ROOT_PASSWORD"
        ));
    }

    #[test]
    fn query_client_without_a_password_is_refused() {
        let result =
            MongodbProvider::new().query_client_command(&ConnectionParams::default(), None);

        assert!(matches!(result, Err(ProviderError::MissingEnvVar(_))));
    }

    #[test]
    fn connection_string_uses_the_container_env_and_escapes_the_password() {
        let params = params_with("app", "p@ss/word:1", "crm");

        assert_eq!(
            MongodbProvider::new().connection_string(&params).unwrap(),
            "mongodb://app:p%40ss%2Fword%3A1@db.example.com:37017/crm?authSource=admin"
        );
    }

    #[test]
    fn name_port_owner_and_signal() {
        let provider = MongodbProvider::new();

        assert_eq!(provider.name(), "mongodb");
        assert_eq!(provider.default_port(), 27017);
        assert_eq!(provider.data_dir_owner(), Some("mongodb:mongodb"));
        assert_eq!(provider.default_signal(), SIGTERM);
        assert_eq!(provider.supported_versions(), vec!["7.0".to_string()]);
    }

    #[test]
    fn the_provider_is_container_backed_and_not_embedded() {
        let provider = MongodbProvider::new();

        assert!(provider.container().is_some());
        assert!(provider.local_engine().is_none());
        assert!(provider.requires_compute());
    }

    #[test]
    fn the_startup_probe_pings_with_the_root_credentials() {
        let probes = MongodbProvider::new().container_startup_probes();

        assert_eq!(probes.len(), 1);
        assert!(probes[0].contains("mongosh"));
        assert!(probes[0].contains("process.env.MONGO_INITDB_ROOT_PASSWORD"));
        assert!(probes[0].contains("ping: 1"));
    }

    #[test]
    fn no_in_instance_command_expands_the_password_into_an_argument() {
        let provider = MongodbProvider::new();
        let params = params_with("root", "pw", "crm");
        let commands = [
            provider.container_startup_probes()[0].to_string(),
            provider.prepare_for_snapshot(&params).unwrap()[0].clone(),
            provider
                .query_in_instance_command("db.t.find()", None)
                .unwrap(),
            provider
                .query_in_instance_stdin_command("db.t.find()", None)
                .unwrap()
                .command,
            provider
                .schema_extraction_spec(&params)
                .unwrap()
                .unwrap()
                .command,
            provider.export_spec(&params, "archive").unwrap().command,
            provider
                .import_spec(&params, "archive", "shop.archive")
                .unwrap()
                .command,
        ];

        for command in commands {
            assert!(!command.contains("-p "), "{command}");
            assert!(!command.contains("--password"), "{command}");
            assert!(!command.contains("mongodb://"), "{command}");
        }
    }

    #[test]
    fn preparing_a_snapshot_flushes_the_data_files_without_leaving_a_lock_behind() {
        let commands = MongodbProvider::new()
            .prepare_for_snapshot(&ConnectionParams::default())
            .unwrap();

        assert_eq!(commands.len(), 1);
        assert!(commands[0].contains("fsync: 1"));
        assert!(!commands[0].contains("lock"));
    }

    #[test]
    fn query_client_connects_with_the_connection_string_and_evaluates_the_query() {
        let params = params_with("root", "pw", "crm");

        let command = MongodbProvider::new()
            .query_client_command(&params, Some("db.customers.find()"))
            .unwrap();

        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(command.get_program(), "mongosh");
        assert_eq!(
            args,
            vec![
                "mongodb://root:pw@db.example.com:37017/crm?authSource=admin",
                "--quiet",
                "--eval",
                "db.customers.find()"
            ]
        );
    }

    #[test]
    fn query_client_without_a_query_opens_the_interactive_shell() {
        let command = MongodbProvider::new()
            .query_client_command(&params_with("root", "pw", "crm"), None)
            .unwrap();

        assert_eq!(command.get_args().count(), 1);
    }

    #[test]
    fn in_instance_query_authenticates_with_the_container_env_and_quotes_the_script() {
        let command = MongodbProvider::new()
            .query_in_instance_command("db.t.find({a: 'x'})", Some("crm"))
            .unwrap();

        assert!(command.contains("process.env.MONGO_INITDB_ROOT_PASSWORD"));
        assert!(command.contains("'crm'"));
        assert!(command.ends_with("\ndb.t.find({a: '\\''x'\\''})'"));
    }

    #[test]
    fn in_instance_query_defaults_to_the_initial_database() {
        let command = MongodbProvider::new()
            .query_in_instance_command("db.t.countDocuments()", None)
            .unwrap();

        assert!(command.contains("\"${MONGO_INITDB_DATABASE:-admin}\""));
    }

    #[test]
    fn in_instance_stdin_query_reads_the_script_from_stdin() {
        let command = MongodbProvider::new()
            .query_in_instance_stdin_command("db.t.find()", None)
            .unwrap();

        assert_eq!(command.stdin, format!("{AUTHENTICATE}\ndb.t.find()"));
        assert!(command.command.ends_with("--eval \"$(cat)\""));
    }

    #[test]
    fn an_empty_query_is_rejected() {
        let provider = MongodbProvider::new();

        assert!(provider.query_in_instance_command("  ", None).is_err());
        assert!(provider.query_in_instance_stdin_command("", None).is_err());
    }

    #[test]
    fn schema_extraction_prints_every_section_the_parser_expects() {
        let spec = MongodbProvider::new()
            .schema_extraction_spec(&ConnectionParams::default())
            .unwrap()
            .expect("mongodb extracts its schema");

        for marker in [
            "GFS_SCHEMA_VERSION",
            "GFS_SCHEMA_SCHEMAS",
            "GFS_SCHEMA_TABLES",
            "GFS_SCHEMA_COLUMNS",
        ] {
            assert!(spec.command.contains(marker), "missing {marker}");
        }
        assert!(spec.command.contains("--file /dev/stdin"));
        assert!(spec.command.contains(AUTHENTICATE));
    }

    #[test]
    fn export_dumps_a_compressed_archive_of_the_repository_database() {
        let spec = MongodbProvider::new()
            .export_spec(&params_with("root", "pw", "crm"), "archive")
            .unwrap();

        assert_eq!(spec.output_filename, "dump.archive.gz");
        assert!(spec.command.contains("mongodump"));
        assert!(
            spec.command
                .contains("--archive=/data/dump.archive.gz --gzip")
        );
        assert!(spec.command.contains("--db='crm'"));
        assert!(!spec.command.contains("nsExclude"));
        assert!(
            spec.command
                .contains("--host='db.example.com' --port=37017")
        );
        assert_eq!(spec.definition.image, "mongo:7.0");
    }

    #[test]
    fn export_and_import_hand_the_password_to_the_sidecar_env_and_never_to_the_command() {
        let provider = MongodbProvider::new();
        let params = params_with("root", "pw-never-in-argv", "crm");

        let export = provider.export_spec(&params, "archive").unwrap();
        let import = provider
            .import_spec(&params, "archive", "shop.archive")
            .unwrap();

        for (command, definition) in [
            (&export.command, &export.definition),
            (&import.command, &import.definition),
        ] {
            assert!(!command.contains("pw-never-in-argv"));
            assert!(command.contains("--config=\"$config\""));
            assert!(definition.env.iter().any(|variable| {
                variable.name == "MONGO_INITDB_ROOT_PASSWORD"
                    && variable.default.as_deref() == Some("pw-never-in-argv")
            }));
        }
    }

    #[test]
    fn export_without_a_password_is_refused() {
        let result = MongodbProvider::new().export_spec(&ConnectionParams::default(), "archive");

        assert!(matches!(result, Err(ProviderError::MissingEnvVar(_))));
    }

    #[test]
    fn export_without_a_user_database_dumps_every_database() {
        let spec = MongodbProvider::new()
            .export_spec(&params_with("root", "pw", "admin"), "archive")
            .unwrap();

        assert!(!spec.command.contains("--db"));
    }

    #[test]
    fn export_refuses_unknown_formats() {
        let result = MongodbProvider::new().export_spec(&ConnectionParams::default(), "sql");

        assert!(matches!(result, Err(ProviderError::UnsupportedFormat(f)) if f == "sql"));
    }

    #[test]
    fn import_decompresses_only_archives_named_gz() {
        let provider = MongodbProvider::new();
        let params = params_with("root", "pw", "crm");

        let plain = provider
            .import_spec(&params, "archive", "shop.archive")
            .unwrap();
        let compressed = provider
            .import_spec(&params, "archive", "shop.archive.gz")
            .unwrap();

        assert!(plain.command.contains("mongorestore"));
        // Without it mongorestore skips a document it cannot insert and exits 0.
        assert!(
            plain.command.contains(" --stopOnError "),
            "{}",
            plain.command
        );
        assert!(plain.command.contains("--archive='/data/shop.archive'"));
        assert!(!plain.command.contains("--gzip"));
        assert!(
            compressed
                .command
                .contains("--archive='/data/shop.archive.gz' --gzip")
        );
        assert_eq!(compressed.input_filename, "shop.archive.gz");
    }

    #[test]
    fn import_refuses_unknown_formats() {
        let result =
            MongodbProvider::new().import_spec(&ConnectionParams::default(), "csv", "a.csv");

        assert!(matches!(result, Err(ProviderError::UnsupportedFormat(f)) if f == "csv"));
    }

    #[test]
    fn export_and_import_advertise_the_archive_format() {
        let provider = MongodbProvider::new();

        assert_eq!(provider.supported_export_formats()[0].id, "archive");
        assert_eq!(provider.supported_import_formats()[0].id, "archive");
        assert!(provider.feature_description("schema").is_some());
    }

    #[test]
    fn files_a_clean_shutdown_rewrites_are_engine_owned_but_collection_data_is_not() {
        let owned = MongodbProvider::new().engine_owned_paths();

        assert!(owned.contains(&"WiredTiger.turtle"));
        assert!(owned.contains(&"diagnostic.data/"));
        assert!(owned.contains(&"mongod.lock"));
        assert!(!owned.iter().any(|path| path.starts_with("collection-")));
        assert!(!owned.iter().any(|path| path.starts_with("index-")));
    }

    #[test]
    fn a_file_rewritten_with_the_same_bytes_by_a_clean_shutdown_holds_the_same_data() {
        let directory = tempfile::tempdir().unwrap();
        let committed = directory.path().join("committed.wt");
        let current = directory.path().join("current.wt");
        std::fs::write(&committed, vec![7u8; 200_000]).unwrap();
        std::fs::write(&current, vec![7u8; 200_000]).unwrap();

        assert!(MongodbProvider::new().holds_same_data("collection-0.wt", &committed, &current));
    }

    #[test]
    fn a_file_whose_bytes_differ_or_that_cannot_be_read_is_user_data() {
        let directory = tempfile::tempdir().unwrap();
        let committed = directory.path().join("committed.wt");
        let changed = directory.path().join("changed.wt");
        let shorter = directory.path().join("shorter.wt");
        let missing = directory.path().join("missing.wt");
        std::fs::write(&committed, vec![7u8; 100_000]).unwrap();
        let mut bytes = vec![7u8; 100_000];
        bytes[99_999] = 8;
        std::fs::write(&changed, bytes).unwrap();
        std::fs::write(&shorter, vec![7u8; 99_999]).unwrap();
        let provider = MongodbProvider::new();

        assert!(!provider.holds_same_data("collection-0.wt", &committed, &changed));
        assert!(!provider.holds_same_data("collection-0.wt", &committed, &shorter));
        assert!(!provider.holds_same_data("collection-0.wt", &committed, &missing));
    }

    #[test]
    fn register_adds_the_provider_under_its_name() {
        let registry =
            gfs_domain::ports::database_provider::InMemoryDatabaseProviderRegistry::new();

        register(&registry).unwrap();

        assert!(registry.get("mongodb").is_some());
    }
}
