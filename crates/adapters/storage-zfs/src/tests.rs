//! Unit tests. These need no ZFS pool and run on any Unix host (macOS or Linux):
//! command *construction* and the discard-refusal *logic* are exercised through a
//! scripted command runner, so the one thing that must never happen — a
//! `zfs destroy -R` cascading into newer snapshots — is asserted here, not left
//! to an integration test that may not run.

use super::*;

const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// ---------------------------------------------------------------------------
// Pure argv builders — the explicit-compression trap lives or dies here
// ---------------------------------------------------------------------------

#[test]
fn clone_argv_sets_compression_and_recordsize_explicitly() {
    let argv = clone_argv("tank/ws@abc", "tank/gfs-abc", "/repo/snap", "lz4", "16K");
    assert_eq!(
        argv,
        vec![
            "clone",
            "-o",
            "compression=lz4",
            "-o",
            "recordsize=16K",
            "-o",
            "mountpoint=/repo/snap",
            "tank/ws@abc",
            "tank/gfs-abc",
        ]
    );
}

#[test]
fn destroy_argv_is_plain_never_recursive() {
    // The single most important construction in this crate.
    let argv = destroy_argv("tank/ws@abc");
    assert_eq!(argv, vec!["destroy", "tank/ws@abc"]);
    assert!(
        !argv
            .iter()
            .any(|a| a.contains('R') || a == "-r" || a == "-f"),
        "destroy must never be recursive/forced"
    );
}

#[test]
fn snapshot_and_list_argv_shapes() {
    assert_eq!(
        snapshot_argv("tank/ws@abc"),
        vec!["snapshot", "tank/ws@abc"]
    );
    assert_eq!(
        list_dataset_argv("/a/b"),
        vec!["list", "-H", "-o", "name", "/a/b"]
    );
    assert_eq!(
        list_snapshots_argv(),
        vec!["list", "-H", "-o", "name", "-t", "snapshot"]
    );
    assert_eq!(
        get_value_argv("clones", "tank/ws@abc"),
        vec!["get", "-Hp", "-o", "value", "clones", "tank/ws@abc"]
    );
}

#[test]
fn hash_from_label_round_trips_the_split_hash() {
    let label = format!("/repo/.gfs/snapshots/{}/{}", &HASH[..2], &HASH[2..]);
    assert_eq!(hash_from_label(&label).as_deref(), Some(HASH));
    assert_eq!(hash_from_label("/repo/some/branch"), None);
}

#[test]
fn clone_dataset_name_is_a_sibling() {
    assert_eq!(clone_dataset_name("tank/a/ws", "tok"), "tank/a/gfs-tok");
    assert_eq!(clone_dataset_name("tank/ws", "tok"), "tank/gfs-tok");
    assert_eq!(clone_dataset_name("tank", "tok"), "tank/gfs-tok");
}

// ---------------------------------------------------------------------------
// stderr classification — AC#3: privilege is a clear error, not a copy fallback
// ---------------------------------------------------------------------------

#[test]
fn privilege_errors_are_internal_naming_the_fix_not_permission_denied() {
    // Real stderr measured on Ubuntu 24.04 ZFS as a non-root user.
    let err = classify_zfs_stderr(
        "tank/ws",
        "Permission denied the ZFS utilities must be run as root.",
    );
    match err {
        StorageError::Internal(msg) => {
            assert!(msg.contains("zfs allow"), "must name the delegation: {msg}");
            assert!(msg.contains("root"), "must name root: {msg}");
        }
        other => panic!(
            "privilege error must be Internal, not {other:?} (PermissionDenied would trigger a silent copy fallback)"
        ),
    }
}

#[test]
fn classify_maps_the_zfs_stderr_vocabulary() {
    assert!(matches!(
        classify_zfs_stderr("s", "cannot destroy 's': snapshot has dependent clones"),
        StorageError::Busy(_)
    ));
    assert!(matches!(
        classify_zfs_stderr("s", "cannot destroy 's': filesystem has children"),
        StorageError::Busy(_)
    ));
    assert!(matches!(
        classify_zfs_stderr("d", "cannot open 'd': dataset does not exist"),
        StorageError::NotFound(_)
    ));
    assert!(matches!(
        classify_zfs_stderr("d", "cannot create 'd': dataset already exists"),
        StorageError::AlreadyExists(_)
    ));
    assert!(matches!(
        classify_zfs_stderr("d", "cannot receive: out of space"),
        StorageError::Internal(_)
    ));
}

