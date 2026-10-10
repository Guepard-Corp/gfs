//! Integration tests for `gfs import` with PostgreSQL SQL format.
//!
//! Run with: `cargo test -p gfs-cli import_postgres_sql -- --test-threads=1`

#![cfg(target_os = "macos")]

use std::fs;

#[path = "../../common/mod.rs"]
mod common;

use common::postgres::*;
use serial_test::serial;

/// Import a plain SQL file and verify the data is loaded.
#[test]
#[serial]
fn import_postgres_sql() {
    with_fresh_repo(|repo_path| {
        let import_dir = repo_path.join("import_data");
        fs::create_dir_all(&import_dir).expect("create import dir");
        let sql_path = import_dir.join("schema_and_data.sql");
        fs::write(
            &sql_path,
            r#"
CREATE TABLE IF NOT EXISTS sql_import (id int, label text);
INSERT INTO sql_import (id, label) VALUES (10, 'ten'), (20, 'twenty');
"#,
        )
        .expect("write SQL");

        let (ok, stdout, stderr) = gfs_import(repo_path, &sql_path, Some("sql"));
        assert!(ok, "gfs import sql should succeed; stderr: {stderr}");
        if !stdout.is_empty() {
            assert!(
                stdout.contains("Imported from"),
                "stdout should mention import; got: {stdout}"
            );
        }

        let container_id = get_container_id(repo_path);
        let result = run_psql_select(
            &container_id,
            "SELECT id, label FROM sql_import ORDER BY id",
        );
        assert!(
            result.contains("10|ten"),
            "sql_import should contain (10,ten); got: {result}"
        );
        assert!(
            result.contains("20|twenty"),
            "sql_import should contain (20,twenty); got: {result}"
        );
    });
}

/// A file whose third statement fails must fail the import and leave the
/// database as it was: statements before and after the bad one included.
#[test]
#[serial]
fn import_postgres_sql_with_a_failing_statement_applies_nothing() {
    with_fresh_repo(|repo_path| {
        let import_dir = repo_path.join("import_data");
        fs::create_dir_all(&import_dir).expect("create import dir");
        let sql_path = import_dir.join("broken.sql");
        fs::write(
            &sql_path,
            r#"
CREATE TABLE partial_import (label text);
INSERT INTO partial_import VALUES ('before');
INSERT INTO no_such_table VALUES (1);
INSERT INTO partial_import VALUES ('after');
"#,
        )
        .expect("write SQL");

        let (ok, stdout, stderr) = gfs_import(repo_path, &sql_path, Some("sql"));
        assert!(
            !ok,
            "an import with a failing statement must fail; stdout: {stdout} stderr: {stderr}"
        );
        assert!(
            stderr.contains("no_such_table"),
            "the error must name what failed; stderr: {stderr}"
        );
        assert!(
            stderr.contains("none of the file was applied"),
            "the error must say what the failure left behind; stderr: {stderr}"
        );

        let container_id = get_container_id(repo_path);
        let result = run_psql_select(
            &container_id,
            "SELECT count(*) FROM pg_tables WHERE tablename = 'partial_import'",
        );
        assert_eq!(
            result.trim(),
            "0",
            "no statement of a failed import may be applied; got: {result}"
        );
    });
}

/// What `gfs export` writes, `gfs import` loads back: the import runs as one
/// transaction, and a dump must not contain anything that cannot run in one.
#[test]
#[serial]
fn import_postgres_sql_loads_what_export_wrote() {
    with_fresh_repo(|repo_path| {
        let container_id = get_container_id(repo_path);
        run_psql_select(
            &container_id,
            "CREATE TABLE round_trip (id int primary key, label text); \
             CREATE INDEX round_trip_label ON round_trip (label); \
             INSERT INTO round_trip VALUES (1, 'one'), (2, 'two');",
        );
        let export_dir = repo_path.join("export_data");
        let (ok, stdout, stderr) = common::cli_runner::run_gfs([
            "gfs",
            "export",
            "--path",
            repo_path.to_str().unwrap(),
            "--format",
            "sql",
            "--output-dir",
            export_dir.to_str().unwrap(),
        ]);
        assert!(
            ok,
            "gfs export should succeed; stdout: {stdout} stderr: {stderr}"
        );
        let dump = fs::read_dir(&export_dir)
            .expect("read export dir")
            .map(|e| e.expect("dir entry").path())
            .find(|p| p.extension().is_some_and(|x| x == "sql"))
            .expect("export wrote a .sql file");

        run_psql_select(&container_id, "DROP TABLE round_trip");
        let (ok, stdout, stderr) = gfs_import(repo_path, &dump, Some("sql"));
        assert!(
            ok,
            "importing an export should succeed; stdout: {stdout} stderr: {stderr}"
        );

        let result = run_psql_select(
            &container_id,
            "SELECT id, label FROM round_trip ORDER BY id",
        );
        assert!(
            result.contains("1|one") && result.contains("2|two"),
            "the exported rows should be back; got: {result}"
        );
    });
}

/// pg_restore carries on past errors by default. Restoring a custom dump over
/// the table it came from fails on CREATE TABLE; the import must then apply
/// nothing, not append the dump's rows to the existing table.
#[test]
#[serial]
fn import_postgres_custom_that_fails_applies_nothing() {
    with_fresh_repo(|repo_path| {
        let container_id = get_container_id(repo_path);
        run_psql_select(
            &container_id,
            "CREATE TABLE restored (label text); INSERT INTO restored VALUES ('a'), ('b');",
        );
        let export_dir = repo_path.join("export_data");
        let (ok, stdout, stderr) = common::cli_runner::run_gfs([
            "gfs",
            "export",
            "--path",
            repo_path.to_str().unwrap(),
            "--format",
            "custom",
            "--output-dir",
            export_dir.to_str().unwrap(),
        ]);
        assert!(
            ok,
            "gfs export should succeed; stdout: {stdout} stderr: {stderr}"
        );
        let dump = fs::read_dir(&export_dir)
            .expect("read export dir")
            .map(|e| e.expect("dir entry").path())
            .next()
            .expect("export wrote a file");

        let (ok, stdout, stderr) = gfs_import(repo_path, &dump, Some("custom"));
        assert!(
            !ok,
            "restoring over an existing table must fail; stdout: {stdout} stderr: {stderr}"
        );
        let result = run_psql_select(&container_id, "SELECT count(*) FROM restored");
        assert_eq!(
            result.trim(),
            "2",
            "a failed restore must not add rows; got: {result}"
        );
    });
}
