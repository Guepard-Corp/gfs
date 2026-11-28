use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gfs_compute_kubernetes::checkout::reprovision_unexposed_after_pvc_restore;
use gfs_compute_kubernetes::{KubernetesCompute, ManagementPassword};
use gfs_db_providers::postgresql::PostgresqlProvider;
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::model::config::{EnvironmentConfig, GfsConfig, RuntimeConfig};
use gfs_domain::model::db_user::RoleSpec;
use gfs_domain::ports::compute::{
    Compute, ComputeDefinition, ExecOutput, InstanceId, StartOptions,
};
use gfs_domain::ports::database_provider::{
    ConnectionParams, ContainerProvider, DatabaseProvider, InMemoryDatabaseProviderRegistry,
    StdinCommand,
};
use gfs_domain::ports::repository::Repository;

const PASSWORD: &str = r"s3:cr\et p@ss";
const LOCAL_LOGINS: [(&str, &str); 2] = [
    (
        "the unix socket",
        "psql -w -U postgres -d postgres -tAc 'select 1'",
    ),
    (
        "127.0.0.1",
        "psql -w -h 127.0.0.1 -U postgres -d postgres -tAc 'select 1'",
    ),
];

fn bench_namespace() -> Option<String> {
    if std::env::var("GFS_K8S_IT").ok().as_deref() != Some("1") {
        return None;
    }
    std::env::var("GFS_K8S_IT_NAMESPACE").ok()
}

fn write_repository_of(instance: &str, repo_path: &std::path::Path) {
    let image = definition().image;
    let version = image.split(':').nth(1).unwrap_or("17").to_string();
    std::fs::create_dir_all(repo_path.join(".gfs")).expect("mkdir .gfs");
    GfsConfig {
        mount_point: None,
        version: String::new(),
        description: String::new(),
        user: None,
        environment: Some(EnvironmentConfig {
            database_provider: "postgres".into(),
            database_version: version,
            database_port: None,
            display_name: None,
        }),
        runtime: Some(RuntimeConfig {
            runtime_provider: "kubernetes".into(),
            runtime_version: "latest".into(),
            container_name: instance.into(),
        }),
        storage: None,
        compute: None,
        deleted_branch_retention_days: None,
    }
    .save(repo_path)
    .expect("save config");
}

fn definition() -> ComputeDefinition {
    let mut definition = PostgresqlProvider::new().definition();
    if let Ok(image) = std::env::var("GFS_K8S_IT_POSTGRES_IMAGE") {
        definition.image = image;
    }
    for var in &mut definition.env {
        if var.name == "POSTGRES_PASSWORD" {
            var.default = Some(PASSWORD.to_string());
        }
    }
    definition
}

struct Database {
    compute: KubernetesCompute,
    namespace: String,
    id: InstanceId,
}

