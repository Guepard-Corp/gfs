//! SPI: catalog lookups + small mutators the router and federation rely on, plus
//! the prod-protection throttle gate.

use core::ffi::c_char;
use std::ffi::{CStr, CString};

use pgrx::pg_sys;

use crate::model::CloneInfo;

pub(crate) unsafe fn spi_text(p: *mut c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(CStr::from_ptr(p).to_string_lossy().into_owned())
    }
}

/// True iff this clone table has DIVERGED from the source via any local write:
/// an INSERT/UPDATE (flagged in `gfs.clone_source.has_local_writes`) or a DELETE
/// (recorded in `gfs.tombstone`). A federated swap runs the query at the SOURCE over
/// the foreign tables, which cannot see local writes, so a federated result would
/// MISS a local insert, return the STALE value of a local update, or RESURRECT a
/// local delete. The router therefore must NOT federate a diverged table; it falls
/// back to a whole-own hydration (do_hydrate copies the source with ON CONFLICT DO
/// NOTHING + tombstone exclusion, which preserves the local insert/update/delete) and
/// serves local. Zero-cost lookup; an unmodified table (the norm) returns false.
pub(crate) unsafe fn relation_diverged(relid: pg_sys::Oid) -> bool {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return false;
    }
    let q = CString::new(format!(
        "SELECT (COALESCE((SELECT has_local_writes FROM gfs.clone_source WHERE relid::oid = {0}), false) \
                 OR EXISTS(SELECT 1 FROM gfs.tombstone WHERE relid::oid = {0}))::int::text",
        u32::from(relid)
    ))
    .unwrap();
    let mut has = false;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        has = spi_text(pg_sys::SPI_getvalue(row, td, 1)).as_deref() == Some("1");
    }
    pg_sys::SPI_finish();
    has
}

/// Flag a clone table as locally written (diverged) so future queries do not federate
/// it. Called from the router when it plans a top-level INSERT/UPDATE/DELETE whose
/// target is a registered clone. A no-op (0 rows) for unregistered relations; runs in
/// the writing transaction, so a rolled-back write does not leave the flag set.
pub(crate) unsafe fn gfs_mark_local_write(relid: pg_sys::Oid) {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    crate::identity::execute_as_extension_owner(&format!(
        // session_replication_role = 'replica' means REPLAYED rows, not user
        // writes: gfs.warm() copies under it precisely so its INSERT of the
        // source's own rows is not mistaken for local divergence (#132 -- a
        // freeze/export that warmed a table used to flag it diverged forever).
        // #130's write-log triggers rely on the same convention.
        "UPDATE gfs.clone_source SET has_local_writes = true \
           WHERE relid::oid = {} AND NOT has_local_writes \
             AND current_setting('session_replication_role') <> 'replica'",
        u32::from(relid)
    ));
    pg_sys::SPI_finish();
}