#[test]
fn from_storage_config_reads_compression_override() {
    let cfg = StorageConfig {
        compression: Some("zstd".into()),
        enable_reflink: true,
        recordsize: None,
    };
    let s = ZfsStorage::from_storage_config(Some(&cfg));
    assert_eq!(s.compression, "zstd");
    assert_eq!(s.recordsize, DEFAULT_RECORDSIZE);

    let d = ZfsStorage::from_storage_config(None);
    assert_eq!(d.compression, DEFAULT_COMPRESSION);
}

/// `from_repo` resolves recordsize from the repo config: the per-provider
/// default (128K for duckdb) and an explicit `[storage].recordsize` override.
#[test]
fn from_repo_resolves_recordsize_per_provider_and_override() {
    use gfs_domain::model::config::{EnvironmentConfig, GfsConfig, StorageConfig};

    fn write_repo(dir: &std::path::Path, provider: &str, recordsize: Option<&str>) {
        let cfg = GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: provider.to_string(),
                database_version: "1".into(),
                database_port: None,
                display_name: None,
            }),
            runtime: None,
            storage: recordsize.map(|rs| StorageConfig {
                compression: None,
                enable_reflink: false,
                recordsize: Some(rs.to_string()),
            }),
            compute: None,
            deleted_branch_retention_days: None,
        };
        std::fs::create_dir_all(dir.join(".gfs")).expect("mk .gfs");
        cfg.save(dir).expect("save config");
    }

    let duck = tempfile::tempdir().unwrap();
    write_repo(duck.path(), "duckdb-server", None);
    assert_eq!(ZfsStorage::from_repo(duck.path()).recordsize, "128K");

    let pg = tempfile::tempdir().unwrap();
    write_repo(pg.path(), "postgres", None);
    assert_eq!(ZfsStorage::from_repo(pg.path()).recordsize, "16K");

    let over = tempfile::tempdir().unwrap();
    write_repo(over.path(), "duckdb-server", Some("16K"));
    assert_eq!(ZfsStorage::from_repo(over.path()).recordsize, "16K");

    // No repo/config at all -> the hardcoded fallback default.
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(
        ZfsStorage::from_repo(empty.path()).recordsize,
        DEFAULT_RECORDSIZE
    );
}

// ---------------------------------------------------------------------------
// Scripted runner: construction + discard logic without a pool
// ---------------------------------------------------------------------------

#[cfg(unix)]
mod scripted {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn out(code: i32, stdout: &str, stderr: &str) -> std::io::Result<Output> {
        use std::os::unix::process::ExitStatusExt;
        Ok(Output {
            status: std::process::ExitStatus::from_raw(if code == 0 { 0 } else { code << 8 }),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        })
    }
    fn ok(stdout: &str) -> std::io::Result<Output> {
        out(0, stdout, "")
    }
    fn fail(stderr: &str) -> std::io::Result<Output> {
        out(1, "", stderr)
    }

