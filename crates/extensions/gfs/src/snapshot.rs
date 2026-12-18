use core::ffi::c_int;

use pgrx::pg_sys;
use pgrx::prelude::*;
use pgrx::PgList;

struct Copied {
    xid: pg_sys::TransactionId,
    relid: pg_sys::Oid,
    local_ref: String,
    visible_from: pg_sys::CommandId,
}

static mut PREV_EXECUTOR_START: pg_sys::ExecutorStart_hook_type = None;
static mut COPIED: Vec<Copied> = Vec::new();

pub(crate) unsafe fn install() {
    PREV_EXECUTOR_START = pg_sys::ExecutorStart_hook;
    pg_sys::ExecutorStart_hook = Some(gfs_executor_start);
}

// Read-only SPI, non-volatile SQL functions, DECLARE CURSOR and EXECUTE run under the planning snapshot, and all plan inside a running portal.
pub(crate) unsafe fn may_run_under_planning_snapshot() -> bool {
    !pg_sys::ActivePortal.is_null() || pg_sys::MyBackendType == pg_sys::BackendType::B_BG_WORKER
}

pub(crate) unsafe fn note_copied(relid: pg_sys::Oid, local_ref: &str) {
    let xid = pg_sys::GetTopTransactionIdIfAny();
    COPIED.retain(|c| c.xid == xid && c.relid != relid);
    if xid == pg_sys::InvalidTransactionId {
        return;
    }
    COPIED.push(Copied {
        xid,
        relid,
        local_ref: local_ref.to_string(),
        visible_from: pg_sys::GetCurrentCommandId(false),
    });
}

#[pg_guard]
unsafe extern "C-unwind" fn gfs_executor_start(query_desc: *mut pg_sys::QueryDesc, eflags: c_int) {
    if !COPIED.is_empty() {
        refuse_unseen_copy(query_desc);
    }
    match PREV_EXECUTOR_START {
        Some(prev) => prev(query_desc, eflags),
        None => pg_sys::standard_ExecutorStart(query_desc, eflags),
    }
}

unsafe fn refuse_unseen_copy(query_desc: *mut pg_sys::QueryDesc) {
    let xid = pg_sys::GetTopTransactionIdIfAny();
    COPIED.retain(|c| c.xid == xid);
    let snapshot = (*query_desc).snapshot;
    let stmt = (*query_desc).plannedstmt;
    if COPIED.is_empty()
        || snapshot.is_null()
        || stmt.is_null()
        || (*snapshot).snapshot_type != pg_sys::SnapshotType::SNAPSHOT_MVCC
    {
        return;
    }
    let curcid = (*snapshot).curcid;
    for rte in PgList::<pg_sys::RangeTblEntry>::from_pg((*stmt).rtable).iter_ptr() {
        if rte.is_null() || (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION {
            continue;
        }
        if let Some(c) = COPIED
            .iter()
            .find(|c| c.relid == (*rte).relid && curcid < c.visible_from)
        {
            pgrx::error!(
                "gfs: rows of {} were copied from the source while this query was planned, but the query \
                 runs under an earlier snapshot that cannot see them (a STABLE or IMMUTABLE function, a \
                 read-only SPI cursor, DECLARE CURSOR or EXECUTE). Run it again after SELECT gfs.warm('{}') \
                 has committed, or from a VOLATILE context",
                c.local_ref,
                c.local_ref
            );
        }
    }
}
