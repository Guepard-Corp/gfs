//! `gfs query` straight after `gfs init` on Docker, with no wait in between.
//!
//! init used to return as soon as the container had started. Docker accepts
//! on the published port before the database listens, so the first query met
//! "Connection reset by peer" (ClickHouse, about 2 s) or "Lost connection"
//! (MySQL, about 19 s) and looked like a broken connection.
//!
//! Runs `gfs` as a subprocess: the Docker query path calls `std::process::exit`.
//! Needs a container runtime, the provider's image and its host client; a
//! provider missing either is skipped, not failed.

mod common;

use std::process::Command;

use common::cli_runner::run_gfs_subprocess_checked;
use common::container_runtime::runtime_command;
use common::shared_tempdir::shared_tempdir;
use gfs_domain::repo_utils::repo_layout;

/// Removes the database container on drop, whether the test passed or not.
struct RemoveContainer(String);

impl Drop for RemoveContainer {
    fn drop(&mut self) {
        let _ = runtime_command().args(["rm", "-f", &self.0]).output();
    }
}

fn succeeds(mut command: Command) -> bool {
    command.output().is_ok_and(|out| out.status.success())
}

fn init_then_query(provider: &str, version: &str, image: &str, client: &str) {
    let mut image_inspect = runtime_command();
    image_inspect.args(["image", "inspect", image]);
    let mut client_version = Command::new(client);
    client_version.arg("--version");
    if !succeeds(image_inspect) || !succeeds(client_version) {
        eprintln!("SKIP: {provider} needs the {image} image and a host {client}");
        return;
    }

    let tmp = shared_tempdir().expect("create temp dir");
    let repo = tmp.path().to_str().expect("utf-8 temp path");
    let (ok, stdout, stderr) = run_gfs_subprocess_checked([
        "gfs",
        "init",
        "--database-provider",
        provider,
        "--database-version",
        version,
        repo,
    ]);
    let _cleanup = repo_layout::get_runtime_config(tmp.path())
        .ok()
        .flatten()
        .map(|runtime| RemoveContainer(runtime.container_name));
    assert!(ok, "{provider} init failed:\n{stdout}\n{stderr}");

    let (ok, stdout, stderr) =
        run_gfs_subprocess_checked(["gfs", "query", "--path", repo, "SELECT 1"]);
    assert!(
        ok,
        "the first {provider} query after init failed:\n{stdout}\n{stderr}"
    );
}

#[test]
fn postgres_answers_the_first_query_after_init() {
    init_then_query("postgres", "17", "gfs-postgres:17", "psql");
}

#[test]
fn mysql_answers_the_first_query_after_init() {
    init_then_query("mysql", "8.0", "mysql:8.0", "mysql");
}

#[test]
fn clickhouse_answers_the_first_query_after_init() {
    init_then_query(
        "clickhouse",
        "24.8.14.39",
        "clickhouse:24.8.14.39",
        "clickhouse-client",
    );
}
