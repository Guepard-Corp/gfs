set -eu
base=@BASE_URL@
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
es() { curl -sS -f -m 300 -u "elastic:$ELASTIC_PASSWORD" -H 'Content-Type: application/json' "$@"; }
@READ_INPUT@ > "$work/dump.ndjson"
grep '^{"gfs_index":' "$work/dump.ndjson" > "$work/headers" || true
grep -v '^{"gfs_index":' "$work/dump.ndjson" > "$work/documents" || true
while IFS= read -r header; do
  index="$(printf '%s\n' "$header" | sed 's/^{"gfs_index":"\([^"]*\)".*/\1/')"
  case "$index" in
    ''|[-_+.]*|*[!a-z0-9._+-]*)
      echo "the bulk file names an index this import does not accept: $index" >&2
      exit 1
      ;;
  esac
  existing="$(curl -sS -m 30 -o /dev/null -w '%{http_code}' -u "elastic:$ELASTIC_PASSWORD" -I "$base/$index")"
  [ "$existing" = "404" ] || continue
  printf '%s\n' "$header" | sed 's/^{"gfs_index":"[^"]*",\("mappings":.*\)$/{\1/' > "$work/body"
  es -X PUT "$base/$index" --data-binary @"$work/body" >/dev/null
done < "$work/headers"
if [ -s "$work/documents" ]; then
  split -l 1000 "$work/documents" "$work/chunk."
  for chunk in "$work"/chunk.*; do
    es -X POST "$base/_bulk?refresh=wait_for" --data-binary @"$chunk" > "$work/response"
    if grep -q '"errors":true' "$work/response"; then
      echo "the bulk load reported errors" >&2
      exit 1
    fi
  done
fi
