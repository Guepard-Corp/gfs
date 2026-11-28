use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use gfs_compute_docker::DockerCompute;
use gfs_db_providers::postgresql::PostgresqlProvider;
use gfs_domain::ports::compute::{Compute, InstanceId, StartOptions};
use gfs_domain::ports::database_provider::ContainerProvider;
use gfs_domain::utils::current_user::current_user_uid_gid;
use tempfile::TempDir;

const PASSWORD: &str = r"s3:cr\et p@ss";
const PGPASS_PATH: &str = "/run/guepard/pg/pgpass";
const SELECT_ONE_OVER_THE_CONTAINER_ADDRESS: &str =
    r#"psql -w -h "$(hostname -i)" -U postgres -d postgres -tAc 'select 1'"#;

static PROVISIONING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn docker_ok() -> bool {
    std::env::var("GFS_DOCKER_IT").ok().as_deref() == Some("1")
        && Command::new("docker")
            .args(["info"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
}

fn shared_workspace() -> TempDir {
    let home = std::env::var_os("HOME").expect("HOME");
    let base = Path::new(&home).join(".gfs-test-tmp");
    std::fs::create_dir_all(&base).expect("shared temp base");
    TempDir::new_in(base).expect("workspace")
}

struct Database {
    id: InstanceId,
    workspace: TempDir,
}

impl Database {
    async fn provision(compute: &DockerCompute) -> Self {
        let workspace = shared_workspace();
        let data_dir = workspace.path().join("data");
        std::fs::create_dir(&data_dir).expect("data dir");

        let mut definition = PostgresqlProvider::new().definition();
        if let Ok(image) = std::env::var("GFS_DOCKER_IT_POSTGRES_IMAGE") {
            definition.image = image;
        }
        for var in &mut definition.env {
            if var.name == "POSTGRES_PASSWORD" {
                var.default = Some(PASSWORD.to_string());
            }
        }
        definition.host_data_dir = Some(data_dir);
        definition.user = current_user_uid_gid();

        let id = {
            let _one_container_name_per_millisecond = PROVISIONING.lock().await;
            let id = compute.provision(&definition).await.expect("provision");
            tokio::time::sleep(Duration::from_millis(2)).await;
            id
        };
        let database = Self { id, workspace };
        compute
            .start(&database.id, StartOptions::default())
            .await
            .expect("start");
        database.wait_until_ready();
        database
    }

    fn exec(&self, docker_args: &[&str], shell: &str) -> (bool, String) {
        let output = Command::new("docker")
            .arg("exec")
            .args(docker_args)
            .args([self.id.0.as_str(), "sh", "-c", shell])
            .output()
            .expect("docker exec");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text.trim().to_string())
    }

    fn wait_until_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(240);
        while !self.exec(&[], "pg_isready -q -h 127.0.0.1 -U postgres").0 {
            assert!(
                self.inspect("{{.State.Running}}") == "true" && Instant::now() < deadline,
                "postgres did not become ready; last log lines:\n{}",
                self.last_log_lines()
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn last_log_lines(&self) -> String {
        let output = Command::new("docker")
            .args(["logs", "--tail", "8", self.id.0.as_str()])
            .output()
            .expect("docker logs");
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    fn inspect(&self, format: &str) -> String {
        let output = Command::new("docker")
            .args(["inspect", "--format", format, self.id.0.as_str()])
            .output()
            .expect("docker inspect");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", "-v", self.id.0.as_str()])
            .output();
    }
}

#[tokio::test]
async fn a_provisioned_database_logs_in_with_its_mounted_password_file() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;

    assert_eq!(
        database.exec(&[], &format!("stat -c %a {PGPASS_PATH}")),
        (true, "400".to_string())
    );
    assert_eq!(
        database.exec(&[], "printenv PGPASSFILE"),
        (true, PGPASS_PATH.to_string())
    );
    assert_eq!(
        database.exec(&[], SELECT_ONE_OVER_THE_CONTAINER_ADDRESS),
        (true, "1".to_string()),
        "the container's own user logs in with the file"
    );
    assert_eq!(
        database.exec(&["-u", "0:0"], SELECT_ONE_OVER_THE_CONTAINER_ADDRESS),
        (true, "1".to_string()),
        "root, the user of gfs management commands, logs in with the file"
    );

    let (logged_in, output) = database.exec(
        &["-e", "PGPASSFILE=/nonexistent"],
        SELECT_ONE_OVER_THE_CONTAINER_ADDRESS,
    );
    assert!(
        !logged_in && output.contains("no password supplied"),
        "without the file the same login is refused, got: {output}"
    );
}

#[tokio::test]
async fn the_password_file_is_bound_read_only_from_beside_the_data_directory() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;

    let host_file = database
        .workspace
        .path()
        .canonicalize()
        .expect("workspace")
        .join("gfs-run")
        .join("pg")
        .join("pgpass");
    assert_eq!(
        std::fs::read_to_string(&host_file).expect("host password file"),
        "*:*:*:*:s3\\:cr\\\\et p@ss\n"
    );
    assert!(
        !database
            .workspace
            .path()
            .join("data")
            .join("pgpass")
            .exists(),
        "the password file stays out of the snapshotted data directory"
    );

    let (wrote, _) = database.exec(&["-u", "0:0"], &format!("echo x >> {PGPASS_PATH}"));
    assert!(!wrote, "the mount is read-only even for root");

    let binds = database.inspect("{{json .HostConfig.Binds}}");
    assert!(
        binds.contains("/gfs-run/pg:/run/guepard/pg:ro"),
        "got binds: {binds}"
    );
    let command = database.inspect("{{json .Config.Cmd}}");
    assert!(
        !command.contains(PASSWORD),
        "the password is in no command argument"
    );
}

#[tokio::test]
async fn the_password_file_survives_a_restart() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;

    compute.restart(&database.id).await.expect("restart");
    database.wait_until_ready();

    assert_eq!(
        database.exec(&[], SELECT_ONE_OVER_THE_CONTAINER_ADDRESS),
        (true, "1".to_string())
    );
}
