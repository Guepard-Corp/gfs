//! Checkout's uncommitted-work check against a real MySQL.
//!
//! Every MySQL start rewrites rows of `mysql.ibd` (character sets, collations,
//! tablespace files, privilege tables) without changing what they say, and every
//! checkout starts the server on the branch it switches to. So these tests go
//! back and forth between branches: a branch must stay clean across any number
//! of starts, and a change made on it after its commit must still be refused
//! however it reaches the data dictionary.
//!
//! Each test provisions its own repository and runs serially, one container at
//! a time. Skips when the `mysql:8.0` image is not present locally. Docker or
//! Podman must be running.

mod common;

use std::path::Path;
use std::thread;
use std::time::Duration;

use common::cli_runner::{self, run_gfs};
use common::mysql::{mysql, with_fresh_repo};
use serial_test::serial;

fn checkout(repo_path: &Path, revision: &str) -> (bool, String) {
    let (ok, _, stderr) = cli_runner::gfs_checkout(repo_path, revision);
    (ok, stderr)
}

fn assert_checkout(repo_path: &Path, revision: &str, why: &str) {
    let (ok, stderr) = checkout(repo_path, revision);
    assert!(
        ok,
        "checkout {revision} should pass ({why}); stderr: {stderr}"
    );
}

fn commit(repo_path: &Path, message: &str) {
    let (ok, _, stderr) = cli_runner::gfs_commit(repo_path, message, None, None);
    assert!(ok, "commit {message} should succeed; stderr: {stderr}");
}

fn compute(repo_path: &Path, action: &str) {
    let (ok, _, stderr) = run_gfs(["gfs", "compute", "--path", path(repo_path), action]);
    assert!(ok, "gfs compute {action} should succeed; stderr: {stderr}");
}

fn path(repo_path: &Path) -> &str {
    repo_path.to_str().unwrap()
}

/// A committed table on `main`, and a branch `other` made from it.
fn main_and_other(repo_path: &Path) {
    mysql(
        repo_path,
        "CREATE DATABASE shop; \
         CREATE TABLE shop.t (id INT AUTO_INCREMENT PRIMARY KEY, v VARCHAR(20)); \
         INSERT INTO shop.t (v) VALUES ('a'), ('b'), ('c'); \
         CREATE TABLE shop.u (id INT AUTO_INCREMENT PRIMARY KEY, v INT)",
    );
    commit(repo_path, "first");
    let (ok, _, stderr) = cli_runner::gfs_checkout_b(repo_path, "other", None);
    assert!(ok, "checkout -b other should succeed; stderr: {stderr}");
}

/// Criterion: a branch whose server has started since its commit is clean.
/// Each checkout starts the server on its target, so the second visit to a
/// branch is the first that finds its data dictionary rewritten.
#[test]
#[serial]
fn round_trips_between_branches_pass_with_and_without_commits() {
    with_fresh_repo(|repo| {
        main_and_other(repo);
        for (i, branch) in ["main", "other", "main", "other", "main"]
            .iter()
            .enumerate()
        {
            assert_checkout(repo, branch, &format!("round trip {i}, no commits"));
        }

        mysql(repo, "INSERT INTO shop.t (v) VALUES ('on main')");
        commit(repo, "main 1");
        assert_checkout(repo, "other", "after a commit on main");
        mysql(repo, "INSERT INTO shop.t (v) VALUES ('on other')");
        commit(repo, "other 1");
        assert_checkout(repo, "main", "after a commit on other");
        commit(repo, "nothing changed");
        for (i, branch) in ["other", "main", "other", "main"].iter().enumerate() {
            assert_checkout(repo, branch, &format!("round trip {i}, after commits"));
        }
    });
}

/// Criteria: a restart, a stop and start, and `gfs compute stop` before a
/// checkout all leave the branch clean.
#[test]
#[serial]
fn restart_stop_and_start_or_a_stopped_server_leave_the_branch_clean() {
    with_fresh_repo(|repo| {
        main_and_other(repo);
        assert_checkout(repo, "main", "first visit back");

        compute(repo, "restart");
        assert!(common::mysql::wait_for_mysql(repo));
        assert_checkout(repo, "other", "leaving main after a restart");
        assert_checkout(repo, "main", "back to main after a restart");

        compute(repo, "stop");
        compute(repo, "start");
        assert!(common::mysql::wait_for_mysql(repo));
        assert_checkout(repo, "other", "leaving main after stop and start");
        assert_checkout(repo, "main", "back to main after stop and start");

        compute(repo, "stop");
        assert_checkout(repo, "other", "leaving main stopped by gfs compute stop");
        assert_checkout(repo, "main", "back to main stopped by gfs compute stop");
    });
}

