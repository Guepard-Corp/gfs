use std::path::Path;
use std::process::Command;

use gfs_compute_docker::DockerCompute;
use gfs_domain::ports::compute::{Compute, ComputeError, InstanceId};

const IMAGE: &str = "alpine:3.20";

fn docker_ok() -> bool {
    std::env::var("GFS_DOCKER_IT").ok().as_deref() == Some("1")
        && Command::new("docker")
            .args(["info"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

struct Container(&'static str);

impl Container {
    fn start(name: &'static str) -> Self {
        Self::start_with(name, &[])
    }

    fn start_with(name: &'static str, options: &[&str]) -> Self {
        let _ = Command::new("docker").args(["rm", "-f", name]).output();
        let started = Command::new("docker")
            .args(["run", "-d", "--name", name])
            .args(options)
            .args([IMAGE, "sleep", "600"])
            .output()
            .expect("docker run");
        assert!(started.status.success(), "container {name} did not start");
        Self(name)
    }

    fn id(&self) -> InstanceId {
        InstanceId(self.0.to_string())
    }

    fn sh(&self, command: &str) -> String {
        let output = Command::new("docker")
            .args(["exec", "--user", "root", self.0, "sh", "-c", command])
            .output()
            .expect("docker exec");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = Command::new("docker").args(["rm", "-f", self.0]).output();
    }
}

fn patterned_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test]
async fn put_file_creates_the_directory_and_replaces_an_existing_file() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure Docker is running");
        return;
    }
    let container = Container::start("gfs-it-put-file");
    let compute = DockerCompute::new().expect("docker client");
    let dir = Path::new("/var/lib/data/.guepard_extensions");

    compute
        .put_file(&container.id(), dir, "installed.json", b"first")
        .await
        .expect("first put");
    compute
        .put_file(&container.id(), dir, "installed.json", b"{\"version\":1}")
        .await
        .expect("second put");

    assert_eq!(
        container.sh("cat /var/lib/data/.guepard_extensions/installed.json"),
        "{\"version\":1}"
    );
    assert_eq!(
        container.sh("ls -A /var/lib/data/.guepard_extensions"),
        "installed.json"
    );
}

#[tokio::test]
async fn put_file_carries_a_large_binary_payload_unchanged() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure Docker is running");
        return;
    }
    let container = Container::start("gfs-it-put-file-large");
    let compute = DockerCompute::new().expect("docker client");
    let content = patterned_bytes(100 * 1024 * 1024);
    let expected_digest = {
        let host_copy = tempfile::NamedTempFile::new().expect("tempfile");
        std::fs::write(host_copy.path(), &content).expect("write");
        let output = Command::new("shasum")
            .args(["-a", "256"])
            .arg(host_copy.path())
            .output()
            .expect("shasum");
        String::from_utf8_lossy(&output.stdout)[..64].to_string()
    };

    compute
        .put_file(
            &container.id(),
            Path::new("/data"),
            "postgis-3.6.1.tar.zst",
            &content,
        )
        .await
        .expect("large put");

    assert_eq!(
        container.sh("sha256sum /data/postgis-3.6.1.tar.zst | cut -c1-64"),
        expected_digest
    );
}

#[tokio::test]
async fn put_file_refuses_a_name_outside_the_directory_before_touching_the_instance() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure Docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker client");

    let refused = compute
        .put_file(
            &InstanceId("gfs-it-put-file-absent".into()),
            Path::new("/data"),
            "../escape",
            b"x",
        )
        .await;

    assert!(matches!(&refused, Err(ComputeError::Internal(m)) if m.contains("file name")));
}

#[tokio::test]
async fn put_file_reports_an_instance_that_does_not_exist() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure Docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker client");

    let missing = compute
        .put_file(
            &InstanceId("gfs-it-put-file-absent".into()),
            Path::new("/data"),
            "a.json",
            b"x",
        )
        .await;

    assert!(
        matches!(missing, Err(ComputeError::NotFound(_))),
        "{missing:?}"
    );
}

#[tokio::test]
async fn an_instance_handed_a_run_as_user_execs_and_receives_files_as_that_user() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure Docker is running");
        return;
    }
    let container = Container::start_with(
        "gfs-it-put-file-run-as",
        &["--user", "0:0", "-e", "GFS_RUN_AS=1000:1000"],
    );
    container.sh("mkdir -p /data && chown 1000:1000 /data");
    let compute = DockerCompute::new().expect("docker client");
    let exec_uid = |user: Option<&'static str>| {
        let compute = &compute;
        let id = container.id();
        async move {
            let output = compute.exec(&id, "id -u", user).await.expect("exec");
            output.stdout.trim().to_string()
        }
    };

    assert_eq!(exec_uid(None).await, "1000");
    assert_eq!(exec_uid(Some("root")).await, "0");
    assert_eq!(exec_uid(Some("0")).await, "0");

    compute
        .put_file(
            &container.id(),
            Path::new("/data/.guepard_extensions"),
            "installed.json",
            b"{}",
        )
        .await
        .expect("put");

    assert_eq!(
        container.sh("stat -c %u:%g /data/.guepard_extensions /data/.guepard_extensions/*"),
        "1000:1000\n1000:1000"
    );
}
