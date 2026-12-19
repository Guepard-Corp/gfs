//! DuckDB provider: a file-backed analytical database that needs no compute
//! instance.
//!
//! Like SQLite, DuckDB is a library, not a server: the database is one file
//! (plus a `.wal` while uncheckpointed writes exist) written by whatever process
//! opened it, typically the user's own application. Every operation GFS
//! performs runs in this process through the engine linked in by the `duckdb`
//! crate's `bundled` feature, pinned by `Cargo.lock`, for the same two reasons
//! as SQLite: the recorded engine version is reproducible, and nothing has to
//! be installed on the host.
//!
//! **One engine, two file formats.** The linked engine is DuckDB 2.0. A binary
//! can link only one DuckDB (`libduckdb-sys` declares `links = "duckdb"`), and
//! 2.0 is the one that reads both: it opens files written by 1.x and keeps
//! their storage version when it writes to them, while 1.x cannot open a file
//! in the 2.0 format. So this provider serves databases of the 1.5 line (the
//! last 1.x) and of 2.0, and the property everything here must preserve is that
//! GFS never upgrades a 1.x file — the user's 1.x application would lose its
//! database.
//!
//! **Snapshot consistency comes from DuckDB's process lock.** DuckDB allows one
//! read-write process, or any number of read-only ones, and enforces it with an
//! OS file lock. [`LocalEngine::prepare_for_snapshot`] opens the file
//! read-write, checkpoints, and holds it open while the storage layer copies.
//! The consequence differs from SQLite and is worth stating: while the user's
//! application has the database open read-write, GFS cannot open it at all, so
//! a commit is refused as busy rather than proceeding alongside the writer.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gfs_domain::ports::database_provider::{
    ConnectionParams, DatabaseProvider, DatabaseProviderRegistry, LocalEngine, ProviderError,
    Result, SnapshotGuard, SupportedFeature,
};

use crate::duckdb_schema::{
    COLUMNS_QUERY, DDL_QUERY, SCHEMAS_QUERY, TABLES_QUERY, VERSION_QUERY, schema_queries,
};
use crate::embedded_file::{FileLayout, Located, refuse_unlisted_dot_command, resolved};

const NAME: &str = "duckdb";

/// Filename of the database inside the workspace data directory.
pub const DB_FILENAME: &str = "db.duckdb";

/// Escape hatch naming the database file outright; see [`FileLayout`].
pub const ENV_DB_PATH: &str = "GFS_DUCKDB_DB_PATH";

/// Optional create-time block size, requested at `gfs init`.
///
/// DuckDB fixes a file's block size when the file is created and cannot change
/// it afterwards. GFS does not create the embedded file — the user's own
/// process does — so the only moment this can be applied is `init`, by laying
/// down an empty file. Carried to [`LocalEngine::initialize`] through
/// [`ConnectionParams`].
pub const ENV_BLOCK_SIZE: &str = "GFS_DUCKDB_BLOCK_SIZE";

/// The DuckDB line the repository was initialised for (`--database-version`),
/// passed to [`LocalEngine::initialize`] so the file it lays down is one that
/// line can open.
pub const ENV_VERSION: &str = "GFS_DUCKDB_VERSION";

/// The storage format a file GFS creates for `version` must carry. The linked
/// 2.0 engine writes `v2.0.0+` by default, which DuckDB 1.x refuses to open.
fn storage_version_for(version: Option<&str>) -> Option<&'static str> {
    match version {
        Some("1.5") => Some("v1.5.0"),
        _ => None,
    }
}

const LAYOUT: FileLayout = FileLayout {
    engine: "DuckDB",
    filename: DB_FILENAME,
    env_override: ENV_DB_PATH,
    is_database: is_duckdb_database,
};

/// Whether `path` is a DuckDB database, by its header rather than its name.
///
/// A DuckDB file starts with an 8-byte checksum followed by the magic `DUCK`.
/// The `.wal` sidecar has no such header, so it is never mistaken for the
/// database, and a database under any name is still found.
fn is_duckdb_database(path: &Path) -> bool {
    use std::io::Read;
    if !path.is_file() {
        return false;
    }
    // Closing a file drops every POSIX lock this process holds on it.
    if held_connections().contains_key(&resolved(path)) {
        return true;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 12];
    f.read_exact(&mut header).is_ok() && &header[8..12] == b"DUCK"
}

/// DuckDB database provider. Implements [`DatabaseProvider`] without requiring
/// a compute instance.
#[derive(Debug, Clone, Default)]
pub struct DuckdbProvider;

impl DuckdbProvider {
    pub fn new() -> Self {
        Self
    }

    fn resolve(params: &ConnectionParams) -> std::result::Result<Located, ProviderError> {
        LAYOUT.resolve(params)
    }

    fn db_path(params: &ConnectionParams) -> std::result::Result<PathBuf, ProviderError> {
        Ok(LAYOUT.resolve(params)?.into_path())
    }