pub(crate) unsafe fn gfs_lookup_clone(relid: pg_sys::Oid) -> Option<CloneInfo> {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return None;
    }
    let q = CString::new(format!(
        "SELECT (SELECT pg_catalog.format('%I.%I', n.nspname, c.relname) FROM pg_catalog.pg_class c \
                  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = s.relid), \
                s.source_ref, \
                COALESCE((SELECT pg_catalog.string_agg(pg_catalog.quote_ident(attname), ', ' ORDER BY attnum) \
                            FROM pg_catalog.pg_attribute WHERE attrelid = s.relid AND attnum > 0 \
                              AND NOT attisdropped AND attgenerated = ''), ''), \
                s.chunk_kind, s.whole_cached::int::text, s.key_col, \
                COALESCE((SELECT attnum FROM pg_catalog.pg_attribute WHERE attrelid = s.relid \
                            AND attname = s.key_col), 0)::text, \
                s.source_rows::text, s.row_bytes::text, s.access_count::text, \
                x.net::text, x.source::text, x.negligible::text, x.ceiling::text, x.horizon::text, \
                s.partial_rows::text, s.no_partial::int::text, \
                x.partial_max_frac::text, x.promote_frac::text, x.max_partial_preds::text, \
                COALESCE((SELECT t.typname FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
                            WHERE a.attrelid = s.relid AND a.attname = s.key_col), ''), \
                COALESCE((SELECT d.drifted FROM gfs.drift_state d WHERE d.relid = s.relid), false)::int::text, \
                COALESCE((SELECT d.schema_drifted FROM gfs.drift_state d WHERE d.relid = s.relid), false)::int::text, \
                COALESCE((SELECT m.frozen FROM gfs.clone_mode m LIMIT 1), false)::int::text \
           FROM gfs.clone_source s, gfs.cost x \
          WHERE s.relid::oid = {} AND pg_catalog.to_regclass(s.source_ref) IS NOT NULL",
        u32::from(relid)
    ))
    .unwrap();
    let mut out = None;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        let g = |i| spi_text(pg_sys::SPI_getvalue(row, td, i));
        let num = |i| g(i).and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
        if let (Some(l), Some(s), Some(c), Some(k), Some(w), Some(kc), Some(at)) =
            (g(1), g(2), g(3), g(4), g(5), g(6), g(7))
        {
            out = Some(CloneInfo {
                local_ref: l,
                source_ref: s,
                collist: c,
                chunk_kind: k,
                whole_cached: w == "1",
                key_col: kc,
                key_type: g(21).unwrap_or_default(),
                key_attno: at.trim().parse::<i16>().unwrap_or(0),
                source_rows: num(8) as i64,
                row_bytes: num(9) as i64,
                access_count: num(10) as i64,
                w_net: num(11),
                w_source: num(12),
                w_negligible: num(13),
                w_ceiling: num(14),
                w_horizon: num(15),
                partial_rows: num(16) as i64,
                no_partial: g(17).as_deref() == Some("1"),
                w_partial_max_frac: num(18),
                w_promote_frac: num(19),
                w_max_partial_preds: num(20) as i64,
                // SOURCE DRIFT: does the source no longer match our local copy?
                // Read from a LOCAL table (gfs.drift_state) so the planner hook
                // never does network I/O. false => behaviour identical to before.
                drifted: g(22).as_deref() == Some("1"),
                // The source's SHAPE changed. Distinct from `drifted` (rows): a
                // stale definition makes federated reads fail outright rather
                // than merely return old data.
                schema_drifted: g(23).as_deref() == Some("1"),
                // #132: frozen (detached snapshot). Local single-row read
                // (gfs.clone_mode); the hook stays free of network I/O.
                frozen: g(24).as_deref() == Some("1"),
            });
        }
    }
    pg_sys::SPI_finish();
    out
}

/// (autopull_on, verdict_is_stale_dated, autoschema_on) for this table, in ONE
/// local query.
/// The planner hook calls this on a scan, so it must never touch the network:
/// both answers come from local catalog tables.
pub(crate) unsafe fn gfs_sync_flags(relid: pg_sys::Oid) -> (bool, bool, bool) {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return (false, false, false);
    }
    let q = CString::new(format!(
        "SELECT p.autopull::int::text, \
                COALESCE((SELECT (d.checked_at < clock_timestamp() - p.check_interval) \
                            FROM gfs.drift_state d WHERE d.relid::oid = {}), true)::int::text, \
                p.autoschema::int::text \
           FROM gfs.sync_policy p LIMIT 1",
        u32::from(relid)
    ))
    .unwrap();
    let mut out = (false, false, false);
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        out = (
            spi_text(pg_sys::SPI_getvalue(row, td, 1)).as_deref() == Some("1"),
            spi_text(pg_sys::SPI_getvalue(row, td, 2)).as_deref() == Some("1"),
            spi_text(pg_sys::SPI_getvalue(row, td, 3)).as_deref() == Some("1"),
        );
    }
    pg_sys::SPI_finish();
    out
}

