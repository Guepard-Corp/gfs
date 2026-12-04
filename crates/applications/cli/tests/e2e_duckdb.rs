//! End-to-end tests for the file-based DuckDB provider.
//!
//! As for SQLite, none of these start a container: `DOCKER_HOST` points at a
//! socket that does not exist, so passing proves the command reached the
//! database without a runtime.
//!
//! The DuckDB-specific property is the storage format. GFS links DuckDB 2.0,
//! which reads 1.x files and leaves them in the 1.x format; the last test
//! checks that with a real DuckDB 1.x CLI, which CI installs and requires.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use common::cli_runner;
use tempfile::tempdir;

/// Serialises every test in this binary; see `e2e_sqlite.rs` for why the
/// in-process CLI and the `DOCKER_HOST` write below require it.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn forbid_container_runtime() {
    assert!(
        SERIAL.try_lock().is_err(),
        "every test in this binary must begin with `let _serial = serial();`"
    );
    static DOCKER_HOST_SET: std::sync::Once = std::sync::Once::new();
    // SAFETY: the caller holds `serial()`, so no other test thread is reading
    // the environment.
    DOCKER_HOST_SET.call_once(|| unsafe {
        std::env::set_var("DOCKER_HOST", "unix:///nonexistent/gfs-test-docker.sock");
    });
}

fn workspace_db(repo: &Path) -> PathBuf {
    let s = fs::read_to_string(repo.join(".gfs/WORKSPACE")).expect("read WORKSPACE");
    PathBuf::from(s.trim()).join("db.duckdb")
}

fn init_duckdb(repo: &Path, version: &str) {
    forbid_container_runtime();
    let (ok, _, stderr) = cli_runner::run_gfs([
        "gfs",
        "init",
        repo.to_str().unwrap(),
        "--database-provider",
        "duckdb",
        "--database-version",
        version,
    ]);
    assert!(
        ok,
        "init duckdb {version} should need no container runtime: {stderr}"
    );
}

fn commit(repo: &Path, message: &str) -> (bool, String, String) {
    cli_runner::run_gfs([
        "gfs",
        "commit",
        "-m",
        message,
        "--path",
        repo.to_str().unwrap(),
    ])
}

fn checkout(repo: &Path, args: &[&str]) {
    let mut argv = vec!["gfs", "checkout"];
    argv.extend_from_slice(args);
    argv.extend(["--path", repo.to_str().unwrap()]);
    let (ok, _, stderr) = cli_runner::run_gfs(argv);
    assert!(ok, "checkout {args:?} failed: {stderr}");
}

fn exec_sql(repo: &Path, sql: &str) {
    let conn = duckdb::Connection::open(workspace_db(repo)).expect("open workspace database");
    conn.execute_batch(sql).expect("apply sql");
}

fn row_count(repo: &Path, table: &str) -> i64 {
    let conn = duckdb::Connection::open(workspace_db(repo)).expect("open workspace database");
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .expect("count rows")
}

#[test]
fn both_versions_init_without_a_runtime_and_are_recorded() {
    let _serial = serial();
    for version in ["1.5", "2.0"] {
        let tmp = tempdir().expect("temp dir");
        init_duckdb(tmp.path(), version);
        let config = fs::read_to_string(tmp.path().join(".gfs/config.toml")).expect("config");
        assert!(
            config.contains("database_provider = \"duckdb\""),
            "{config}"
        );
        assert!(
            config.contains(&format!("database_version = \"{version}\"")),
            "{config}"
        );
        assert!(
            !config.contains("[runtime]"),
            "embedded: no runtime section\n{config}"
        );
    }
}

#[test]
fn an_unsupported_version_is_refused_rather_than_recorded() {
    let _serial = serial();
    forbid_container_runtime();
    let tmp = tempdir().expect("temp dir");
    let (ok, _, stderr) = cli_runner::run_gfs([
        "gfs",
        "init",
        tmp.path().to_str().unwrap(),
        "--database-provider",
        "duckdb",
        "--database-version",
        "0.9",
    ]);
    assert!(!ok, "0.9 is not supported");
    assert!(stderr.contains("1.5") && stderr.contains("2.0"), "{stderr}");
    assert!(!tmp.path().join(".gfs/config.toml").exists());
}

#[test]
fn commit_before_any_write_succeeds() {
    let _serial = serial();
    let tmp = tempdir().expect("temp dir");
    init_duckdb(tmp.path(), "2.0");
    let (ok, _, stderr) = commit(tmp.path(), "empty");
    assert!(
        ok,
        "the first commit of a fresh repository must succeed: {stderr}"
    );
}

#[test]
fn commit_captures_schema_from_the_linked_engine() {
    let _serial = serial();
    let tmp = tempdir().expect("temp dir");
    let repo = tmp.path();
    init_duckdb(repo, "2.0");
    exec_sql(
        repo,
        "CREATE TABLE author(id INTEGER PRIMARY KEY, name VARCHAR NOT NULL);
         CREATE TABLE book(id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES author(id));",
    );
    let (ok, _, stderr) = commit(repo, "schema");
    assert!(ok, "commit failed: {stderr}");

    let head = fs::read_to_string(repo.join(".gfs/refs/heads/main")).expect("main ref");
    let (ok, stdout, stderr) = cli_runner::run_gfs_subprocess([
        "gfs",
        "schema",
        "show",
        head.trim(),
        "--path",
        repo.to_str().unwrap(),
    ]);
    assert!(ok, "schema show failed: {stderr}");
    assert!(stdout.contains("\"driver\": \"duckdb\""), "{stdout}");
    assert!(stdout.contains("\"name\": \"book\""), "{stdout}");
    assert!(
        stdout.contains("\"target_table_name\": \"author\""),
        "{stdout}"
    );
}

