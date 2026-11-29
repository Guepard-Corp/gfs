use std::ffi::{CStr, CString};

use pgrx::{pg_guard, pg_sys, PgList};
use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Term {
    And(Vec<Term>),
    Or(Vec<Term>),
    Not(Box<Term>),
    Op {
        opno: u32,
        args: Vec<Term>,
    },
    Any {
        opno: u32,
        use_or: bool,
        left: Box<Term>,
        right: Box<Term>,
    },
    NullTest {
        arg: Box<Term>,
        is_null: bool,
    },
    Relabel {
        arg: Box<Term>,
        type_oid: u32,
        typmod: i32,
    },
    Column {
        attnum: i16,
    },
    Const {
        type_oid: u32,
        typmod: i32,
        text: Option<String>,
    },
}

fn is_catalog_operator(opno: pg_sys::Oid) -> bool {
    u32::from(opno) < pg_sys::FirstNormalObjectId
}

fn node_list(list: *mut pg_sys::List) -> Vec<*mut pg_sys::Node> {
    if list.is_null() {
        return Vec::new();
    }
    unsafe { PgList::<pg_sys::Node>::from_pg(list).iter_ptr().collect() }
}

unsafe fn const_text(constant: *mut pg_sys::Const) -> Option<String> {
    let (mut output, mut is_varlena) = (pg_sys::InvalidOid, false);
    pg_sys::getTypeOutputInfo((*constant).consttype, &mut output, &mut is_varlena);
    let text = pg_sys::OidOutputFunctionCall(output, (*constant).constvalue);
    if text.is_null() {
        return None;
    }
    Some(CStr::from_ptr(text).to_string_lossy().into_owned())
}

pub(crate) unsafe fn from_node(node: *mut pg_sys::Node, scanrelid: pg_sys::Index) -> Option<Term> {
    if node.is_null() || pg_sys::contain_volatile_functions(node) {
        return None;
    }
    term_of(node, scanrelid)
}

unsafe fn terms_of(list: *mut pg_sys::List, scanrelid: pg_sys::Index) -> Option<Vec<Term>> {
    node_list(list)
        .into_iter()
        .map(|arg| term_of(arg, scanrelid))
        .collect()
}

