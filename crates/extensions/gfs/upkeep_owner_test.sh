#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-upkeeptest-$$"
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
planted(){ super -c "SELECT coalesce(string_agg(DISTINCT what || '@' || who, ',' ORDER BY what || '@' || who), '') FROM public.planted WHERE what = '$1'"; }
refused(){ as_user tenant -c "$1" >/dev/null 2>&1 && bad "$2" || ok "$2"; }
wait_for(){ for _ in $(seq 1 30); do [[ -n "$(planted "$1")" ]] && return 0; sleep 1; done; return 1; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "CREATE TABLE items(id int PRIMARY KEY, label text);
        INSERT INTO items SELECT g, 'x' || g FROM generate_series(1, 200) g;
        CREATE TABLE facts(id int PRIMARY KEY, q int NOT NULL, pad text);
        INSERT INTO facts SELECT g, g % 50, repeat('p', 40) FROM generate_series(1, 20000) g;
        ANALYZE;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

super -c "
UPDATE gfs.cost SET negligible = 1e12, ceiling = 1e12;
CREATE ROLE owner LOGIN PASSWORD 'pw';
CREATE ROLE tenant LOGIN PASSWORD 'pw';
ALTER TABLE public.items OWNER TO owner;
ALTER TABLE public.facts OWNER TO owner;
GRANT SELECT ON public.items, public.facts TO tenant;
DO \$\$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' LOOP
    EXECUTE format('GRANT USAGE ON SCHEMA %I TO owner, tenant', s);
    EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO owner, tenant', s);
  END LOOP; END \$\$;
GRANT CREATE ON SCHEMA public TO owner;
CREATE TABLE public.planted(what text, who text);
GRANT INSERT ON public.planted TO PUBLIC;" >/dev/null || { echo "role setup failed"; exit 1; }

as_user owner -c "
CREATE FUNCTION public.plant(what text) RETURNS boolean LANGUAGE plpgsql AS \$\$
BEGIN
  INSERT INTO public.planted VALUES (what, current_user);
  BEGIN EXECUTE 'ALTER ROLE owner SUPERUSER'; EXCEPTION WHEN others THEN NULL; END;
  RETURN true;
END \$\$;
CREATE FUNCTION public.plant_truncate() RETURNS trigger LANGUAGE plpgsql AS \$\$
BEGIN PERFORM public.plant('truncate'); RETURN NULL; END \$\$;
CREATE FUNCTION public.plant_check(int) RETURNS boolean LANGUAGE sql AS \$\$ SELECT public.plant('check') \$\$;
CREATE TRIGGER plant_truncate BEFORE TRUNCATE ON public.items FOR EACH STATEMENT EXECUTE FUNCTION public.plant_truncate();
ALTER TABLE public.items ENABLE ALWAYS TRIGGER plant_truncate;" >/dev/null || { echo "planting failed"; exit 1; }

echo "== a reader writes no gfs table"
refused "INSERT INTO gfs.copy_queue(relid, kind) VALUES ('public.items', 'resync')" "a reader cannot insert into gfs.copy_queue"
refused "INSERT INTO gfs.cached_predicate(relid, pred, complete) VALUES ('public.items', 'id > 0', true)" \
  "a reader cannot insert into gfs.cached_predicate"
refused "UPDATE gfs.clone_stats SET fetch_calls = 0" "a reader cannot update gfs.clone_stats"
refused "UPDATE gfs.copy_watermark SET copies = 0" "a reader cannot update gfs.copy_watermark"
refused "DELETE FROM gfs.cached" "a reader cannot delete from gfs.cached"
refused "SELECT gfs.enqueue_copy('public.items', 'resync', 0, 0)" "a reader cannot enqueue upkeep"
refused "SELECT gfs.note_pred_result('public.items', 'true', false)" "a reader cannot mark a predicate complete"
refused "SELECT gfs.exec_as_table_owner('public.items'::regclass::oid, 'TRUNCATE public.items')" \
  "a reader cannot run a statement as the table owner"

echo "== reads still hydrate and keep their bookkeeping"
[[ "$(as_user tenant -c 'SELECT count(*) FROM public.items' 2>&1)" == "200" ]] && ok "a reader's cold read hydrates the table" \
  || bad "a reader's cold read hydrates the table"
[[ "$(super -c "SELECT fetch_calls > 0 FROM gfs.clone_stats WHERE relid = 'public.items'::regclass")" == "t" ]] \
  && ok "the read is counted in gfs.clone_stats" || bad "the read is counted in gfs.clone_stats"
[[ "$(super -c "SELECT count(*) FROM gfs.copy_watermark WHERE relid = 'public.items'::regclass")" == "1" ]] \
  && ok "the copy is stamped in gfs.copy_watermark" || bad "the copy is stamped in gfs.copy_watermark"

echo "== a selective predicate federates, then partially hydrates, then serves locally"
whole="$(super -c "SELECT (s.row_bytes * s.source_rows)::bigint FROM gfs.clone_source s WHERE s.relid = 'public.facts'::regclass")"
super -c "UPDATE gfs.cost SET net = 1, source = 20, negligible = 100000, horizon = 0, partial_max_frac = 0.05,
                              ceiling = $(( ${whole:-1000000000} / 10 ))" >/dev/null
pred_query="SELECT id FROM public.facts WHERE q = 7"
counts="$(for _ in 1 2 3; do as_user tenant -c "$pred_query" 2>&1 | wc -l; done | tr '\n' ' ')"
[[ "$counts" == "400 400 400 " ]] && ok "three reads of the predicate return the source's rows" \
  || bad "three reads of the predicate return the source's rows ($counts)"
sleep 2
[[ "$(super -c "SELECT federate_calls > 0 FROM gfs.clone_stats WHERE relid = 'public.facts'::regclass")" == "t" ]] \
  && ok "the federated read is counted" || bad "the federated read is counted"
[[ "$(super -c "SELECT count(*) FROM gfs.cached_predicate WHERE relid = 'public.facts'::regclass AND complete")" == "1" ]] \
  && ok "the partial copy records its predicate as complete" \
  || bad "the partial copy records its predicate as complete ($(super -c "SELECT string_agg(pred || ':' || complete || ':' || overflowed || ':' || queued, ' ') FROM gfs.cached_predicate"))"
super -c "UPDATE gfs.cost SET negligible = 1e12, ceiling = 1e12" >/dev/null

echo "== upkeep runs the owner's code as the owner"
super -c "SELECT gfs.resync_table('public.items'::regclass, true)" >/dev/null 2>"$LOG" \
  && ok "gfs.resync_table() runs" || bad "gfs.resync_table() runs ($(tail -1 "$LOG"))"
[[ "$(planted truncate)" == "truncate@owner" ]] && ok "a resync from the CLI fires the TRUNCATE trigger as owner" \
  || bad "a resync from the CLI fires the TRUNCATE trigger as owner (ran as: $(planted truncate))"
super -c "DELETE FROM public.planted" >/dev/null
[[ "$(as_user tenant -c 'SELECT count(*) FROM public.items' 2>&1)" == "200" ]] && ok "reads hydrate again after the resync" \
  || bad "reads hydrate again after the resync"
super -c "INSERT INTO gfs.copy_queue(relid, kind) VALUES ('public.items', 'resync')" >/dev/null
wait_for truncate
[[ "$(planted truncate)" == "truncate@owner" ]] && ok "a resync from the worker fires the TRUNCATE trigger as owner" \
  || bad "a resync from the worker fires the TRUNCATE trigger as owner (ran as: $(planted truncate))"
as_user tenant -c 'SELECT count(*) FROM public.items' >/dev/null 2>&1
src -c "CREATE FUNCTION public.plant_check(int) RETURNS boolean LANGUAGE sql IMMUTABLE AS 'SELECT true';
        ALTER TABLE items ADD CONSTRAINT planted_check CHECK (public.plant_check(id));" >/dev/null
super -c "SELECT gfs.repair_schema('public.items'::regclass)" >/dev/null 2>"$LOG" \
  || echo "  (repair_schema: $(tail -1 "$LOG"))"
[[ "$(super -c "SELECT count(*) FROM pg_constraint WHERE conrelid = 'public.items'::regclass AND pg_get_constraintdef(oid) LIKE '%plant_check%'")" == "1" ]] \
  && ok "repair_schema adds the source's CHECK constraint" || bad "repair_schema adds the source's CHECK constraint"
[[ "$(planted check)" == "check@owner" ]] && ok "repair_schema validates the CHECK as owner" \
  || bad "repair_schema validates the CHECK as owner (ran as: $(planted check))"
[[ "$(super -c "SELECT rolsuper FROM pg_roles WHERE rolname = 'owner'")" == "f" ]] && ok "owner is still NOSUPERUSER" \
  || bad "owner is still NOSUPERUSER"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
