//! Schema diff engine for comparing database schemas between commits.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{Column, DatasourceMetadata, Index, MaterializedView, Table, View};

/// Types of diff operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum DiffOperation {
    Add,
    Drop,
    Modify,
}

/// Types of schema entities.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum DiffEntity {
    Table,
    Column,
    PrimaryKey,
    ForeignKey,
    Index,
    View,
    Function,
}

/// A single schema mutation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaMutation {
    pub entity: DiffEntity,
    pub operation: DiffOperation,
    pub target: String,
    pub metadata: HashMap<String, String>,
    pub is_breaking: bool,
}

/// Complete schema diff result.
#[derive(Debug, Serialize, Deserialize)]
pub struct SchemaDiff {
    pub from_commit: String,
    pub to_commit: String,
    pub mutations: Vec<SchemaMutation>,
    pub has_breaking_changes: bool,
}

impl SchemaDiff {
    /// Determine exit code based on changes.
    pub fn exit_code(&self) -> i32 {
        if self.mutations.is_empty() {
            0 // No changes
        } else if self.has_breaking_changes {
            2 // Breaking changes
        } else {
            1 // Safe changes only
        }
    }
}

/// Compute the diff between two schema versions.
pub fn compute_schema_diff(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    from_commit: &str,
    to_commit: &str,
) -> SchemaDiff {
    let mut mutations = Vec::new();

    // Compare tables and views
    diff_tables(old_metadata, new_metadata, &mut mutations);
    let reported_views = diff_views(old_metadata, new_metadata, &mut mutations);
    diff_materialized_views(old_metadata, new_metadata, &mut mutations);

    // Compare columns
    diff_columns(old_metadata, new_metadata, &reported_views, &mut mutations);

    // Compare primary keys, foreign keys and indexes
    diff_keys_and_indexes(old_metadata, new_metadata, &mut mutations);

    // Check for breaking changes
    let has_breaking_changes = mutations.iter().any(|m| m.is_breaking);

    SchemaDiff {
        from_commit: from_commit.to_string(),
        to_commit: to_commit.to_string(),
        mutations,
        has_breaking_changes,
    }
}

/// Compare tables between old and new metadata.
fn diff_tables(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    mutations: &mut Vec<SchemaMutation>,
) {
    let old_tables: HashMap<String, &Table> = old_metadata
        .tables
        .iter()
        .map(|t| (format!("{}.{}", t.schema, t.name), t))
        .collect();

    let new_tables: HashMap<String, &Table> = new_metadata
        .tables
        .iter()
        .map(|t| (format!("{}.{}", t.schema, t.name), t))
        .collect();

    // A schema recorded before partitioned tables were listed still carries
    // their columns: a relation either side knows only that way is not new.
    let old_relations = relations(old_metadata);
    let new_relations = relations(new_metadata);

    // Find dropped tables
    for table_name in old_tables.keys() {
        if !new_tables.contains_key(table_name) && !new_relations.contains(table_name) {
            mutations.push(SchemaMutation {
                entity: DiffEntity::Table,
                operation: DiffOperation::Drop,
                target: table_name.clone(),
                metadata: HashMap::new(),
                is_breaking: true, // Dropping a table is always breaking
            });
        }
    }

    // Find added tables
    for (table_name, table) in &new_tables {
        if !old_tables.contains_key(table_name) && !old_relations.contains(table_name) {
            let mut metadata = HashMap::new();
            if let Some(comment) = &table.comment {
                metadata.insert("comment".to_string(), comment.clone());
            }

            mutations.push(SchemaMutation {
                entity: DiffEntity::Table,
                operation: DiffOperation::Add,
                target: table_name.clone(),
                metadata,
                is_breaking: false, // Adding a table is safe
            });
        }
    }
}

