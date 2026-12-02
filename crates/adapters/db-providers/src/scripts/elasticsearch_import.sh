set -eu
base=@BASE_URL@
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
es() { curl -sS -f -m 300 -u "elastic:$ELASTIC_PASSWORD" -H 'Content-Type: application/json' "$@"; }
cat > "$work/bulk.awk" <<'GFS_BULK_AWK'
@BULK@
GFS_BULK_AWK
@READ_INPUT@ > "$work/dump.ndjson"
: > "$work/headers"
: > "$work/documents"
: > "$work/created"
awk -v step=split -v headers="$work/headers" -v documents="$work/documents" -f "$work/bulk.awk" "$work/dump.ndjson"
while IFS= read -r header; do
  index="$(printf '%s\n' "$header" | sed 's/^{"gfs_index":"\([^"]*\)".*/\1/')"
  case "$index" in
    ''|[-_+.]*|*[!a-z0-9._+-]*)
      echo "the bulk file names an index this import does not accept: $index" >&2
      exit 1
      ;;
  esac
  existing="$(curl -sS -m 30 -o /dev/null -w '%{http_code}' -u "elastic:$ELASTIC_PASSWORD" -I "$base/$index")"
  if [ "$existing" != "404" ]; then
    echo "index $index already exists; its documents are not imported" >&2
    continue
  fi
  printf '%s\n' "$header" | sed 's/^{"gfs_index":"[^"]*",\("mappings":.*\)$/{\1/' > "$work/body"
  es -X PUT "$base/$index" --data-binary @"$work/body" >/dev/null
  printf '%s\n' "$index" >> "$work/created"
done < "$work/headers"
awk -v step=keep -v created_file="$work/created" -f "$work/bulk.awk" "$work/created" "$work/documents" > "$work/kept"
if [ -s "$work/kept" ]; then
  split -l 1000 "$work/kept" "$work/chunk."
  for chunk in "$work"/chunk.*; do
    es -X POST "$base/_bulk?refresh=wait_for" --data-binary @"$chunk" > "$work/response"
    if grep -q '"errors":true' "$work/response"; then
      echo "the bulk load reported errors" >&2
      exit 1
    fi
  done
fi
