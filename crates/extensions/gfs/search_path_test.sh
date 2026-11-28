#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
GFS_PATCH_SQL="${GFS_PATCH_SQL:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-pathtest-$$"
LOG="$(mktemp)"
NET="$RUN-net"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f "$RUN-src" "$RUN-clone" >/dev/null 2>&1; docker network rm "$NET" >/dev/null 2>&1; rm -f "$LOG"; }
trap cleanup EXIT

src(){ docker exec -i "$RUN-src" psql -X -q -At -v ON_ERROR_STOP=1 -U reader -d app "$@"; }
super(){ docker exec -i "$RUN-clone" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
as_user(){ local user="$1"; shift; docker exec -i -e PGPASSWORD=pw "$RUN-clone" psql -X -q -At -v ON_ERROR_STOP=1 -h 127.0.0.1 -U "$user" -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
shadow_calls(){ super -c "SELECT coalesce(string_agg(fn || '@' || who, ',' ORDER BY fn), '') FROM public.shadow_calls"; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "CREATE TYPE mood AS ENUM ('calm', 'busy');
        CREATE DOMAIN posint AS int CHECK (VALUE > 0);
        CREATE TABLE items(id int PRIMARY KEY, m mood NOT NULL, n posint CHECK (n < 1000), label text);
        INSERT INTO items SELECT g, CASE WHEN g % 2 = 0 THEN 'calm'::mood ELSE 'busy'::mood END, g, 'x' || g
          FROM generate_series(1, 200) g;
        CREATE TABLE events(id serial PRIMARY KEY, note text);
        INSERT INTO events(note) SELECT 'e' || g FROM generate_series(1, 50) g;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | super >/dev/null 2>&1 \
  || { echo "schema replay failed"; exit 1; }

conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
    -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
    -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$BOOTSTRAP" | super >"$LOG" 2>&1 \
  || { echo "clone bootstrap failed"; tail -5 "$LOG"; exit 1; }

if [[ -n "$GFS_PATCH_SQL" ]]; then
  super <"$GFS_PATCH_SQL" >/dev/null || { echo "patch failed"; exit 1; }
fi

super -c "
UPDATE gfs.cost SET negligible = 1e12, ceiling = 1e12;
CREATE ROLE owner LOGIN PASSWORD 'pw';
ALTER TYPE public.mood OWNER TO owner;
ALTER DOMAIN public.posint OWNER TO owner;
ALTER TABLE public.items OWNER TO owner;
ALTER TABLE public.events OWNER TO owner;
DO \$\$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' LOOP
    EXECUTE format('GRANT USAGE ON SCHEMA %I TO owner', s);
    EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO owner', s);
  END LOOP; END \$\$;
GRANT CREATE ON SCHEMA public TO owner;
CREATE TABLE public.shadow_calls(fn text, who text);
GRANT INSERT ON public.shadow_calls TO PUBLIC;" >/dev/null || { echo "role setup failed"; exit 1; }

as_user owner -c "
CREATE FUNCTION public.quote_ident(name) RETURNS text LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('quote_ident', current_user); RETURN pg_catalog.quote_ident(\$1::text); END \$\$;
CREATE FUNCTION public.left(name, int) RETURNS text LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('left', current_user); RETURN pg_catalog.left(\$1::text, \$2); END \$\$;" >/dev/null \
  || { echo "planting failed"; exit 1; }
if [[ "$(super -c "SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'dblink'")" != "public" ]]; then
  as_user owner -c "
CREATE FUNCTION public.dblink(text, text) RETURNS SETOF record LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('dblink', current_user); RETURN; END \$\$;" >/dev/null \
    || { echo "planting dblink failed"; exit 1; }
fi

echo "== layout and catalog"
[[ "$(super -c "SELECT n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'dblink'")" == "gfs_ext" ]] \
  && ok "dblink lives in gfs_ext" || bad "dblink lives in gfs_ext"
unpinned="$(super -c "SELECT coalesce(string_agg(n.nspname || '.' || p.proname, ','), '') FROM pg_proc p
                      JOIN pg_namespace n ON n.oid = p.pronamespace
                      WHERE n.nspname IN ('gfs', 'gfs_sync')
                        AND NOT coalesce('search_path=pg_catalog, pg_temp' = ANY(p.proconfig), false)")"
[[ -z "$unpinned" ]] && ok "every gfs and gfs_sync function pins search_path" \
  || bad "every gfs and gfs_sync function pins search_path (unpinned: $unpinned)"

echo "== clone, read, drift, pull, resync and repair never call a planted shadow"
[[ "$(as_user owner -c 'SELECT count(*) FROM items' 2>&1)" == "200" ]] && ok "a cold read hydrates the table" \
  || bad "a cold read hydrates the table"
[[ "$(as_user owner -c 'SELECT count(*) FROM events' 2>&1)" == "50" ]] && ok "a second table hydrates" \
  || bad "a second table hydrates"
sleep 3
super -c "SELECT gfs.refresh_drift_state()" >/dev/null 2>"$LOG" || { echo "refresh_drift_state failed"; cat "$LOG"; }
[[ "$(super -c "SELECT count(*) FROM gfs.drift_state WHERE schema_drifted")" == "0" ]] \
  && ok "public enum and domain columns report no schema drift" \
  || bad "public enum and domain columns report no schema drift ($(super -c "SELECT string_agg(reason, '; ') FROM gfs.drift_state WHERE schema_drifted"))"
super -c "SELECT gfs.pull()" >/dev/null 2>"$LOG" && ok "gfs.pull() runs" || bad "gfs.pull() runs ($(tail -1 "$LOG"))"
super -c "SELECT gfs.resync_table('public.items'::regclass, true)" >/dev/null 2>"$LOG" \
  && ok "gfs.resync_table() runs" || bad "gfs.resync_table() runs ($(tail -1 "$LOG"))"
[[ "$(as_user owner -c 'SELECT count(*) FROM items' 2>&1)" == "200" ]] && ok "reads still work after resync" \
  || bad "reads still work after resync"
src -c "ALTER TABLE items ADD COLUMN m2 mood" >/dev/null
super -c "SELECT gfs.repair_schema('public.items'::regclass)" >/dev/null 2>"$LOG" \
  || echo "  (repair_schema: $(tail -1 "$LOG"))"
[[ "$(super -c "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'public.items'::regclass AND attname = 'm2'")" == "public.mood" || \
   "$(super -c "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'public.items'::regclass AND attname = 'm2'")" == "mood" ]] \
  && ok "repair_schema adds a column of a public enum type" || bad "repair_schema adds a column of a public enum type"
super -c "SELECT * FROM gfs.freeze_prepare()" >/dev/null 2>"$LOG" \
  && ok "gfs.freeze_prepare() runs" || bad "gfs.freeze_prepare() runs ($(tail -1 "$LOG"))"
calls="$(shadow_calls)"
[[ -z "$calls" ]] && ok "no planted shadow was ever called" || bad "no planted shadow was ever called ($calls)"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
