use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use gfs_compute_docker::DockerCompute;
use gfs_db_providers::postgresql::PostgresqlProvider;
use gfs_domain::model::db_user::{DeployEnvSpec, RoleSpec};
use gfs_domain::ports::compute::{Compute, ExecOutput, InstanceId, StartOptions};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DatabaseProvider, StdinCommand,
};
use gfs_domain::utils::current_user::current_user_uid_gid;
use tempfile::TempDir;

const PASSWORD: &str = r"s3:cr\et p@ss";
const PGPASS_PATH: &str = "/run/guepard/pg/pgpass";
const HBA_PATH: &str = "/gfs-hba/pg_hba.conf";
const SELECT_ONE_OVER_THE_CONTAINER_ADDRESS: &str =
    r#"psql -w -h "$(hostname -i)" -U postgres -d postgres -tAc 'select 1'"#;
const LOCAL_LOGINS: [(&str, &str); 3] = [
    (
        "the unix socket",
        "psql -w -U postgres -d postgres -tAc 'select 1'",
    ),
    (
        "127.0.0.1",
        "psql -w -h 127.0.0.1 -U postgres -d postgres -tAc 'select 1'",
    ),
    (
        "::1",
        "psql -w -h ::1 -U postgres -d postgres -tAc 'select 1'",
    ),
];
const SEALED_RULES: &str = "local all all scram-sha-256\n\
     host all all 127.0.0.1/32 scram-sha-256\n\
     host all all ::1/128 scram-sha-256\n\
     host all all all scram-sha-256";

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

    fn assert_local_logins_need_the_password_file(&self) {
        for (route, login) in LOCAL_LOGINS {
            for user in [None, Some("0:0"), Some("postgres")] {
                let mut without_file = vec!["-e", "PGPASSFILE=/nonexistent"];
                without_file.extend(user.iter().flat_map(|u| ["-u", *u]));
                let (logged_in, output) = self.exec(&without_file, login);
                assert!(
                    !logged_in && output.contains("no password supplied"),
                    "a login over {route} as {user:?} without a password must be refused, \
                     got: {output}"
                );
            }
            for user in [None, Some("0:0")] {
                let with_file: Vec<&str> = user.iter().flat_map(|u| ["-u", *u]).collect();
                assert_eq!(
                    self.exec(&with_file, login),
                    (true, "1".to_string()),
                    "a login over {route} as {user:?} with the password file must succeed"
                );
            }
        }
    }

    async fn run(&self, compute: &DockerCompute, command: &str) -> ExecOutput {
        let output = compute.exec(&self.id, command, None).await.expect("exec");
        assert_eq!(
            output.exit_code, 0,
            "`{command}` failed: {}{}",
            output.stdout, output.stderr
        );
        output
    }

    async fn run_with_stdin(&self, compute: &DockerCompute, command: &StdinCommand) -> ExecOutput {
        let output = compute
            .exec_with_stdin(&self.id, &command.command, command.stdin.as_bytes(), None)
            .await
            .expect("exec");
        assert_eq!(
            output.exit_code, 0,
            "`{}` failed: {}{}",
            command.command, output.stdout, output.stderr
        );
        output
    }

    fn login_from_a_sidecar(&self, password: Option<&str>) -> (bool, String) {
        let address = self.inspect("{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}");
        let image = self.inspect("{{.Config.Image}}");
        let mut command = Command::new("docker");
        command.args(["run", "--rm", "--entrypoint", "psql"]);
        if let Some(password) = password {
            command.args(["-e", &format!("PGPASSWORD={password}")]);
        }
        let output = command
            .args([image.as_str(), "-w", "-h", address.as_str()])
            .args(["-U", "postgres", "-d", "postgres", "-tAc", "select 1"])
            .output()
            .expect("docker run");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        (output.status.success(), text.trim().to_string())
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

#[tokio::test]
async fn a_local_login_without_the_password_is_refused_on_first_boot_and_after_a_restart() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;

    database.assert_local_logins_need_the_password_file();

    compute.restart(&database.id).await.expect("restart");
    database.wait_until_ready();

    database.assert_local_logins_need_the_password_file();
}

#[tokio::test]
async fn the_server_reads_the_sealed_file_and_its_first_boot_initialisation_completes() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;

    assert_eq!(
        database.exec(&[], "psql -w -U postgres -d postgres -tAc 'show hba_file'"),
        (true, HBA_PATH.to_string())
    );
    assert_eq!(
        database.exec(&[], &format!("cat {HBA_PATH}")),
        (true, SEALED_RULES.to_string())
    );
    let logs = Command::new("docker")
        .args(["logs", database.id.0.as_str()])
        .output()
        .expect("docker logs");
    assert!(
        String::from_utf8_lossy(&logs.stdout).contains("PostgreSQL init process complete"),
        "the image entrypoint must finish its first-boot initialisation under scram"
    );
    assert!(
        !database
            .workspace
            .path()
            .join("data")
            .join("pg_hba.conf.gfs")
            .exists()
    );
}