/// Compare columns between old and new metadata. The columns of a view added
/// or dropped as a whole are left out: its VIEW line already says so.
fn diff_columns(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    reported_views: &HashSet<String>,
    mutations: &mut Vec<SchemaMutation>,
) {
    // Build column maps using schema.table.column as key
    let old_columns: HashMap<String, &Column> = old_metadata
        .columns
        .iter()
        .map(|c| (format!("{}.{}.{}", c.schema, c.table, c.name), c))
        .collect();

    let new_columns: HashMap<String, &Column> = new_metadata
        .columns
        .iter()
        .map(|c| (format!("{}.{}.{}", c.schema, c.table, c.name), c))
        .collect();

    let existing_relations = relations(old_metadata);

    // Find dropped columns
    for (column_name, old_col) in &old_columns {
        if !new_columns.contains_key(column_name)
            && !reported_views.contains(&relation_key(old_col))
        {
            let mut metadata = HashMap::new();
            metadata.insert("type".to_string(), shown_type(old_col));
            metadata.insert("nullable".to_string(), old_col.is_nullable.to_string());

            mutations.push(SchemaMutation {
                entity: DiffEntity::Column,
                operation: DiffOperation::Drop,
                target: column_name.clone(),
                metadata,
                is_breaking: true, // Dropping a column is breaking
            });
        }
    }

    // Find added columns
    for (column_name, new_col) in &new_columns {
        if !old_columns.contains_key(column_name)
            && !reported_views.contains(&relation_key(new_col))
        {
            let mut metadata = HashMap::new();
            metadata.insert("type".to_string(), shown_type(new_col));
            metadata.insert("nullable".to_string(), new_col.is_nullable.to_string());
            if let Some(default) = &new_col.default_value {
                metadata.insert("default".to_string(), default.to_string());
            }

            // Adding a NOT NULL column without a default is breaking, but only
            // to a relation that already existed: a new table has no rows or
            // writers to break.
            let existed = existing_relations.contains(&relation_key(new_col));
            let is_breaking = existed && !new_col.is_nullable && new_col.default_value.is_none();

            mutations.push(SchemaMutation {
                entity: DiffEntity::Column,
                operation: DiffOperation::Add,
                target: column_name.clone(),
                metadata,
                is_breaking,
            });
        }
    }

    // Find modified columns
    for (column_name, old_col) in &old_columns {
        if let Some(new_col) = new_columns.get(column_name) {
            let mut changes = HashMap::new();
            let mut is_breaking = false;

            // Check type change. Length and precision are compared only when
            // both sides recorded them: a schema recorded without them says
            // nothing about them.
            let (old_type, new_type) = if old_col.full_type.is_some() && new_col.full_type.is_some()
            {
                (shown_type(old_col), shown_type(new_col))
            } else {
                (old_col.data_type.clone(), new_col.data_type.clone())
            };
            if old_type != new_type {
                changes.insert("type".to_string(), format!("{old_type}->{new_type}"));

                // Check if it's a narrowing change
                if is_type_narrowing(&old_type, &new_type) {
                    is_breaking = true;
                }
            }

            // Check nullable change
            if old_col.is_nullable != new_col.is_nullable {
                let nullable_change = format!("{}->{}", old_col.is_nullable, new_col.is_nullable);
                changes.insert("nullable".to_string(), nullable_change);

                // Adding NOT NULL constraint is breaking
                if old_col.is_nullable && !new_col.is_nullable {
                    is_breaking = true;
                }
            }

            // Check default value change
            if old_col.default_value != new_col.default_value {
                let old_default = old_col
                    .default_value
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "NULL".to_string());
                let new_default = new_col
                    .default_value
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "NULL".to_string());
                changes.insert(
                    "default".to_string(),
                    format!("{}->{}", old_default, new_default),
                );
            }

            // If there are changes, add a mutation
            if !changes.is_empty() {
                mutations.push(SchemaMutation {
                    entity: DiffEntity::Column,
                    operation: DiffOperation::Modify,
                    target: column_name.clone(),
                    metadata: changes,
                    is_breaking,
                });
            }
        }
    }
}

fn relation_key(column: &Column) -> String {
    format!("{}.{}", column.schema, column.table)
}

/// Every relation a schema names, as `schema.name`: its tables, its views, and
/// any relation it knows only through its columns.
fn relations(metadata: &DatasourceMetadata) -> HashSet<String> {
    metadata
        .tables
        .iter()
        .map(|t| format!("{}.{}", t.schema, t.name))
        .chain(
            metadata
                .views
                .iter()
                .flatten()
                .map(|v| format!("{}.{}", v.schema, v.name)),
        )
        .chain(metadata.columns.iter().map(relation_key))
        .collect()
}

/// Compare views, and return the views reported as added or dropped. A schema
/// recorded without a view list (`views: None`) says nothing about views, so
/// they are compared only when both sides list them.
///
/// A view on both sides whose columns changed is left to `diff_columns`: one
/// COLUMN line per column, with its own breaking flag, as for a table.
fn diff_views(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    mutations: &mut Vec<SchemaMutation>,
) -> HashSet<String> {
    let mut reported = HashSet::new();
    let (Some(old_views), Some(new_views)) = (&old_metadata.views, &new_metadata.views) else {
        return reported;
    };
    // A table replaced by a view of the same name keeps its column lines.
    let (old_relations, new_relations) = (relations(old_metadata), relations(new_metadata));
    let names = |views: &[View]| -> HashSet<String> {
        views
            .iter()
            .map(|v| format!("{}.{}", v.schema, v.name))
            .collect()
    };
    let (old_names, new_names) = (names(old_views), names(new_views));
    for name in old_names.difference(&new_names) {
        if !new_relations.contains(name) {
            reported.insert(name.clone());
        }
        mutations.push(SchemaMutation {
            entity: DiffEntity::View,
            operation: DiffOperation::Drop,
            target: name.clone(),
            metadata: HashMap::new(),
            is_breaking: true, // a reader of the view loses it
        });
    }
    for name in new_names.difference(&old_names) {
        if !old_relations.contains(name) {
            reported.insert(name.clone());
        }
        mutations.push(SchemaMutation {
            entity: DiffEntity::View,
            operation: DiffOperation::Add,
            target: name.clone(),
            metadata: HashMap::new(),
            is_breaking: false,
        });
    }
    reported
}

/// Compare materialized views, reported as VIEW lines with `materialized=true`.
/// Like views, they are compared only when both sides list them.
fn diff_materialized_views(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    mutations: &mut Vec<SchemaMutation>,
) {
    let (Some(old_views), Some(new_views)) = (
        &old_metadata.materialized_views,
        &new_metadata.materialized_views,
    ) else {
        return;
    };
    let names = |views: &[MaterializedView]| -> HashSet<String> {
        views
            .iter()
            .map(|v| format!("{}.{}", v.schema, v.name))
            .collect()
    };
    let (old_names, new_names) = (names(old_views), names(new_views));
    let mut push = |name: &String, operation: DiffOperation, is_breaking: bool| {
        let mut metadata = HashMap::new();
        metadata.insert("materialized".to_string(), "true".to_string());
        mutations.push(SchemaMutation {
            entity: DiffEntity::View,
            operation,
            target: name.clone(),
            metadata,
            is_breaking,
        });
    };
    for name in old_names.difference(&new_names) {
        push(name, DiffOperation::Drop, true);
    }
    for name in new_names.difference(&old_names) {
        push(name, DiffOperation::Add, false);
    }
}