unsafe fn term_of(node: *mut pg_sys::Node, scanrelid: pg_sys::Index) -> Option<Term> {
    if node.is_null() {
        return None;
    }
    match (*node).type_ {
        pg_sys::NodeTag::T_Var => {
            let var = node as *mut pg_sys::Var;
            if (*var).varno < 1
                || (*var).varno as u32 != scanrelid
                || (*var).varlevelsup != 0
                || (*var).varattno < 1
            {
                return None;
            }
            Some(Term::Column {
                attnum: (*var).varattno,
            })
        }
        pg_sys::NodeTag::T_Const => {
            let constant = node as *mut pg_sys::Const;
            let text = if (*constant).constisnull {
                None
            } else {
                Some(const_text(constant)?)
            };
            Some(Term::Const {
                type_oid: u32::from((*constant).consttype),
                typmod: (*constant).consttypmod,
                text,
            })
        }
        pg_sys::NodeTag::T_RelabelType => {
            let relabel = node as *mut pg_sys::RelabelType;
            Some(Term::Relabel {
                arg: Box::new(term_of((*relabel).arg as *mut pg_sys::Node, scanrelid)?),
                type_oid: u32::from((*relabel).resulttype),
                typmod: (*relabel).resulttypmod,
            })
        }
        pg_sys::NodeTag::T_NullTest => {
            let test = node as *mut pg_sys::NullTest;
            if (*test).argisrow {
                return None;
            }
            Some(Term::NullTest {
                arg: Box::new(term_of((*test).arg as *mut pg_sys::Node, scanrelid)?),
                is_null: (*test).nulltesttype == pg_sys::NullTestType::IS_NULL,
            })
        }
        pg_sys::NodeTag::T_OpExpr => {
            let op = node as *mut pg_sys::OpExpr;
            if !is_catalog_operator((*op).opno) {
                return None;
            }
            let args = terms_of((*op).args, scanrelid)?;
            if args.is_empty() || args.len() > 2 {
                return None;
            }
            Some(Term::Op {
                opno: u32::from((*op).opno),
                args,
            })
        }
        pg_sys::NodeTag::T_ScalarArrayOpExpr => {
            let op = node as *mut pg_sys::ScalarArrayOpExpr;
            if !is_catalog_operator((*op).opno) {
                return None;
            }
            let mut args = terms_of((*op).args, scanrelid)?;
            if args.len() != 2 {
                return None;
            }
            let right = args.pop()?;
            let left = args.pop()?;
            Some(Term::Any {
                opno: u32::from((*op).opno),
                use_or: (*op).useOr,
                left: Box::new(left),
                right: Box::new(right),
            })
        }
        pg_sys::NodeTag::T_BoolExpr => {
            let expr = node as *mut pg_sys::BoolExpr;
            let mut args = terms_of((*expr).args, scanrelid)?;
            match (*expr).boolop {
                pg_sys::BoolExprType::AND_EXPR => Some(Term::And(args)),
                pg_sys::BoolExprType::OR_EXPR => Some(Term::Or(args)),
                pg_sys::BoolExprType::NOT_EXPR if args.len() == 1 => {
                    Some(Term::Not(Box::new(args.pop()?)))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn to_value(term: &Term) -> Value {
    match term {
        Term::And(args) => json!({ "and": args.iter().map(to_value).collect::<Vec<_>>() }),
        Term::Or(args) => json!({ "or": args.iter().map(to_value).collect::<Vec<_>>() }),
        Term::Not(arg) => json!({ "not": to_value(arg) }),
        Term::Op { opno, args } => {
            json!({ "op": opno, "args": args.iter().map(to_value).collect::<Vec<_>>() })
        }
        Term::Any {
            opno,
            use_or,
            left,
            right,
        } => {
            json!({ "any": opno, "or": use_or, "args": [to_value(left), to_value(right)] })
        }
        Term::NullTest { arg, is_null } => json!({ "null": to_value(arg), "is": is_null }),
        Term::Relabel {
            arg,
            type_oid,
            typmod,
        } => json!({ "relabel": to_value(arg), "type": type_oid, "typmod": typmod }),
        Term::Column { attnum } => json!({ "col": attnum }),
        Term::Const {
            type_oid,
            typmod,
            text,
        } => json!({ "const": text, "type": type_oid, "typmod": typmod }),
    }
}

pub(crate) fn encode(term: &Term) -> String {
    to_value(term).to_string()
}

fn u32_of(value: &Value) -> Option<u32> {
    value.as_u64().and_then(|n| u32::try_from(n).ok())
}

fn i32_of(value: &Value) -> Option<i32> {
    value.as_i64().and_then(|n| i32::try_from(n).ok())
}

fn list_of(value: &Value) -> Option<Vec<Term>> {
    value.as_array()?.iter().map(from_value).collect()
}

fn from_value(value: &Value) -> Option<Term> {
    let object = value.as_object()?;
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    let has_exactly = |expected: &[&str]| {
        keys.len() == expected.len() && expected.iter().all(|key| object.contains_key(*key))
    };
    if has_exactly(&["and"]) {
        return Some(Term::And(list_of(&object["and"])?));
    }
    if has_exactly(&["or"]) {
        return Some(Term::Or(list_of(&object["or"])?));
    }
    if has_exactly(&["not"]) {
        return Some(Term::Not(Box::new(from_value(&object["not"])?)));
    }
    if has_exactly(&["op", "args"]) {
        return Some(Term::Op {
            opno: u32_of(&object["op"])?,
            args: list_of(&object["args"])?,
        });
    }
    if has_exactly(&["any", "or", "args"]) {
        let mut args = list_of(&object["args"])?;
        if args.len() != 2 {
            return None;
        }
        let right = args.pop()?;
        let left = args.pop()?;
        return Some(Term::Any {
            opno: u32_of(&object["any"])?,
            use_or: object["or"].as_bool()?,
            left: Box::new(left),
            right: Box::new(right),
        });
    }
    if has_exactly(&["null", "is"]) {
        return Some(Term::NullTest {
            arg: Box::new(from_value(&object["null"])?),
            is_null: object["is"].as_bool()?,
        });
    }
    if has_exactly(&["relabel", "type", "typmod"]) {
        return Some(Term::Relabel {
            arg: Box::new(from_value(&object["relabel"])?),
            type_oid: u32_of(&object["type"])?,
            typmod: i32_of(&object["typmod"])?,
        });
    }
    if has_exactly(&["col"]) {
        return Some(Term::Column {
            attnum: object["col"].as_i64().and_then(|n| i16::try_from(n).ok())?,
        });
    }
    if has_exactly(&["const", "type", "typmod"]) {
        let text = match &object["const"] {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => return None,
        };
        return Some(Term::Const {
            type_oid: u32_of(&object["type"])?,
            typmod: i32_of(&object["typmod"])?,
            text,
        });
    }
    None
}

pub(crate) fn decode(encoded: &str) -> Option<Term> {
    from_value(&serde_json::from_str(encoded).ok()?)
}

unsafe fn owned_text(text: *const std::os::raw::c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    Some(CStr::from_ptr(text).to_string_lossy().into_owned())
}

unsafe fn type_name(type_oid: u32, typmod: i32) -> Option<String> {
    owned_text(pg_sys::format_type_extended(
        pg_sys::Oid::from(type_oid),
        typmod,
        (pg_sys::FORMAT_TYPE_TYPEMOD_GIVEN
            | pg_sys::FORMAT_TYPE_FORCE_QUALIFY
            | pg_sys::FORMAT_TYPE_INVALID_AS_NULL) as _,
    ))
}

unsafe fn operator_name(opno: u32) -> Option<String> {
    let opno = pg_sys::Oid::from(opno);
    if !is_catalog_operator(opno) {
        return None;
    }
    let name = owned_text(pg_sys::get_opname(opno))?;
    if name.is_empty() || !name.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c)) {
        return None;
    }
    Some(format!("OPERATOR(pg_catalog.{name})"))
}

unsafe fn column_name(relid: pg_sys::Oid, attnum: i16) -> Option<String> {
    if attnum < 1 {
        return None;
    }
    let name = owned_text(pg_sys::get_attname(relid, attnum, true))?;
    if name.starts_with("........pg.dropped.") {
        return None;
    }
    let name = CString::new(name).ok()?;
    owned_text(pg_sys::quote_identifier(name.as_ptr()))
}

unsafe fn literal(text: &str) -> Option<String> {
    let text = CString::new(text).ok()?;
    owned_text(pg_sys::quote_literal_cstr(text.as_ptr()))
}

unsafe fn render_list(relid: pg_sys::Oid, args: &[Term], joiner: &str) -> Option<String> {
    if args.is_empty() {
        return None;
    }
    let parts: Option<Vec<String>> = args.iter().map(|arg| render_term(relid, arg)).collect();
    Some(format!("({})", parts?.join(joiner)))
}

unsafe fn render_term(relid: pg_sys::Oid, term: &Term) -> Option<String> {
    match term {
        Term::And(args) => render_list(relid, args, " AND "),
        Term::Or(args) => render_list(relid, args, " OR "),
        Term::Not(arg) => Some(format!("(NOT {})", render_term(relid, arg)?)),
        Term::Op { opno, args } => {
            let operator = operator_name(*opno)?;
            match args.as_slice() {
                [only] => Some(format!("({operator} {})", render_term(relid, only)?)),
                [left, right] => Some(format!(
                    "({} {operator} {})",
                    render_term(relid, left)?,
                    render_term(relid, right)?
                )),
                _ => None,
            }
        }
        Term::Any {
            opno,
            use_or,
            left,
            right,
        } => Some(format!(
            "({} {} {} ({}))",
            render_term(relid, left)?,
            operator_name(*opno)?,
            if *use_or { "ANY" } else { "ALL" },
            render_term(relid, right)?
        )),
        Term::NullTest { arg, is_null } => Some(format!(
            "({} IS {}NULL)",
            render_term(relid, arg)?,
            if *is_null { "" } else { "NOT " }
        )),
        Term::Relabel {
            arg,
            type_oid,
            typmod,
        } => Some(format!(
            "({})::{}",
            render_term(relid, arg)?,
            type_name(*type_oid, *typmod)?
        )),
        Term::Column { attnum } => column_name(relid, *attnum),
        Term::Const {
            type_oid,
            typmod,
            text,
        } => {
            let type_text = type_name(*type_oid, *typmod)?;
            match text {
                Some(text) => Some(format!("{}::{type_text}", literal(text)?)),
                None => Some(format!("NULL::{type_text}")),
            }
        }
    }
}

pub(crate) unsafe fn render(relid: pg_sys::Oid, encoded: &str) -> Option<String> {
    render_term(relid, &decode(encoded)?)
}

#[no_mangle]
pub extern "C" fn pg_finfo_gfs_check_predicate() -> &'static pg_sys::Pg_finfo_record {
    const V1: pg_sys::Pg_finfo_record = pg_sys::Pg_finfo_record { api_version: 1 };
    &V1
}

#[pg_guard]
#[no_mangle]
pub unsafe extern "C-unwind" fn gfs_check_predicate(
    fcinfo: pg_sys::FunctionCallInfo,
) -> pg_sys::Datum {
    let relid: Option<pg_sys::Oid> = pgrx::fcinfo::pg_getarg(fcinfo, 0);
    let encoded: Option<&str> = pgrx::fcinfo::pg_getarg(fcinfo, 1);
    let (Some(relid), Some(encoded)) = (relid, encoded) else {
        pgrx::error!("gfs: check_predicate needs a table and a predicate");
    };
    if render(relid, encoded).is_none() {
        pgrx::error!("gfs: refused a predicate that is not typed terms over this table's columns and catalog operators");
    }
    pg_sys::Datum::from(0)
}