/// #132: is this clone frozen (a detached snapshot)? Local single-row read; on
/// any failure says false so a healthy lazy clone is never wrongly muted.
pub(crate) unsafe fn gfs_is_frozen() -> bool {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return false;
    }
    let q = CString::new(
        "SELECT COALESCE((SELECT frozen FROM gfs.clone_mode LIMIT 1), false)::int::text",
    )
    .unwrap();
    let mut frozen = false;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        frozen = spi_text(pg_sys::SPI_getvalue(row, td, 1)).as_deref() == Some("1");
    }
    pg_sys::SPI_finish();
    frozen
}

/// Run one unit of async upkeep for the background worker. `resync` puts a single
/// table back on the lazy path (truncate + clear cached state + re-anchor just that
/// table); `driftcheck` recomputes the stale verdicts. Both are plain SQL so the
/// logic lives next to the catalog it mutates.
pub(crate) unsafe fn gfs_run_upkeep(relid: pg_sys::Oid, kind: &str) {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    let sql = match kind {
        "resync" => format!("SELECT gfs.resync_table({}::oid::regclass)", u32::from(relid)),
        "schemafix" => format!("SELECT gfs.repair_schema({}::oid::regclass)", u32::from(relid)),
        _ => "SELECT gfs.refresh_drift_state()".to_string(),
    };
    if let Ok(q) = CString::new(sql) {
        pg_sys::SPI_execute(q.as_ptr(), false, 0);
    }
    pg_sys::SPI_finish();
}

/// Measure the source table's CURRENT row count (pushed down to the source) and
/// store it, returning the fresh value. `None` when it could not be measured.
///
/// Called only when the router is about to copy a table WHOLE, which is the one
/// moment a stale size does real damage: believing a now-huge table is small is
/// exactly how a clone drags gigabytes over a slow link. Writing the value back
/// means the next query reads the corrected number and does not measure again.
pub(crate) unsafe fn gfs_verify_source_rows(relid: pg_sys::Oid) -> Option<f64> {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return None;
    }
    let q = CString::new(format!(
        "SELECT gfs.verify_source_rows({}::oid::regclass)::text",
        u32::from(relid)
    ))
    .unwrap();
    let as_owner = crate::identity::as_extension_owner();
    let mut out = None;
    if pg_sys::SPI_execute(q.as_ptr(), false, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        out = spi_text(pg_sys::SPI_getvalue(row, (*tt).tupdesc, 1))
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v >= 0.0);
    }
    drop(as_owner);
    pg_sys::SPI_finish();
    out
}

/// Increment the per-table access counter (drives the amortization horizon H).
pub(crate) unsafe fn bump_access(relid: pg_sys::Oid) {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    crate::identity::execute_as_extension_owner(&format!(
        "UPDATE gfs.clone_source SET access_count = access_count + 1 WHERE relid::oid = {}",
        u32::from(relid)
    ));
    pg_sys::SPI_finish();
}

/// True when `relid` is a plain-table inheritance parent (pg_inherits, relkind 'r').
/// The clone's schema replay mirrors the source's INHERITS hierarchy, so this equals
/// "the source table has INHERITS children". Own SPI connection (planner-hook safe).
pub(crate) unsafe fn gfs_has_children(relid: pg_sys::Oid) -> bool {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return false;
    }
    let q = CString::new(format!(
        "SELECT EXISTS(SELECT 1 FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhparent \
          WHERE i.inhparent = {} AND c.relkind = 'r')::int::text",
        u32::from(relid)
    ))
    .unwrap();
    let mut has = false;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        has = spi_text(pg_sys::SPI_getvalue(row, (*tt).tupdesc, 1)).as_deref() == Some("1");
    }
    pg_sys::SPI_finish();
    has
}

pub(crate) unsafe fn gfs_source_oid(relid: pg_sys::Oid) -> Option<pg_sys::Oid> {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return None;
    }
    let q = CString::new(format!(
        "SELECT to_regclass(source_ref)::oid::int8 FROM gfs.clone_source \
         WHERE relid::oid = {} AND to_regclass(source_ref) IS NOT NULL",
        u32::from(relid)
    ))
    .unwrap();
    let mut out = None;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        if let Some(s) = spi_text(pg_sys::SPI_getvalue(row, td, 1)) {
            if let Ok(v) = s.trim().parse::<u32>() {
                if v != 0 {
                    out = Some(pg_sys::Oid::from(v));
                }
            }
        }
    }
    pg_sys::SPI_finish();
    out
}