    /// Open the database in this process.
    ///
    /// Extension auto-install and auto-load are off on every connection: a
    /// database file is the user's data, and reading its catalog must never
    /// make GFS download or load code because the file mentions an extension.
    fn open(path: &Path, read_only: bool) -> duckdb::Result<duckdb::Connection> {
        let mode = if read_only {
            duckdb::AccessMode::ReadOnly
        } else {
            duckdb::AccessMode::ReadWrite
        };
        let config = duckdb::Config::default()
            .access_mode(mode)?
            .with("autoinstall_known_extensions", "false")?
            .with("autoload_known_extensions", "false")?;
        duckdb::Connection::open_with_flags(path, config)
    }

    /// Run one schema query, which returns a single text value.
    fn scalar(conn: &duckdb::Connection, sql: &str) -> std::result::Result<String, ProviderError> {
        conn.query_row(sql, [], |r| r.get::<_, String>(0))
            .map_err(|e| ProviderError::InvalidParams(format!("schema query failed: {e}")))
    }
}

impl DatabaseProvider for DuckdbProvider {
    fn name(&self) -> &str {
        NAME
    }

    /// DuckDB runs in-process against a file. No container, no VM.
    fn local_engine(&self) -> Option<&dyn LocalEngine> {
        Some(self)
    }

    fn connection_string(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        // The absolute-path form duckdb_engine (SQLAlchemy) accepts.
        Ok(format!("duckdb:///{}", Self::db_path(params)?.display()))
    }

    /// The storage-format families a workspace database may be in: the last
    /// 1.x line and 2.0. The linked 2.0 engine reads and commits both, and
    /// leaves a 1.x file in the 1.x format.
    fn supported_versions(&self) -> Vec<String> {
        vec!["1.5".into(), "2.0".into()]
    }

    fn supported_features(&self) -> Vec<SupportedFeature> {
        vec![SupportedFeature {
            id: "schema".into(),
            description: "Schema and DDL inspection".into(),
        }]
    }

    fn schema_extraction_queries(&self) -> std::collections::HashMap<String, String> {
        schema_queries()
    }

    fn query_client_command(
        &self,
        params: &ConnectionParams,
        query: Option<&str>,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        // `gfs query` is the only thing that needs a host `duckdb` CLI.
        // Everything GFS does on its own behalf runs through the linked engine.
        let mut cmd = std::process::Command::new("duckdb");
        // A script on stdin otherwise runs on past a failing statement.
        if query.is_some() {
            cmd.arg("-bail");
        }
        cmd.arg(Self::db_path(params)?);
        Ok(cmd)
    }

    fn confined_query_client_command(
        &self,
        params: &ConnectionParams,
        query: &str,
    ) -> std::result::Result<std::process::Command, ProviderError> {
        refuse_unlisted_dot_command("duckdb", query)?;
        if let Ok(version) = std::process::Command::new("duckdb")
            .arg("--version")
            .output()
        {
            let version = String::from_utf8_lossy(&version.stdout);
            if !safe_mode_locks_the_configuration(&version) {
                return Err(ProviderError::InvalidParams(format!(
                    "queries here need the duckdb client 1.5 or later, whose safe mode cannot \
                     write files; this host has {}",
                    version.trim()
                )));
            }
        }
        let mut cmd = std::process::Command::new("duckdb");
        cmd.args(["-safe", "-bail"]).arg(Self::db_path(params)?);
        Ok(cmd)
    }
}

fn safe_mode_locks_the_configuration(version: &str) -> bool {
    let mut parts = version
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    version >= (1, 5)
}

/// In-process execution against the linked DuckDB engine.
impl LocalEngine for DuckdbProvider {
    /// Read the catalog through a read-only connection and emit the delimited
    /// payload the shared parser consumes.
    ///
    /// A repository initialised but never written to has no database yet; that
    /// is an empty schema, not an error, so the first `gfs commit` succeeds.
    fn extract_schema(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<String, ProviderError> {
        let Located::Existing(path) = Self::resolve(params)? else {
            return Ok(render_sections(
                &engine_version()?,
                r#"[{"id":1,"name":"main","owner":"main"}]"#,
                "[]",
                "[]",
                "",
            ));
        };
        // A second open of a guarded file would drop the guard's lock on close.
        let guarded = held_connections()
            .get(&resolved(&path))
            .map(duckdb::Connection::try_clone);
        let conn = guarded
            .unwrap_or_else(|| Self::open(&path, true))
            .map_err(|e| open_failure(&path, e))?;
        let q = |sql: &str| Self::scalar(&conn, sql);
        Ok(render_sections(
            &q(VERSION_QUERY)?,
            &q(SCHEMAS_QUERY)?,
            &q(TABLES_QUERY)?,
            &q(COLUMNS_QUERY)?,
            &q(DDL_QUERY)?,
        ))
    }

    /// Lay down an empty database at the requested block size, if one was
    /// requested and no file exists yet.
    ///
    /// `block_size` is a create-time, immutable property of a DuckDB file, so it
    /// can only be set as the file is created. GFS normally leaves creation to
    /// the user's own process; when the user asks for a specific block size that
    /// is no longer possible, so an empty file carrying it is written here and
    /// the user's first open inherits the size. Without the option this is a
    /// no-op (the file is created as before), and an existing file is never
    /// rewritten — the user may be bringing their own database, whose block size
    /// is already fixed and whose contents must not be touched.
    ///
    /// The value is handed to DuckDB unchecked: DuckDB enforces "a power of two,
    /// at least 16384" itself, and its error is surfaced rather than
    /// reimplemented.
    fn initialize(&self, params: &ConnectionParams) -> std::result::Result<(), ProviderError> {
        let Some(block_size) = params
            .get_env(ENV_BLOCK_SIZE)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(());
        };
        let path = match Self::resolve(params)? {
            Located::Absent(p) => p,
            Located::Existing(_) => return Ok(()),
        };
        // ATTACH with BLOCK_SIZE creates the file; DETACH flushes and closes it
        // before the connection drops. The next open (the user's) finds a file
        // whose block size is already fixed.
        let conn = duckdb::Connection::open_in_memory().map_err(|e| {
            ProviderError::InvalidParams(format!("cannot start the DuckDB engine: {e}"))
        })?;
        let quoted = path.display().to_string().replace('\'', "''");
        let storage = storage_version_for(params.get_env(ENV_VERSION))
            .map(|v| format!(", STORAGE_VERSION '{v}'"))
            .unwrap_or_default();
        conn.execute_batch(&format!(
            "ATTACH '{quoted}' AS gfs_init (BLOCK_SIZE {block_size}{storage}); DETACH gfs_init"
        ))
        .map_err(|e| {
            ProviderError::InvalidParams(format!(
                "cannot create '{}' with block_size {block_size}: {e}",
                path.display()
            ))
        })
    }