#[test]
fn branches_isolate_writes_and_checkout_restores_them() {
    let _serial = serial();
    let tmp = tempdir().expect("temp dir");
    let repo = tmp.path();
    init_duckdb(repo, "2.0");
    exec_sql(
        repo,
        "CREATE TABLE t(v VARCHAR); INSERT INTO t VALUES ('a');",
    );
    assert!(commit(repo, "one row").0);

    checkout(repo, &["-b", "feature"]);
    exec_sql(repo, "INSERT INTO t VALUES ('b');");
    assert!(commit(repo, "two rows").0);

    checkout(repo, &["main"]);
    assert_eq!(
        row_count(repo, "t"),
        1,
        "main must not see the feature write"
    );
    checkout(repo, &["feature"]);
    assert_eq!(
        row_count(repo, "t"),
        2,
        "switching back restores the branch"
    );
}

// -- a database held by another process -------------------------------------

const HOLD_DB: &str = "GFS_DUCKDB_E2E_HOLD_DB";

/// Not a test: holds `$GFS_DUCKDB_E2E_HOLD_DB` open read-write, as a user's
/// application would, until `<db>.release` appears. Writes `<db>.ready` once
/// the lock is held.
#[test]
#[ignore = "helper process for a_commit_while_another_process_holds_the_database_is_refused"]
fn hold_database_open() {
    let Ok(db) = std::env::var(HOLD_DB) else {
        return;
    };
    let _conn = duckdb::Connection::open(&db).expect("holder opens the database");
    fs::write(format!("{db}.ready"), "").unwrap();
    for _ in 0..3000 {
        if Path::new(&format!("{db}.release")).exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("holder was never released");
}

#[test]
fn a_commit_while_another_process_holds_the_database_is_refused() {
    let _serial = serial();
    let tmp = tempdir().expect("temp dir");
    let repo = tmp.path();
    init_duckdb(repo, "2.0");
    exec_sql(repo, "CREATE TABLE t(i INTEGER); INSERT INTO t VALUES (1);");
    let db = workspace_db(repo);

    let mut holder = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "hold_database_open", "--ignored"])
        .env(HOLD_DB, &db)
        .spawn()
        .expect("spawn holder");
    let ready = PathBuf::from(format!("{}.ready", db.display()));
    while !ready.exists() {
        assert!(holder.try_wait().unwrap().is_none(), "holder exited early");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let (ok, _, stderr) = commit(repo, "while held");
    fs::write(format!("{}.release", db.display()), "").unwrap();
    assert!(holder.wait().unwrap().success());

    assert!(
        !ok,
        "a commit must not snapshot a database another process has open"
    );
    assert!(stderr.contains("open in another process"), "{stderr}");
    let (ok, _, stderr) = commit(repo, "after release");
    assert!(ok, "once released the commit goes through: {stderr}");
}

// -- DuckDB 1.x files ----------------------------------------------------------

/// A host DuckDB CLI of the 1.x line: `$GFS_DUCKDB_1X_CLI`, else `duckdb`.
/// With `GFS_REQUIRE_DUCKDB_1X=1` (set in CI) its absence fails the test
/// instead of skipping it.
fn duckdb_1x_cli() -> Option<PathBuf> {
    let bin = std::env::var_os("GFS_DUCKDB_1X_CLI")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("duckdb"));
    let found = std::process::Command::new(&bin)
        .arg("--version")
        .output()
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
fn a_1x_database_survives_commit_and_checkout_readable_by_duckdb_1x() {
    let _serial = serial();
    let Some(cli) = duckdb_1x_cli() else {
        eprintln!("skipped: no DuckDB 1.x CLI (set GFS_DUCKDB_1X_CLI)");
        return;
    };
    let tmp = tempdir().expect("temp dir");
    let repo = tmp.path();
    init_duckdb(repo, "1.5");
    // Resolved on every call: each checkout switches the active workspace, and
    // writing to a stale one is a real uncommitted change that checkout (rightly)
    // refuses to overwrite.
    let run = |sql: &str| {
        let out = std::process::Command::new(&cli)
            .arg(workspace_db(repo))
            .args(["-csv", "-noheader", "-c", sql])
            .output()
            .expect("run duckdb 1.x");
        assert!(
            out.status.success(),
            "duckdb 1.x: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run("CREATE TABLE t(i INTEGER PRIMARY KEY); INSERT INTO t SELECT range FROM range(1000);");
    let (ok, _, stderr) = commit(repo, "written by 1.x");
    assert!(ok, "commit failed: {stderr}");

    checkout(repo, &["-b", "feature"]);
    run("INSERT INTO t VALUES (1000);");
    assert!(commit(repo, "1.x write on feature").0);

    checkout(repo, &["main"]);
    assert_eq!(
        run("SELECT count(*) FROM t"),
        "1000",
        "restored main, read by 1.x"
    );
    checkout(repo, &["feature"]);
    assert_eq!(
        run("SELECT count(*) FROM t"),
        "1001",
        "restored feature, read by 1.x"
    );
}
