use pgrx::pg_sys;

use crate::keyrange::push_list;
use crate::predicate::{encode, from_node, Term};

pub(crate) unsafe fn deparse_restriction(
    _relid: pg_sys::Oid,
    plan: *mut pg_sys::Plan,
    scanrelid: pg_sys::Index,
    tag: pg_sys::NodeTag,
) -> Option<String> {
    let mut conds: Vec<*mut pg_sys::Node> = Vec::new();
    push_list(&mut conds, (*plan).qual);
    match tag {
        pg_sys::NodeTag::T_IndexScan => push_list(
            &mut conds,
            (*(plan as *mut pg_sys::IndexScan)).indexqualorig,
        ),
        pg_sys::NodeTag::T_BitmapHeapScan => push_list(
            &mut conds,
            (*(plan as *mut pg_sys::BitmapHeapScan)).bitmapqualorig,
        ),
        pg_sys::NodeTag::T_IndexOnlyScan => push_list(
            &mut conds,
            (*(plan as *mut pg_sys::IndexOnlyScan)).recheckqual,
        ),
        _ => {}
    }
    let mut terms: Vec<Term> = Vec::new();
    for node in conds {
        if let Some(term) = from_node(node, scanrelid) {
            if !terms.contains(&term) {
                terms.push(term);
            }
        }
    }
    match terms.len() {
        0 => None,
        1 => terms.pop().map(|term| encode(&term)),
        _ => Some(encode(&Term::And(terms))),
    }
}
