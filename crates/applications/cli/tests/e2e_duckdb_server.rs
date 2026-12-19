//! End-to-end coverage for `duckdb-server`: DuckDB 2.0 served over Quack in a
//! container.
//!
//! Needs a container runtime and the `gfs-duckdb-server:2.0` image, built from
//! `crates/extensions/duckdb-server` (CI builds it before the tests). Test names
//! contain `duckdb_server`, so runners without Docker skip them by that name.

mod common;

use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::Duration;

use common::{cli_runner, container_runtime};
use gfs_domain::ports::database_provider::run_with_stdin;
use gfs_domain::repo_utils::repo_layout;
use serial_test::serial;

/// Tears the repository down through `gfs destroy` (on success or panic), and
/// stops any container a checkout replaced.
struct Teardown<'a> {
    repo: &'a Path,
    replaced: Vec<String>,
}

impl Drop for Teardown<'_> {
    fn drop(&mut self) {
        for id in &self.replaced {
            let _ = container_runtime::runtime_command()
                .args(["stop", id])
                .output();
        }
        let _ = cli_runner::run_gfs_subprocess([
            "gfs",
            "destroy",
            "--yes",
            "--path",
            self.repo.to_str().unwrap(),
        ]);
    }
}

fn container_of(repo: &Path) -> Option<String> {
    repo_layout::get_runtime_config(repo)
        .ok()
        .flatten()
        .map(|r| r.container_name)
}

const PASSWORD: &str = "custom-quack-pw";

/// The token the server in `container` was started with.
fn password_in(container: &str) -> String {
    let out = container_runtime::runtime_command()
        .args(["exec", container, "printenv", "QUACK_PASSWORD"])
        .output()
        .expect("printenv");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// SQL through the server, the only way in: the server holds the file's lock.
fn sql(container: &str, sql: &str) -> Result<String, String> {
    let out = container_runtime::runtime_command()
        .args([
            "exec",
            container,
            "gfs-duckdb-sql",
            "-csv",
            "-noheader",
            "-c",
            sql,
        ])
        .output()
        .expect("run gfs-duckdb-sql");
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

fn sql_on_stdin(container: &str, sql: &str) -> (bool, String) {
    let mut client = container_runtime::runtime_command();
    client
        .args(["exec", "-i", container, "gfs-duckdb-sql"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = run_with_stdin(&mut client, sql).expect("run gfs-duckdb-sql");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The last line of `sql`, retried while the server is starting.
fn query(container: &str, q: &str) -> String {
    let mut last = String::new();
    for _ in 0..30 {
        match sql(container, q) {
            Ok(out) => return out.lines().last().unwrap_or("").to_string(),
            Err(e) => last = e,
        }
        thread::sleep(Duration::from_millis(500));
    }
    panic!("duckdb server never answered {q:?}: {last}");
}

#[test]
#[serial]
fn duckdb_server_commit_and_checkout_restore_data_through_the_server() {
    let temp = common::shared_tempdir::shared_tempdir().expect("temp dir");
    let repo = temp.path();
    let (ok, _, stderr) = cli_runner::run_gfs([
        "gfs",
        "init",
        repo.to_str().unwrap(),
        "--database-provider",
        "duckdb-server",
        "--database-version",
        "2.0",
        "--database-password",
        PASSWORD,
    ]);
    assert!(
        ok,
        "gfs init duckdb-server 2.0 (is the gfs-duckdb-server:2.0 image built?): {stderr}"
    );
    let mut teardown = Teardown {
        repo,
        replaced: Vec::new(),
    };
    let container = container_of(repo).expect("init records a container");
    assert!(
        container.starts_with("gfs-duckdb-"),
        "a DuckDB server is named after its own provider: {container}"
    );
    assert_eq!(
        password_in(&container),
        PASSWORD,
        "--database-password reaches the server"
    );

    assert_eq!(query(&container, "SELECT version()"), "v2.0.0");
    query(
        &container,
        "CREATE TABLE author(id INTEGER PRIMARY KEY, name VARCHAR NOT NULL);
         INSERT INTO author VALUES (1, 'ada');",
    );

    let (ok, _, stderr) = cli_runner::gfs_commit(repo, "one author", None, None);
    assert!(ok, "first commit: {stderr}");
    let first = repo_layout::get_current_commit_id(repo).expect("first commit");

    let (ok, stdout, stderr) = cli_runner::run_gfs_subprocess([
        "gfs",
        "schema",
        "show",
        &first,
        "--path",
        repo.to_str().unwrap(),
    ]);
    assert!(ok, "schema show: {stderr}");
    assert!(stdout.contains("\"driver\": \"duckdb-server\""), "{stdout}");
    assert!(stdout.contains("\"name\": \"author\""), "{stdout}");
    assert!(
        stdout.contains("CREATE TABLE author"),
        "DDL captured:\n{stdout}"
    );

    let longer_than_one_argument = format!("SELECT length('{}') AS n;", "x".repeat(200_000));
    let (ok, output) = sql_on_stdin(&container, &longer_than_one_argument);
    assert!(ok && output.contains("200000"), "{output}");
    let (ok, output) = sql_on_stdin(
        &container,
        "SELECT nope; INSERT INTO author VALUES (9, 'late');",
    );
    assert!(!ok, "a failing statement fails the query: {output}");
    assert_eq!(
        query(&container, "SELECT count(*) FROM author WHERE id = 9"),
        "0",
        "nothing after the failing statement ran"
    );

    query(&container, "INSERT INTO author VALUES (2, 'grace');");
    let (ok, _, stderr) = cli_runner::gfs_commit(repo, "two authors", None, None);
    assert!(ok, "second commit: {stderr}");

    let (ok, _, stderr) = cli_runner::gfs_checkout(repo, &first);
    assert!(ok, "checkout first commit: {stderr}");
    let restored = container_of(repo).expect("container after checkout");
    if restored != container {
        teardown.replaced.push(container);
    }
    assert_eq!(
        password_in(&restored),
        PASSWORD,
        "a checkout reprovision must keep the password, not reset it to the default"
    );
    assert_eq!(
        query(&restored, "SELECT count(*) FROM author"),
        "1",
        "checkout restores the first committed state"
    );
}

#[test]
#[serial]
fn duckdb_server_refuses_versions_without_stable_quack() {
    for version in ["1.5", "1.5.6", "1.4"] {
        let temp = common::shared_tempdir::shared_tempdir().expect("temp dir");
        let (ok, _, stderr) = cli_runner::run_gfs([
            "gfs",
            "init",
            temp.path().to_str().unwrap(),
            "--database-provider",
            "duckdb-server",
            "--database-version",
            version,
        ]);
        assert!(
            !ok,
            "duckdb-server {version} must be refused: Quack is stable only from 2.0"
        );
        // Refused as a version, before provisioning -- not merely failing later
        // on a `gfs-duckdb-server:<version>` image that does not exist, which
        // would pass this test even if the version were wrongly advertised.
        assert!(
            stderr.contains("not a supported") && stderr.contains("Supported: 2.0"),
            "{stderr}"
        );
        assert!(!temp.path().join(".gfs/config.toml").exists());
    }
}