pub(crate) unsafe fn gfs_is_covered(relid: pg_sys::Oid, lo: i64, hi: i64) -> bool {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return false;
    }
    let q = CString::new(format!(
        "SELECT EXISTS(SELECT 1 FROM gfs.cached \
           WHERE relid::oid = {} AND lo <= {} AND hi >= {})::int::text",
        u32::from(relid),
        lo,
        hi
    ))
    .unwrap();
    let mut covered = false;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        covered = spi_text(pg_sys::SPI_getvalue(row, td, 1)).as_deref() == Some("1");
    }
    pg_sys::SPI_finish();
    covered
}

/// State of a predicate in the catalog: None = never seen; Some((complete,
/// overflowed, queued)). complete=true -> matching rows fully hydrated (serve
/// local); overflowed=true -> a prior capped pull found too many matches (not
/// selective -> federate, never partial again); queued=true -> an async partial
/// copy is pending in the background (federate meanwhile); (false,false,false) ->
/// a "seen once" second-chance marker (the next identical touch may partial-hydrate).
pub(crate) unsafe fn gfs_pred_state(relid: pg_sys::Oid, pred: &str) -> Option<(bool, bool, bool)> {
    let pred = text_arg(pred)?;
    let row = select_first_with_args(
        "SELECT complete::int::text, overflowed::int::text, queued::int::text \
           FROM gfs.cached_predicate WHERE relid = $1::pg_catalog.regclass AND pred = $2",
        &[oid_arg(relid), pred.arg()],
    )?;
    let flag = |i: usize| row.get(i).and_then(|v| v.as_deref()) == Some("1");
    Some((flag(0), flag(1), flag(2)))
}

/// Mark a (seen) predicate as QUEUED for an asynchronous partial copy. Idempotent:
/// re-enqueueing a queued predicate is a no-op. The background worker will perform
/// the capped, self-validating hydration and flip it to complete/overflowed.
pub(crate) unsafe fn gfs_enqueue_partial(relid: pg_sys::Oid, pred: &str) {
    let Some(pred) = text_arg(pred) else {
        return;
    };
    execute_with_args(
        "SELECT gfs.enqueue_partial($1::pg_catalog.regclass, $2)",
        &[oid_arg(relid), pred.arg()],
    );
}

/// Pick ONE pending async partial copy for the background worker. A plain snapshot
/// read with NO row lock: the worker's single-drainer advisory lock already
/// guarantees no other drainer races for the same job, so a `FOR UPDATE` here would
/// only add a long-held lock (the copy takes seconds) that deadlocks with regular
/// query backends touching gfs.clone_source / gfs.cached_predicate in the opposite
/// order. The job stays `queued` until the copy commits and clears it, so an
/// aborted attempt is simply re-picked next poll. Returns (relid, predicate), or
/// None if the queue is empty.
pub(crate) unsafe fn gfs_claim_copy() -> Option<(pg_sys::Oid, String)> {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return None;
    }
    let q = CString::new(
        "SELECT relid::oid::int8::text, pred FROM gfs.cached_predicate \
           WHERE queued AND NOT complete AND NOT overflowed LIMIT 1",
    )
    .unwrap();
    let mut out = None;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        let oid = spi_text(pg_sys::SPI_getvalue(row, td, 1))
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|v| *v != 0)
            .map(pg_sys::Oid::from);
        let pred = spi_text(pg_sys::SPI_getvalue(row, td, 2));
        if let (Some(o), Some(p)) = (oid, pred) {
            out = Some((o, p));
        }
    }
    pg_sys::SPI_finish();
    out
}

