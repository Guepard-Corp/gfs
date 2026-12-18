use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gfs_compute_docker::DockerCompute;
use gfs_domain::adapters::gfs_repository::GfsRepository;
use gfs_domain::model::config::{GfsConfig, RepoCredentials};
use gfs_domain::ports::compute::Compute;
use gfs_domain::ports::database_provider::InMemoryDatabaseProviderRegistry;
use gfs_domain::ports::repository::Repository;
use gfs_domain::ports::storage::StoragePort;
use gfs_domain::usecases::repository::commit_repo_usecase::CommitRepoUseCase;
use gfs_domain::usecases::repository::execute_query_usecase::ExecuteQueryUseCase;
use gfs_domain::usecases::repository::export_repo_usecase::ExportRepoUseCase;
use gfs_domain::usecases::repository::import_repo_usecase::ImportRepoUseCase;
use gfs_domain::usecases::repository::init_repo_usecase::{
    DatabaseCredentials, InitRepositoryUseCase,
};
use gfs_storage_file::FileStorage;

struct Engine {
    provider: &'static str,
    version: &'static str,
    format: &'static str,
    ready_query: &'static str,
    insert: &'static str,
    read_back: &'static str,
    expected: &'static str,
    remove: &'static str,
}

const MONGODB: Engine = Engine {
    provider: "mongodb",
    version: "7.0",
    format: "archive",
    ready_query: "db.adminCommand({ ping: 1 }).ok",
    insert: "db.getSiblingDB('shop').customers.insertMany([{ _id: 'c1', email: 'ada@example.com', tier: 'gold' }, { _id: 'c2', email: 'alan@example.com', tier: 'silver' }])",
    read_back: "db.getSiblingDB('shop').customers.find({}, { email: 1 }).sort({ _id: 1 }).toArray().map(d => d._id + '=' + d.email).join(',')",
    expected: "c1=ada@example.com,c2=alan@example.com",
    remove: "db.getSiblingDB('shop').dropDatabase()",
};

const ELASTICSEARCH: Engine = Engine {
    provider: "elasticsearch",
    version: "8.15.3",
    format: "ndjson",
    ready_query: "GET /_cluster/health?wait_for_status=yellow&timeout=5s",
    insert: "POST /tickets/_bulk?refresh=true\n{\"index\":{\"_id\":\"t1\"}}\n{\"subject\":\"Refund \\\"late\\\" order\",\"tags\":[\"billing\"],\"history\":[{\"by\":\"ada\",\"note\":\"a ] b }\"}]}\n{\"index\":{\"_id\":\"t2\"}}\n{\"subject\":\"Login fails\",\"tags\":[]}\n",
    read_back: "POST /tickets/_mget?filter_path=docs._id,docs._source\n{\"ids\":[\"t1\",\"t2\"]}",
    expected: "{\"docs\":[{\"_id\":\"t1\",\"_source\":{\"subject\":\"Refund \\\"late\\\" order\",\"tags\":[\"billing\"],\"history\":[{\"by\":\"ada\",\"note\":\"a ] b }\"}]}},{\"_id\":\"t2\",\"_source\":{\"subject\":\"Login fails\",\"tags\":[]}}]}",
    remove: "DELETE /tickets",
};

fn docker_required() -> bool {
    if std::env::var("GFS_DOCKER_IT").ok().as_deref() != Some("1") {
        eprintln!("skip: set GFS_DOCKER_IT=1 to run the document provider suite on Docker");
        return false;
    }
    let docker_answers = Command::new("docker")
        .arg("info")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    assert!(docker_answers, "GFS_DOCKER_IT=1 but Docker does not answer");
    true
}

struct Instance {
    compute: Arc<DockerCompute>,
    registry: Arc<InMemoryDatabaseProviderRegistry>,
    repo: PathBuf,
}

impl Drop for Instance {
    fn drop(&mut self) {
        if let Ok(config) = GfsConfig::load(&self.repo)
            && let Some(runtime) = config.runtime
        {
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", &runtime.container_name])
                .output();
        }
    }
}

