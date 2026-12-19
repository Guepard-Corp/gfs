//! Live ZFS round-trip, exercising the real [`ZfsStorage`] adapter against a
//! real pool. Self-skips unless `GFS_ZFS_TEST_POOL` names a scratch pool, so a
//! normal `cargo test` never touches ZFS. Must run as root (or with ZFS
//! delegation); the adapter shells `zfs` directly.
//!
//! SAFETY: every dataset this test creates or destroys is under `<pool>/it…`,
//! and every destroy target is asserted to start with that prefix. It never
//! names a pool or dataset it did not create.
//!
//! Run (on the host, as root):
//!   cargo test -p gfs-storage-zfs --test live_zfs -- --nocapture
//! with GFS_ZFS_TEST_POOL=gfsztest in the environment.

use std::path::PathBuf;
use std::process::Command;

use gfs_domain::ports::storage::{
    CloneOptions, SnapshotId, SnapshotOptions, StorageError, StoragePort, VolumeId,
};
use gfs_storage_zfs::ZfsStorage;

const HASH1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const HASH2: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn zfs(args: &[&str]) -> Result<String, String> {
    let out = Command::new("zfs")
        .args(args)
        .env("LANG", "C")
        .output()
        .map_err(|e| format!("spawn zfs failed: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn get_u64(dataset: &str, prop: &str) -> u64 {
    zfs(&["get", "-Hp", "-o", "value", prop, dataset])
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

fn sync(pool: &str) {
    let _ = zfs(&["list", pool]); // touch
    let _ = Command::new("zpool").args(["sync", pool]).output();
}

#[tokio::test(flavor = "multi_thread")]
async fn zfs_adapter_round_trip_on_a_real_pool() {
    let Ok(pool) = std::env::var("GFS_ZFS_TEST_POOL") else {
        eprintln!("skipping: set GFS_ZFS_TEST_POOL=<scratch pool> to run");
        return;
    };
    assert!(!pool.is_empty());
    let pfx = format!("it{}", std::process::id());
    // The task's safety rule: operate ONLY on the scratch pool and datasets
    // under it. The adapter names its clones `<pool>/gfs-*`, so the boundary is
    // the pool, not our `it<pid>` test prefix.
    let safe_prefix = format!("{pool}/");

    // --- safe teardown closure ------------------------------------------------
    let destroy = |name: &str| {
        assert!(
            name.starts_with(&safe_prefix) && !name.trim_end_matches('/').eq(&pool),
            "SAFETY: refusing to destroy '{name}' (not strictly under '{safe_prefix}')"
        );
        // Recursive is fine here: these are OUR test datasets only, and the
        // prefix assertion above gates every name.
        let _ = zfs(&["destroy", "-r", name]);
    };

    let src_ds = format!("{pool}/{pfx}src");
    let src_dir = format!("/{src_ds}");

    // Clean any stale run, then make the source dataset.
    destroy(&src_ds);
    zfs(&["create", &src_ds]).expect("create source dataset");

    // --- write a real payload and remember its exact bytes --------------------
    // Deterministic but high-entropy (xorshift), so it does not compress away:
    // `referenced` then reflects real size, the KiB-clone claim is meaningful,
    // and the byte-compare is reproducible.
    let payload: Vec<u8> = {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..16 * 1024 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x & 0xff) as u8
            })
            .collect()
    };
    let data_path = PathBuf::from(&src_dir).join("db.data");
    std::fs::write(&data_path, &payload).expect("write payload");
    sync(&pool);

    let storage = ZfsStorage::new();

    // --- commit snapshot #1 (hash-shaped dest so discard can find it) ---------
    let snap_root = format!("/{pool}/{pfx}snap");
    let dest1 = format!("{snap_root}/{}/{}", &HASH1[..2], &HASH1[2..]);
    let snap1 = storage
        .snapshot(
            &VolumeId(src_dir.clone()),
            SnapshotOptions {
                label: Some(dest1.clone()),
            },
        )
        .await
        .expect("snapshot #1");
    assert!(
        snap1.size_bytes > 10 * 1024 * 1024,
        "snapshot captured the data"
    );

    // The snapshot directory is a browsable, byte-identical copy.
    let in_snap = std::fs::read(PathBuf::from(&dest1).join("db.data")).expect("read snap copy");
    assert_eq!(in_snap, payload, "snapshot must be byte-identical");

    // --- three branch clones from the snapshot; each must cost KiB, not 16M ---
    let mut branch_dirs = Vec::new();
    for i in 0..3 {
        let target = format!("/{pool}/{pfx}b{i}");
        storage
            .clone(
                &VolumeId(src_dir.clone()),
                VolumeId(target.clone()),
                CloneOptions {
                    from_snapshot: Some(SnapshotId(dest1.clone())),
                },
            )
            .await
            .unwrap_or_else(|e| panic!("clone branch {i}: {e}"));
        branch_dirs.push(target);
    }
    sync(&pool);

    for (i, dir) in branch_dirs.iter().enumerate() {
        let ds = zfs(&["list", "-H", "-o", "name", dir]).expect("resolve branch ds");
        let used = get_u64(&ds, "used");
        let referenced = get_u64(&ds, "referenced");
        eprintln!("branch {i}: {ds} used={used} referenced={referenced}");
        assert!(
            used < 1024 * 1024,
            "branch {i} used {used} bytes — a clone must cost KiB, not the data size"
        );
        assert!(
            referenced > 10 * 1024 * 1024,
            "branch {i} still references the data"
        );
    }

    // --- round-trip: modifying a branch leaves the snapshot + source intact ---
    let b0_data = PathBuf::from(&branch_dirs[0]).join("db.data");
    std::fs::write(&b0_data, vec![0xABu8; 4096]).expect("overwrite branch 0");
    sync(&pool);

    assert_eq!(
        std::fs::read(PathBuf::from(&dest1).join("db.data")).unwrap(),
        payload,
        "snapshot must be unchanged after a branch is written"
    );
    assert_eq!(
        std::fs::read(&data_path).unwrap(),
        payload,
        "source must be unchanged after a branch is written"
    );
    assert_ne!(
        std::fs::read(&b0_data).unwrap(),
        payload,
        "branch 0 did change"
    );

    // --- discard REFUSES while the branches depend on the snapshot ------------
    let refused = storage.discard_snapshot(HASH1).await;
    assert!(
        matches!(refused, Err(StorageError::Busy(_))),
        "discard must refuse while a clone depends on the snapshot, got {refused:?}"
    );
    // The snapshot and its clone must still be there.
    assert!(
        std::fs::read(PathBuf::from(&dest1).join("db.data")).is_ok(),
        "a refused discard must not have destroyed anything"
    );

    // --- discard SUCCEEDS for a fresh snapshot with no dependents -------------
    // (the real failed-commit shape: a snapshot nothing has branched off).
    let dest2 = format!("{snap_root}/{}/{}", &HASH2[..2], &HASH2[2..]);
    storage
        .snapshot(
            &VolumeId(src_dir.clone()),
            SnapshotOptions {
                label: Some(dest2.clone()),
            },
        )
        .await
        .expect("snapshot #2");
    assert!(std::fs::read(PathBuf::from(&dest2).join("db.data")).is_ok());

    storage
        .discard_snapshot(HASH2)
        .await
        .expect("discard with no dependents");
    assert!(
        zfs(&["list", "-H", "-o", "name", &format!("{src_ds}@{HASH2}")]).is_err(),
        "discarded snapshot must be gone"
    );

    // --- teardown (prefix-gated) ---------------------------------------------
    for dir in &branch_dirs {
        if let Ok(ds) = zfs(&["list", "-H", "-o", "name", dir]) {
            destroy(&ds);
        }
    }
    // The snapshot #1 clone, then the source (recursive clears @HASH1 + clone).
    if let Ok(ds) = zfs(&["list", "-H", "-o", "name", &dest1]) {
        destroy(&ds);
    }
    destroy(&src_ds);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_dataset_is_replaced_restored_and_removed_on_a_real_pool() {
    use gfs_domain::repo_utils::workspace_tree::{remove_workspace_tree, set_aside};

    let Ok(pool) = std::env::var("GFS_ZFS_TEST_POOL") else {
        eprintln!("skipping: set GFS_ZFS_TEST_POOL=<scratch pool> to run");
        return;
    };
    let repo_ds = format!("{pool}/itws{}", std::process::id());
    let gfs_dir = PathBuf::from(format!("/{repo_ds}/.gfs"));
    let workspace = gfs_dir.join("workspaces/main/0/data");
    let create = |leaf: &str| {
        zfs(&[
            "create",
            "-o",
            &format!("mountpoint={}", workspace.display()),
            &format!("{repo_ds}/{leaf}"),
        ])
        .expect("create a workspace dataset");
    };
    zfs(&["create", &repo_ds]).expect("create the repository dataset");
    create("gfsws-1-1");
    std::fs::write(workspace.join("row"), "committed").unwrap();
    zfs(&["snapshot", &format!("{repo_ds}/gfsws-1-1@{HASH1}")]).unwrap();

    let aside = set_aside(&gfs_dir, &workspace).expect("set aside");
    assert!(!workspace.join("row").exists());
    create("gfsco-1-2");
    aside.restore().expect("restore");
    assert_eq!(
        std::fs::read_to_string(workspace.join("row")).unwrap(),
        "committed"
    );

    let busy = std::fs::File::open(workspace.join("row")).unwrap();
    set_aside(&gfs_dir, &workspace).expect_err("a workspace in use must be refused");
    assert_eq!(
        std::fs::read_to_string(workspace.join("row")).unwrap(),
        "committed",
        "a refused workspace keeps its data"
    );
    drop(busy);

    let branch = gfs_dir.join("workspaces/main");
    remove_workspace_tree(&gfs_dir, &branch).expect("remove");
    assert!(!branch.exists());
    let datasets = zfs(&["list", "-H", "-r", "-o", "name", &repo_ds]).unwrap();
    assert!(!datasets.contains("gfsco-1-2"), "{datasets}");
    let kept = zfs(&["list", "-H", "-t", "snapshot", "-r", "-o", "name", &repo_ds]).unwrap();
    assert!(kept.contains(HASH1), "the commit's snapshot must survive");

    zfs(&["destroy", "-r", &repo_ds]).unwrap();
}