impl Database {
    async fn provision(namespace: String) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let compute = KubernetesCompute::new(Some(namespace.clone()))
            .await
            .expect("kubernetes compute");
        let id = compute.provision(&definition()).await.expect("provision");
        let database = Self {
            compute,
            namespace,
            id,
        };
        database
            .compute
            .start(&database.id, StartOptions::default())
            .await
            .expect("start");
        database.wait_until_ready().await;
        database
    }

    async fn exec(&self, command: &str) -> ExecOutput {
        self.compute
            .exec(&self.id, command, None)
            .await
            .expect("exec")
    }

    async fn run(&self, command: &str) -> ExecOutput {
        let output = self.exec(command).await;
        assert_eq!(
            output.exit_code, 0,
            "`{command}` failed: {}{}",
            output.stdout, output.stderr
        );
        output
    }

    async fn run_with_stdin(&self, command: &StdinCommand) -> ExecOutput {
        let output = self
            .compute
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

    async fn wait_until(&self, what: &str, command: &str) {
        let deadline = Instant::now() + Duration::from_secs(240);
        loop {
            if let Ok(output) = self.compute.exec(&self.id, command, None).await
                && output.exit_code == 0
            {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn wait_until_ready(&self) {
        self.wait_until(
            "postgres to accept connections",
            "pg_isready -q -h 127.0.0.1 -U postgres",
        )
        .await;
    }

    async fn assert_passwordless_local_logins_are_refused(&self) {
        for (route, login) in LOCAL_LOGINS {
            let output = self.exec(&format!("PGPASSFILE=/nonexistent {login}")).await;
            assert!(
                output.exit_code != 0 && output.stderr.contains("no password supplied"),
                "a login over {route} without a password must be refused, got: {}{}",
                output.stdout,
                output.stderr
            );
        }
    }

    fn secret_entry(&self, secret: &str, key: &str) -> String {
        self.kubectl(&[
            "get",
            "secret",
            secret,
            "-o",
            &format!("jsonpath={{.data.{key}}}"),
        ])
    }

    fn kubectl(&self, args: &[&str]) -> String {
        let output = Command::new("kubectl")
            .args(["-n", self.namespace.as_str()])
            .args(args)
            .output()
            .expect("kubectl");
        assert!(
            output.status.success(),
            "kubectl {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let instance = self.id.0.as_str();
        let _ = Command::new("kubectl")
            .args(["-n", self.namespace.as_str(), "delete", "--wait=false"])
            .arg(format!("statefulset/{instance}"))
            .arg(format!("service/{instance}-svc"))
            .arg(format!("persistentvolumeclaim/{instance}-data"))
            .arg(format!("secret/{instance}-credentials"))
            .output();
    }
}

#[tokio::test]
async fn a_pod_refuses_passwordless_local_logins_and_every_management_flow_logs_in() {
    let Some(namespace) = bench_namespace() else {
        eprintln!("skip: set GFS_K8S_IT=1 and GFS_K8S_IT_NAMESPACE");
        return;
    };
    let database = Database::provision(namespace).await;
    let provider = PostgresqlProvider::new();
    let params = ConnectionParams {
        host: "127.0.0.1".to_string(),
        port: 5432,
        env: vec![("POSTGRES_PASSWORD".to_string(), PASSWORD.to_string())],
    };

    assert_eq!(
        database.run("printenv PGPASSFILE").await.stdout.trim(),
        "/run/guepard/pg/pgpass"
    );
    assert_eq!(
        database
            .run("stat -L -c '%a %u:%g' /run/guepard/pg/pgpass")
            .await
            .stdout
            .trim(),
        "400 0:0"
    );
    assert_eq!(
        database.run("cat /gfs-hba/pg_hba.conf").await.stdout.trim(),
        "local all all scram-sha-256\n\
         host all all 127.0.0.1/32 scram-sha-256\n\
         host all all ::1/128 scram-sha-256"
    );
    assert_eq!(
        database
            .run("psql -w -U postgres -d postgres -tAc 'show hba_file'")
            .await
            .stdout
            .trim(),
        "/gfs-hba/pg_hba.conf"
    );
    database
        .assert_passwordless_local_logins_are_refused()
        .await;
    for (_, login) in LOCAL_LOGINS {
        assert_eq!(database.run(login).await.stdout.trim(), "1");
    }

    for probe in provider.container_startup_probes() {
        database.run(probe).await;
    }
    let create = provider
        .create_role_command(&RoleSpec {
            username: "app_user".into(),
            password: "first pw".into(),
            preset: None,
            default_privileges_owner: None,
        })
        .expect("create role command");
    database.run_with_stdin(&create).await;
    let alter = provider
        .alter_password_command("app_user", "second pw")
        .expect("alter password command");
    database.run_with_stdin(&alter).await;
    let roles = database
        .run(&provider.list_roles_command().expect("list roles"))
        .await;
    assert!(roles.stdout.contains("app_user"), "got: {}", roles.stdout);
    let query = provider
        .query_in_instance_command("SELECT 41 + 1;", None)
        .expect("query command");
    assert!(database.run(&query).await.stdout.contains("42"));
    for checkpoint in
        ContainerProvider::prepare_for_snapshot(&provider, &params).expect("checkpoint")
    {
        database.run(&checkpoint).await;
    }
    let extraction = provider
        .schema_extraction_spec(&params)
        .expect("schema extraction spec")
        .expect("postgres extracts schemas");
    assert!(
        database
            .run(&extraction.command)
            .await
            .stdout
            .contains("PostgreSQL")
    );
}

#[tokio::test]
async fn a_database_whose_secret_predates_the_pgpass_key_gets_it_when_it_is_reprovisioned() {
    let Some(namespace) = bench_namespace() else {
        eprintln!("skip: set GFS_K8S_IT=1 and GFS_K8S_IT_NAMESPACE");
        return;
    };
    let database = Database::provision(namespace).await;
    let instance = database.id.0.clone();
    let secret = format!("{instance}-credentials");
    let login = LOCAL_LOGINS[1].1;

    let password_before = database.secret_entry(&secret, "POSTGRES_PASSWORD");
    database.kubectl(&[
        "patch",
        "secret",
        &secret,
        "--type=json",
        "-p",
        r#"[{"op":"remove","path":"/data/pgpass"}]"#,
    ]);
    database.kubectl(&["delete", "pod", &format!("{instance}-0"), "--wait=true"]);
    database.wait_until_ready().await;

    let without_key = database.exec(login).await;
    assert!(
        without_key.exit_code != 0 && without_key.stderr.contains("no password supplied"),
        "the pod starts without the key, and its management login is refused, got: {}{}",
        without_key.stdout,
        without_key.stderr
    );

    database
        .compute
        .provision_pinned(&definition(), &instance, None)
        .await
        .expect("reprovision");
    database
        .wait_until("the password file to reach the pod", login)
        .await;

    assert_eq!(database.run(login).await.stdout.trim(), "1");
    database
        .assert_passwordless_local_logins_are_refused()
        .await;
    assert_eq!(
        database.secret_entry(&secret, "POSTGRES_PASSWORD"),
        password_before,
        "the reprovision completes the Secret from its own password"
    );
    assert!(!database.secret_entry(&secret, "pgpass").is_empty());
}

#[tokio::test]
async fn a_reprovision_with_a_fresh_management_password_logs_in_with_it_and_refuses_the_old_one() {
    let Some(namespace) = bench_namespace() else {
        eprintln!("skip: set GFS_K8S_IT=1 and GFS_K8S_IT_NAMESPACE");
        return;
    };
    const FRESH_PASSWORD: &str = r"fr3sh:p\w for-the-clone";
    let database = Database::provision(namespace).await;
    let instance = database.id.0.clone();
    let secret = format!("{instance}-credentials");
    let login = LOCAL_LOGINS[1].1;
    let login_with_the_old_password =
        format!("PGPASSFILE=/nonexistent PGPASSWORD='{PASSWORD}' {login}");
    assert_eq!(
        database
            .run(&login_with_the_old_password)
            .await
            .stdout
            .trim(),
        "1"
    );

    database
        .run(&format!(
            "psql -w -h 127.0.0.1 -U postgres -d postgres -v ON_ERROR_STOP=1 \
             -c \"ALTER ROLE postgres PASSWORD '{FRESH_PASSWORD}'\""
        ))
        .await;
    let stale_file = database.exec(login).await;
    assert!(
        stale_file.exit_code != 0 && stale_file.stderr.contains("password authentication failed"),
        "the source's password file no longer opens the masked clone, got: {}{}",
        stale_file.stdout,
        stale_file.stderr
    );

    let repo = tempfile::tempdir().expect("repo dir");
    write_repository_of(&instance, repo.path());
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    gfs_db_providers::register_all(&*registry).expect("register providers");
    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let fresh = ManagementPassword::new(FRESH_PASSWORD).expect("management password");

    reprovision_unexposed_after_pvc_restore(
        &database.compute,
        registry,
        repository,
        repo.path(),
        format!("{instance}-data"),
        Some(&fresh),
    )
    .await
    .expect("reprovision with a fresh management password");
    database
        .wait_until("the fresh password file to reach the pod", login)
        .await;

    assert_eq!(database.run(login).await.stdout.trim(), "1");
    let old_password = database.exec(&login_with_the_old_password).await;
    assert!(
        old_password.exit_code != 0
            && old_password
                .stderr
                .contains("password authentication failed"),
        "the source's password is refused, got: {}{}",
        old_password.stdout,
        old_password.stderr
    );
    database
        .assert_passwordless_local_logins_are_refused()
        .await;
    assert_eq!(
        database
            .run("cat /run/guepard/pg/pgpass")
            .await
            .stdout
            .trim(),
        r"*:*:*:*:fr3sh\:p\\w for-the-clone"
    );
    assert_eq!(
        database.kubectl(&[
            "get",
            "secret",
            &secret,
            "-o",
            "go-template={{.data.POSTGRES_PASSWORD | base64decode}}"
        ]),
        FRESH_PASSWORD
    );
    let template_env = database.kubectl(&[
        "get",
        "statefulset",
        &instance,
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env}",
    ]);
    assert!(
        !template_env.contains("fr3sh"),
        "the password is no literal env of the pod template"
    );
}
