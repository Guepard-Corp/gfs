set -eu
base=@BASE_URL@
work="$(mktemp -d)"
# A failed import deletes the indices it created, leaving the cluster as it was.
rollback() {
  [ "$1" -ne 0 ] && [ -f "$work/created" ] || return 0
  while IFS= read -r index; do
    curl -sS -f -m 60 -o /dev/null -u "elastic:$ELASTIC_PASSWORD" -X DELETE "$base/$index" ||
      echo "index $index, which this import created, was not deleted" >&2
  done < "$work/created"
}
trap 'rollback $?; rm -rf "$work"' EXIT
es() { curl -sS -f -m 300 -u "elastic:$ELASTIC_PASSWORD" -H 'Content-Type: application/json' "$@"; }
cat > "$work/bulk.awk" <<'GFS_BULK_AWK'
@BULK@
GFS_BULK_AWK
@READ_INPUT@ > "$work/dump.ndjson"
: > "$work/headers"
: > "$work/documents"
: > "$work/created"
awk -v step=split -v headers="$work/headers" -v documents="$work/documents" -f "$work/bulk.awk" "$work/dump.ndjson"
index_of() { printf '%s\n' "$1" | sed 's/^{"gfs_index":"\([^"]*\)".*/\1/'; }
# Every index is checked before any is created: an import never replaces an
# existing index, and it loads nothing rather than skip one.
existing=""
while IFS= read -r header; do
  index="$(index_of "$header")"
  case "$index" in
    ''|[-_+.]*|*[!a-z0-9._+-]*)
      echo "the bulk file names an index this import does not accept: $index" >&2
      exit 1
      ;;
  esac
  status="$(curl -sS -m 30 -o /dev/null -w '%{http_code}' -u "elastic:$ELASTIC_PASSWORD" -I "$base/$index")"
  case "$status" in
    404) ;;
    200) existing="$existing $index" ;;
    *)
      echo "could not check whether index $index exists (HTTP $status); nothing was imported" >&2
      exit 1
      ;;
  esac
done < "$work/headers"
if [ -n "$existing" ]; then
  echo "these indices already exist:$existing; nothing was imported" >&2
  exit 1
fi
while IFS= read -r header; do
  index="$(index_of "$header")"
  printf '%s\n' "$header" | sed 's/^{"gfs_index":"[^"]*",\("mappings":.*\)$/{\1/' > "$work/body"
  es -X PUT "$base/$index" --data-binary @"$work/body" >/dev/null
  printf '%s\n' "$index" >> "$work/created"
done < "$work/headers"
awk -v step=keep -v created_file="$work/created" -f "$work/bulk.awk" "$work/created" "$work/documents" > "$work/kept"
if [ -s "$work/kept" ]; then
  # At most 500 documents and @BULK_BYTES@ bytes per request, whole action and
  # document pairs: one request over http.max_content_length is refused (413).
  LC_ALL=C awk -v dir="$work" -v limit=@BULK_BYTES@ '
    NR % 2 == 1 { pair = $0 "\n"; next }
    {
      pair = pair $0 "\n"
      if (out == "" || lines == 1000 || (size > 0 && size + length(pair) > limit)) {
        if (out != "") close(out)
        out = sprintf("%s/chunk.%06d", dir, ++chunks)
        lines = 0
        size = 0
      }
      printf "%s", pair > out
      lines += 2
      size += length(pair)
    }' "$work/kept"
  for chunk in "$work"/chunk.*; do
    es -X POST "$base/_bulk?refresh=wait_for" --data-binary @"$chunk" > "$work/response"
    if grep -q '"errors":true' "$work/response"; then
      echo "the bulk load reported errors" >&2
      exit 1
    fi
  done
fi
