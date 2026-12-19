#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-nestedtest-$$"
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
expect(){ local name="$1" want="$2" got="$3"; [[ "$got" == "$want" ]] && ok "$name" || bad "$name (want $want, got $got)"; }
whole(){ super -c "SELECT whole_cached FROM gfs.clone_source WHERE relid = 'public.$1'::regclass"; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "
CREATE TABLE ti(id bigint PRIMARY KEY, v int);
INSERT INTO ti SELECT g, g % 7 FROM generate_series(1, 50000) g;
CREATE TABLE tp(id bigint PRIMARY KEY, v int);
INSERT INTO tp SELECT g, g % 7 FROM generate_series(1, 50000) g;
CREATE TABLE tw(id bigint PRIMARY KEY, v int);
INSERT INTO tw SELECT g, g % 7 FROM generate_series(1, 50000) g;
CREATE TABLE tr(id bigint PRIMARY KEY, v int);
INSERT INTO tr SELECT g, g % 7 FROM generate_series(1, 50000) g;
CREATE TABLE small(id bigint PRIMARY KEY);
INSERT INTO small SELECT g FROM generate_series(1, 300) g;
CREATE TABLE div(id bigint PRIMARY KEY);
INSERT INTO div SELECT g FROM generate_series(1, 300) g;
ANALYZE;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

super -c "
CREATE FUNCTION fi() RETURNS bigint IMMUTABLE LANGUAGE sql AS \$\$ SELECT count(*) FROM ti \$\$;
CREATE FUNCTION fp() RETURNS bigint IMMUTABLE LANGUAGE plpgsql AS
  \$\$ DECLARE n bigint; BEGIN SELECT count(*) INTO n FROM tp; RETURN n; END \$\$;
CREATE FUNCTION fw() RETURNS bigint IMMUTABLE LANGUAGE sql AS \$\$ SELECT count(*) FROM tw \$\$;
CREATE FUNCTION fr() RETURNS bigint IMMUTABLE LANGUAGE sql AS \$\$ SELECT count(*) FROM tr WHERE id BETWEEN 1001 AND 3000 \$\$;
CREATE FUNCTION fsmall() RETURNS bigint IMMUTABLE LANGUAGE sql AS \$\$ SELECT count(*) FROM small \$\$;
CREATE FUNCTION fdiv() RETURNS bigint IMMUTABLE LANGUAGE sql AS \$\$ SELECT count(*) FROM div \$\$;" >/dev/null \
  || { echo "function setup failed"; exit 1; }

echo "== an IMMUTABLE function folded while its caller is planned reads the source's rows"
expect "IMMUTABLE SQL function" 50000 "$(super -c 'SELECT fi()' 2>&1)"
expect "IMMUTABLE plpgsql function" 50000 "$(super -c 'SELECT fp()' 2>&1)"
expect "IMMUTABLE function folded into a WHERE clause" 50000 \
  "$(super -c 'SELECT count(*) FROM generate_series(1, 60000) g WHERE g <= fw()' 2>&1)"
expect "IMMUTABLE function over a key range" 2000 "$(super -c 'SELECT fr()' 2>&1)"

echo "== a nested read that copies the table whole still returns every row, then serves it locally"
super -c "UPDATE gfs.cost SET negligible = 1e12, ceiling = 1e12" >/dev/null
expect "fsmall() first call" 300 "$(super -c 'SELECT fsmall()' 2>&1)"
expect "small ends up owned whole" t "$(whole small)"
expect "fsmall() once owned" 300 "$(super -c 'SELECT fsmall()' 2>&1)"

echo "== a locally written table read in nested planning never returns a partial result"
super -c "INSERT INTO div VALUES (1000001)" >/dev/null
out="$(super -c 'SELECT fdiv()' 2>&1)"
[[ "$out" == *"earlier snapshot that cannot see them"* ]] && ok "fdiv() refuses instead of returning a partial count" \
  || bad "fdiv() refuses instead of returning a partial count (got $out)"
super -c "SELECT gfs.warm('public.div')" >/dev/null 2>"$LOG" || echo "  (warm: $(tail -1 "$LOG"))"
expect "fdiv() after gfs.warm returns 301" 301 "$(super -c 'SELECT fdiv()' 2>&1)"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