/// Compare primary keys, foreign keys and indexes of the tables both sides
/// hold, and list those of a table added in the diff. A dropped table's TABLE
/// DROP already says its keys went.
///
/// A schema recorded without an index list (`indexes: None`) was extracted
/// before keys were: its key lists are empty whatever the database held. Keys
/// and indexes are therefore compared only when both sides carry an index list.
///
/// Like adding NOT NULL, adding a key or a unique index restricts what writers
/// may store, so it is breaking; dropping one is breaking too, since readers
/// relied on it. A plain index changes neither and never is.
fn diff_keys_and_indexes(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    mutations: &mut Vec<SchemaMutation>,
) {
    let tables = |metadata: &DatasourceMetadata| -> HashMap<String, Table> {
        metadata
            .tables
            .iter()
            .map(|t| (format!("{}.{}", t.schema, t.name), t.clone()))
            .collect()
    };
    let (old_tables, new_tables) = (tables(old_metadata), tables(new_metadata));
    if let Some(new_indexes) = &new_metadata.indexes {
        list_keys_of_added_tables(
            old_metadata,
            new_metadata,
            new_indexes,
            &new_tables,
            mutations,
        );
    }
    let (Some(old_indexes), Some(new_indexes)) = (&old_metadata.indexes, &new_metadata.indexes)
    else {
        return;
    };
    for (name, old_table) in &old_tables {
        if let Some(new_table) = new_tables.get(name) {
            diff_primary_key(name, old_table, new_table, mutations);
            diff_foreign_keys(name, old_table, new_table, mutations);
        }
    }
    let shared: HashSet<&String> = old_tables
        .keys()
        .filter(|name| new_tables.contains_key(*name))
        .collect();
    let old = keyed_indexes(old_metadata, old_indexes, &shared);
    let new = keyed_indexes(new_metadata, new_indexes, &shared);
    for (name, index) in &old {
        match new.get(name) {
            None => mutations.push(index_mutation(name, DiffOperation::Drop, index, index)),
            Some(now) if now.index_definition != index.index_definition => {
                mutations.push(index_mutation(name, DiffOperation::Modify, index, now))
            }
            Some(_) => {}
        }
    }
    for (name, index) in &new {
        if !old.contains_key(name) {
            mutations.push(index_mutation(name, DiffOperation::Add, index, index));
        }
    }
}

/// The keys and indexes of a table added in the diff, as additions. None is
/// breaking: nothing could depend on a table that did not exist. Only the new
/// side needs an index list, since the table is new whatever the old side
/// recorded.
fn list_keys_of_added_tables(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    new_indexes: &[Index],
    new_tables: &HashMap<String, Table>,
    mutations: &mut Vec<SchemaMutation>,
) {
    let old_relations = relations(old_metadata);
    let added: HashSet<&String> = new_tables
        .keys()
        .filter(|name| !old_relations.contains(*name))
        .collect();
    let first = mutations.len();
    let mut names: Vec<&&String> = added.iter().collect();
    names.sort();
    for name in names {
        let table = &new_tables[*name];
        let mut empty = table.clone();
        empty.primary_keys.clear();
        empty.relationships.clear();
        diff_primary_key(name, &empty, table, mutations);
        diff_foreign_keys(name, &empty, table, mutations);
    }
    let mut indexes: Vec<_> = keyed_indexes(new_metadata, new_indexes, &added)
        .into_iter()
        .collect();
    indexes.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, index) in indexes {
        mutations.push(index_mutation(&name, DiffOperation::Add, index, index));
    }
    for mutation in &mut mutations[first..] {
        mutation.is_breaking = false;
    }
}

fn diff_primary_key(
    table_name: &str,
    old_table: &Table,
    new_table: &Table,
    mutations: &mut Vec<SchemaMutation>,
) {
    let columns = |table: &Table| -> Vec<String> {
        table.primary_keys.iter().map(|k| k.name.clone()).collect()
    };
    let (old, new) = (columns(old_table), columns(new_table));
    if old == new {
        return;
    }
    let operation = match (old.is_empty(), new.is_empty()) {
        (true, _) => DiffOperation::Add,
        (_, true) => DiffOperation::Drop,
        _ => DiffOperation::Modify,
    };
    let mut metadata = HashMap::new();
    metadata.insert(
        "columns".to_string(),
        match operation {
            DiffOperation::Add => new.join(","),
            DiffOperation::Drop => old.join(","),
            DiffOperation::Modify => format!("{}->{}", old.join(","), new.join(",")),
        },
    );
    mutations.push(SchemaMutation {
        entity: DiffEntity::PrimaryKey,
        operation,
        target: table_name.to_string(),
        metadata,
        is_breaking: true,
    });
}

