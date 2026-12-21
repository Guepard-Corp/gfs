mod common;

use std::net::TcpListener;

use common::{cli_runner, clickhouse};
use gfs_domain::repo_utils::repo_layout;
use serial_test::serial;

fn recorded_container(repo: &std::path::Path) -> String {
    repo_layout::get_runtime_config(repo)
        .unwrap()
        .unwrap()
        .container_name
}

#[test]
#[serial]
fn clickhouse_restart_applies_a_new_port_and_keeps_uncommitted_rows() {
    clickhouse::with_fresh_repo(|repo| {
        let path = repo.to_str().unwrap();
        clickhouse::run_clickhouse_query(
            &clickhouse::get_container_id(repo),
            "CREATE TABLE t (id UInt32) ENGINE = MergeTree ORDER BY id; INSERT INTO t VALUES (7)",
        );
        let listener = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let set_port = ["gfs", "compute", "--path", path, "config", "db.port", &port];
        let restart = ["gfs", "compute", "--path", path, "restart"];
        let (ok, _, stderr) = cli_runner::run_gfs_subprocess_checked(set_port);
        assert!(ok, "{stderr}");

        let before = recorded_container(repo);
        let (ok, _, stderr) = cli_runner::run_gfs_subprocess_checked(restart);
        assert!(!ok && stderr.contains("already in use"), "{stderr}");
        assert_eq!(recorded_container(repo), before);

        drop(listener);
        let (ok, _, stderr) = cli_runner::run_gfs_subprocess_checked(restart);
        assert!(ok, "{stderr}");
        let (_, status, _) =
            cli_runner::run_gfs_subprocess_checked(["gfs", "status", "--path", path]);
        assert!(status.contains(&format!(":{port}")), "{status}");
        let rows = clickhouse::run_clickhouse_query(
            &clickhouse::get_container_id(repo),
            "SELECT id FROM t",
        );
        assert_eq!(rows.trim(), "7");
    });
}
