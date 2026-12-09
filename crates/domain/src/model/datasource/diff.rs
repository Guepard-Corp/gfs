//! Schema diff engine for comparing database schemas between commits.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{Column, DatasourceMetadata, Table, View};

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
    diff_views(old_metadata, new_metadata, &mut mutations);

    // Compare columns
    diff_columns(old_metadata, new_metadata, &mut mutations);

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

/// Compare columns between old and new metadata.
fn diff_columns(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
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
        if !new_columns.contains_key(column_name) {
            let mut metadata = HashMap::new();
            metadata.insert("type".to_string(), old_col.data_type.clone());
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
        if !old_columns.contains_key(column_name) {
            let mut metadata = HashMap::new();
            metadata.insert("type".to_string(), new_col.data_type.clone());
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

            // Check type change
            if old_col.data_type != new_col.data_type {
                let type_change = format!("{}->{}", old_col.data_type, new_col.data_type);
                changes.insert("type".to_string(), type_change.clone());

                // Check if it's a narrowing change
                if is_type_narrowing(&old_col.data_type, &new_col.data_type) {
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

/// Compare views. A schema recorded without a view list (`views: None`) says
/// nothing about views, so they are compared only when both sides list them.
fn diff_views(
    old_metadata: &DatasourceMetadata,
    new_metadata: &DatasourceMetadata,
    mutations: &mut Vec<SchemaMutation>,
) {
    let (Some(old_views), Some(new_views)) = (&old_metadata.views, &new_metadata.views) else {
        return;
    };
    let names = |views: &[View]| -> HashSet<String> {
        views
            .iter()
            .map(|v| format!("{}.{}", v.schema, v.name))
            .collect()
    };
    let (old_names, new_names) = (names(old_views), names(new_views));
    for name in old_names.difference(&new_names) {
        mutations.push(SchemaMutation {
            entity: DiffEntity::View,
            operation: DiffOperation::Drop,
            target: name.clone(),
            metadata: HashMap::new(),
            is_breaking: true, // a reader of the view loses it
        });
    }
    for name in new_names.difference(&old_names) {
        mutations.push(SchemaMutation {
            entity: DiffEntity::View,
            operation: DiffOperation::Add,
            target: name.clone(),
            metadata: HashMap::new(),
            is_breaking: false,
        });
    }
}

/// Check if a type change is narrowing (breaking).
fn is_type_narrowing(old_type: &str, new_type: &str) -> bool {
    // Parse varchar lengths
    if let (Some(old_len), Some(new_len)) = (
        extract_varchar_length(old_type),
        extract_varchar_length(new_type),
    ) {
        return new_len < old_len; // varchar(255) -> varchar(100) is narrowing
    }

    // Common narrowing patterns
    match (old_type, new_type) {
        ("bigint", "int") | ("bigint", "smallint") | ("bigint", "integer") => true,
        ("int", "smallint") | ("integer", "smallint") => true,
        ("double precision", "real") => true,
        ("text", s) if s.starts_with("varchar") => true,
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

    #[test]
    fn test_extract_varchar_length() {
        assert_eq!(extract_varchar_length("varchar(255)"), Some(255));
        assert_eq!(extract_varchar_length("varchar(100)"), Some(100));
        assert_eq!(extract_varchar_length("character varying(50)"), Some(50));
        assert_eq!(extract_varchar_length("text"), None);
        assert_eq!(extract_varchar_length("int"), None);
    }
}