fn diff_foreign_keys(
    table_name: &str,
    old_table: &Table,
    new_table: &Table,
    mutations: &mut Vec<SchemaMutation>,
) {
    // One relationship per column: a composite key is one constraint name. A
    // table also lists the keys that reference it; those belong to the table
    // that holds them.
    let keys = |table: &Table| -> HashMap<String, String> {
        let mut grouped: HashMap<String, (Vec<String>, String, Vec<String>)> = HashMap::new();
        let held = table
            .relationships
            .iter()
            .filter(|r| r.source_schema == table.schema && r.source_table_name == table.name);
        for r in held {
            let entry = grouped.entry(r.constraint_name.clone()).or_insert_with(|| {
                (
                    Vec::new(),
                    format!("{}.{}", r.target_table_schema, r.target_table_name),
                    Vec::new(),
                )
            });
            entry.0.push(r.source_column_name.clone());
            entry.2.push(r.target_column_name.clone());
        }
        grouped
            .into_iter()
            .map(|(name, (from, target, to))| {
                (
                    name,
                    format!("({})->{}({})", from.join(","), target, to.join(",")),
                )
            })
            .collect()
    };
    let (old, new) = (keys(old_table), keys(new_table));
    let mut push = |name: &str, operation: DiffOperation, references: String| {
        let mut metadata = HashMap::new();
        metadata.insert("references".to_string(), references);
        mutations.push(SchemaMutation {
            entity: DiffEntity::ForeignKey,
            operation,
            target: format!("{table_name}.{name}"),
            metadata,
            is_breaking: true,
        });
    };
    for (name, references) in &old {
        match new.get(name) {
            None => push(name, DiffOperation::Drop, references.clone()),
            Some(now) if now != references => {
                push(name, DiffOperation::Modify, format!("{references}->{now}"))
            }
            Some(_) => {}
        }
    }
    for (name, references) in &new {
        if !old.contains_key(name) {
            push(name, DiffOperation::Add, references.clone());
        }
    }
}

/// The indexes of the tables both sides hold, keyed `schema.table.index`.
/// Primary-key indexes are left out: the primary key reports those.
fn keyed_indexes<'a>(
    metadata: &DatasourceMetadata,
    indexes: &'a [Index],
    shared: &HashSet<&String>,
) -> HashMap<String, &'a Index> {
    let table_of: HashMap<i64, String> = metadata
        .tables
        .iter()
        .map(|t| (t.id, format!("{}.{}", t.schema, t.name)))
        .collect();
    indexes
        .iter()
        .filter(|index| !index.is_primary)
        .filter_map(|index| {
            let table = table_of.get(&index.table_id)?;
            let name = index.name.as_ref()?;
            shared
                .contains(table)
                .then(|| (format!("{table}.{name}"), index))
        })
        .collect()
}

fn index_mutation(
    target: &str,
    operation: DiffOperation,
    old: &Index,
    new: &Index,
) -> SchemaMutation {
    let mut metadata = HashMap::new();
    if old.is_unique || new.is_unique {
        metadata.insert(
            "unique".to_string(),
            if old.is_unique == new.is_unique {
                "true".to_string()
            } else {
                format!("{}->{}", old.is_unique, new.is_unique)
            },
        );
    }
    SchemaMutation {
        entity: DiffEntity::Index,
        operation,
        target: target.to_string(),
        metadata,
        is_breaking: old.is_unique || new.is_unique,
    }
}

/// A column's type with its length or precision, in the provider's short type
/// name: `varchar(100)`, `numeric(6,1)`. The modifier comes from `full_type`;
/// without one this is `data_type`. It never holds a space, so the agentic
/// line format stays one `key=value` per field.
fn shown_type(column: &Column) -> String {
    let modifier = column.full_type.as_deref().and_then(|full| {
        let open = full.find('(')?;
        let close = open + full[open..].find(')')?;
        Some(&full[open..=close])
    });
    match modifier {
        Some(modifier) if !column.data_type.contains('(') => {
            format!("{}{}", column.data_type, modifier)
        }
        _ => column.data_type.clone(),
    }
}

/// Precision and scale of `numeric(p,s)` / `numeric(p)`; `None` for anything
/// else, an unconstrained `numeric` included.
fn numeric_precision(type_str: &str) -> Option<(u32, u32)> {
    let inner = type_str
        .strip_prefix("numeric(")
        .or_else(|| type_str.strip_prefix("decimal("))?
        .strip_suffix(')')?;
    let mut parts = inner.split(',').map(|p| p.trim().parse::<u32>());
    let precision = parts.next()?.ok()?;
    let scale = parts.next().unwrap_or(Ok(0)).ok()?;
    Some((precision, scale))
}

fn is_varchar(type_str: &str) -> bool {
    type_str.starts_with("varchar") || type_str.starts_with("character varying")
}

/// Check if a type change is narrowing (breaking).
fn is_type_narrowing(old_type: &str, new_type: &str) -> bool {
    // Parse varchar lengths
    match (
        extract_varchar_length(old_type),
        extract_varchar_length(new_type),
    ) {
        (Some(old_len), Some(new_len)) => return new_len < old_len, // varchar(255) -> varchar(100)
        (None, Some(_)) if is_varchar(old_type) => return true,     // unbounded -> bounded
        _ => {}
    }

    // numeric(10,2) -> numeric(6,1) loses integer digits or scale; an
    // unconstrained numeric -> numeric(p,s) can no longer hold every value.
    match (numeric_precision(old_type), numeric_precision(new_type)) {
        (Some((old_p, old_s)), Some((new_p, new_s))) => {
            return new_s < old_s || new_p.saturating_sub(new_s) < old_p.saturating_sub(old_s);
        }
        (None, Some(_)) if old_type == "numeric" => return true,
        _ => {}
    }
    if numeric_precision(old_type).is_some()
        && matches!(
            new_type,
            "int2" | "int4" | "int8" | "smallint" | "integer" | "bigint"
        )
    {
        return true;
    }

    // Common narrowing patterns
    match (old_type, new_type) {
        ("bigint", "int") | ("bigint", "smallint") | ("bigint", "integer") => true,
        ("int", "smallint") | ("integer", "smallint") => true,
        ("double precision", "real") => true,
        ("text", s) if is_varchar(s) => true,
        ("numeric", "int") | ("numeric", "integer") | ("numeric", "bigint") => true,
        // PostgreSQL records `udt_name`, so these are the names it actually stores.
        ("int8", "int4") | ("int8", "int2") | ("int4", "int2") => true,
        ("float8", "float4") => true,
        ("numeric", "int2") | ("numeric", "int4") | ("numeric", "int8") => true,
        _ => false,
    }
}

