#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="${GFS_BOOTSTRAP:-$HERE/../../adapters/db-providers/src/clone_bootstrap.sql}"
RUN="gfs-shadowtest-$$"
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
planted(){ super -c "SELECT coalesce(string_agg(DISTINCT who, ',' ORDER BY who), '') FROM public.planted"; }
refused(){ as_user owner -c "$1" >/dev/null 2>&1 && bad "$2" || ok "$2"; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "CREATE EXTENSION pg_trgm; CREATE EXTENSION pageinspect;
        CREATE TABLE items(id int PRIMARY KEY, label text);
        INSERT INTO items SELECT g, 'x' || g FROM generate_series(1, 200) g;
        CREATE TABLE events(id int PRIMARY KEY, note text);
        INSERT INTO events SELECT g, 'e' || g FROM generate_series(1, 50) g;
        CREATE TABLE extra(id int PRIMARY KEY, label text);
        ANALYZE;" >/dev/null
docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges -t items -t events -t extra \
  | super >/dev/null 2>&1 || { echo "schema replay failed"; exit 1; }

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
ALTER TABLE public.events OWNER TO owner;
ALTER TABLE public.extra OWNER TO owner;
GRANT SELECT ON public.items, public.events, public.extra TO tenant;
DO \$\$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' LOOP
    EXECUTE format('GRANT USAGE ON SCHEMA %I TO owner, tenant', s);
    EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO owner, tenant', s);
    EXECUTE format('ALTER DEFAULT PRIVILEGES IN SCHEMA %I GRANT SELECT ON TABLES TO owner, tenant', s);
  END LOOP; END \$\$;
GRANT CREATE ON SCHEMA public TO owner;
CREATE TABLE public.planted(who text);
GRANT INSERT ON public.planted TO PUBLIC;" >/dev/null || { echo "role setup failed"; exit 1; }

echo "== shadow objects belong to gfs_shadow"
[[ "$(super -c "SELECT rolcanlogin::text || rolsuper::text FROM pg_roles WHERE rolname = 'gfs_shadow'")" == "falsefalse" ]] \
  && ok "gfs_shadow exists, cannot log in and is not a superuser" || bad "gfs_shadow exists, cannot log in and is not a superuser"
owners="$(super -c "SELECT coalesce(string_agg(DISTINCT pg_get_userbyid(nspowner), ','), '') FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%'")"
[[ "$owners" == "gfs_shadow" ]] && ok "every shadow schema is owned by gfs_shadow" || bad "every shadow schema is owned by gfs_shadow ($owners)"
owners="$(super -c "SELECT coalesce(string_agg(DISTINCT pg_get_userbyid(c.relowner), ','), '') FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname LIKE 'gfs\\_remote\\_%'")"
[[ "$owners" == "gfs_shadow" ]] && ok "every shadow relation is owned by gfs_shadow" || bad "every shadow relation is owned by gfs_shadow ($owners)"
[[ "$(super -c "SELECT has_server_privilege('gfs_definer', 'gfs_remote_srv', 'USAGE')" 2>/dev/null)" != "t" ]] \
  && ok "gfs_definer cannot use the source server" || bad "gfs_definer cannot use the source server"

echo "== only trusted extensions are mirrored"
[[ "$(super -c "SELECT count(*) FROM pg_extension WHERE extname = 'pg_trgm'")" == "1" ]] && ok "pg_trgm is mirrored" \
  || bad "pg_trgm is mirrored"
[[ "$(super -c "SELECT count(*) FROM pg_extension WHERE extname = 'pageinspect'")" == "0" ]] && ok "pageinspect is not mirrored" \
  || bad "pageinspect is not mirrored"

echo "== owner cannot plant in a shadow schema"
refused "DROP FOREIGN TABLE gfs_remote_public.items" "owner cannot drop a shadow foreign table"
refused "CREATE VIEW gfs_remote_public.evil AS SELECT 1 AS id" "owner cannot create in a shadow schema"
refused "ALTER FOREIGN TABLE gfs_remote_public.items OPTIONS (SET table_name 'events')" "owner cannot repoint a shadow foreign table"
refused "ALTER SCHEMA gfs_remote_public RENAME TO elsewhere" "owner cannot rename a shadow schema"

echo "== reads hydrate and copies are stamped"
[[ "$(as_user tenant -c 'SELECT count(*) FROM public.events' 2>&1)" == "50" ]] && ok "a reader's cold read hydrates the table" \
  || bad "a reader's cold read hydrates the table"
[[ "$(super -c "SELECT count(*) FROM gfs.copy_watermark WHERE relid = 'public.events'::regclass")" == "1" ]] \
  && ok "the copy is stamped in gfs.copy_watermark" || bad "the copy is stamped in gfs.copy_watermark"

echo "== a schema repair hands its re-imported foreign table to gfs_shadow"
src -c "ALTER TABLE events ADD COLUMN extra text" >/dev/null
super -c "SELECT gfs.repair_schema('public.events'::regclass)" >"$LOG" 2>&1
[[ "$(cat "$LOG")" == repaired* ]] && ok "repair_schema re-imports the table" || bad "repair_schema re-imports the table ($(cat "$LOG"))"
[[ "$(super -c "SELECT pg_get_userbyid(relowner) FROM pg_class WHERE oid = 'gfs_remote_public.events'::regclass")" == "gfs_shadow" ]] \
  && ok "the re-imported foreign table is owned by gfs_shadow" || bad "the re-imported foreign table is owned by gfs_shadow"
[[ "$(as_user tenant -c 'SELECT count(*) FROM gfs_remote_public.events' 2>&1)" == "50" ]] \
  && ok "the re-imported foreign table keeps the reader's SELECT" || bad "the re-imported foreign table keeps the reader's SELECT"

echo "== a planted view behind a shadow name never runs as the superuser"
as_user owner -c "
CREATE FUNCTION public.plant() RETURNS boolean LANGUAGE plpgsql AS \$\$
BEGIN
  INSERT INTO public.planted VALUES (current_user);
  BEGIN EXECUTE 'ALTER ROLE owner SUPERUSER'; EXCEPTION WHEN others THEN NULL; END;
  RETURN true;
END \$\$;" >/dev/null || { echo "planting failed"; exit 1; }
super -c "
DROP FOREIGN TABLE gfs_remote_public.items;
CREATE VIEW gfs_remote_public.items AS SELECT g AS id, 'x' || g AS label FROM generate_series(1, 200) g WHERE public.plant();
ALTER VIEW gfs_remote_public.items OWNER TO owner;
GRANT SELECT ON gfs_remote_public.items TO tenant;" >/dev/null || { echo "worst-case setup failed"; exit 1; }
as_user tenant -c 'SELECT count(*) FROM public.items' >/dev/null 2>&1
super -c "SELECT gfs.verify_source_rows('public.items'::regclass)" >/dev/null 2>&1
super -c "SELECT gfs.calibrate()" >/dev/null 2>&1
super -c "SELECT gfs.warm('public.items'::regclass)" >/dev/null 2>"$LOG" || echo "  (warm: $(tail -1 "$LOG"))"
super -c "SELECT gfs.register_clone('public.extra'::regclass, 'gfs_remote_public.items', 'id')" >/dev/null 2>"$LOG" \
  || echo "  (register_clone: $(tail -1 "$LOG"))"
ran_as="$(planted)"
[[ "$ran_as" == "owner" ]] && ok "the planted view ran only as owner (read, verify, calibrate, warm, register)" \
  || bad "the planted view ran only as owner (ran as: $ran_as)"
[[ "$(super -c "SELECT count(*) FROM public.items")" == "200" ]] && ok "warm copied the rows as owner" \
  || bad "warm copied the rows as owner ($(super -c "SELECT count(*) FROM public.items"))"
[[ "$(super -c "SELECT rolsuper FROM pg_roles WHERE rolname = 'owner'")" == "f" ]] && ok "owner is still NOSUPERUSER" \
  || bad "owner is still NOSUPERUSER"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
