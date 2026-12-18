#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-rospitest-$$"
LOG="$(mktemp)"
NET="$RUN-net"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f "$RUN-src" "$RUN-clone" >/dev/null 2>&1; docker network rm "$NET" >/dev/null 2>&1; rm -f "$LOG"; }
trap cleanup EXIT

src(){ docker exec -i "$RUN-src" psql -X -q -At -v ON_ERROR_STOP=1 -U reader -d app "$@"; }
super(){ docker exec -i "$RUN-clone" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
expect(){ local name="$1" want="$2" got="$3"; [[ "$got" == "$want" ]] && ok "$name" || bad "$name (want $want, got $got)"; }
whole(){ super -c "SELECT whole_cached FROM gfs.clone_source WHERE relid = 'public.$1'::regclass"; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "
CREATE TABLE t(id bigint PRIMARY KEY, v int);
INSERT INTO t SELECT g, g % 7 FROM generate_series(1, 50000) g;
CREATE TABLE r(id bigint PRIMARY KEY, v int);
INSERT INTO r SELECT g, g % 7 FROM generate_series(1, 50000) g;
CREATE TABLE twice(id bigint PRIMARY KEY);
INSERT INTO twice SELECT g FROM generate_series(1, 300) g;
CREATE TABLE cur(id bigint PRIMARY KEY);
INSERT INTO cur SELECT g FROM generate_series(1, 300) g;
CREATE TABLE prep(id bigint PRIMARY KEY);
INSERT INTO prep SELECT g FROM generate_series(1, 300) g;
CREATE TABLE sqlf(id bigint PRIMARY KEY);
INSERT INTO sqlf SELECT g FROM generate_series(1, 300) g;
CREATE TABLE vol(id bigint PRIMARY KEY);
INSERT INTO vol SELECT g FROM generate_series(1, 300) g;
CREATE TABLE div(id bigint PRIMARY KEY);
INSERT INTO div SELECT g FROM generate_series(1, 300) g;
CREATE TABLE divv(id bigint PRIMARY KEY);
INSERT INTO divv SELECT g FROM generate_series(1, 300) g;
ANALYZE;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

super -c "
CREATE FUNCTION fs() RETURNS SETOF bigint STABLE LANGUAGE plpgsql AS \$\$ BEGIN RETURN QUERY SELECT id FROM t; END \$\$;
CREATE FUNCTION fr() RETURNS SETOF bigint STABLE LANGUAGE plpgsql AS
  \$\$ BEGIN RETURN QUERY SELECT id FROM r WHERE id BETWEEN 1001 AND 3000; END \$\$;
CREATE FUNCTION ftwice() RETURNS bigint STABLE LANGUAGE plpgsql AS
  \$\$ DECLARE a bigint; b bigint; BEGIN SELECT count(*) INTO a FROM twice; SELECT count(*) INTO b FROM twice; RETURN a + b; END \$\$;
CREATE FUNCTION fsql() RETURNS bigint STABLE LANGUAGE sql AS \$\$ SELECT count(*) FROM sqlf \$\$;
CREATE FUNCTION fvol() RETURNS SETOF bigint VOLATILE LANGUAGE plpgsql AS \$\$ BEGIN RETURN QUERY SELECT id FROM vol; END \$\$;
CREATE FUNCTION fdiv() RETURNS SETOF bigint STABLE LANGUAGE plpgsql AS \$\$ BEGIN RETURN QUERY SELECT id FROM div; END \$\$;
CREATE FUNCTION fdivv() RETURNS SETOF bigint VOLATILE LANGUAGE plpgsql AS \$\$ BEGIN RETURN QUERY SELECT id FROM divv; END \$\$;" >/dev/null \
  || { echo "function setup failed"; exit 1; }

echo "== a STABLE function returns the whole table on every call, including the call that owns it"
for i in 1 2 3 4 5; do
  expect "fs() call $i (whole_cached before: $(whole t))" 50000 "$(super -c 'SELECT count(*) FROM fs()' 2>&1)"
done
expect "t ends up owned whole" t "$(whole t)"
expect "the owned table serves the full count locally" 50000 "$(super -c 'SELECT count(*) FROM t' 2>&1)"

echo "== a STABLE function over a key range returns the range on the call that hydrates it"
for i in 1 2; do
  expect "fr() call $i" 2000 "$(super -c 'SELECT count(*) FROM fr()' 2>&1)"
done
expect "the range is recorded as covered" t "$(super -c "SELECT EXISTS(SELECT 1 FROM gfs.cached WHERE relid = 'public.r'::regclass AND lo <= 1001 AND hi >= 3000)" 2>&1)"

echo "== two reads of the same table under one STABLE snapshot both see it"
super -c "UPDATE gfs.cost SET negligible = 1e12, ceiling = 1e12" >/dev/null
expect "ftwice()" 600 "$(super -c 'SELECT ftwice()' 2>&1)"
expect "ftwice() again" 600 "$(super -c 'SELECT ftwice()' 2>&1)"

echo "== a STABLE SQL function, a cursor and an EXECUTE reuse the snapshot of the statement that planned them"
expect "STABLE SQL function" 300 "$(super -c 'SELECT fsql()' 2>&1)"
expect "DECLARE CURSOR" 300 "$(super -c "BEGIN; DECLARE c CURSOR FOR SELECT id FROM cur; FETCH ALL FROM c; COMMIT;" 2>&1 | grep -c '^[0-9]')"
expect "the cursor read owned cur" t "$(whole cur)"
expect "EXECUTE of a prepared statement" 300 "$(super -c "PREPARE p AS SELECT count(*) FROM prep; EXECUTE p;" 2>&1)"

echo "== a VOLATILE function still serves the copied rows"
expect "fvol() first call" 300 "$(super -c 'SELECT count(*) FROM fvol()' 2>&1)"
expect "fvol() owned vol" t "$(whole vol)"

echo "== a locally written table that cannot be federated never returns a partial result"
super -c "INSERT INTO div VALUES (1000001); INSERT INTO divv VALUES (1000001);" >/dev/null
out="$(super -c 'SELECT count(*) FROM fdiv()' 2>&1)"
[[ "$out" == *"earlier snapshot that cannot see them"* ]] && ok "fdiv() (STABLE) refuses instead of returning a partial count" \
  || bad "fdiv() (STABLE) refuses instead of returning a partial count (got $out)"
super -c "SELECT gfs.warm('public.div')" >/dev/null 2>"$LOG" || echo "  (warm: $(tail -1 "$LOG"))"
expect "fdiv() after gfs.warm returns 301" 301 "$(super -c 'SELECT count(*) FROM fdiv()' 2>&1)"
expect "fdivv() (VOLATILE) returns 301" 301 "$(super -c 'SELECT count(*) FROM fdivv()' 2>&1)"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
