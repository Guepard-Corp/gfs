set -eu
base=@BASE_URL@
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cat > "$work/hits.awk" <<'GFS_HITS_AWK'
@HITS@
GFS_HITS_AWK
es() { curl -sS -f -m 120 -u "elastic:$ELASTIC_PASSWORD" -H 'Content-Type: application/json' "$@"; }
page_filter='filter_path=_scroll_id,hits.hits._id,hits.hits._source'
es "$base/_cat/indices?h=index&expand_wildcards=open&s=index" > "$work/all_indices"
grep -v '^\.' "$work/all_indices" > "$work/indices" || true
: > "$work/dump.ndjson"
while IFS= read -r index; do
  [ -n "$index" ] || continue
  es "$base/$index/_mapping" | sed 's/^{"[^"]*":{"mappings":\(.*\)}}$/\1/' > "$work/mapping"
  printf '{"gfs_index":"%s","mappings":%s}\n' "$index" "$(cat "$work/mapping")" >> "$work/dump.ndjson"
  es -X POST "$base/$index/_search?scroll=2m&$page_filter" -d '{"size":500,"sort":["_doc"]}' > "$work/page"
  scroll_id=""
  while :; do
    # A page is one JSON line: mawk reads a long line in quadratic time (149 s
    # for 166 MB) and sed needs over 1 GiB for it. Both read it folded into
    # 8 MiB lines, which the hit splitter joins back, so the output is the same.
    scroll_id="$(fold -b -w 8388608 "$work/page" | sed -n '1{s/^{"_scroll_id":"\([^"]*\)".*/\1/p;q;}')"
    fold -b -w 8388608 "$work/page" | awk -v index_name="$index" -f "$work/hits.awk" > "$work/lines"
    [ -s "$work/lines" ] || break
    cat "$work/lines" >> "$work/dump.ndjson"
    [ -n "$scroll_id" ] || break
    es -X POST "$base/_search/scroll?$page_filter" -d "{\"scroll\":\"2m\",\"scroll_id\":\"$scroll_id\"}" > "$work/page"
  done
  if [ -n "$scroll_id" ]; then
    es -X DELETE "$base/_search/scroll" -d "{\"scroll_id\":\"$scroll_id\"}" >/dev/null || true
  fi
done < "$work/indices"
gzip -c "$work/dump.ndjson" > @OUTPUT@
