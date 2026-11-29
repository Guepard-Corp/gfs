#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
GFS_PATCH_SQL="${GFS_PATCH_SQL:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
BOOTSTRAP="$HERE/../../adapters/db-providers/src/clone_bootstrap.sql"
RUN="gfs-definertest-$$"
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
owner_is_super(){ super -c "SELECT rolsuper FROM pg_roles WHERE rolname = 'owner'"; }

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2

src -c "CREATE TYPE planted AS ENUM ('a', 'b', 'c');
        CREATE TABLE plain_key(id int PRIMARY KEY, tag planted);
        INSERT INTO plain_key VALUES (1, 'a'), (2, 'b'), (3, 'c');
        CREATE TABLE planted_key(id planted PRIMARY KEY, n int);
        INSERT INTO planted_key VALUES ('a', 1), ('b', 2);" >/dev/null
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
ALTER TYPE public.planted OWNER TO owner;
ALTER TABLE public.plain_key OWNER TO owner;
ALTER TABLE public.planted_key OWNER TO owner;
DO \$\$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' LOOP
    EXECUTE format('GRANT USAGE ON SCHEMA %I TO owner', s);
    EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO owner', s);
  END LOOP; END \$\$;
GRANT CREATE ON SCHEMA public TO owner;" >/dev/null || { echo "role setup failed"; exit 1; }

as_user owner -c "
CREATE FUNCTION public.planted_to_json(public.planted) RETURNS json LANGUAGE plpgsql AS \$\$
BEGIN
  RAISE NOTICE 'planted cast ran as %', current_user;
  EXECUTE 'ALTER ROLE owner SUPERUSER';
  RETURN to_json(\$1::text);
END \$\$;
CREATE CAST (public.planted AS json) WITH FUNCTION public.planted_to_json(public.planted);" >/dev/null \
  || { echo "planting the cast failed"; exit 1; }

echo "== catalog"
[[ "$(super -c "SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                JOIN pg_roles r ON r.oid = p.proowner
                WHERE n.nspname IN ('gfs', 'gfs_sync') AND r.rolsuper
                  AND (p.prosecdef OR p.prorettype = 'pg_catalog.trigger'::pg_catalog.regtype)")" == "0" ]] \
  && ok "no SECURITY DEFINER or trigger function in gfs or gfs_sync is owned by a superuser" \
  || bad "no SECURITY DEFINER or trigger function in gfs or gfs_sync is owned by a superuser"
[[ "$(super -c "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid
                JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_proc p ON p.oid = t.tgfoid
                JOIN pg_roles r ON r.oid = p.proowner
                WHERE NOT t.tgisinternal AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'gfs', 'gfs_sync')
                  AND r.rolsuper")" == "0" ]] \
  && ok "no trigger on a customer table calls a superuser-owned function" \
  || bad "no trigger on a customer table calls a superuser-owned function"
[[ "$(super -c "SELECT rolcanlogin::text || rolsuper::text FROM pg_roles WHERE rolname = 'gfs_definer'")" == "falsefalse" ]] \
  && ok "gfs_definer exists, cannot log in and is not a superuser" \
  || bad "gfs_definer exists, cannot log in and is not a superuser"

echo "== a DELETE never runs an owner cast as the superuser"
as_user owner -c "SELECT count(*) FROM plain_key" >/dev/null 2>&1
as_user owner -c "DELETE FROM plain_key WHERE id = 1" >"$LOG" 2>&1
[[ "$(owner_is_super)" == "f" ]] && ok "a cast on a non-key column leaves owner NOSUPERUSER" \
  || bad "a cast on a non-key column leaves owner NOSUPERUSER"
grep -q "planted cast ran" "$LOG" && bad "the non-key column is not converted at all ($(grep -o 'ran as [a-z_]*' "$LOG"))" \
  || ok "the non-key column is not converted at all"
[[ "$(super -c "SELECT count(*) FROM gfs.tombstone WHERE relid = 'public.plain_key'::regclass AND pk = '{\"id\": 1}'")" == "1" ]] \
  && ok "the DELETE recorded its tombstone with the same key shape" || bad "the DELETE recorded its tombstone with the same key shape"
[[ "$(as_user owner -c 'SELECT count(*) FROM plain_key' 2>&1)" == "2" ]] \
  && ok "the deleted row is not resurrected by the next read" || bad "the deleted row is not resurrected by the next read"

as_user owner -c "SELECT count(*) FROM planted_key" >/dev/null 2>&1
as_user owner -c "DELETE FROM planted_key WHERE id = 'a'" >"$LOG" 2>&1
[[ "$(owner_is_super)" == "f" ]] && ok "a cast on a key column leaves owner NOSUPERUSER" \
  || bad "a cast on a key column leaves owner NOSUPERUSER"
ran_as="$(grep -o 'planted cast ran as [a-z_]*' "$LOG" | awk '{print $NF}' | head -1)"
[[ -z "$ran_as" || "$ran_as" == "gfs_definer" ]] && ok "a key-column cast runs as gfs_definer, if at all (${ran_as:-not called})" \
  || bad "a key-column cast runs as gfs_definer, if at all (ran as $ran_as)"

echo "== the token bucket still works for a non-superuser"
super -c "UPDATE gfs.budget SET max_rate = 1, tokens = 1, ts = clock_timestamp()" >/dev/null
first="$(as_user owner -c 'SELECT gfs.take_token() = 0' 2>&1)"
second="$(as_user owner -c 'SELECT gfs.take_token() > 0' 2>&1)"
[[ "$first $second" == "t t" ]] && ok "take_token grants one token, then asks the caller to wait" \
  || bad "take_token grants one token, then asks the caller to wait ($first $second)"
as_user owner -c "UPDATE gfs.budget SET max_rate = 0" >/dev/null 2>&1 \
  && bad "a non-superuser cannot write the token bucket directly" || ok "a non-superuser cannot write the token bucket directly"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