    /// Open the database read-write, fold the WAL in, and keep it open.
    ///
    /// Holding the read-write connection IS the quiesce: DuckDB's file lock
    /// admits one read-write process, so for as long as the guard lives no
    /// other process can open the database to write it. `CHECKPOINT` first
    /// writes the `.wal` back into the main file, so the snapshot is one
    /// self-contained file rather than a file and a log copied separately.
    ///
    /// Checkpointing a 1.x file with the 2.0 engine keeps the file's storage
    /// version; that is the property a 1.x user depends on, and the tests
    /// check it against the file header and against a real 1.x engine.
    fn prepare_for_snapshot(
        &self,
        params: &ConnectionParams,
    ) -> std::result::Result<Option<Box<dyn SnapshotGuard>>, ProviderError> {
        let path = match Self::resolve(params)? {
            Located::Absent(_) => return Ok(None),
            Located::Existing(p) => p,
        };
        let conn = Self::open(&path, false).map_err(|e| open_failure(&path, e))?;
        conn.execute_batch("CHECKPOINT").map_err(|e| {
            ProviderError::InvalidParams(format!(
                "cannot checkpoint '{}' before the snapshot: {e}",
                path.display()
            ))
        })?;
        // Open for writing on Windows, DuckDB shares the file with nobody, so the
        // snapshot could not copy it. Read-only still keeps every writer out.
        #[cfg(windows)]
        let conn = {
            drop(conn);
            Self::open(&path, true).map_err(|e| open_failure(&path, e))?
        };
        let database = resolved(&path);
        held_connections().insert(database.clone(), conn);
        Ok(Some(Box::new(DuckdbSnapshotGuard { database })))
    }
}

/// The linked engine's version, from a throwaway in-memory database.
fn engine_version() -> std::result::Result<String, ProviderError> {
    duckdb::Connection::open_in_memory()
        .and_then(|c| c.version())
        .map_err(|e| ProviderError::InvalidParams(format!("cannot start the DuckDB engine: {e}")))
}

/// Holds the database open read-write, and so locked against other
/// processes, for the duration of a storage snapshot. Dropping it closes the
/// connection, which releases the lock.
struct DuckdbSnapshotGuard {
    database: PathBuf,
}

impl Drop for DuckdbSnapshotGuard {
    fn drop(&mut self) {
        held_connections().remove(&self.database);
    }
}

type HeldConnections = std::collections::HashMap<PathBuf, duckdb::Connection>;

fn held_connections() -> std::sync::MutexGuard<'static, HeldConnections> {
    static HELD: std::sync::LazyLock<std::sync::Mutex<HeldConnections>> =
        std::sync::LazyLock::new(Default::default);
    HELD.lock().unwrap_or_else(|e| e.into_inner())
}

impl SnapshotGuard for DuckdbSnapshotGuard {
    fn describe(&self) -> String {
        "duckdb read-write file lock after CHECKPOINT".to_string()
    }
}

/// Distinguish "another process holds this database" from every other reason
/// it could not be opened.
///
/// Only the first may be snapshotted unquiesced under
/// `GFS_ALLOW_UNFROZEN_SNAPSHOT`; a corrupt or unreadable file must never be
/// reported as busy. DuckDB's C API reports both through the same error code,
/// so the lock conflict is recognised by its message: "Could not set lock on
/// file" since DuckDB 0.x, and "File is already open in" on Windows.
fn is_held_by_another_process(message: &str) -> bool {
    message.contains("Could not set lock on file") || message.contains("File is already open in")
}

