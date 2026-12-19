//! The host clients `gfs query` and the MCP `query` tool spawn, run through
//! stand-ins first on `PATH`: each stand-in records what the client was given
//! and exits non-zero. A real database is not needed, so this runs on every
//! runner, unlike `e2e_query` in the CLI, which needs the `gfs-postgres` image.
//!
//! What it guards: neither the password nor the SQL is an argument of the
//! client, the password is in the client's environment, the SQL arrives on its
//! stdin, and the client's exit status is the caller's.

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use gfs_domain::ports::database_provider::{ConnectionParams, DatabaseProvider, run_with_stdin};

use crate::clickhouse::ClickhouseProvider;
use crate::duckdb_server::DuckdbServerProvider;
use crate::mysql::MysqlProvider;
use crate::postgresql::PostgresqlProvider;
use crate::sqlite::{self, SqliteProvider};

const PASSWORD: &str = "pw-4f1c";
const SQL: &str = "SELECT 'sql-4f1c'; SELECT 1/0;";

struct Seen {
    args: Vec<String>,
    password_in_env: String,
    stdin: String,
    exit_code: Option<i32>,
}

/// Runs `cmd` with a stand-in for `cmd`'s program first on its `PATH`, writes
/// `SQL` to it as the callers do, and returns what the stand-in saw.
/// `password_var` names the environment variable the client reads its password
/// from; the stand-in records its value.
fn through_a_stand_in(mut cmd: Command, password_var: &str) -> Seen {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let dir = tempfile::tempdir().expect("tempdir");
    let at = dir.path().display();
    let stand_in = dir.path().join(&program);
    std::fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{at}/args'\n\
             printf '%s' \"${password_var}\" > '{at}/env'\n\
             cat > '{at}/stdin'\n\
             exit 3\n"
        ),
    )
    .expect("write the stand-in");
    std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755))
        .expect("make the stand-in executable");

    // First on the path, so the stand-in is found before any real client.
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    cmd.env("PATH", path);
    let output = run_with_stdin(&mut cmd, SQL).expect("the stand-in runs");
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).expect(name);
    Seen {
        args: read("args").lines().map(str::to_string).collect(),
        password_in_env: read("env"),
        stdin: read("stdin"),
        exit_code: output.status.code(),
    }
}

fn assert_the_secrets_stay_off_the_command_line(client: &str, seen: &Seen) {
    assert_eq!(
        seen.password_in_env, PASSWORD,
        "{client}: no password in its environment"
    );
    assert_eq!(seen.stdin, SQL, "{client}: the SQL did not arrive on stdin");
    assert_eq!(
        seen.exit_code,
        Some(3),
        "{client}: its exit status was lost"
    );
    for arg in &seen.args {
        assert!(
            !arg.contains(PASSWORD) && !arg.contains("sql-4f1c"),
            "{client}: a secret is on the command line: {:?}",
            seen.args
        );
    }
}

fn params(env: &[(&str, &str)]) -> ConnectionParams {
    ConnectionParams {
        host: "127.0.0.1".into(),
        port: 5555,
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

#[test]
fn psql_gets_its_password_from_the_environment_and_the_sql_on_stdin() {
    let cmd = PostgresqlProvider::new()
        .query_client_command(
            &params(&[
                ("POSTGRES_USER", "app"),
                ("POSTGRES_PASSWORD", PASSWORD),
                ("POSTGRES_DB", "app"),
            ]),
            Some(SQL),
        )
        .unwrap();
    assert_the_secrets_stay_off_the_command_line("psql", &through_a_stand_in(cmd, "PGPASSWORD"));
}

#[test]
fn mysql_gets_its_password_from_the_environment_and_the_sql_on_stdin() {
    let cmd = MysqlProvider::new()
        .query_client_command(&params(&[("MYSQL_ROOT_PASSWORD", PASSWORD)]), Some(SQL))
        .unwrap();
    assert_the_secrets_stay_off_the_command_line("mysql", &through_a_stand_in(cmd, "MYSQL_PWD"));
}

#[test]
fn clickhouse_client_gets_its_password_from_the_environment_and_the_sql_on_stdin() {
    let cmd = ClickhouseProvider::new()
        .query_client_command(
            &params(&[
                ("CLICKHOUSE_USER", "app"),
                ("CLICKHOUSE_PASSWORD", PASSWORD),
            ]),
            Some(SQL),
        )
        .unwrap();
    let seen = through_a_stand_in(cmd, "CLICKHOUSE_PASSWORD");
    assert_the_secrets_stay_off_the_command_line("clickhouse-client", &seen);
}

#[test]
fn sqlite3_gets_the_sql_on_stdin_and_stops_at_the_first_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join(sqlite::DB_FILENAME);
    let cmd = SqliteProvider::new()
        .query_client_command(
            &params(&[
                (
                    gfs_domain::ports::database_provider::LOCAL_DATA_DIR_ENV,
                    dir.path().to_str().unwrap(),
                ),
                (sqlite::ENV_DB_PATH, db.to_str().unwrap()),
            ]),
            Some(SQL),
        )
        .unwrap();
    // No password to hide; the stand-in records an unset variable as empty.
    let seen = through_a_stand_in(cmd, "NO_SUCH_VARIABLE");
    assert_eq!(seen.stdin, SQL, "the SQL did not arrive on stdin");
    assert_eq!(seen.args, ["-bail", db.to_str().unwrap()]);
    assert_eq!(seen.exit_code, Some(3));
}

#[test]
fn duckdb_server_reads_the_sql_on_stdin_and_stops_at_its_first_error() {
    let cmd = DuckdbServerProvider::new()
        .query_client_command(&params(&[("QUACK_PASSWORD", PASSWORD)]), Some(SQL))
        .expect("a client command");
    let seen = through_a_stand_in(cmd, "GFS_QUACK_TOKEN");
    assert_the_secrets_stay_off_the_command_line("duckdb", &seen);
    assert!(seen.args.contains(&"-bail".to_string()), "{:?}", seen.args);
}