/// Clear the queued flag for a predicate after its async copy has run (the copy
/// itself set complete or overflowed). Runs in the worker's job transaction.
pub(crate) unsafe fn gfs_clear_queued(relid: pg_sys::Oid, pred: &str) {
    let Some(pred) = text_arg(pred) else {
        return;
    };
    run_with_args(
        "UPDATE gfs.cached_predicate SET queued = false \
           WHERE relid = $1::pg_catalog.regclass AND pred = $2",
        &[oid_arg(relid), pred.arg()],
    );
}

// ---------------------------------------------------------------------------
// gfs.copy_queue: typed async copies (kind='whole' | 'time') for the background
// worker. The predicate partial stays on gfs.cached_predicate.queued (above),
// untouched. enqueue/pending-checks are used by the router (Phase B/C); claim/clear
// are used by the worker.
// ---------------------------------------------------------------------------

/// Enqueue a typed async copy job. Idempotent on (relid, kind, lo, hi).
#[allow(dead_code)]
pub(crate) unsafe fn gfs_enqueue_copy(relid: pg_sys::Oid, kind: &str, lo: i64, hi: i64) {
    let Some(kind) = text_arg(kind) else {
        return;
    };
    execute_with_args(
        "SELECT gfs.enqueue_copy($1::pg_catalog.regclass, $2, $3, $4)",
        &[oid_arg(relid), kind.arg(), int8_arg(lo), int8_arg(hi)],
    );
}

#[allow(dead_code)]
unsafe fn copy_queue_exists(sql: &str) -> bool {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return false;
    }
    let q = CString::new(sql).unwrap();
    let mut yes = false;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        yes = spi_text(pg_sys::SPI_getvalue(row, td, 1)).as_deref() == Some("1");
    }
    pg_sys::SPI_finish();
    yes
}

/// True if a whole-table async copy is already queued (router federates, no dup).
#[allow(dead_code)]
pub(crate) unsafe fn gfs_whole_queued(relid: pg_sys::Oid) -> bool {
    copy_queue_exists(&format!(
        "SELECT EXISTS(SELECT 1 FROM gfs.copy_queue WHERE relid::oid = {} AND kind = 'whole')::int::text",
        u32::from(relid)
    ))
}

/// True if a queued temporal copy already COVERS [lo,hi] (router federates, no dup).
#[allow(dead_code)]
pub(crate) unsafe fn gfs_time_queued(relid: pg_sys::Oid, lo: i64, hi: i64) -> bool {
    copy_queue_exists(&format!(
        "SELECT EXISTS(SELECT 1 FROM gfs.copy_queue WHERE relid::oid = {} AND kind = 'time' \
           AND lo <= {} AND hi >= {})::int::text",
        u32::from(relid),
        lo,
        hi
    ))
}

/// Pick ONE queued async copy job for the worker (plain snapshot read; the worker's
/// single-drainer advisory lock means no row lock is needed -- same rationale as
/// gfs_claim_copy). Returns (relid, kind, lo, hi), or None if the queue is empty.
pub(crate) unsafe fn gfs_claim_copy_job() -> Option<(pg_sys::Oid, String, i64, i64)> {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return None;
    }
    let q = CString::new(
        "SELECT relid::oid::int8::text, kind, lo::text, hi::text FROM gfs.copy_queue \
           ORDER BY enqueued_at LIMIT 1",
    )
    .unwrap();
    let mut out = None;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        let g = |i| spi_text(pg_sys::SPI_getvalue(row, td, i));
        let oid = g(1)
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|v| *v != 0)
            .map(pg_sys::Oid::from);
        let kind = g(2);
        let lo = g(3).and_then(|s| s.trim().parse::<i64>().ok());
        let hi = g(4).and_then(|s| s.trim().parse::<i64>().ok());
        if let (Some(o), Some(k), Some(l), Some(hh)) = (oid, kind, lo, hi) {
            out = Some((o, k, l, hh));
        }
    }
    pg_sys::SPI_finish();
    out
}