/// Extract varchar length from type string like "varchar(255)".
fn extract_varchar_length(type_str: &str) -> Option<usize> {
    if !type_str.starts_with("varchar") && !type_str.starts_with("character varying") {
        return None;
    }

    let start = type_str.find('(')?;
    let end = type_str.find(')')?;
    let len_str = &type_str[start + 1..end];
    len_str.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_diff_exit_code_no_changes() {
        let diff = SchemaDiff {
            from_commit: "abc123".to_string(),
            to_commit: "def456".to_string(),
            mutations: vec![],
            has_breaking_changes: false,
        };
        assert_eq!(diff.exit_code(), 0);
    }

    #[test]
    fn test_diff_exit_code_safe_changes() {
        let diff = SchemaDiff {
            from_commit: "abc123".to_string(),
            to_commit: "def456".to_string(),
            mutations: vec![SchemaMutation {
                entity: DiffEntity::Column,
                operation: DiffOperation::Add,
                target: "users.email".to_string(),
                metadata: HashMap::new(),
                is_breaking: false,
            }],
            has_breaking_changes: false,
        };
        assert_eq!(diff.exit_code(), 1);
    }

    #[test]
    fn test_diff_exit_code_breaking_changes() {
        let diff = SchemaDiff {
            from_commit: "abc123".to_string(),
            to_commit: "def456".to_string(),
            mutations: vec![SchemaMutation {
                entity: DiffEntity::Table,
                operation: DiffOperation::Drop,
                target: "orders".to_string(),
                metadata: HashMap::new(),
                is_breaking: true,
            }],
            has_breaking_changes: true,
        };
        assert_eq!(diff.exit_code(), 2);
    }

    #[test]
    fn test_table_dropped_is_breaking() {
        let mutation = SchemaMutation {
            entity: DiffEntity::Table,
            operation: DiffOperation::Drop,
            target: "orders".to_string(),
            metadata: HashMap::new(),
            is_breaking: true,
        };
        assert!(mutation.is_breaking);
    }

    #[test]
    fn test_column_added_nullable_is_safe() {
        let mut metadata = HashMap::new();
        metadata.insert("nullable".to_string(), "true".to_string());

        let mutation = SchemaMutation {
            entity: DiffEntity::Column,
            operation: DiffOperation::Add,
            target: "users.verified_at".to_string(),
            metadata,
            is_breaking: false,
        };
        assert!(!mutation.is_breaking);
    }

    #[test]
    fn test_type_narrowing_varchar() {
        assert!(is_type_narrowing("varchar(255)", "varchar(100)"));
        assert!(!is_type_narrowing("varchar(100)", "varchar(255)"));
    }

    #[test]
    fn test_type_narrowing_integers() {
        assert!(is_type_narrowing("bigint", "int"));
        assert!(is_type_narrowing("int", "smallint"));
        assert!(!is_type_narrowing("int", "bigint"));
    }

    fn column(table: &str, name: &str, data_type: &str, nullable: bool) -> Column {
        serde_json::from_value(serde_json::json!({
            "id": format!("public.{table}.{name}"), "table_id": 1, "schema": "public",
            "table": table, "name": name, "ordinal_position": 1, "data_type": data_type,
            "format": data_type, "is_identity": false, "identity_generation": null,
            "is_generated": false, "is_nullable": nullable, "is_updatable": true,
            "is_unique": false, "check": null, "default_value": null, "enums": [],
            "comment": null
        }))
        .expect("column fixture")
    }

    fn metadata(columns: Vec<Column>) -> DatasourceMetadata {
        let mut m: DatasourceMetadata = serde_json::from_value(serde_json::json!({
            "version": "17", "driver": "postgres", "schemas": [], "tables": [], "columns": []
        }))
        .expect("metadata fixture");
        m.columns = columns;
        m
    }

    #[test]
    fn a_not_null_column_of_a_new_table_is_not_breaking() {
        let old = metadata(vec![]);
        let new = metadata(vec![column("audit", "id", "int8", false)]);
        let diff = compute_schema_diff(&old, &new, "a", "b");
        assert_eq!(diff.mutations.len(), 1);
        assert!(!diff.has_breaking_changes, "{:?}", diff.mutations);
    }

    #[test]
    fn a_not_null_column_added_to_an_existing_table_stays_breaking() {
        let old = metadata(vec![column("users", "id", "int4", false)]);
        let new = metadata(vec![
            column("users", "id", "int4", false),
            column("users", "code", "text", false),
        ]);
        assert!(compute_schema_diff(&old, &new, "a", "b").has_breaking_changes);
    }

    #[test]
    fn narrowing_a_postgres_integer_is_breaking() {
        let old = metadata(vec![column("users", "age", "int8", true)]);
        let new = metadata(vec![column("users", "age", "int4", true)]);
        assert!(compute_schema_diff(&old, &new, "a", "b").has_breaking_changes);
        assert!(!compute_schema_diff(&new, &old, "a", "b").has_breaking_changes);
    }

    fn table(name: &str) -> Table {
        serde_json::from_value(serde_json::json!({
            "id": 1, "schema": "public", "name": name, "rls_enabled": false,
            "rls_forced": false, "bytes": 0, "size": "0 bytes", "live_rows_estimate": 0,
            "dead_rows_estimate": 0, "comment": null, "primary_keys": [], "relationships": []
        }))
        .expect("table fixture")
    }

    fn view(name: &str) -> View {
        serde_json::from_value(serde_json::json!({
            "id": 2, "schema": "public", "name": name, "is_updatable": false, "comment": null
        }))
        .expect("view fixture")
    }

    #[test]
    fn a_new_view_is_reported_as_a_view_and_dropping_one_is_breaking() {
        let mut old = metadata(vec![]);
        old.views = Some(vec![]);
        let mut new = metadata(vec![column("v_users", "id", "int4", true)]);
        new.views = Some(vec![view("v_users")]);
        let added = compute_schema_diff(&old, &new, "a", "b");
        assert!(
            added.mutations.iter().any(|m| m.entity == DiffEntity::View
                && m.operation == DiffOperation::Add
                && m.target == "public.v_users"),
            "{:?}",
            added.mutations
        );
        assert!(!added.has_breaking_changes);
        let dropped = compute_schema_diff(&new, &old, "b", "a");
        assert!(dropped.has_breaking_changes, "{:?}", dropped.mutations);
    }

    #[test]
    fn a_view_added_or_dropped_is_one_line_without_its_columns() {
        let mut old = metadata(vec![]);
        old.views = Some(vec![]);
        let mut new = metadata(vec![
            column("v_users", "id", "int4", true),
            column("v_users", "email", "text", true),
        ]);
        new.views = Some(vec![view("v_users")]);
        let m = only(&compute_schema_diff(&old, &new, "a", "b")).clone();
        assert_eq!(
            (m.entity, m.operation),
            (DiffEntity::View, DiffOperation::Add)
        );
        let dropped = compute_schema_diff(&new, &old, "b", "a");
        let m = only(&dropped);
        assert_eq!(
            (&m.entity, &m.operation),
            (&DiffEntity::View, &DiffOperation::Drop)
        );
        assert!(m.is_breaking);

        // Without a view list on one side, the view's columns are all there is.
        let mut unlisted = old.clone();
        unlisted.views = None;
        let columns_only = compute_schema_diff(&new, &unlisted, "b", "a");
        assert_eq!(
            columns_only.mutations.len(),
            2,
            "{:?}",
            columns_only.mutations
        );
        assert!(
            columns_only
                .mutations
                .iter()
                .all(|m| m.entity == DiffEntity::Column)
        );
    }

    fn materialized(name: &str) -> MaterializedView {
        serde_json::from_value(serde_json::json!({
            "id": 3, "schema": "public", "name": name, "is_populated": true, "comment": null
        }))
        .expect("materialized view fixture")
    }

    #[test]
    fn a_materialized_view_is_a_view_line_marked_materialized() {
        let mut old = metadata(vec![]);
        old.materialized_views = Some(vec![]);
        let mut new = metadata(vec![]);
        new.materialized_views = Some(vec![materialized("order_totals")]);
        let added = compute_schema_diff(&old, &new, "a", "b");
        let m = only(&added);
        assert_eq!(
            (&m.entity, &m.operation, m.target.as_str()),
            (
                &DiffEntity::View,
                &DiffOperation::Add,
                "public.order_totals"
            )
        );
        assert_eq!(
            m.metadata.get("materialized").map(String::as_str),
            Some("true")
        );
        assert!(!added.has_breaking_changes);
        assert!(compute_schema_diff(&new, &old, "b", "a").has_breaking_changes);

        // A schema recorded without the list says nothing about them.
        let mut unlisted = old.clone();
        unlisted.materialized_views = None;
        assert!(
            compute_schema_diff(&unlisted, &new, "a", "b")
                .mutations
                .is_empty()
        );
        assert!(
            compute_schema_diff(&new, &unlisted, "b", "a")
                .mutations
                .is_empty()
        );
    }

    #[test]
    fn a_column_change_of_a_view_on_both_sides_is_a_column_line() {
        let mut old = metadata(vec![column("v_users", "id", "int4", true)]);
        old.views = Some(vec![view("v_users")]);
        let mut new = metadata(vec![
            column("v_users", "id", "int4", true),
            column("v_users", "email", "text", true),
        ]);
        new.views = Some(vec![view("v_users")]);
        let m = only(&compute_schema_diff(&old, &new, "a", "b")).clone();
        assert_eq!(
            (m.entity, m.operation, m.target.as_str()),
            (
                DiffEntity::Column,
                DiffOperation::Add,
                "public.v_users.email"
            )
        );
        let back = compute_schema_diff(&new, &old, "b", "a");
        assert!(only(&back).is_breaking);
    }

    #[test]
    fn a_schema_recorded_without_views_or_partitioned_tables_diffs_clean_against_one_with_them() {
        // Recorded before views and partitioned tables were listed: only columns.
        let old = metadata(vec![
            column("events", "id", "int8", false),
            column("v_users", "id", "int4", true),
        ]);
        let mut new = old.clone();
        new.tables = vec![table("events")];
        new.views = Some(vec![view("v_users")]);
        let diff = compute_schema_diff(&old, &new, "a", "b");
        assert!(diff.mutations.is_empty(), "{:?}", diff.mutations);
        let back = compute_schema_diff(&new, &old, "b", "a");
        assert!(back.mutations.is_empty(), "{:?}", back.mutations);
    }

    fn keyed_table(name: &str, id: i64, pk: &[&str], fks: &[(&str, &str, &str, &str)]) -> Table {
        let mut t = table(name);
        t.id = id;
        t.primary_keys = pk
            .iter()
            .map(|c| {
                serde_json::from_value(serde_json::json!({
                    "table_id": id, "name": c, "schema": "public", "table_name": name
                }))
                .expect("pk fixture")
            })
            .collect();
        t.relationships = fks
            .iter()
            .map(|(constraint, column, target, target_column)| {
                serde_json::from_value(serde_json::json!({
                    "id": 1, "constraint_name": constraint, "source_schema": "public",
                    "source_table_name": name, "source_column_name": column,
                    "target_table_schema": "public", "target_table_name": target,
                    "target_column_name": target_column
                }))
                .expect("fk fixture")
            })
            .collect();
        t
    }

    fn index(table_id: i64, name: &str, unique: bool, primary: bool, definition: &str) -> Index {
        serde_json::from_value(serde_json::json!({
            "id": 100, "table_id": table_id, "schema": "public", "name": name,
            "is_unique": unique, "is_primary": primary, "index_definition": definition,
            "access_method": "btree", "comment": null
        }))
        .expect("index fixture")
    }

    /// users(id pk, email unique) and orders(id pk, user_id fk -> users, index on user_id).
    fn keyed_schema() -> DatasourceMetadata {
        let mut m = metadata(vec![]);
        m.tables = vec![
            keyed_table("users", 1, &["id"], &[]),
            keyed_table(
                "orders",
                2,
                &["id"],
                &[("orders_user_id_fkey", "user_id", "users", "id")],
            ),
        ];
        m.indexes = Some(vec![
            index(
                1,
                "users_pkey",
                true,
                true,
                "CREATE UNIQUE INDEX users_pkey ON public.users USING btree (id)",
            ),
            index(
                1,
                "users_email_key",
                true,
                false,
                "CREATE UNIQUE INDEX users_email_key ON public.users USING btree (email)",
            ),
            index(
                2,
                "orders_pkey",
                true,
                true,
                "CREATE UNIQUE INDEX orders_pkey ON public.orders USING btree (id)",
            ),
            index(
                2,
                "orders_user_idx",
                false,
                false,
                "CREATE INDEX orders_user_idx ON public.orders USING btree (user_id)",
            ),
        ]);
        m
    }

    fn only(diff: &SchemaDiff) -> &SchemaMutation {
        assert_eq!(diff.mutations.len(), 1, "{:?}", diff.mutations);
        &diff.mutations[0]
    }

    #[test]
    fn dropping_a_foreign_key_a_unique_constraint_or_a_primary_key_is_breaking() {
        let before = keyed_schema();

        let mut no_fk = before.clone();
        no_fk.tables[1].relationships.clear();
        let m = only(&compute_schema_diff(&before, &no_fk, "a", "b")).clone();
        assert_eq!(
            (m.entity, m.operation, m.target.as_str()),
            (
                DiffEntity::ForeignKey,
                DiffOperation::Drop,
                "public.orders.orders_user_id_fkey"
            )
        );
        assert!(m.is_breaking);

        let mut no_unique = before.clone();
        no_unique
            .indexes
            .as_mut()
            .unwrap()
            .retain(|i| i.name.as_deref() != Some("users_email_key"));
        let m = only(&compute_schema_diff(&before, &no_unique, "a", "b")).clone();
        assert_eq!(
            (m.entity, m.operation, m.target.as_str()),
            (
                DiffEntity::Index,
                DiffOperation::Drop,
                "public.users.users_email_key"
            )
        );
        assert!(m.is_breaking);

        let mut no_pk = before.clone();
        no_pk.tables[1].primary_keys.clear();
        no_pk
            .indexes
            .as_mut()
            .unwrap()
            .retain(|i| i.name.as_deref() != Some("orders_pkey"));
        let m = only(&compute_schema_diff(&before, &no_pk, "a", "b")).clone();
        assert_eq!(
            (m.entity, m.operation, m.target.as_str()),
            (DiffEntity::PrimaryKey, DiffOperation::Drop, "public.orders")
        );
        assert!(m.is_breaking);
    }

    #[test]
    fn a_key_is_reported_once_by_the_table_that_holds_it() {
        // Recorded as a schema browser reads them: users also lists the key
        // of orders that references it.
        let mut both_ways = keyed_schema();
        let incoming = both_ways.tables[1].relationships[0].clone();
        both_ways.tables[0].relationships.push(incoming);

        let mut no_fk = both_ways.clone();
        for t in &mut no_fk.tables {
            t.relationships.clear();
        }
        let m = only(&compute_schema_diff(&both_ways, &no_fk, "a", "b")).clone();
        assert_eq!(m.target, "public.orders.orders_user_id_fkey");

        // Recorded with outgoing keys only, the same database diffs clean.
        let outgoing_only = keyed_schema();
        assert!(
            compute_schema_diff(&outgoing_only, &both_ways, "a", "b")
                .mutations
                .is_empty()
        );
        assert!(
            compute_schema_diff(&both_ways, &outgoing_only, "b", "a")
                .mutations
                .is_empty()
        );
    }

    #[test]
    fn a_plain_index_added_or_dropped_is_reported_and_never_breaking() {
        let with = keyed_schema();
        let mut without = with.clone();
        without
            .indexes
            .as_mut()
            .unwrap()
            .retain(|i| i.name.as_deref() != Some("orders_user_idx"));
        let dropped = compute_schema_diff(&with, &without, "a", "b");
        let m = only(&dropped);
        assert_eq!(
            (&m.entity, &m.operation),
            (&DiffEntity::Index, &DiffOperation::Drop)
        );
        assert!(!dropped.has_breaking_changes);
        let added = compute_schema_diff(&without, &with, "b", "a");
        assert_eq!(only(&added).operation, DiffOperation::Add);
        assert!(!added.has_breaking_changes);
    }

    #[test]
    fn the_keys_and_indexes_of_a_new_table_are_listed_and_never_breaking() {
        let mut before = keyed_schema();
        before.tables.retain(|t| t.name == "users");
        before.indexes.as_mut().unwrap().retain(|i| i.table_id == 1);
        let after = keyed_schema();
        let diff = compute_schema_diff(&before, &after, "a", "b");
        let mut lines: Vec<(DiffEntity, String)> = diff
            .mutations
            .iter()
            .map(|m| (m.entity.clone(), m.target.clone()))
            .collect();
        lines.sort();
        assert_eq!(
            lines,
            vec![
                (DiffEntity::Table, "public.orders".to_string()),
                (DiffEntity::PrimaryKey, "public.orders".to_string()),
                (
                    DiffEntity::ForeignKey,
                    "public.orders.orders_user_id_fkey".to_string()
                ),
                (
                    DiffEntity::Index,
                    "public.orders.orders_user_idx".to_string()
                ),
            ]
        );
        assert!(!diff.has_breaking_changes, "{:?}", diff.mutations);

        // A unique index of a new table is listed, and still not breaking.
        let mut unique = after.clone();
        for i in unique.indexes.as_mut().unwrap() {
            if i.name.as_deref() == Some("orders_user_idx") {
                i.is_unique = true;
            }
        }
        let diff = compute_schema_diff(&before, &unique, "a", "b");
        assert!(diff.mutations.iter().any(|m| m.entity == DiffEntity::Index
            && m.metadata.get("unique").map(String::as_str) == Some("true")));
        assert!(!diff.has_breaking_changes, "{:?}", diff.mutations);

        // Dropping the table stays TABLE DROP alone, breaking.
        let dropped = compute_schema_diff(&after, &before, "b", "a");
        let m = only(&dropped);
        assert_eq!(
            (&m.entity, &m.operation),
            (&DiffEntity::Table, &DiffOperation::Drop)
        );
        assert!(m.is_breaking);

        // A new side recorded without an index list lists no keys.
        let mut unlisted = after.clone();
        unlisted.indexes = None;
        let diff = compute_schema_diff(&before, &unlisted, "a", "b");
        assert_eq!(only(&diff).entity, DiffEntity::Table);
    }

    #[test]
    fn a_schema_recorded_without_keys_diffs_clean_against_one_with_them() {
        // Recorded before keys were extracted: empty key lists, no index list.
        let new = keyed_schema();
        let mut old = new.clone();
        for t in &mut old.tables {
            t.primary_keys.clear();
            t.relationships.clear();
        }
        old.indexes = None;
        assert!(
            compute_schema_diff(&old, &new, "a", "b")
                .mutations
                .is_empty()
        );
        assert!(
            compute_schema_diff(&new, &old, "b", "a")
                .mutations
                .is_empty()
        );
    }

    fn typed(table: &str, name: &str, data_type: &str, full_type: Option<&str>) -> Column {
        let mut c = column(table, name, data_type, true);
        c.full_type = full_type.map(str::to_string);
        c
    }

    #[test]
    fn a_length_or_precision_change_is_reported_and_narrowing_one_is_breaking() {
        let old = metadata(vec![
            typed("users", "email", "varchar", Some("character varying(255)")),
            typed("orders", "total", "numeric", Some("numeric(10,2)")),
        ]);
        let new = metadata(vec![
            typed("users", "email", "varchar", Some("character varying(100)")),
            typed("orders", "total", "numeric", Some("numeric(6,1)")),
        ]);
        let narrowed = compute_schema_diff(&old, &new, "a", "b");
        assert_eq!(narrowed.mutations.len(), 2, "{:?}", narrowed.mutations);
        assert!(
            narrowed.mutations.iter().all(|m| m.is_breaking),
            "{:?}",
            narrowed.mutations
        );
        let email = narrowed
            .mutations
            .iter()
            .find(|m| m.target == "public.users.email")
            .expect("email change");
        assert_eq!(email.metadata["type"], "varchar(255)->varchar(100)");

        let widened = compute_schema_diff(&new, &old, "b", "a");
        assert_eq!(widened.mutations.len(), 2, "{:?}", widened.mutations);
        assert!(!widened.has_breaking_changes, "{:?}", widened.mutations);
    }

    #[test]
    fn a_column_recorded_without_its_full_type_shows_no_type_change() {
        let old = metadata(vec![typed("users", "email", "varchar", None)]);
        let new = metadata(vec![typed(
            "users",
            "email",
            "varchar",
            Some("character varying(100)"),
        )]);
        assert!(
            compute_schema_diff(&old, &new, "a", "b")
                .mutations
                .is_empty()
        );
        assert!(
            compute_schema_diff(&new, &old, "b", "a")
                .mutations
                .is_empty()
        );
    }

    #[test]
    fn numeric_narrowing() {
        assert!(is_type_narrowing("numeric(10,2)", "numeric(6,1)"));
        assert!(is_type_narrowing("numeric(10,2)", "numeric(10,1)"));
        assert!(!is_type_narrowing("numeric(6,1)", "numeric(10,2)"));
        assert!(is_type_narrowing("numeric", "numeric(10,2)"));
        assert!(!is_type_narrowing("numeric(10,2)", "numeric"));
        assert!(is_type_narrowing("numeric(10,2)", "int4"));
        assert!(is_type_narrowing("varchar", "varchar(10)"));
        assert!(!is_type_narrowing("varchar(10)", "varchar"));
    }

    #[test]
    fn test_extract_varchar_length() {
        assert_eq!(extract_varchar_length("varchar(255)"), Some(255));
        assert_eq!(extract_varchar_length("varchar(100)"), Some(100));
        assert_eq!(extract_varchar_length("character varying(50)"), Some(50));
        assert_eq!(extract_varchar_length("text"), None);
        assert_eq!(extract_varchar_length("int"), None);
    }
}