#[tokio::test]
async fn the_deploy_bootstrap_confines_the_management_role_in_the_file_the_server_reads() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;
    let bootstrap = PostgresqlProvider::new()
        .bootstrap_deploy_env_command(&DeployEnvSpec {
            owner: "app_owner".into(),
            owner_password: "owner-pw".into(),
            group: "developers".into(),
            database: "postgres".into(),
        })
        .expect("bootstrap command");

    let output = compute
        .exec_with_stdin(
            &database.id,
            &bootstrap.command,
            bootstrap.stdin.as_bytes(),
            None,
        )
        .await
        .expect("exec");
    assert_eq!(output.exit_code, 0, "bootstrap failed: {}", output.stderr);

    let expected = format!(
        "# gfs-managed loopback-only postgres\n\
         local all \"postgres\" scram-sha-256\n\
         host all \"postgres\" 127.0.0.1/32 scram-sha-256\n\
         host all \"postgres\" ::1/128 scram-sha-256\n\
         host all \"postgres\" all reject\n\
         {SEALED_RULES}"
    );
    assert_eq!(
        database.exec(&[], &format!("cat {HBA_PATH}")),
        (true, expected)
    );

    database.assert_local_logins_need_the_password_file();
    let (logged_in, output) = database.exec(&[], SELECT_ONE_OVER_THE_CONTAINER_ADDRESS);
    assert!(
        !logged_in && output.contains("pg_hba.conf rejects connection"),
        "the management role is refused off loopback even with its password, got: {output}"
    );
    assert_eq!(
        database.exec(
            &["-e", "PGPASSWORD=owner-pw"],
            r#"psql -w -h "$(hostname -i)" -U app_owner -d postgres -tAc 'select 1'"#
        ),
        (true, "1".to_string()),
        "a client role still logs in over the endpoint with its own password"
    );
}

#[tokio::test]
async fn every_management_flow_logs_in_on_a_sealed_database() {
    if !docker_ok() {
        eprintln!("skip: set GFS_DOCKER_IT=1 and ensure docker is running");
        return;
    }
    let compute = DockerCompute::new().expect("docker compute");
    let database = Database::provision(&compute).await;
    let provider = PostgresqlProvider::new();
    let params = ConnectionParams {
        host: "127.0.0.1".to_string(),
        port: 5432,
        env: vec![("POSTGRES_PASSWORD".to_string(), PASSWORD.to_string())],
    };
    database.assert_local_logins_need_the_password_file();

    for probe in provider.container_startup_probes() {
        database.run(&compute, probe).await;
    }

    let create = provider
        .create_role_command(&RoleSpec {
            username: "app_user".into(),
            password: "first pw".into(),
            preset: None,
            default_privileges_owner: None,
        })
        .expect("create role command");
    database.run_with_stdin(&compute, &create).await;

    let alter = provider
        .alter_password_command("app_user", "second pw")
        .expect("alter password command");
    database.run_with_stdin(&compute, &alter).await;
    assert_eq!(
        database.exec(
            &["-e", "PGPASSWORD=second pw"],
            r#"psql -w -h "$(hostname -i)" -U app_user -d postgres -tAc 'select 1'"#
        ),
        (true, "1".to_string())
    );

    let roles = database
        .run(
            &compute,
            &provider.list_roles_command().expect("list roles"),
        )
        .await;
    assert!(roles.stdout.contains("app_user"), "got: {}", roles.stdout);

    let query = provider
        .query_in_instance_command("SELECT 41 + 1;", None)
        .expect("query command");
    assert!(database.run(&compute, &query).await.stdout.contains("42"));
    let query_on_stdin = provider
        .query_in_instance_stdin_command("SELECT 20 + 3;", None)
        .expect("stdin query command");
    assert!(
        database
            .run_with_stdin(&compute, &query_on_stdin)
            .await
            .stdout
            .contains("23")
    );

    for checkpoint in
        ContainerProvider::prepare_for_snapshot(&provider, &params).expect("checkpoint")
    {
        database.run(&compute, &checkpoint).await;
    }

    let extraction = provider
        .schema_extraction_spec(&params)
        .expect("schema extraction spec")
        .expect("postgres extracts schemas");
    let extracted = database.run(&compute, &extraction.command).await;
    assert!(
        extracted.stdout.contains("PostgreSQL") && extracted.stdout.contains("GFS_SCHEMA_DDL"),
        "got: {}",
        extracted.stdout
    );
    assert!(
        !extracted.stderr.contains("no password supplied")
            && !extracted.stderr.contains("authentication failed"),
        "got: {}",
        extracted.stderr
    );

    assert_eq!(
        database.login_from_a_sidecar(Some(PASSWORD)),
        (true, "1".to_string()),
        "a sidecar, like the local side of the clone bootstrap, logs in with its own PGPASSWORD"
    );
    let (logged_in, output) = database.login_from_a_sidecar(None);
    assert!(
        !logged_in && output.contains("no password supplied"),
        "got: {output}"
    );
}