/// Remove a finished/aborted async copy job. Runs in the worker's job transaction.
pub(crate) unsafe fn gfs_clear_copy_job(relid: pg_sys::Oid, kind: &str, lo: i64, hi: i64) {
    let Some(kind) = text_arg(kind) else {
        return;
    };
    run_with_args(
        "DELETE FROM gfs.copy_queue \
          WHERE relid = $1::pg_catalog.regclass AND kind = $2 AND lo = $3 AND hi = $4",
        &[oid_arg(relid), kind.arg(), int8_arg(lo), int8_arg(hi)],
    );
}

/// Record a predicate as SEEN (second-chance marker, complete=false) without
/// contacting the source -- so its NEXT identical touch is eligible for partial.
pub(crate) unsafe fn gfs_note_pred_seen(relid: pg_sys::Oid, pred: &str) {
    let Some(pred) = text_arg(pred) else {
        return;
    };
    execute_with_args(
        "SELECT gfs.note_pred_seen($1::pg_catalog.regclass, $2)",
        &[oid_arg(relid), pred.arg()],
    );
}

/// Count of fully-hydrated (complete) partial predicates for this table -- the
/// CONTACT-cap input for the promote guard.
pub(crate) unsafe fn gfs_pred_count(relid: pg_sys::Oid) -> i64 {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return 0;
    }
    let q = CString::new(format!(
        "SELECT count(*)::int8::text FROM gfs.cached_predicate \
           WHERE relid::oid = {} AND complete",
        u32::from(relid)
    ))
    .unwrap();
    let mut n = 0i64;
    if pg_sys::SPI_execute(q.as_ptr(), true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        n = spi_text(pg_sys::SPI_getvalue(row, td, 1))
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0);
    }
    pg_sys::SPI_finish();
    n
}

/// Mark a table terminally un-ownable: federate every call, stop probing/partialing.
pub(crate) unsafe fn gfs_set_no_partial(relid: pg_sys::Oid) {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    crate::identity::execute_as_extension_owner(&format!(
        "UPDATE gfs.clone_source SET no_partial = true WHERE relid::oid = {}",
        u32::from(relid)
    ));
    pg_sys::SPI_finish();
}

/// Count a query that was pushed to the source for this clone table (so the demo
/// can label it "federated" rather than "local" — it returned 0 hydrated rows but
/// did contact the source).
pub(crate) unsafe fn bump_federate(relid: pg_sys::Oid) {
    execute_with_args(
        "SELECT gfs.bump_federate($1::pg_catalog.regclass)",
        &[oid_arg(relid)],
    );
}

pub(crate) struct TextArg {
    _source: CString,
    datum: pg_sys::Datum,
}

impl TextArg {
    pub(crate) fn arg(&self) -> (pg_sys::Oid, pg_sys::Datum) {
        (pg_sys::TEXTOID, self.datum)
    }
}

pub(crate) unsafe fn text_arg(value: &str) -> Option<TextArg> {
    let source = CString::new(value).ok()?;
    let datum = pg_sys::Datum::from(pg_sys::cstring_to_text(source.as_ptr()));
    Some(TextArg {
        _source: source,
        datum,
    })
}

pub(crate) fn oid_arg(oid: pg_sys::Oid) -> (pg_sys::Oid, pg_sys::Datum) {
    (pg_sys::OIDOID, pg_sys::Datum::from(u32::from(oid)))
}

pub(crate) fn int8_arg(value: i64) -> (pg_sys::Oid, pg_sys::Datum) {
    (pg_sys::INT8OID, pg_sys::Datum::from(value))
}

pub(crate) fn bool_arg(value: bool) -> (pg_sys::Oid, pg_sys::Datum) {
    (pg_sys::BOOLOID, pg_sys::Datum::from(value))
}

pub(crate) unsafe fn execute_with_args(sql: &str, args: &[(pg_sys::Oid, pg_sys::Datum)]) {
    execute_with_args_as(crate::identity::as_gfs_definer, sql, args);
}

