set -eu
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
es() { curl -sS -f -m 60 -u "elastic:$ELASTIC_PASSWORD" "http://127.0.0.1:9200$1"; }
cat > "$work/common.awk" <<'GFS_COMMON_AWK'
@COMMON@
GFS_COMMON_AWK
cat > "$work/tables.awk" <<'GFS_TABLES_AWK'
@TABLES@
GFS_TABLES_AWK
cat > "$work/columns.awk" <<'GFS_COLUMNS_AWK'
@COLUMNS@
GFS_COLUMNS_AWK
cat > "$work/fields.awk" <<'GFS_FIELDS_AWK'
@FIELDS@
GFS_FIELDS_AWK
es '/_mapping?expand_wildcards=open' > "$work/mapping.json"
es '/_cat/indices?h=index,docs.count,store.size&bytes=b&expand_wildcards=open' > "$work/indices.txt"
echo "GFS_SCHEMA_VERSION"
es '/?filter_path=version.number' | sed -n 's/.*"number" *: *"\([^"]*\)".*/\1/p'
echo "GFS_SCHEMA_SCHEMAS"
echo '[{"id":1,"name":"default","owner":"elastic"}]'
echo "GFS_SCHEMA_TABLES"
awk -f "$work/common.awk" -f "$work/tables.awk" "$work/indices.txt"
echo "GFS_SCHEMA_COLUMNS"
awk -f "$work/fields.awk" "$work/mapping.json" > "$work/fields.tsv"
awk -f "$work/common.awk" -f "$work/columns.awk" "$work/fields.tsv"
