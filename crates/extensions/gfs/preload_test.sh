#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:17}"
RUN="gfs-preloadtest-$$"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f -v "$RUN-default" "$RUN-chosen" "$RUN-altered" >/dev/null 2>&1; }
trap cleanup EXIT
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
sql(){ local name="$1"; shift; docker exec "$name" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -h 127.0.0.1 -c "$@"; }
start(){ local name="$1"; shift; docker run -d --name "$name" -e POSTGRES_PASSWORD=pw "$GFS_IMAGE" "$@" >/dev/null && ready "$name"; }

echo "== $GFS_IMAGE"
start "$RUN-default" -c listen_addresses='*' || { echo "start failed"; exit 1; }
[[ "$(sql "$RUN-default" 'SHOW shared_preload_libraries')" == "pg_stat_statements" ]] \
  && ok "a server with no preload configured preloads pg_stat_statements" \
  || bad "a server with no preload configured preloads pg_stat_statements"
[[ "$(sql "$RUN-default" 'SHOW pg_stat_statements.track_utility')" == "off" ]] \
  && ok "utility statements, which can carry passwords, are not recorded" \
  || bad "utility statements, which can carry passwords, are not recorded"
sql "$RUN-default" 'CREATE EXTENSION pg_stat_statements' >/dev/null
[[ "$(sql "$RUN-default" 'SELECT count(*) > 0 FROM pg_stat_statements')" == "t" ]] \
  && ok "pg_stat_statements answers once created" \
  || bad "pg_stat_statements answers once created"

start "$RUN-chosen" -c "shared_preload_libraries=" || { echo "start failed"; exit 1; }
[[ "$(sql "$RUN-chosen" 'SHOW shared_preload_libraries')" == "" ]] \
  && ok "a preload given on the command line is kept" \
  || bad "a preload given on the command line is kept"

start "$RUN-altered" || { echo "start failed"; exit 1; }
sql "$RUN-altered" "ALTER SYSTEM SET shared_preload_libraries = 'auto_explain'" >/dev/null
docker restart "$RUN-altered" >/dev/null && ready "$RUN-altered"
[[ "$(sql "$RUN-altered" 'SHOW shared_preload_libraries')" == "auto_explain" ]] \
  && ok "a preload set by ALTER SYSTEM is kept across a restart" \
  || bad "a preload set by ALTER SYSTEM is kept across a restart"

echo "passed $PASS, failed $FAIL"
[[ $FAIL -eq 0 ]]
