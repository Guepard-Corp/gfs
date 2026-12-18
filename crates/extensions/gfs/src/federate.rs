//! Federate: rewrite clone RTEs -> foreign tables so postgres_fdw pushes down.

use core::ffi::{c_char, c_int, c_void};

use pgrx::{pg_guard, pg_sys};

use crate::catalog::{bump_federate, gfs_has_children, gfs_source_oid};

pub(crate) unsafe fn swap_clone_rtes_to_foreign(query: *mut pg_sys::Query) -> i32 {
    // `SELECT ... FROM ONLY parent` can never federate: postgres_fdw cannot deparse
    // ONLY, so the remote scan would include the child rows the query explicitly
    // excluded. Checked BEFORE any mutation (the caller re-plans this same Query
    // after hydration, so a half-swapped tree must never leak out); on a hit the
    // caller's fallback whole-hydrates locally, which is correct (hydration fetches
    // ONLY-parent rows).
    if walk_query(query, Mode::FindOnlyParent).hits > 0 {
        return 0;
    }
    walk_query(query, Mode::Swap).hits
}

enum Mode {
    FindOnlyParent,
    Swap,
}

struct Walk {
    mode: Mode,
    query: *mut pg_sys::Query,
    hits: i32,
}

unsafe fn walk_query(query: *mut pg_sys::Query, mode: Mode) -> Walk {
    let mut walk = Walk {
        mode,
        query: core::ptr::null_mut(),
        hits: 0,
    };
    if !query.is_null() {
        walk_node(
            query as *mut pg_sys::Node,
            &mut walk as *mut Walk as *mut c_void,
        );
    }
    walk
}

#[pg_guard]
unsafe extern "C-unwind" fn walk_node(node: *mut pg_sys::Node, context: *mut c_void) -> bool {
    if node.is_null() {
        return false;
    }
    let walk = &mut *(context as *mut Walk);
    match (*node).type_ {
        pg_sys::NodeTag::T_Query => {
            let outer = walk.query;
            walk.query = node as *mut pg_sys::Query;
            let stop = pg_sys::query_tree_walker(
                walk.query,
                Some(walk_node),
                context,
                pg_sys::QTW_EXAMINE_RTES_BEFORE as c_int,
            );
            walk.query = outer;
            stop
        }
        pg_sys::NodeTag::T_RangeTblEntry => visit_rte(walk, node as *mut pg_sys::RangeTblEntry),
        _ => pg_sys::expression_tree_walker(node, Some(walk_node), context),
    }
}

unsafe fn visit_rte(walk: &mut Walk, rte: *mut pg_sys::RangeTblEntry) -> bool {
    if (*rte).rtekind != pg_sys::RTEKind::RTE_RELATION {
        return false;
    }
    match walk.mode {
        Mode::FindOnlyParent => {
            if !(*rte).inh
                && gfs_source_oid((*rte).relid).is_some()
                && gfs_has_children((*rte).relid)
            {
                walk.hits += 1;
                return true;
            }
        }
        Mode::Swap => {
            let original = (*rte).relid;
            if let Some(foreign) = gfs_source_oid(original) {
                bump_federate(original);
                pg_sys::LockRelationOid(foreign, pg_sys::AccessShareLock as pg_sys::LOCKMODE);
                (*rte).relid = foreign;
                (*rte).relkind = pg_sys::RELKIND_FOREIGN_TABLE as c_char;
                (*rte).inh = false;
                retarget_permission_info(walk.query, rte, foreign);
                walk.hits += 1;
            }
        }
    }
    false
}

#[cfg(any(feature = "pg16", feature = "pg17", feature = "pg18"))]
unsafe fn retarget_permission_info(
    query: *mut pg_sys::Query,
    rte: *mut pg_sys::RangeTblEntry,
    foreign: pg_sys::Oid,
) {
    if (*rte).perminfoindex > 0 {
        if let Some(pi) = pgrx::PgList::<pg_sys::RTEPermissionInfo>::from_pg((*query).rteperminfos)
            .get_ptr(((*rte).perminfoindex - 1) as usize)
        {
            (*pi).relid = foreign;
        }
    }
}

// Before PostgreSQL 16 the permissions to check live on the RTE itself, under the relid swapped above.
#[cfg(any(feature = "pg14", feature = "pg15"))]
unsafe fn retarget_permission_info(
    _query: *mut pg_sys::Query,
    _rte: *mut pg_sys::RangeTblEntry,
    _foreign: pg_sys::Oid,
) {
}