    #[derive(Debug)]
    struct Scripted {
        calls: Mutex<Vec<Vec<String>>>,
        responses: Mutex<VecDeque<std::io::Result<Output>>>,
    }
    impl Scripted {
        fn new(responses: Vec<std::io::Result<Output>>) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into_iter().collect()),
            })
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }
    #[async_trait]
    impl ZfsCommandRunner for Scripted {
        async fn run(&self, args: &[String]) -> std::io::Result<Output> {
            self.calls.lock().unwrap().push(args.to_vec());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| ok(""))
        }
    }

    fn assert_no_forced_destroy(calls: &[Vec<String>]) {
        for c in calls {
            if c.first().map(String::as_str) == Some("destroy") {
                assert_eq!(
                    c.len(),
                    2,
                    "destroy must be exactly [destroy, name] with no flags, got {c:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn discard_destroys_clone_then_snapshot_and_never_forces() {
        let snap = format!("tank/src@{HASH}");
        let runner = Scripted::new(vec![
            ok(&format!("{snap}\ntank/other@deadbeef\n")), // list snapshots
            ok("tank/gfs-abc\n"),                          // get clones
            ok(""),                                        // destroy clone
            ok(""),                                        // destroy snapshot
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        storage.discard_snapshot(HASH).await.expect("discard ok");

        let calls = runner.calls();
        assert_eq!(calls[0], list_snapshots_argv());
        assert_eq!(calls[1], get_value_argv("clones", &snap));
        assert_eq!(calls[2], destroy_argv("tank/gfs-abc"));
        assert_eq!(calls[3], destroy_argv(&snap));
        assert_no_forced_destroy(&calls);
    }

    #[tokio::test]
    async fn discard_refuses_when_a_branch_depends_and_never_touches_the_snapshot() {
        let snap = format!("tank/src@{HASH}");
        let runner = Scripted::new(vec![
            ok(&format!("{snap}\n")), // list snapshots
            ok("tank/gfs-abc\n"),     // get clones
            fail("cannot destroy 'tank/gfs-abc': filesystem has children"), // destroy clone refuses
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        let err = storage
            .discard_snapshot(HASH)
            .await
            .expect_err("must refuse");
        assert!(matches!(err, StorageError::Busy(_)), "got {err:?}");

        let calls = runner.calls();
        // The snapshot itself must never be destroyed once a dependent refused.
        assert!(
            !calls.iter().any(|c| c == &destroy_argv(&snap)),
            "refused discard must not destroy the snapshot: {calls:?}"
        );
        assert_no_forced_destroy(&calls);
    }

    #[tokio::test]
    async fn discard_with_no_clones_destroys_only_the_snapshot() {
        let snap = format!("tank/src@{HASH}");
        let runner = Scripted::new(vec![
            ok(&format!("{snap}\n")), // list
            ok("-\n"),                // get clones: none
            ok(""),                   // destroy snapshot
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        storage.discard_snapshot(HASH).await.expect("ok");

        let calls = runner.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2], destroy_argv(&snap));
        assert_no_forced_destroy(&calls);
    }

    #[tokio::test]
    async fn discard_is_idempotent_when_the_snapshot_is_gone() {
        let runner = Scripted::new(vec![ok("tank/src@feedface\n")]); // no HASH match
        let storage = ZfsStorage::with_runner(runner.clone());
        storage.discard_snapshot(HASH).await.expect("ok");
        assert_eq!(runner.calls().len(), 1, "only the list is issued");
    }

    #[tokio::test]
    async fn snapshot_issues_snapshot_then_clone_with_explicit_properties() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join(&HASH[..2]).join(&HASH[2..]);
        let src = "/data/ws";
        let runner = Scripted::new(vec![
            ok("tank/ws\n"),  // dataset_for_path
            ok("/data/ws\n"), // mountpoint: the workspace is the dataset root
            ok(""),           // snapshot
            ok(""),           // clone
            ok("42\n"),       // get referenced
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        let snapshot = storage
            .snapshot(
                &VolumeId(src.into()),
                SnapshotOptions {
                    label: Some(dest.to_string_lossy().into_owned()),
                },
            )
            .await
            .expect("snapshot ok");
        assert_eq!(snapshot.size_bytes, 42);

        let calls = runner.calls();
        assert_eq!(calls[0], list_dataset_argv(src));
        assert_eq!(calls[1], get_value_argv("mountpoint", "tank/ws"));
        assert_eq!(calls[2], snapshot_argv(&format!("tank/ws@{HASH}")));
        // The clone must carry explicit compression — the documented trap.
        let clone_call = &calls[3];
        assert_eq!(clone_call[0], "clone");
        assert!(clone_call.contains(&"compression=lz4".to_string()));
        assert!(clone_call.contains(&"recordsize=16K".to_string()));
        assert!(
            clone_call
                .iter()
                .any(|a| a == &format!("mountpoint={}", dest.display()))
        );
        assert_eq!(clone_call[clone_call.len() - 2], format!("tank/ws@{HASH}"));
        assert_eq!(clone_call[clone_call.len() - 1], format!("tank/gfs-{HASH}"));
    }

    #[tokio::test]
    async fn snapshot_rolls_back_the_snapshot_when_the_clone_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join(&HASH[..2]).join(&HASH[2..]);
        let runner = Scripted::new(vec![
            ok("tank/ws\n"),                                // dataset_for_path
            ok("/data/ws\n"),                               // mountpoint
            ok(""),                                         // snapshot
            fail("cannot create 'tank/gfs': out of space"), // clone fails
            ok(""),                                         // rollback destroy
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        let err = storage
            .snapshot(
                &VolumeId("/data/ws".into()),
                SnapshotOptions {
                    label: Some(dest.to_string_lossy().into_owned()),
                },
            )
            .await
            .expect_err("clone failure propagates");
        assert!(matches!(err, StorageError::Internal(_)));

        let calls = runner.calls();
        // The leaked snapshot is destroyed — plainly.
        assert_eq!(
            calls.last().unwrap(),
            &destroy_argv(&format!("tank/ws@{HASH}"))
        );
        assert_no_forced_destroy(&calls);
    }

    #[tokio::test]
    async fn clone_from_snapshot_snapshots_the_source_and_clones_explicitly() {
        let runner = Scripted::new(vec![
            ok("tank/gfs-parent\n"),            // dataset_for_path(from_snapshot dir)
            ok("/repo/.gfs/snapshots/ab/cd\n"), // mountpoint: a dataset root
            ok(""),                             // snapshot
            ok(""),                             // clone
            ok("10\n"),                         // referenced
            ok("0\n"),                          // used
            ok("5\n"),                          // available
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        let status = storage
            .clone(
                &VolumeId("/unused".into()),
                VolumeId("/repo/.gfs/workspaces/b1/0/data".into()),
                CloneOptions {
                    from_snapshot: Some(SnapshotId("/repo/.gfs/snapshots/ab/cd".into())),
                },
            )
            .await
            .expect("clone ok");
        assert_eq!(status.used_bytes, 0); // a fresh clone costs nothing

        let calls = runner.calls();
        assert_eq!(calls[0], list_dataset_argv("/repo/.gfs/snapshots/ab/cd"));
        assert_eq!(calls[2][0], "snapshot");
        assert_eq!(calls[3][0], "clone");
        assert!(calls[3].contains(&"compression=lz4".to_string()));
    }

    /// A workspace that is a plain directory inside a larger dataset (a
    /// repository created before this adapter, or a checkout that fell back to
    /// a copy): `zfs list -H -o name <dir>` names the CONTAINING dataset, and a
    /// commit must refuse rather than snapshot that dataset's whole tree.
    #[tokio::test]
    async fn snapshot_refuses_a_workspace_that_is_not_its_own_dataset() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join(&HASH[..2]).join(&HASH[2..]);
        let ws = "/tank/repo/.gfs/workspaces/main/0/data";
        let runner = Scripted::new(vec![
            ok("tank/repo\n"),  // dataset_for_path: the containing dataset
            ok("/tank/repo\n"), // its mountpoint is not the workspace
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        let err = storage
            .snapshot(
                &VolumeId(ws.into()),
                SnapshotOptions {
                    label: Some(dest.to_string_lossy().into_owned()),
                },
            )
            .await
            .expect_err("must refuse");
        assert!(matches!(err, StorageError::Internal(_)), "got {err:?}");

        let calls = runner.calls();
        assert!(
            !calls
                .iter()
                .any(|c| matches!(c.first().map(String::as_str), Some("snapshot" | "clone"))),
            "snapshotted or cloned the containing dataset for {ws}: {calls:?}"
        );
    }

    /// A repository whose active workspace is `ws` (via `.gfs/WORKSPACE`).
    fn repo_with_workspace(ws: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".gfs")).unwrap();
        std::fs::write(tmp.path().join(".gfs/WORKSPACE"), ws).unwrap();
        tmp
    }

    /// A repository created before this adapter keeps its workspace as a plain
    /// directory inside the repository's dataset: commits must not use ZFS, so
    /// the caller falls back to the copying adapter instead of refusing.
    #[tokio::test]
    async fn a_workspace_inside_a_larger_dataset_is_not_served() {
        let repo = repo_with_workspace(".gfs/workspaces/main/0/data");
        let ws = repo.path().join(".gfs/workspaces/main/0/data");
        let runner = Scripted::new(vec![
            ok("tank/repo\n"),                           // list: containing dataset
            ok(&format!("{}\n", repo.path().display())), // its mountpoint: the repo root
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        assert!(!storage.serves_repo(repo.path()).await);
        assert_eq!(runner.calls()[0], list_dataset_argv(&ws.to_string_lossy()));
    }

    #[tokio::test]
    async fn a_workspace_that_is_its_own_dataset_is_served() {
        let repo = repo_with_workspace(".gfs/workspaces/main/0/data");
        let ws = repo.path().join(".gfs/workspaces/main/0/data");
        let runner = Scripted::new(vec![
            ok("tank/repo/gfsws-1\n"),
            ok(&format!("{}\n", ws.display())),
        ]);
        let storage = ZfsStorage::with_runner(runner.clone());
        assert!(storage.serves_repo(repo.path()).await);
    }

    #[tokio::test]
    async fn a_failing_zfs_query_is_not_served() {
        let repo = repo_with_workspace(".gfs/workspaces/main/0/data");
        let runner = Scripted::new(vec![fail("cannot open: dataset does not exist")]);
        let storage = ZfsStorage::with_runner(runner.clone());
        assert!(!storage.serves_repo(repo.path()).await);
    }
}

// ---------------------------------------------------------------------------
// destroy: what gfs created for one repository, in dependency order
// ---------------------------------------------------------------------------

const H2: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

/// A repository at /r: workspace dataset, two commit clones, a checkout clone
/// of the first commit, plus a foreign dataset mounted elsewhere.
fn repo_listing() -> (String, String) {
    let fs = format!(
        "pool\t/pool\t-\n\
         pool/r\t/r\t-\n\
         pool/r/gfsws-1\t/r/.gfs/workspaces/main/0/data\t-\n\
         pool/r/gfs-{HASH}\t/r/.gfs/snapshots/aa/bb\tpool/r/gfsws-1@{HASH}\n\
         pool/r/gfs-{H2}\t/r/.gfs/snapshots/cc/dd\tpool/r/gfsws-1@{H2}\n\
         pool/r/gfsco-7-9\t/r/.gfs/workspaces/detached/x/data\tpool/r/gfs-{HASH}@gfsco-7-9\n\
         pool/other/gfs-x\t/elsewhere\tpool/other@{HASH}\n"
    );
    let snaps = format!(
        "pool/r/gfsws-1@{HASH}\tpool/r/gfs-{HASH}\n\
         pool/r/gfsws-1@{H2}\tpool/r/gfs-{H2}\n\
         pool/r/gfs-{HASH}@gfsco-7-9\tpool/r/gfsco-7-9\n\
         pool/other@{HASH}\tpool/other/gfs-x\n"
    );
    (fs, snaps)
}

#[test]
fn teardown_destroys_clones_before_their_origins_and_nothing_foreign() {
    let (fs, snaps) = repo_listing();
    let order = teardown_order("/r/.gfs", &fs, &snaps);
    assert_eq!(
        order,
        vec![
            "pool/r/gfsco-7-9".to_string(),
            format!("pool/r/gfs-{HASH}@gfsco-7-9"),
            format!("pool/r/gfs-{HASH}"),
            format!("pool/r/gfsws-1@{HASH}"),
            format!("pool/r/gfs-{H2}"),
            format!("pool/r/gfsws-1@{H2}"),
            "pool/r/gfsws-1".to_string(),
        ]
    );
    assert!(order.iter().all(|n| !n.contains("other") && n != "pool/r"));
}

#[test]
fn teardown_drops_a_gfs_origin_snapshot_on_the_repository_dataset() {
    // A commit taken while the workspace was a plain directory snapshotted the
    // repository's own dataset; its clone sits beside it, mounted under .gfs.
    let fs = format!("pool/r\t/r\t-\npool/gfs-{HASH}\t/r/.gfs/snapshots/aa/bb\tpool/r@{HASH}\n");
    let snaps = format!("pool/r@{HASH}\tpool/gfs-{HASH}\npool/r@keep\t-\n");
    let order = teardown_order("/r/.gfs", &fs, &snaps);
    assert_eq!(
        order,
        vec![format!("pool/gfs-{HASH}"), format!("pool/r@{HASH}")]
    );
}

#[test]
fn teardown_never_lists_a_snapshot_gfs_did_not_name() {
    let fs = "pool/r/gfsws-1\t/r/.gfs/workspaces/main/0/data\t-\n";
    let snaps = "pool/r/gfsws-1@before-upgrade\t-\n";
    let order = teardown_order("/r/.gfs", fs, snaps);
    // The dataset is listed (ZFS will refuse it while the snapshot exists);
    // the user's snapshot is not.
    assert_eq!(order, vec!["pool/r/gfsws-1".to_string()]);
}

#[cfg(unix)]
mod destroy_scripted {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    fn out(code: i32, stderr: &str, stdout: &str) -> std::io::Result<Output> {
        use std::os::unix::process::ExitStatusExt;
        Ok(Output {
            status: std::process::ExitStatus::from_raw(if code == 0 { 0 } else { code << 8 }),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        })
    }

    #[derive(Debug)]
    struct Scripted {
        calls: Mutex<Vec<Vec<String>>>,
        responses: Mutex<VecDeque<std::io::Result<Output>>>,
    }
    #[async_trait]
    impl ZfsCommandRunner for Scripted {
        async fn run(&self, args: &[String]) -> std::io::Result<Output> {
            self.calls.lock().unwrap().push(args.to_vec());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| out(0, "", ""))
        }
    }

    fn storage(responses: Vec<std::io::Result<Output>>) -> (ZfsStorage, Arc<Scripted>) {
        let runner = Arc::new(Scripted {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into_iter().collect()),
        });
        (ZfsStorage::with_runner(runner.clone()), runner)
    }

    #[tokio::test]
    async fn destroy_issues_only_plain_destroys_in_order_and_tolerates_gone() {
        let (fs, snaps) = repo_listing();
        let (storage, runner) = storage(vec![
            out(0, "", &fs),
            out(0, "", &snaps),
            out(
                1,
                "cannot open 'pool/r/gfsco-7-9': dataset does not exist",
                "",
            ),
        ]);
        let destroyed = storage
            .destroy_repo_datasets(Path::new("/r"))
            .await
            .expect("destroy ok");
        assert_eq!(destroyed, 6, "seven objects, one already gone");
        let calls = runner.calls.lock().unwrap().clone();
        assert_eq!(calls[0], list_filesystems_argv());
        assert_eq!(calls[1], list_snapshot_clones_argv());
        assert!(calls[2..].iter().all(|c| c.len() == 2 && c[0] == "destroy"));
        assert_eq!(calls.len(), 9);
    }

    #[tokio::test]
    async fn destroy_reports_a_busy_mount_and_keeps_going_plainly() {
        let (fs, snaps) = repo_listing();
        let (storage, runner) = storage(vec![
            out(0, "", &fs),
            out(0, "", &snaps),
            out(
                1,
                "cannot unmount '/r/.gfs/workspaces/detached/x/data': pool or dataset is busy",
                "",
            ),
            out(
                1,
                "cannot destroy snapshot: snapshot has dependent clones",
                "",
            ),
        ]);
        let err = storage
            .destroy_repo_datasets(Path::new("/r"))
            .await
            .expect_err("busy must fail");
        let msg = err.to_string();
        assert!(msg.contains("pool/r/gfsco-7-9"), "{msg}");
        let calls = runner.calls.lock().unwrap().clone();
        assert!(calls[2..].iter().all(|c| c.len() == 2 && c[0] == "destroy"));
    }
}