impl Instance {
    async fn query(&self, query: &str) -> Result<String, String> {
        ExecuteQueryUseCase::new(self.compute.clone(), self.registry.clone())
            .run(&self.repo, query, None)
            .await
            .map(|output| output.stdout.trim().to_string())
            .map_err(|error| error.to_string())
    }

    async fn wait_until_ready(&self, engine: &Engine) {
        let deadline = Instant::now() + Duration::from_secs(240);
        loop {
            match self.query(engine.ready_query).await {
                Ok(_) => return,
                Err(error) if Instant::now() > deadline => {
                    panic!("{} never became ready: {error}", engine.provider)
                }
                Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
            }
        }
    }
}

async fn create(engine: &Engine, repo: &Path) -> Instance {
    let compute = Arc::new(DockerCompute::new().expect("docker compute"));
    let registry = Arc::new(InMemoryDatabaseProviderRegistry::new());
    gfs_db_providers::register_all(registry.as_ref()).expect("register providers");
    let repository: Arc<dyn Repository> = Arc::new(GfsRepository::new());
    let instance = Instance {
        compute: compute.clone(),
        registry: registry.clone(),
        repo: repo.to_path_buf(),
    };
    InitRepositoryUseCase::new(repository, Some(compute as Arc<dyn Compute>), registry)
        .run(
            repo.to_path_buf(),
            None,
            Some(engine.provider.into()),
            Some(engine.version.into()),
            None,
            DatabaseCredentials::default(),
            None,
            None,
            Default::default(),
        )
        .await
        .expect("init provisions the database");
    instance
}

async fn round_trip(engine: Engine) {
    if !docker_required() {
        return;
    }
    let directory = tempfile::tempdir().expect("tempdir");
    let repo = directory.path().join(engine.provider);
    std::fs::create_dir_all(&repo).expect("repo dir");

    let instance = create(&engine, &repo).await;
    let password = RepoCredentials::load(&repo)
        .password
        .expect("a generated password is recorded");
    assert_eq!(password.len(), 32);
    instance.wait_until_ready(&engine).await;

    instance.query(engine.insert).await.expect("insert");
    assert_eq!(
        instance.query(engine.read_back).await.unwrap(),
        engine.expected
    );

    let storage: Arc<dyn StoragePort> = Arc::new(FileStorage::new());
    let commit = CommitRepoUseCase::new(
        Arc::new(GfsRepository::new()),
        instance.compute.clone(),
        storage,
        instance.registry.clone(),
    )
    .run(
        repo.clone(),
        "seed".into(),
        Some("gfs".into()),
        Some("gfs@example.com".into()),
        None,
        None,
    )
    .await
    .expect("snapshot");
    assert!(!commit.is_empty());
    instance.wait_until_ready(&engine).await;
    assert_eq!(
        instance.query(engine.read_back).await.unwrap(),
        engine.expected
    );

    let export = ExportRepoUseCase::new(instance.compute.clone(), instance.registry.clone())
        .run(&repo, None, engine.format)
        .await
        .expect("export");
    let exported = std::fs::read(&export.file_path).expect("exported file");
    assert!(!exported.is_empty());
    let decompressed = Command::new("gzip")
        .arg("-dc")
        .arg(&export.file_path)
        .output()
        .expect("gzip runs");
    let readable = if decompressed.status.success() {
        decompressed.stdout
    } else {
        exported
    };
    assert!(
        !String::from_utf8_lossy(&readable).contains(&password),
        "the export holds no credential"
    );

    instance
        .query(engine.remove)
        .await
        .expect("remove the data");
    assert_ne!(
        instance.query(engine.read_back).await.unwrap_or_default(),
        engine.expected
    );

    ImportRepoUseCase::new(instance.compute.clone(), instance.registry.clone())
        .run(&repo, export.file_path.clone(), engine.format)
        .await
        .expect("import");
    assert_eq!(
        instance.query(engine.read_back).await.unwrap(),
        engine.expected
    );
}

#[tokio::test]
async fn mongodb_is_created_queried_snapshotted_exported_and_imported_on_docker() {
    round_trip(MONGODB).await;
}

#[tokio::test]
async fn elasticsearch_is_created_queried_snapshotted_exported_and_imported_on_docker() {
    round_trip(ELASTICSEARCH).await;
}
