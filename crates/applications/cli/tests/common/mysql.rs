//! Shared utilities for MySQL integration tests.

#![allow(dead_code)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::Duration;

use super::cli_runner;
use super::container_runtime;
use gfs_domain::repo_utils::repo_layout;

pub const TEST_VERSION: &str = "8.0";

/// Guard that stops and removes the repository's container on drop (success or
/// panic). Checkout may recreate the container, so the current one is looked up
/// again as well.
struct ContainerCleanupGuard {
    initial_container_id: String,
    repo_path: PathBuf,
}

impl Drop for ContainerCleanupGuard {
    fn drop(&mut self) {
        let current = repo_layout::get_runtime_config(&self.repo_path)
            .ok()
            .flatten()
            .map(|r| r.container_name);
        for id in std::iter::once(self.initial_container_id.clone()).chain(current) {
            let _ = container_runtime::runtime_command()
                .args(["stop", &id])
                .output();
            let _ = container_runtime::runtime_command()
                .args(["rm", "-f", &id])
                .output();
        }
        // Snapshot directories are read-only, which makes the temp dir's own
        // removal fail silently and leave each repository (about 1 GB) behind.
        make_writable(&self.repo_path);
    }
}

#[cfg(not(unix))]
fn make_writable(_dir: &Path) {}

#[cfg(unix)]
fn make_writable(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

/// Create a fresh repo with MySQL, run the given closure, then clean up the
/// container.
///
/// Skips (does not fail) when the `mysql:8.0` image is not present locally,
/// following the repo's "skip gracefully when prerequisites are missing" rule:
/// `gfs init` would otherwise pull it, which a test run should not do.
pub fn with_fresh_repo<F>(f: F)
where
    F: FnOnce(&Path),
{
    let image = format!("mysql:{TEST_VERSION}");
    let img_ok = container_runtime::runtime_command()
        .args(["image", "inspect", &image])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !img_ok {
        eprintln!("SKIP: image {image} absent — pull it with: docker pull {image}");
        return;
    }

    let temp = crate::common::shared_tempdir::shared_tempdir().expect("create temp dir for repo");
    let repo_path = temp.path();

    assert!(
        cli_runner::gfs_init_with_provider(repo_path, "mysql", TEST_VERSION),
        "gfs init should succeed"
    );
    let _container_guard = ContainerCleanupGuard {
        initial_container_id: get_container_id(repo_path),
        repo_path: repo_path.to_path_buf(),
    };
    let (ok, _, _) = cli_runner::gfs_config(repo_path, "user.name", Some("Test User"));
    assert!(ok, "gfs config user.name should succeed");
    let (ok, _, _) = cli_runner::gfs_config(repo_path, "user.email", Some("test@example.com"));
    assert!(ok, "gfs config user.email should succeed");
    assert!(
        wait_for_mysql(repo_path),
        "MySQL should be ready before test body"
    );

    f(repo_path);
}

pub fn get_container_id(repo_path: &Path) -> String {
    repo_layout::get_runtime_config(repo_path)
        .ok()
        .flatten()
        .map(|r| r.container_name)
        .expect("runtime config with container_name")
}

/// Run `sql` as root inside the repository's current container, sent on stdin.
/// Returns whether the client succeeded, and its output.
pub fn run_mysql(repo_path: &Path, sql: &str) -> (bool, String) {
    let mut child = container_runtime::runtime_command()
        .args([
            "exec",
            "-i",
            &get_container_id(repo_path),
            "sh",
            "-c",
            r#"MYSQL_PWD="$MYSQL_ROOT_PASSWORD" mysql -h 127.0.0.1 -u root -N -B"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run mysql client");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(sql.as_bytes())
        .expect("write sql");
    let out = child.wait_with_output().expect("wait for mysql client");
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// Like [`run_mysql`], panicking when the statement fails.
pub fn mysql(repo_path: &Path, sql: &str) -> String {
    let (ok, out) = run_mysql(repo_path, sql);
    assert!(ok, "`{sql}` should succeed; got: {out}");
    out
}

pub fn wait_for_mysql(repo_path: &Path) -> bool {
    let mut last = String::new();
    for _ in 0..120 {
        let (ok, out) = run_mysql(repo_path, "SELECT 1");
        if ok {
            return true;
        }
        last = out;
        thread::sleep(Duration::from_millis(500));
    }
    eprintln!("mysql readiness failed, last output:\n{last}");
    false
}