unsafe fn execute_with_args_as(
    enter: unsafe fn() -> Option<crate::identity::AsRole>,
    sql: &str,
    args: &[(pg_sys::Oid, pg_sys::Datum)],
) {
    let Ok(query) = CString::new(sql) else {
        return;
    };
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    let Some(as_role) = enter() else {
        pg_sys::SPI_finish();
        return;
    };
    let mut types: Vec<pg_sys::Oid> = args.iter().map(|(oid, _)| *oid).collect();
    let mut values: Vec<pg_sys::Datum> = args.iter().map(|(_, datum)| *datum).collect();
    pg_sys::SPI_execute_with_args(
        query.as_ptr(),
        args.len() as i32,
        types.as_mut_ptr(),
        values.as_mut_ptr(),
        std::ptr::null(),
        false,
        0,
    );
    drop(as_role);
    pg_sys::SPI_finish();
}

unsafe fn run_with_args(sql: &str, args: &[(pg_sys::Oid, pg_sys::Datum)]) {
    let Ok(query) = CString::new(sql) else {
        return;
    };
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    spi_with_args(&query, args, false, 0);
    pg_sys::SPI_finish();
}

unsafe fn select_first_with_args(
    sql: &str,
    args: &[(pg_sys::Oid, pg_sys::Datum)],
) -> Option<Vec<Option<String>>> {
    let query = CString::new(sql).ok()?;
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return None;
    }
    let mut row = None;
    if spi_with_args(&query, args, true, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let table = pg_sys::SPI_tuptable;
        let width = (*(*table).tupdesc).natts;
        row = Some(
            (1..=width)
                .map(|i| spi_text(pg_sys::SPI_getvalue(*(*table).vals, (*table).tupdesc, i)))
                .collect(),
        );
    }
    pg_sys::SPI_finish();
    row
}

unsafe fn spi_with_args(
    query: &CString,
    args: &[(pg_sys::Oid, pg_sys::Datum)],
    read_only: bool,
    count: i64,
) -> i32 {
    let mut types: Vec<pg_sys::Oid> = args.iter().map(|(oid, _)| *oid).collect();
    let mut values: Vec<pg_sys::Datum> = args.iter().map(|(_, datum)| *datum).collect();
    pg_sys::SPI_execute_with_args(
        query.as_ptr(),
        args.len() as i32,
        types.as_mut_ptr(),
        values.as_mut_ptr(),
        std::ptr::null(),
        read_only,
        count as _,
    )
}

pub(crate) unsafe fn refuse_predicate(relid: pg_sys::Oid, pred: &str) {
    let Some(pred) = text_arg(pred) else {
        return;
    };
    execute_with_args(
        "SELECT gfs.note_pred_result($1::pg_catalog.regclass, $2, true)",
        &[oid_arg(relid), pred.arg()],
    );
}

pub(crate) unsafe fn note_copy(relid: pg_sys::Oid) {
    execute_with_args_as(
        crate::identity::as_extension_owner,
        "SELECT gfs.note_copy($1::pg_catalog.regclass)",
        &[oid_arg(relid)],
    );
}

/// Prod-protection gate: before contacting the source, consume a rate-limit token;
/// if the per-clone budget is exhausted, wait (back-pressure, bounded) so 100s of
/// clones can't overwhelm the prod source. No-op when max_rate = 0 (unlimited).
pub(crate) unsafe fn gfs_throttle() {
    if pg_sys::SPI_connect() != pg_sys::SPI_OK_CONNECT as i32 {
        return;
    }
    let q = CString::new("SELECT gfs.take_token()").unwrap();
    let mut wait = 0.0f64;
    if pg_sys::SPI_execute(q.as_ptr(), false, 1) == pg_sys::SPI_OK_SELECT as i32
        && pg_sys::SPI_processed == 1
    {
        let tt = pg_sys::SPI_tuptable;
        let row = *(*tt).vals;
        let td = (*tt).tupdesc;
        if let Some(s) = spi_text(pg_sys::SPI_getvalue(row, td, 1)) {
            wait = s.trim().parse::<f64>().unwrap_or(0.0);
        }
    }
    pg_sys::SPI_finish();
    if wait > 0.0 {
        // bounded per call so we never block a backend pathologically long
        let us = (wait.min(1.0) * 1_000_000.0) as core::ffi::c_long;
        pg_sys::pg_usleep(us);
    }
}