fn open_failure(path: &Path, err: duckdb::Error) -> ProviderError {
    let message = err.to_string();
    if is_held_by_another_process(&message) {
        ProviderError::Busy(format!(
            "'{}' is open in another process. DuckDB allows one process to open a \
             database for writing, so GFS cannot read or quiesce it until that process \
             closes it: {message}",
            path.display()
        ))
    } else {
        ProviderError::InvalidParams(format!("cannot open '{}': {message}", path.display()))
    }
}

/// Assemble the delimited schema payload the shared parser expects.
fn render_sections(version: &str, schemas: &str, tables: &str, columns: &str, ddl: &str) -> String {
    format!(
        "GFS_SCHEMA_VERSION\n{version}\n\
         GFS_SCHEMA_SCHEMAS\n{schemas}\n\
         GFS_SCHEMA_TABLES\n{tables}\n\
         GFS_SCHEMA_COLUMNS\n{columns}\n\
         GFS_SCHEMA_DDL\n{ddl}\n"
    )
}

/// Registers the DuckDB provider in `registry` under the name `"duckdb"`.
pub fn register(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    registry.register(Arc::new(DuckdbProvider::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfs_domain::ports::database_provider::LOCAL_DATA_DIR_ENV;

    fn params_for_dir(dir: &Path) -> ConnectionParams {
        ConnectionParams {
            host: String::new(),
            port: 0,
            env: vec![(
                LOCAL_DATA_DIR_ENV.to_string(),
                dir.to_string_lossy().into_owned(),
            )],
        }
    }

    /// Run `sql` against `path` in this process and close it again.
    fn exec(path: &Path, sql: &str) {
        let conn = duckdb::Connection::open(path).expect("open");
        conn.execute_batch(sql).expect("exec");
    }

    /// Each `GFS_SCHEMA_*` marker with every line up to the next one, as the
    /// shared parser reads it; DDL spans many lines.
    fn sections(payload: &str) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::<String, Vec<&str>>::new();
        let mut key = String::new();
        for line in payload.lines() {
            if line.starts_with("GFS_SCHEMA_") {
                key = line.to_string();
                out.entry(key.clone()).or_default();
            } else {
                out.entry(key.clone()).or_default().push(line);
            }
        }
        out.into_iter().map(|(k, v)| (k, v.join("\n"))).collect()
    }

    fn json(payload: &str, key: &str) -> serde_json::Value {
        serde_json::from_str(&sections(payload)[key]).expect("section is JSON")
    }

    /// The storage version DuckDB itself reports for a file.
    fn storage_version(path: &Path) -> String {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS f (READ_ONLY)",
            path.display().to_string().replace('\'', "''")
        ))
        .unwrap();
        conn.query_row(
            "SELECT tags['storage_version'] FROM duckdb_databases() WHERE database_name = 'f'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    }

    // -- child process ------------------------------------------------------
    //
    // DuckDB's lock is an OS file lock, which POSIX scopes to the PROCESS: a
    // second open from another thread of the same process is not excluded. So
    // exclusion can only be observed from another process. The child is this
    // test binary re-run on the ignored test below.

    const CHILD_DB: &str = "GFS_DUCKDB_TEST_CHILD_DB";
    const CHILD_MODE: &str = "GFS_DUCKDB_TEST_CHILD_MODE";

    fn child(db: &Path, mode: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "duckdb::tests::child_process",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_DB, db)
        .env(CHILD_MODE, mode);
        cmd
    }

    #[test]
    fn a_confined_query_is_refused_dot_commands_that_reach_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let params = params_for_dir(dir.path());
        for escape in [".shell id", "SELECT 1;\n.output /tmp/x"] {
            let refused = DuckdbProvider::new().confined_query_client_command(&params, escape);
            assert!(
                matches!(refused, Err(ProviderError::InvalidParams(_))),
                "{escape}"
            );
        }
    }

    #[test]
    fn only_clients_whose_safe_mode_cannot_write_files_are_accepted() {
        for (version, accepted) in [
            ("v1.2.2 7c039464e4", false),
            ("v1.4.4 (Andium) 6ddac802ff", false),
            ("v1.5.0 (Variegata) 3a3967aa81", true),
            ("v1.5.6 (Variegata) 069cc9f9b5\n", true),
            ("v1.10.0", true),
            ("v2.0.0 (Name) 0123456789", true),
            ("", false),
        ] {
            assert_eq!(
                safe_mode_locks_the_configuration(version),
                accepted,
                "{version}"
            );
        }
    }

    /// Not a test: the other process for the lock tests. `try` exits 0 if it
    /// could open the database read-write, 3 if the lock refused it. `hold`
    /// opens it, writes `<db>.ready`, and keeps it open until `<db>.release`
    /// appears.
    #[test]
    #[ignore = "helper process for the lock tests"]
    fn child_process() {
        let (Ok(db), Ok(mode)) = (std::env::var(CHILD_DB), std::env::var(CHILD_MODE)) else {
            return;
        };
        let db = PathBuf::from(db);
        match (mode.as_str(), duckdb::Connection::open(&db)) {
            ("try", Ok(_)) => std::process::exit(0),
            ("try", Err(e)) if is_held_by_another_process(&e.to_string()) => std::process::exit(3),
            ("hold", Ok(_conn)) => {
                let marker = |ext: &str| PathBuf::from(format!("{}.{ext}", db.display()));
                std::fs::write(marker("ready"), "").unwrap();
                for _ in 0..3000 {
                    if marker("release").exists() {
                        std::process::exit(0);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                std::process::exit(4)
            }
            (_, r) => panic!("child: unexpected {mode} outcome: {:?}", r.err()),
        }
    }

    // -- registration -------------------------------------------------------

    #[test]
    fn registers_as_duckdb_and_needs_no_compute() {
        let p = DuckdbProvider::new();
        assert_eq!(p.name(), "duckdb");
        assert!(p.local_engine().is_some(), "duckdb runs in this process");
        assert!(p.container().is_none());
        assert!(!p.requires_compute());
        assert_eq!(p.supported_versions(), vec!["1.5", "2.0"]);
    }

    #[test]
    fn the_linked_engine_is_duckdb_2() {
        let version = engine_version().unwrap();
        assert!(version.starts_with("v2."), "linked engine is {version}");
    }

    #[test]
    fn connections_never_install_or_autoload_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        exec(&db, "CREATE TABLE t(i INTEGER)");
        for read_only in [true, false] {
            let conn = DuckdbProvider::open(&db, read_only).unwrap();
            let setting = |name: &str| -> bool {
                conn.query_row(&format!("SELECT current_setting('{name}')"), [], |r| {
                    r.get(0)
                })
                .unwrap()
            };
            assert!(
                !setting("autoinstall_known_extensions"),
                "read_only={read_only}"
            );
            assert!(
                !setting("autoload_known_extensions"),
                "read_only={read_only}"
            );
        }
    }

    // -- initialize (create-time block_size) --------------------------------

    /// Whether `path` reopens at `block_size`. A DuckDB file's block size is
    /// fixed at creation; reopening with a different one is the documented
    /// error ("block size parameter does not match the file's block size"), so
    /// a successful attach is proof the file carries exactly this size.
    fn reopens_at_block_size(path: &Path, block_size: u64) -> bool {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS probe (BLOCK_SIZE {block_size}); DETACH probe",
            path.display().to_string().replace('\'', "''")
        ))
        .is_ok()
    }

    fn params_with_block_size(dir: &Path, block_size: &str) -> ConnectionParams {
        let mut params = params_for_dir(dir);
        params
            .env
            .push((ENV_BLOCK_SIZE.to_string(), block_size.to_string()));
        params
    }

    #[test]
    fn initialize_lays_down_an_empty_file_at_the_requested_block_size() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        DuckdbProvider::new()
            .initialize(&params_with_block_size(dir.path(), "16384"))
            .unwrap();

        assert!(is_duckdb_database(&db), "initialize created a DuckDB file");
        assert!(
            reopens_at_block_size(&db, 16384),
            "the file was created at block_size 16384"
        );
        assert!(
            !reopens_at_block_size(&db, 262144),
            "a file at 16384 must refuse the default 262144, proving the size took"
        );
    }

    #[test]
    fn initialize_for_1_5_lays_down_a_file_duckdb_1x_can_open() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        let mut params = params_with_block_size(dir.path(), "16384");
        params
            .env
            .push((ENV_VERSION.to_string(), "1.5".to_string()));
        DuckdbProvider::new().initialize(&params).unwrap();

        let format = storage_version(&db);
        assert!(
            format.starts_with("v1."),
            "a 1.5 repository got a {format} file"
        );
        assert!(reopens_at_block_size(&db, 16384));
        if let Some(cli) = duckdb_1x_cli() {
            let out = std::process::Command::new(cli)
                .arg(&db)
                .args(["-c", "SELECT 1"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "DuckDB 1.x cannot open the file: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn initialize_for_2_0_keeps_the_2_0_format() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        let mut params = params_with_block_size(dir.path(), "16384");
        params
            .env
            .push((ENV_VERSION.to_string(), "2.0".to_string()));
        DuckdbProvider::new().initialize(&params).unwrap();

        assert!(storage_version(&db).starts_with("v2."));
    }

    #[test]
    fn initialize_without_a_block_size_creates_no_file() {
        let dir = tempfile::tempdir().unwrap();
        DuckdbProvider::new()
            .initialize(&params_for_dir(dir.path()))
            .unwrap();
        assert!(
            !dir.path().join(DB_FILENAME).exists(),
            "no block_size requested: creation is still the user's job"
        );
    }

    #[test]
    fn initialize_never_rewrites_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        // A plain file, as the user's own process would create it: default size.
        exec(&db, "CREATE TABLE t(i INTEGER)");
        let before = std::fs::read(&db).unwrap();

        DuckdbProvider::new()
            .initialize(&params_with_block_size(dir.path(), "16384"))
            .unwrap();

        assert!(
            std::fs::read(&db).unwrap() == before,
            "a bring-your-own database must be left byte-for-byte untouched"
        );
        assert!(
            reopens_at_block_size(&db, 262144),
            "an ordinary file keeps DuckDB's default block_size of 262144"
        );
    }

    // -- discovery ----------------------------------------------------------

    #[test]
    fn a_database_under_another_name_in_a_subdirectory_is_found() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        let db = dir.path().join("data/analytics.ddb");
        exec(&db, "CREATE TABLE t(i INTEGER)");
        let s = DuckdbProvider::new()
            .connection_string(&params_for_dir(dir.path()))
            .unwrap();
        assert!(Path::new(&s).ends_with("data/analytics.ddb"), "{s}");
    }

    #[test]
    fn the_wal_sidecar_and_other_files_are_not_mistaken_for_a_database() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("db.duckdb.wal"), b"not a database header").unwrap();
        std::fs::write(dir.path().join("notes.duckdb"), b"plain text").unwrap();
        assert!(!is_duckdb_database(&dir.path().join("db.duckdb.wal")));
        let p = DuckdbProvider::new();
        assert!(
            p.prepare_for_snapshot(&params_for_dir(dir.path()))
                .unwrap()
                .is_none(),
            "no database in the workspace: nothing to quiesce"
        );
    }

    #[test]
    fn two_databases_in_a_workspace_are_reported_not_guessed() {
        let dir = tempfile::tempdir().unwrap();
        exec(&dir.path().join("a.duckdb"), "CREATE TABLE t(i INTEGER)");
        exec(&dir.path().join("b.duckdb"), "CREATE TABLE t(i INTEGER)");
        let err = DuckdbProvider::new()
            .extract_schema(&params_for_dir(dir.path()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("2 DuckDB databases"), "{err}");
    }

    // -- schema -------------------------------------------------------------

    #[test]
    fn schema_before_the_first_write_is_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let payload = DuckdbProvider::new()
            .extract_schema(&params_for_dir(dir.path()))
            .unwrap();
        assert!(sections(&payload)["GFS_SCHEMA_VERSION"].starts_with("v2."));
        assert_eq!(json(&payload, "GFS_SCHEMA_TABLES"), serde_json::json!([]));
        assert_eq!(json(&payload, "GFS_SCHEMA_SCHEMAS")[0]["name"], "main");
    }

    #[test]
    fn schema_reports_keys_nullability_and_every_schema() {
        let dir = tempfile::tempdir().unwrap();
        exec(
            &dir.path().join(DB_FILENAME),
            "CREATE TABLE parent(a INTEGER, b INTEGER, PRIMARY KEY (a, b));
             CREATE TABLE child(id INTEGER PRIMARY KEY, email VARCHAR UNIQUE NOT NULL,
                                pa INTEGER, pb INTEGER, note VARCHAR,
                                FOREIGN KEY (pa, pb) REFERENCES parent(a, b));
             CREATE SCHEMA sales;
             CREATE TABLE sales.orders(x INTEGER, y INTEGER, UNIQUE (x, y));
             CREATE VIEW v AS SELECT id FROM child;",
        );
        let payload = DuckdbProvider::new()
            .extract_schema(&params_for_dir(dir.path()))
            .unwrap();

        let schemas = json(&payload, "GFS_SCHEMA_SCHEMAS");
        let names: Vec<&str> = schemas
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["main", "sales"]);

        let tables = json(&payload, "GFS_SCHEMA_TABLES");
        let table = |schema: &str, name: &str| {
            tables
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["schema"] == schema && t["name"] == name)
                .unwrap_or_else(|| panic!("table {schema}.{name} missing: {tables}"))
                .clone()
        };
        assert_eq!(tables.as_array().unwrap().len(), 3, "views are not tables");
        assert_eq!(
            table("main", "parent")["primary_keys"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let fks = table("main", "child")["relationships"].clone();
        let fks = fks.as_array().unwrap();
        assert_eq!(fks.len(), 2, "one entry per column pair: {fks:?}");
        assert_eq!(fks[0]["id"], fks[1]["id"], "a composite key shares one id");
        assert_eq!(fks[0]["target_table_name"], "parent");

        let columns = json(&payload, "GFS_SCHEMA_COLUMNS");
        let column = |table: &str, name: &str| {
            columns
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["table"] == table && c["name"] == name)
                .unwrap_or_else(|| panic!("column {table}.{name} missing"))
                .clone()
        };
        assert_eq!(column("child", "id")["is_unique"], true);
        assert_eq!(column("child", "id")["is_nullable"], false);
        assert_eq!(column("child", "email")["is_unique"], true);
        assert_eq!(column("child", "email")["is_nullable"], false);
        assert_eq!(column("child", "note")["is_nullable"], true);
        assert_eq!(column("child", "note")["is_unique"], false);
        assert_eq!(column("parent", "a")["is_unique"], false, "composite key");
        assert_eq!(
            column("orders", "x")["is_unique"],
            false,
            "composite unique"
        );
        assert_eq!(column("child", "id")["ordinal_position"], 1);
        assert_eq!(column("child", "id")["data_type"], "INTEGER");

        let ddl = &sections(&payload)["GFS_SCHEMA_DDL"];
        assert!(ddl.contains("CREATE TABLE sales.orders"), "{ddl}");
        assert!(ddl.contains("CREATE VIEW v"), "{ddl}");
    }

    #[test]
    fn table_ids_do_not_depend_on_creation_order() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        exec(
            &a.path().join(DB_FILENAME),
            "CREATE TABLE x(i INT); CREATE TABLE y(i INT);",
        );
        exec(
            &b.path().join(DB_FILENAME),
            "CREATE TABLE y(i INT); CREATE TABLE x(i INT);",
        );
        let p = DuckdbProvider::new();
        assert_eq!(
            p.extract_schema(&params_for_dir(a.path())).unwrap(),
            p.extract_schema(&params_for_dir(b.path())).unwrap(),
            "the same schema must produce the same payload, so the schema hash is stable"
        );
    }

    #[test]
    fn schema_extraction_leaves_the_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        exec(&db, "CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1);");
        let before = std::fs::read(&db).unwrap();
        DuckdbProvider::new()
            .extract_schema(&params_for_dir(dir.path()))
            .unwrap();
        assert!(
            std::fs::read(&db).unwrap() == before,
            "a read-only open wrote"
        );
    }

    // -- snapshot guard -----------------------------------------------------

    /// Leaves committed rows in `<db>.wal`, not in the main file.
    fn database_with_pending_wal(db: &Path) {
        let conn = duckdb::Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE t(i INTEGER); CHECKPOINT;
             PRAGMA disable_checkpoint_on_shutdown;
             SET wal_autocheckpoint = '1GB';
             INSERT INTO t SELECT range FROM range(1000);",
        )
        .unwrap();
    }

    fn wal_len(db: &Path) -> u64 {
        std::fs::metadata(format!("{}.wal", db.display()))
            .map(|m| m.len())
            .unwrap_or(0)
    }

    #[test]
    fn the_guard_folds_the_wal_into_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        database_with_pending_wal(&db);
        assert!(wal_len(&db) > 0, "precondition: the WAL holds the inserts");

        let guard = DuckdbProvider::new()
            .prepare_for_snapshot(&params_for_dir(dir.path()))
            .unwrap()
            .expect("a database exists, so there is a guard");
        assert_eq!(wal_len(&db), 0, "CHECKPOINT left rows only in the WAL");
        drop(guard);
    }

    #[test]
    fn the_guard_excludes_other_processes_until_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        exec(&db, "CREATE TABLE t(i INTEGER)");

        let guard = DuckdbProvider::new()
            .prepare_for_snapshot(&params_for_dir(dir.path()))
            .unwrap()
            .unwrap();
        let held = child(&db, "try").status().unwrap();
        assert_eq!(
            held.code(),
            Some(3),
            "another process opened the guarded database"
        );

        drop(guard);
        let released = child(&db, "try").status().unwrap();
        assert_eq!(released.code(), Some(0), "the lock outlived the guard");
    }

    #[test]
    fn the_guarded_database_can_be_copied_with_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        database_with_pending_wal(&db);
        let guard = DuckdbProvider::new()
            .prepare_for_snapshot(&params_for_dir(dir.path()))
            .unwrap()
            .unwrap();

        let copy = dir.path().join("copy.db");
        std::fs::copy(&db, &copy).expect("the snapshot reads the file under the guard");
        drop(guard);

        let rows: i64 = duckdb::Connection::open(&copy)
            .unwrap()
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1000);
    }

    #[test]
    fn looking_at_the_database_again_keeps_the_guards_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("app.duckdb");
        exec(&db, "CREATE TABLE t(i INTEGER)");
        let p = DuckdbProvider::new();
        let params = params_for_dir(dir.path());
        let locked_out = || child(&db, "try").status().unwrap().code() == Some(3);

        let guard = p.prepare_for_snapshot(&params).unwrap().unwrap();
        DuckdbProvider::resolve(&params).unwrap();
        assert!(locked_out(), "finding the file again dropped the lock");
        p.extract_schema(&params).unwrap();
        assert!(locked_out(), "reading the schema dropped the lock");

        drop(guard);
        assert!(!locked_out(), "the lock outlived the guard");
    }

    #[test]
    fn a_query_is_read_from_stdin_and_stops_at_its_first_error() {
        let dir = tempfile::tempdir().unwrap();
        let params = params_for_dir(dir.path());
        let args = |query| -> Vec<_> {
            let cmd = DuckdbProvider::new()
                .query_client_command(&params, query)
                .unwrap();
            cmd.get_args().map(ToOwned::to_owned).collect()
        };
        let db = dir.path().join(DB_FILENAME).into_os_string();
        assert_eq!(args(None), std::slice::from_ref(&db));
        assert_eq!(args(Some("SELECT 1")), ["-bail".into(), db]);
    }

    /// Commit holds the guard across schema extraction (`commit_repo_usecase`),
    /// so the read-only open must succeed beside the read-write one in the
    /// same process, and must see the checkpointed rows.
    #[test]
    fn schema_can_be_read_while_this_process_holds_the_guard() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        database_with_pending_wal(&db);
        let p = DuckdbProvider::new();
        let params = params_for_dir(dir.path());
        let guard = p.prepare_for_snapshot(&params).unwrap().unwrap();
        let payload = p
            .extract_schema(&params)
            .expect("schema under our own guard");
        assert_eq!(
            json(&payload, "GFS_SCHEMA_TABLES")[0]["live_rows_estimate"],
            1000
        );
        drop(guard);
    }

    #[test]
    fn a_database_open_in_another_process_is_reported_as_busy() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        exec(&db, "CREATE TABLE t(i INTEGER)");
        let ready = PathBuf::from(format!("{}.ready", db.display()));
        let mut holder = child(&db, "hold").spawn().unwrap();
        while !ready.exists() {
            assert!(holder.try_wait().unwrap().is_none(), "holder exited early");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let p = DuckdbProvider::new();
        let guard = p.prepare_for_snapshot(&params_for_dir(dir.path()));
        let schema = p.extract_schema(&params_for_dir(dir.path()));

        std::fs::write(format!("{}.release", db.display()), "").unwrap();
        assert!(holder.wait().unwrap().success());
        assert!(
            matches!(guard, Err(ProviderError::Busy(_))),
            "expected Busy, got {:?}",
            guard.err()
        );
        assert!(
            schema.is_err(),
            "schema read while another process holds the file"
        );
    }

    #[test]
    fn a_corrupt_database_is_not_reported_as_busy() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = vec![0u8; 8192];
        bytes[8..12].copy_from_slice(b"DUCK");
        std::fs::write(dir.path().join(DB_FILENAME), bytes).unwrap();
        let err = DuckdbProvider::new()
            .prepare_for_snapshot(&params_for_dir(dir.path()))
            .err()
            .expect("a corrupt file cannot be quiesced");
        assert!(
            matches!(err, ProviderError::InvalidParams(_)),
            "a corrupt file must never be Busy (that invites an unfrozen snapshot): {err:?}"
        );
    }

    // -- 1.x files ----------------------------------------------------------

    /// A database in the 1.x storage format, written by the linked engine.
    ///
    /// The real-1.x-engine test below is the stronger check; this one runs
    /// everywhere, including where no 1.x CLI is installed.
    fn database_in_1x_format(db: &Path) {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "ATTACH '{}' AS f (STORAGE_VERSION 'v1.5.0');
             CREATE TABLE f.t(i INTEGER, s VARCHAR);
             INSERT INTO f.t SELECT range, 'row ' || range FROM range(100);",
            db.display()
        ))
        .unwrap();
    }

    #[test]
    fn quiescing_a_1x_database_keeps_it_in_the_1x_format() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        database_in_1x_format(&db);
        let before = storage_version(&db);
        assert!(
            before.starts_with("v1."),
            "precondition: a 1.x file, got {before}"
        );

        let p = DuckdbProvider::new();
        let params = params_for_dir(dir.path());
        drop(p.prepare_for_snapshot(&params).unwrap());
        p.extract_schema(&params).unwrap();

        assert_eq!(storage_version(&db), before, "GFS upgraded a 1.x file");
    }

    /// A host `duckdb` CLI of the 1.x line, if installed. CI installs one and
    /// sets `GFS_REQUIRE_DUCKDB_1X=1`, so this test cannot pass by skipping
    /// there.
    fn duckdb_1x_cli() -> Option<PathBuf> {
        let bin = std::env::var_os("GFS_DUCKDB_1X_CLI")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("duckdb"));
        let out = std::process::Command::new(&bin).arg("--version").output();
        let found = out
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("v1."));
        if !found && std::env::var("GFS_REQUIRE_DUCKDB_1X").is_ok_and(|v| v == "1") {
            panic!(
                "GFS_REQUIRE_DUCKDB_1X=1 but no DuckDB 1.x CLI at {}",
                bin.display()
            );
        }
        found.then_some(bin)
    }

    #[test]
    fn a_database_written_by_real_duckdb_1x_stays_readable_by_it() {
        let Some(cli) = duckdb_1x_cli() else {
            eprintln!("skipped: no DuckDB 1.x CLI (set GFS_DUCKDB_1X_CLI)");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB_FILENAME);
        let run = |sql: &str| {
            let out = std::process::Command::new(&cli)
                .arg(&db)
                .args(["-csv", "-noheader", "-c", sql])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "duckdb 1.x: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run("CREATE TABLE t(i INTEGER PRIMARY KEY, s VARCHAR);
             INSERT INTO t SELECT range, 'row ' || range FROM range(1000);");

        let p = DuckdbProvider::new();
        let params = params_for_dir(dir.path());
        drop(p.prepare_for_snapshot(&params).unwrap());
        let payload = p.extract_schema(&params).unwrap();
        assert_eq!(json(&payload, "GFS_SCHEMA_TABLES")[0]["name"], "t");

        assert_eq!(run("SELECT count(*), sum(i) FROM t"), "1000,499500");
    }
}
