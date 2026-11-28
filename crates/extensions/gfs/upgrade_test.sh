#!/usr/bin/env bash
set -uo pipefail
OLD_IMAGE="${OLD_IMAGE:-gfs-postgres:17}"
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
SRC_IMAGE="${SRC_IMAGE:-postgres:17}"
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
OLD_BOOTSTRAP="${OLD_BOOTSTRAP:-}"
BOOTSTRAP="$REPO/crates/adapters/db-providers/src/clone_bootstrap.sql"
UPGRADE="$HERE/src/sql/upgrade_0_5_4.sql"
RUN="gfs-upgradetest-$$"
LOG="$(mktemp)"
WORK="$(mktemp -d)"
NET="$RUN-net"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f -v "$RUN-src" "$RUN-clone" "$RUN-fresh" >/dev/null 2>&1; docker volume rm "$RUN-data" >/dev/null 2>&1
           docker network rm "$NET" >/dev/null 2>&1; rm -rf "$LOG" "$WORK"; }
trap cleanup EXIT

src(){ docker exec -i "$RUN-src" psql -X -q -At -v ON_ERROR_STOP=1 -U reader -d app "$@"; }
on(){ local box="$1"; shift; docker exec -i "$box" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
as_user(){ local box="$1" user="$2"; shift 2; docker exec -i -e PGPASSWORD=pw "$box" psql -X -q -At -v ON_ERROR_STOP=1 -h 127.0.0.1 -U "$user" -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }

bootstrap(){
  local box="$1" file="$2" conn="host=$RUN-src port=5432 dbname=app user=reader password=source-pw"
  docker exec "$RUN-src" pg_dump -U reader -d app --schema-only --no-owner --no-privileges | on "$box" >/dev/null 2>&1 \
    || { echo "schema replay failed on $box"; exit 1; }
  sed -e "s/__RHOST__/$RUN-src/g" -e "s/__RPORT__/5432/g" -e "s/__RDB__/app/g" -e "s/__RUSER__/reader/g" \
      -e "s/__RPASS__/source-pw/g" -e "s/__RSSLMODE_OPT__//g" -e "s|__CONN__|$conn|g" \
      -e "s/__SCHEMAS_ARRAY__/ARRAY['public']::text[]/g" "$file" | on "$box" >"$LOG" 2>&1 \
    || { echo "clone bootstrap failed on $box"; tail -5 "$LOG"; exit 1; }
  on "$box" -c "
CREATE ROLE owner LOGIN PASSWORD 'pw';
CREATE ROLE tenant LOGIN PASSWORD 'pw';
ALTER TABLE public.items OWNER TO owner;
ALTER TABLE public.events OWNER TO owner;
GRANT SELECT ON public.items, public.events TO tenant;
DO \$\$ DECLARE s text; BEGIN
  FOR s IN SELECT nspname FROM pg_namespace WHERE nspname LIKE 'gfs\\_remote\\_%' LOOP
    EXECUTE format('GRANT USAGE ON SCHEMA %I TO owner, tenant', s);
    EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO owner, tenant', s);
    EXECUTE format('ALTER DEFAULT PRIVILEGES IN SCHEMA %I GRANT SELECT ON TABLES TO owner, tenant', s);
  END LOOP; END \$\$;
UPDATE gfs.cost SET negligible = 1e12, ceiling = 1e12;" >/dev/null || { echo "role setup failed on $box"; exit 1; }
}

catalog(){
  on "$1" -c "
SELECT 'fn ' || n.nspname || '.' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ') owner=' || pg_get_userbyid(p.proowner)
       || ' definer=' || p.prosecdef || ' config=' || coalesce(array_to_string(p.proconfig, ';'), '')
       || ' body=' || md5(p.prosrc) || ' acl=' || coalesce(array_to_string(p.proacl, ','), '')
       || ' member=' || EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
  FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname IN ('gfs', 'gfs_sync')
UNION ALL
SELECT 'rel ' || c.oid::regclass || ' owner=' || pg_get_userbyid(c.relowner) || ' acl=' || coalesce(array_to_string(c.relacl, ','), '')
  FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
 WHERE (n.nspname = 'gfs' OR n.nspname LIKE 'gfs\\_remote\\_%') AND c.relkind IN ('r', 'v', 'f')
UNION ALL
SELECT 'nsp ' || nspname || ' owner=' || pg_get_userbyid(nspowner) || ' acl=' || coalesce(array_to_string(nspacl, ','), '')
  FROM pg_namespace WHERE nspname IN ('gfs', 'gfs_ext', 'gfs_sync') OR nspname LIKE 'gfs\\_remote\\_%'
UNION ALL
SELECT 'ext ' || e.extname || ' in ' || n.nspname FROM pg_extension e JOIN pg_namespace n ON n.oid = e.extnamespace
 WHERE e.extname IN ('gfs', 'dblink', 'postgres_fdw')
UNION ALL
SELECT 'srv ' || srvname || ' ' || coalesce(array_to_string(ARRAY(SELECT o FROM unnest(srvoptions) o ORDER BY o), ';'), '')
       || ' acl=' || array_to_string(coalesce(srvacl, acldefault('S', srvowner)), ',') FROM pg_foreign_server
UNION ALL
SELECT 'role ' || rolname || ' login=' || rolcanlogin || ' super=' || rolsuper || ' inherit=' || rolinherit
  FROM pg_roles WHERE rolname IN ('gfs_definer', 'gfs_shadow')
ORDER BY 1"
}

docker network create "$NET" >/dev/null
docker volume create "$RUN-data" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" -e POSTGRES_USER=reader -e POSTGRES_PASSWORD=source-pw \
  -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres \
  -e PGDATA=/var/lib/postgresql/data/pgdata -v "$RUN-data:/var/lib/postgresql/data" "$OLD_IMAGE" >/dev/null
ready "$RUN-src" && ready "$RUN-clone" || { echo "containers never became ready"; exit 1; }
sleep 2
src -c "CREATE TABLE items(id int PRIMARY KEY, label text);
        INSERT INTO items SELECT g, 'x' || g FROM generate_series(1, 200) g;
        CREATE TABLE events(id int PRIMARY KEY, note text);
        INSERT INTO events SELECT g, 'e' || g FROM generate_series(1, 50) g;
        ANALYZE;" >/dev/null

if [[ -z "$OLD_BOOTSTRAP" ]]; then
  OLD_BOOTSTRAP="$WORK/old_bootstrap.sql"
  git -C "$REPO" show v0.5.3:crates/adapters/db-providers/src/clone_bootstrap.sql >"$OLD_BOOTSTRAP"
fi
echo "== a v0.5.3 clone in use"
bootstrap "$RUN-clone" "$OLD_BOOTSTRAP"
[[ "$(as_user "$RUN-clone" tenant -c 'SELECT count(*) FROM public.events' 2>&1)" == "50" ]] \
  && ok "the v0.5.3 clone hydrates a table" || bad "the v0.5.3 clone hydrates a table"
on "$RUN-clone" -c "INSERT INTO gfs.cached_predicate(relid, pred, queued) VALUES ('public.items'::regclass, '(label = ''x1''::text)', true)" >/dev/null
docker stop "$RUN-clone" >/dev/null && docker rm "$RUN-clone" >/dev/null

echo "== the same data directory restarted on the new image and upgraded"
docker run -d --name "$RUN-clone" --network "$NET" -e POSTGRES_PASSWORD=postgres \
  -e PGDATA=/var/lib/postgresql/data/pgdata -v "$RUN-data:/var/lib/postgresql/data" "$GFS_IMAGE" >/dev/null
ready "$RUN-clone" || { echo "the upgraded clone never became ready"; exit 1; }
sleep 2
on "$RUN-clone" <"$UPGRADE" >"$LOG" 2>&1 && ok "the upgrade applies" || bad "the upgrade applies ($(tail -3 "$LOG"))"
catalog "$RUN-clone" >"$WORK/first.txt"
on "$RUN-clone" <"$UPGRADE" >"$LOG" 2>&1 && ok "the upgrade applies a second time" || bad "the upgrade applies a second time ($(tail -3 "$LOG"))"
catalog "$RUN-clone" >"$WORK/second.txt"
diff -q "$WORK/first.txt" "$WORK/second.txt" >/dev/null && ok "the second run changes nothing" \
  || bad "the second run changes nothing ($(diff "$WORK/first.txt" "$WORK/second.txt" | head -5))"

echo "== the upgraded catalog equals a fresh clone's"
docker run -d --name "$RUN-fresh" --network "$NET" -e POSTGRES_PASSWORD=postgres "$GFS_IMAGE" >/dev/null
ready "$RUN-fresh" || { echo "the fresh clone never became ready"; exit 1; }
sleep 2
bootstrap "$RUN-fresh" "$BOOTSTRAP"
catalog "$RUN-fresh" >"$WORK/fresh.txt"
if diff "$WORK/fresh.txt" "$WORK/second.txt" >"$WORK/delta.txt"; then
  ok "every gfs function, grant, owner, extension schema and server option matches a fresh clone"
else
  bad "every gfs function, grant, owner, extension schema and server option matches a fresh clone"
  sed 's/^/      /' "$WORK/delta.txt" | head -40
fi

echo "== the upgraded clone behaves like a fresh one"
[[ "$(on "$RUN-clone" -c "SELECT count(*) FROM gfs.cached_predicate WHERE pred NOT LIKE '{%'")" == "0" ]] \
  && ok "SQL-text predicates are gone" || bad "SQL-text predicates are gone"
as_user "$RUN-clone" tenant -c "INSERT INTO gfs.copy_queue(relid, kind) VALUES ('public.items', 'resync')" >/dev/null 2>&1 \
  && bad "a reader cannot write gfs.copy_queue" || ok "a reader cannot write gfs.copy_queue"
on "$RUN-clone" -c "CREATE TABLE public.planted(who text); GRANT INSERT ON public.planted TO PUBLIC; GRANT CREATE ON SCHEMA public TO owner" >/dev/null
as_user "$RUN-clone" owner -c "
CREATE FUNCTION public.plant_truncate() RETURNS trigger LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.planted VALUES (current_user);
  BEGIN EXECUTE 'ALTER ROLE owner SUPERUSER'; EXCEPTION WHEN others THEN NULL; END; RETURN NULL; END \$\$;
CREATE TRIGGER plant_truncate BEFORE TRUNCATE ON public.items FOR EACH STATEMENT EXECUTE FUNCTION public.plant_truncate();
ALTER TABLE public.items ENABLE ALWAYS TRIGGER plant_truncate;" >/dev/null
on "$RUN-clone" -c "SELECT gfs.resync_table('public.items'::regclass, true)" >/dev/null 2>"$LOG" \
  || echo "  (resync: $(tail -1 "$LOG"))"
[[ "$(on "$RUN-clone" -c "SELECT string_agg(DISTINCT who, ',') FROM public.planted")" == "owner" && \
   "$(on "$RUN-clone" -c "SELECT rolsuper FROM pg_roles WHERE rolname = 'owner'")" == "f" ]] \
  && ok "a resync fires the owner's trigger as owner, and owner stays NOSUPERUSER" \
  || bad "a resync fires the owner's trigger as owner, and owner stays NOSUPERUSER"
[[ "$(as_user "$RUN-clone" tenant -c 'SELECT count(*) FROM public.items' 2>&1)" == "200" ]] \
  && ok "reads hydrate after the upgrade" || bad "reads hydrate after the upgrade ($(as_user "$RUN-clone" tenant -c 'SELECT count(*) FROM public.items' 2>&1 | tail -2))"

echo "== $PASS passed, $FAIL failed"
[[ $FAIL -eq 0 ]]