/// Criterion: no false clean. Each change, made after the last commit on a
/// branch whose server has started since, is refused once the branch is left
/// and checked out again; `--force` then discards it for the next case.
#[test]
#[serial]
fn every_kind_of_uncommitted_change_is_refused() {
    let cases = [
        ("row insert", "INSERT INTO shop.t (v) VALUES ('x')"),
        ("row update", "UPDATE shop.t SET v = 'z' WHERE id = 1"),
        ("row delete", "DELETE FROM shop.t WHERE id = 2"),
        ("CREATE TABLE", "CREATE TABLE shop.n (id INT)"),
        ("ALTER TABLE", "ALTER TABLE shop.t ADD COLUMN w INT"),
        ("DROP TABLE", "DROP TABLE shop.u"),
        ("CREATE USER", "CREATE USER 'alice'@'%' IDENTIFIED BY 'pw'"),
        ("GRANT", "GRANT SELECT ON shop.* TO 'root'@'localhost'"),
        ("CREATE ROLE", "CREATE ROLE 'reader'"),
        (
            "CREATE VIEW",
            "CREATE VIEW shop.v1 AS SELECT id FROM shop.t",
        ),
        ("CREATE PROCEDURE", "CREATE PROCEDURE shop.p1() SELECT 1"),
        (
            "CREATE FUNCTION",
            "CREATE FUNCTION shop.f1() RETURNS INT DETERMINISTIC RETURN 1",
        ),
        (
            "CREATE TRIGGER",
            "CREATE TRIGGER shop.tr1 BEFORE INSERT ON shop.t FOR EACH ROW SET NEW.v = NEW.v",
        ),
        (
            "CREATE EVENT",
            "CREATE EVENT shop.e1 ON SCHEDULE AT '2099-01-01 00:00:00' DO SELECT 1",
        ),
        ("AUTO_INCREMENT", "ALTER TABLE shop.t AUTO_INCREMENT = 1000"),
    ];
    with_fresh_repo(|repo| {
        main_and_other(repo);
        assert_checkout(repo, "main", "the server has now started since the commit");

        let mut accepted = Vec::new();
        for (kind, sql) in cases {
            mysql(repo, sql);
            assert_checkout(repo, "other", &format!("leaving main after {kind}"));
            let (ok, stderr) = checkout(repo, "main");
            if ok || !stderr.contains("uncommitted changes") {
                accepted.push(format!("{kind}: ok={ok}, stderr: {stderr}"));
            }
            let (ok, _, stderr) =
                run_gfs(["gfs", "checkout", "--path", path(repo), "--force", "main"]);
            assert!(
                ok,
                "checkout --force main should discard {kind}; stderr: {stderr}"
            );
        }
        assert!(
            accepted.is_empty(),
            "each change must be refused as uncommitted work; these were not:\n{}",
            accepted.join("\n")
        );
    });
}

/// The persistent statistics are recomputed in the background after a bulk
/// insert, after the commit that captured it: no user change, so the round trip
/// passes.
#[test]
#[serial]
fn statistics_recomputed_after_a_commit_are_not_uncommitted_work() {
    with_fresh_repo(|repo| {
        main_and_other(repo);
        assert_checkout(repo, "main", "first visit back");
        mysql(
            repo,
            "INSERT INTO shop.t (v) SELECT 'bulk' FROM information_schema.COLUMNS a, \
             information_schema.COLUMNS b LIMIT 50000",
        );
        commit(repo, "bulk");
        let before = mysql(
            repo,
            "SELECT n_rows, last_update FROM mysql.innodb_table_stats \
             WHERE database_name = 'shop' AND table_name = 't'",
        );
        // InnoDB recalculates after 10% of a table changes, asynchronously.
        thread::sleep(Duration::from_secs(30));
        let after = mysql(
            repo,
            "SELECT n_rows, last_update FROM mysql.innodb_table_stats \
             WHERE database_name = 'shop' AND table_name = 't'",
        );
        eprintln!("statistics at commit: {before}statistics 30 s later: {after}");
        assert_checkout(repo, "other", "leaving main after the recalculation");
        assert_checkout(repo, "main", "statistics are not uncommitted work");
    });
}
