#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
ONLY="${1:-}"
RUN="gfs-subplantest-$$"
LOG="$(mktemp)"
NET="$RUN-net"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f -v "$RUN-src" "$RUN-clone" >/dev/null 2>&1; docker network rm "$NET" >/dev/null 2>&1; rm -f "$LOG"; }
trap cleanup EXIT

src(){ docker exec -i "$RUN-src" psql -X -q -At -v ON_ERROR_STOP=1 -U reader -d app "$@"; }
super(){ docker exec -i "$RUN-clone" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
first_read_matches(){
  local name="$1" query="$2" expected got
  [[ -n "$ONLY" && "$ONLY" != "$name" ]] && return
  expected="$(src -c "$query" 2>&1)"
  got="$(super -c "$query" 2>&1)"
  if [[ "$got" == "$expected" ]]; then ok "$name: first read returns the source's result ($expected)"
  else bad "$name: first read returned '$got', the source returns '$expected'"; fi
}

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

tables="t_scalar t_exists t_in t_not_in t_cte t_outer t_inner t_small"
for t in $tables; do
  rows=50000; [[ "$t" == t_small ]] && rows=200
  src -c "CREATE TABLE $t(id bigint PRIMARY KEY, v int NOT NULL);
          INSERT INTO $t SELECT g, g % 1000 FROM generate_series(1, $rows) g;" >/dev/null
done
src -c "ANALYZE" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

echo "== a clone table read only inside a subplan, first read on a fresh clone"
first_read_matches scalar "SELECT (SELECT count(*) FROM t_scalar)"
first_read_matches exists "SELECT 1 WHERE EXISTS (SELECT 1 FROM t_exists)"
first_read_matches in "SELECT 1 WHERE 4242 IN (SELECT id FROM t_in)"
first_read_matches not_in "SELECT count(*) FROM generate_series(1, 10) g WHERE g NOT IN (SELECT id FROM t_not_in)"
first_read_matches cte "WITH c AS MATERIALIZED (SELECT * FROM t_cte) SELECT count(*) FROM c"

echo "== a clone table read both at the top level and inside a subplan"
first_read_matches mixed "SELECT count(*) FROM t_outer WHERE v < (SELECT max(v) FROM t_inner)"

echo "== a small clone table read inside a subplan"
first_read_matches small "SELECT (SELECT sum(v) FROM t_small)"

echo "== every table read inside a subplan went through the router"
for t in $tables; do
  [[ -n "$ONLY" ]] && break
  route="$(super -c "SELECT access_count || ' access, ' || federate_calls || ' federated, whole_cached=' || whole_cached
                       FROM gfs.clones WHERE clone = '$t'")"
  [[ "$route" =~ ^[1-9][0-9]*\ access ]] && ok "$t routed ($route)" || bad "$t never routed ($route)"
done

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
