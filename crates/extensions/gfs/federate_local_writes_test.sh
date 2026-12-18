#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-fedlwtest-$$"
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
flag(){ super -c "SELECT $2 FROM gfs.clone_source WHERE relid = 'public.$1'::regclass"; }
fed(){ super -c "SELECT federate_calls FROM gfs.clone_stats WHERE relid = 'public.$1'::regclass"; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "
DO \$\$ DECLARE t text; BEGIN
  FOR i IN 1..6 LOOP
    EXECUTE format('CREATE TABLE b%s(id bigint PRIMARY KEY, v int)', i);
    EXECUTE format('INSERT INTO b%s SELECT g, g FROM generate_series(1, 2000) g', i);
  END LOOP;
  FOREACH t IN ARRAY ARRAY['oi', 'ou', 'od', 'ctl'] LOOP
    EXECUTE format('CREATE TABLE %I(id bigint PRIMARY KEY, v int)', t);
    EXECUTE format('INSERT INTO %I SELECT g, g FROM generate_series(1, 10) g', t);
  END LOOP;
END \$\$;
CREATE TABLE rng(id bigint PRIMARY KEY, v int);
INSERT INTO rng SELECT g, g FROM generate_series(1, 1000) g;
ANALYZE;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

echo "== setup: own oi/ou/od/ctl whole and a key range of rng, then write locally to all but ctl"
for t in oi ou od ctl; do
  super -c "SELECT gfs.warm('public.$t')" >/dev/null 2>"$LOG" || { echo "warm $t failed: $(tail -1 "$LOG")"; exit 1; }
done
expect "rng range 1..10 hydrates" 10 "$(super -c 'SELECT count(*) FROM rng WHERE id BETWEEN 1 AND 10' 2>&1)"
super -c "
INSERT INTO oi VALUES (11, 11);
UPDATE ou SET v = 300 WHERE id = 3;
DELETE FROM od WHERE id = 5;
UPDATE rng SET v = 300 WHERE id = 3;" >/dev/null
for t in oi ou od ctl; do expect "$t is owned whole" t "$(flag $t whole_cached)"; done
for b in b1 b2 b3 b4 b5 b6; do expect "$b is not owned" f "$(flag $b whole_cached)"; done
super -c "UPDATE gfs.cost SET negligible = 0, ceiling = 0" >/dev/null

echo "== a join with an owned table that has no local writes still federates"
before="$(fed ctl)"
expect "join with ctl" 10 "$(super -c 'SELECT count(*) FROM b6 b JOIN ctl c ON c.id = b.id' 2>&1)"
[[ "$(fed ctl)" -gt "$before" ]] && ok "ctl was sent to the source" || bad "ctl was sent to the source"

echo "== a join that federates a large table serves the local writes of the table it is joined with"
expect "local INSERT in an owned table" 11 "$(super -c 'SELECT count(*) FROM b1 b JOIN oi o ON o.id = b.id' 2>&1)"
expect "local UPDATE in an owned table" 352 "$(super -c 'SELECT sum(o.v) FROM b2 b JOIN ou o ON o.id = b.id' 2>&1)"
expect "local DELETE in an owned table" 9 "$(super -c 'SELECT count(*) FROM b3 b JOIN od o ON o.id = b.id' 2>&1)"
expect "local UPDATE in a covered key range" 352 \
  "$(super -c 'SELECT sum(r.v) FROM b4 b JOIN rng r ON r.id = b.id WHERE r.id BETWEEN 1 AND 10' 2>&1)"
expect "an IN subquery over an owned table with a local INSERT" 11 \
  "$(super -c 'SELECT count(*) FROM b5 b WHERE b.id IN (SELECT id FROM oi)' 2>&1)"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
