//! The SQL that captures a DuckDB schema, shared by the embedded `duckdb`
//! provider (run in process) and `duckdb-server` (run inside its container), so
//! the two cannot drift. Each query returns one `VARCHAR`.

/// Engine version of whatever DuckDB runs the query: the linked one in
/// process, the server's own over Quack.
pub(crate) const VERSION_QUERY: &str = "SELECT version()";

/// The attached file's own schemas. `main` is flagged internal by DuckDB but
/// is where user tables live by default, so it is kept; `information_schema`
/// and `pg_catalog` are not.
///
/// Every section is ONE `VARCHAR` holding a JSON array, built with
/// `to_json(list(... ORDER BY ...))` rather than `json_group_array`, which is a
/// macro and cannot take `ORDER BY`. The order is what keeps the schema hash
/// stable when nothing changed. Shared with `duckdb-server`, which runs these
/// same statements inside its container, so the two providers cannot drift.
pub(crate) const SCHEMAS_QUERY: &str = "\
SELECT coalesce(to_json(list(json_object('id', id, 'name', schema_name, 'owner', schema_name) ORDER BY id)), '[]'::JSON)::VARCHAR
FROM (SELECT row_number() OVER (ORDER BY schema_name) AS id, schema_name FROM duckdb_schemas()
      WHERE database_name = current_database() AND (NOT internal OR schema_name = 'main'))";

/// User tables, numbered by (schema, name). DuckDB's own `table_oid` is
/// assigned when the catalog loads, so it shifts whenever an unrelated table
/// is added; a row number over the name does not.
macro_rules! table_ids {
    () => {
        "t AS (SELECT row_number() OVER (ORDER BY schema_name, table_name) AS id, schema_name, table_name,
             comment, coalesce(estimated_size, 0) AS est
      FROM duckdb_tables() WHERE database_name = current_database() AND NOT internal AND NOT temporary)"
    };
}

/// Tables with their primary keys and foreign keys. A composite foreign key is
/// one entry per column pair sharing the constraint's id, so it stays
/// distinguishable from two single-column keys.
///
/// shortcut: DuckDB reports no schema for a referenced table, so the source
/// schema is assumed; revisit if cross-schema foreign keys appear.
pub(crate) const TABLES_QUERY: &str = concat!("WITH ", table_ids!(), ",
pk AS (SELECT schema_name, table_name, unnest(constraint_column_names) AS col,
              generate_subscripts(constraint_column_names, 1) AS pos
       FROM duckdb_constraints() WHERE database_name = current_database() AND constraint_type = 'PRIMARY KEY'),
fk AS (SELECT schema_name, table_name, constraint_index, constraint_name, referenced_table,
              unnest(constraint_column_names) AS src, unnest(referenced_column_names) AS tgt,
              generate_subscripts(constraint_column_names, 1) AS pos
       FROM duckdb_constraints() WHERE database_name = current_database() AND constraint_type = 'FOREIGN KEY')
SELECT coalesce(to_json(list(json_object(
  'id', t.id, 'schema', t.schema_name, 'name', t.table_name, 'rls_enabled', false, 'rls_forced', false,
  'bytes', 0, 'size', '0 bytes', 'live_rows_estimate', t.est, 'dead_rows_estimate', 0, 'comment', t.comment,
  'primary_keys', (SELECT coalesce(to_json(list(json_object('table_id', t.id, 'name', pk.col,
                     'schema', t.schema_name, 'table_name', t.table_name) ORDER BY pk.pos)), '[]'::JSON)
                   FROM pk WHERE pk.schema_name = t.schema_name AND pk.table_name = t.table_name),
  'relationships', (SELECT coalesce(to_json(list(json_object('id', fk.constraint_index,
                     'constraint_name', fk.constraint_name, 'source_schema', t.schema_name,
                     'source_table_name', t.table_name, 'source_column_name', fk.src,
                     'target_table_schema', t.schema_name, 'target_table_name', fk.referenced_table,
                     'target_column_name', fk.tgt) ORDER BY fk.constraint_index, fk.pos)), '[]'::JSON)
                    FROM fk WHERE fk.schema_name = t.schema_name AND fk.table_name = t.table_name)
) ORDER BY t.id)), '[]'::JSON)::VARCHAR FROM t");

/// Columns of user tables (views are not tables, as for SQLite). A column is
/// unique when a single-column PRIMARY KEY or UNIQUE constraint covers it
/// alone; a composite key makes no one column unique.
pub(crate) const COLUMNS_QUERY: &str = concat!(
    "WITH ",
    table_ids!(),
    ",
uq AS (SELECT schema_name, table_name, constraint_column_names[1] AS col FROM duckdb_constraints()
       WHERE database_name = current_database() AND constraint_type IN ('PRIMARY KEY', 'UNIQUE')
         AND len(constraint_column_names) = 1)
SELECT coalesce(to_json(list(json_object(
  'id', c.schema_name || '.' || c.table_name || '.' || c.column_name, 'table_id', t.id,
  'schema', c.schema_name, 'table', c.table_name, 'name', c.column_name,
  'ordinal_position', c.column_index, 'data_type', c.data_type, 'format', c.data_type,
  'is_identity', false, 'identity_generation', NULL, 'is_generated', false,
  'is_nullable', c.is_nullable, 'is_updatable', true,
  'is_unique', EXISTS (SELECT 1 FROM uq WHERE uq.schema_name = c.schema_name
                       AND uq.table_name = c.table_name AND uq.col = c.column_name),
  'check', NULL, 'default_value', c.column_default, 'enums', '[]'::JSON, 'comment', c.comment
) ORDER BY t.id, c.column_index)), '[]'::JSON)::VARCHAR
FROM duckdb_columns() c JOIN t ON t.schema_name = c.schema_name AND t.table_name = c.table_name
WHERE c.database_name = current_database()"
);

/// Schema-only DDL. Sequences first, because a table default can reference one.
pub(crate) const DDL_QUERY: &str = "\
SELECT coalesce(string_agg(sql, chr(10) ORDER BY ord, schema_name, name), '') FROM (
  SELECT 0 AS ord, schema_name, sequence_name AS name, sql FROM duckdb_sequences()
    WHERE database_name = current_database() AND NOT temporary
  UNION ALL SELECT 1, schema_name, table_name, sql FROM duckdb_tables()
    WHERE database_name = current_database() AND NOT internal AND NOT temporary
  UNION ALL SELECT 2, schema_name, view_name, sql FROM duckdb_views()
    WHERE database_name = current_database() AND NOT internal AND NOT temporary
  UNION ALL SELECT 3, schema_name, index_name, sql FROM duckdb_indexes()
    WHERE database_name = current_database() AND sql IS NOT NULL)";

/// The schema queries, keyed as [`DatabaseProvider::schema_extraction_queries`]
/// documents, plus `ddl`.
pub(crate) fn schema_queries() -> std::collections::HashMap<String, String> {
    [
        ("version", VERSION_QUERY),
        ("schemas", SCHEMAS_QUERY),
        ("tables", TABLES_QUERY),
        ("columns", COLUMNS_QUERY),
        ("ddl", DDL_QUERY),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}
