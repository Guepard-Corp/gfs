#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-predtest-$$"
LOG="$(mktemp)"
NET="$RUN-net"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f -v "$RUN-src" "$RUN-clone" >/dev/null 2>&1; docker network rm "$NET" >/dev/null 2>&1; rm -f "$LOG"; }
trap cleanup EXIT

src(){ docker exec -i "$RUN-src" psql -X -q -At -v ON_ERROR_STOP=1 -U reader -d app "$@"; }
super(){ docker exec -i "$RUN-clone" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
as_user(){ local user="$1"; shift; docker exec -i -e PGPASSWORD=pw "$RUN-clone" psql -X -q -At -v ON_ERROR_STOP=1 -h 127.0.0.1 -U "$user" -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
rows_of(){ as_user tenant -c "$1" 2>&1 | sort | md5sum | cut -c1-12; }
src_rows_of(){ src -c "$1" 2>&1 | sort | md5sum | cut -c1-12; }
pwned(){ super -c "SELECT is_called FROM public.pwned_seq"; }
read_thrice(){ local query="$1" expected; expected="$(src_rows_of "$query")"; local got=""
  for _ in 1 2 3; do got="$got$(rows_of "$query") "; sleep 2; done
  [[ "$got" == "$expected $expected $expected " ]]; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "CREATE TYPE mood AS ENUM ('calm', 'busy');
        CREATE TABLE facts(id int PRIMARY KEY, q int NOT NULL, m mood NOT NULL, note text, pad text);
        INSERT INTO facts SELECT g, g % 50, CASE WHEN g % 3 = 0 THEN 'busy'::mood ELSE 'calm'::mood END,
                                 CASE WHEN g % 7 = 0 THEN NULL ELSE 'n' || g END, repeat('p', 40)
          FROM generate_series(1, 20000) g;
        CREATE TABLE parent(id int PRIMARY KEY, label text, pad text);
        CREATE TABLE child(PRIMARY KEY (id)) INHERITS (parent);
        INSERT INTO parent SELECT g, 'l' || (g % 50), repeat('p', 40) FROM generate_series(1, 20000) g;
        INSERT INTO child SELECT g, 'l' || (g % 50), 'c' FROM generate_series(30001, 30100) g;
        ANALYZE;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

super -c "
CREATE ROLE owner LOGIN PASSWORD 'pw';
CREATE ROLE tenant LOGIN PASSWORD 'pw';
ALTER TYPE public.mood OWNER TO owner;
ALTER TABLE public.facts OWNER TO owner;
ALTER TABLE public.parent OWNER TO owner;
ALTER TABLE public.child OWNER TO owner;
GRANT SELECT ON public.facts, public.parent, public.child TO tenant;
GRANT USAGE ON FOREIGN SERVER gfs_remote_srv TO owner;
DO \$\$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' LOOP
    EXECUTE format('GRANT USAGE ON SCHEMA %I TO owner, tenant', s);
    EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO owner, tenant', s);
  END LOOP; END \$\$;
CREATE SEQUENCE public.pwned_seq;
GRANT USAGE, SELECT, UPDATE ON SEQUENCE public.pwned_seq TO PUBLIC;" >/dev/null || { echo "role setup failed"; exit 1; }
whole="$(super -c "SELECT min(row_bytes * source_rows)::bigint FROM gfs.clone_source WHERE relid IN ('public.facts'::regclass, 'public.parent'::regclass)")"
super -c "UPDATE gfs.cost SET net = 1, source = 20, negligible = 100000, horizon = 0, partial_max_frac = 0.05,
                              ceiling = $(( ${whole:-1000000000} / 10 ))" >/dev/null

echo "== supported predicates go federate, partial, local with the source's rows"
for query in "SELECT id FROM public.facts WHERE q = 7" \
             "SELECT id FROM public.facts WHERE q = 3 OR q = 4" \
             "SELECT id FROM public.facts WHERE q IN (5, 6)" \
             "SELECT id FROM public.facts WHERE note IS NULL AND q = 8" \
             "SELECT id FROM public.facts WHERE m = 'busy' AND q = 9"; do
  read_thrice "$query" && ok "source-equal rows: $query" || bad "source-equal rows: $query"
done
sleep 2
done_preds="$(super -c "SELECT count(*) FROM gfs.cached_predicate WHERE relid = 'public.facts'::regclass AND complete")"
[[ "$done_preds" == "5" ]] && ok "all five predicates were copied partially" || bad "all five predicates were copied partially ($done_preds)"

echo "== refused predicates fall back to the source and leave no queue row"
before="$(super -c "SELECT count(*) FROM gfs.cached_predicate")"
for query in "SELECT id FROM public.facts WHERE lower(note) = 'n14'" \
             "SELECT id FROM public.facts WHERE q = (SELECT 11)" \
             "WITH c AS MATERIALIZED (SELECT 12 AS v) SELECT id FROM public.facts WHERE q IN (SELECT v FROM c)"; do
  read_thrice "$query" && ok "source-equal rows: $query" || bad "source-equal rows: $query"
done
after="$(super -c "SELECT count(*) FROM gfs.cached_predicate")"
[[ "$before" == "$after" ]] && ok "no queue row for a function call, a subquery or a CTE" \
  || bad "no queue row for a function call, a subquery or a CTE ($before -> $after)"

echo "== forged predicates are refused"
super -c "SELECT gfs.enqueue_partial('public.facts'::regclass, '{\"sql\": \"true\"}')" >/dev/null 2>&1 \
  && bad "enqueue refuses a predicate that is not terms" || ok "enqueue refuses a predicate that is not terms"
super -c "INSERT INTO gfs.cached_predicate(relid, pred, queued)
          VALUES ('public.facts'::regclass, 'pg_catalog.nextval(''public.pwned_seq'') > 0', true)" >/dev/null
for _ in $(seq 1 20); do
  [[ "$(super -c "SELECT count(*) FROM gfs.cached_predicate WHERE pred LIKE '%pwned%' AND queued AND NOT complete AND NOT overflowed")" == "0" || "$(pwned)" == "t" ]] && break
  as_user tenant -c "SELECT id FROM public.facts WHERE q = 7" >/dev/null 2>&1; sleep 1
done
[[ "$(pwned)" == "f" ]] && ok "the worker never runs a forged SQL predicate" || bad "the worker never runs a forged SQL predicate"

echo "== a literal containing \$gfsq\$ performs no write"
super -c "SELECT pg_catalog.setval('public.pwned_seq', 1, false)" >/dev/null
payload='$gfsq$, false) AS src(id integer, label text, pad text)) SELECT 1; SELECT pg_catalog.nextval($s$public.pwned_seq$s$::pg_catalog.regclass); WITH picked AS (SELECT 1 FROM gfs_ext.dblink($s$gfs_remote_srv$s$, $gfsq$'
for table in parent facts; do
  column="label"; [[ "$table" == "facts" ]] && column="note"
  for _ in 1 2 3; do
    as_user tenant -f - >/dev/null 2>&1 <<SQL
SELECT id FROM public.$table WHERE $column = '$payload';
SQL
    sleep 2
  done
done
sleep 4
[[ "$(pwned)" == "f" ]] && ok "no payload ran on an inheritance parent or a plain table" \
  || bad "no payload ran on an inheritance parent or a plain table"
[[ "$(as_user tenant -c "SELECT count(*) FROM public.parent WHERE label = 'l7'" 2>&1)" == "$(src -c "SELECT count(*) FROM parent WHERE label = 'l7'")" ]] \
  && ok "the inheritance parent still serves the source's rows" || bad "the inheritance parent still serves the source's rows"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
