#!/usr/bin/env bash
set -uo pipefail
PG_MAJOR="${1:-17}"
GFS_IMAGE="${GFS_IMAGE:-gfs-postgres:$PG_MAJOR}"
MOUNT=/var/lib/postgresql/data
EXT_DIR="$MOUNT/.guepard_extensions"
RUN="gfs-exttest-$$"
VOL="$RUN-vol"
WORK="$(mktemp -d)"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){ docker rm -f "$RUN-build" "$RUN-db" >/dev/null 2>&1; docker volume rm "$VOL" >/dev/null 2>&1; rm -rf "$WORK"; }
trap cleanup EXIT

super(){ docker exec -i "$RUN-db" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$RUN-db" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
start_db(){
  docker rm -f "$RUN-db" >/dev/null 2>&1
  docker run -d --name "$RUN-db" "$@" -e POSTGRES_PASSWORD=pw -e PGDATA="$MOUNT" -v "$VOL:$MOUNT" "$GFS_IMAGE" >/dev/null
}
postgres_uid(){ docker exec "$RUN-db" sh -c 'stat -c %u "/proc/$(head -1 "$PGDATA/postmaster.pid")"'; }
exited(){ for _ in $(seq 1 30); do [ "$(docker inspect -f '{{.State.Status}}' "$RUN-db" 2>/dev/null)" = exited ] && return 0; sleep 1; done; return 1; }
on_volume(){ docker run --rm -i -v "$VOL:$MOUNT" --entrypoint sh "$GFS_IMAGE" -c "$1"; }
record(){
  on_volume "mkdir -p $EXT_DIR && cat > $EXT_DIR/installed.json" <<JSON
{"version":1,"extensions":[{"name":"vector","version":"$VERSION","archive":"$1","sha256":"$SHA256"}]}
JSON
}
refuses_to_start(){
  local name="$1" message="$2"; shift 2
  start_db "$@"
  if exited && [ "$(docker inspect -f '{{.State.ExitCode}}' "$RUN-db")" != 0 ] \
     && docker logs "$RUN-db" 2>&1 | grep -q "gfs-unpack-extensions: .*$message"; then
    ok "$name"
  else
    bad "$name"; docker logs "$RUN-db" 2>&1 | tail -5
  fi
}

echo "== build a vector archive from $GFS_IMAGE"
docker run -d --name "$RUN-build" --user root --entrypoint sleep "$GFS_IMAGE" 900 >/dev/null
docker exec "$RUN-build" sh -c "apt-get update -qq && apt-get install -y -qq --no-install-recommends postgresql-$PG_MAJOR-pgvector" >"$WORK/apt.log" 2>&1 \
  || { echo "pgvector install failed"; tail -5 "$WORK/apt.log"; exit 1; }
VERSION="$(docker exec "$RUN-build" dpkg-query -W -f '${Version}' "postgresql-$PG_MAJOR-pgvector" | sed 's/-.*//')"
ARCHIVE="vector-$VERSION.tar.zst"
docker diff "$RUN-build" | sed -n 's/^[AC] \///p' \
  | grep -Ev '^(var/lib/apt|var/lib/dpkg|var/cache|var/log|usr/share/doc|usr/share/man|tmp|root|run)(/|$)' >"$WORK/paths"
docker exec -i "$RUN-build" sh -c 'tar -C / --no-recursion -cf - -T - | zstd -q -19' <"$WORK/paths" >"$WORK/$ARCHIVE" \
  || { echo "archive build failed"; exit 1; }
docker rm -f "$RUN-build" >/dev/null
SHA256="$(shasum -a 256 "$WORK/$ARCHIVE" | cut -d' ' -f1)"
echo "   $ARCHIVE $(wc -c <"$WORK/$ARCHIVE" | tr -d ' ') bytes, $(wc -l <"$WORK/paths" | tr -d ' ') paths"

echo "== a volume without .guepard_extensions starts as before"
docker volume create "$VOL" >/dev/null
start_db
if ready; then ok "starts without an extensions directory"; else bad "starts without an extensions directory"; docker logs "$RUN-db" 2>&1 | tail -5; exit 1; fi
super -c "CREATE EXTENSION vector" >/dev/null 2>&1 && bad "vector is absent from the image" || ok "vector is absent from the image"

echo "== a recorded archive is unpacked before postgres starts"
on_volume "mkdir -p $EXT_DIR && cat > $EXT_DIR/$ARCHIVE" <"$WORK/$ARCHIVE"
record "$ARCHIVE"
start_db
ready || { bad "starts with a recorded archive"; docker logs "$RUN-db" 2>&1 | tail -5; exit 1; }
super -c "CREATE EXTENSION vector" >/dev/null 2>"$WORK/err" || tail -2 "$WORK/err"
[ "$(super -c "SELECT '[1,2,3]'::vector")" = "[1,2,3]" ] && ok "vector answers after CREATE EXTENSION" || bad "vector answers after CREATE EXTENSION"
start_db
ready || { bad "restarts on the same volume"; docker logs "$RUN-db" 2>&1 | tail -5; exit 1; }
[ "$(super -c "SELECT '[1,2,3]'::vector")" = "[1,2,3]" ] && ok "vector answers in a re-created container" || bad "vector answers in a re-created container"

echo "== a container handed GFS_RUN_AS unpacks as root, then runs postgres as that user"
on_volume "chown -R 1234:1234 $MOUNT"
start_db -e GFS_RUN_AS=1234:1234
ready || { bad "starts as root with GFS_RUN_AS"; docker logs "$RUN-db" 2>&1 | tail -5; exit 1; }
[ "$(postgres_uid)" = 1234 ] && ok "postgres runs as the GFS_RUN_AS user" || bad "postgres runs as the GFS_RUN_AS user"
[ "$(super -c "SELECT '[1,2,3]'::vector")" = "[1,2,3]" ] && ok "vector answers under GFS_RUN_AS" || bad "vector answers under GFS_RUN_AS"
[ "$(docker run --rm -e GFS_RUN_AS=1234:1234 "$GFS_IMAGE" id -u)" = 1234 ] && ok "another command runs as the GFS_RUN_AS user" || bad "another command runs as the GFS_RUN_AS user"
[ -z "$(on_volume "find $MOUNT -user 0 | head -1")" ] && ok "nothing on the volume belongs to root" || bad "nothing on the volume belongs to root"

echo "== a container that does not start as root cannot load extensions"
refuses_to_start "a non-root start with a recorded archive fails" "must start as root" --user 1234:1234
on_volume "printf '{\"version\":1,\"extensions\":[]}' > $EXT_DIR/installed.json && chown 1234:1234 $EXT_DIR/installed.json"
start_db --user 1234:1234
ready && ok "a non-root start without a recorded archive works" || { bad "a non-root start without a recorded archive works"; docker logs "$RUN-db" 2>&1 | tail -5; }
record "$ARCHIVE"

echo "== a broken record stops the start"
docker rm -f "$RUN-db" >/dev/null 2>&1
on_volume "printf corrupt >> $EXT_DIR/$ARCHIVE"
refuses_to_start "a corrupt archive fails the start" "is corrupt"
on_volume "rm $EXT_DIR/$ARCHIVE"
refuses_to_start "a missing archive fails the start" "is missing"
record "../$ARCHIVE"
refuses_to_start "an archive name outside the directory is refused" "refused archive name"
on_volume "printf '{' > $EXT_DIR/installed.json"
refuses_to_start "an unreadable installed.json fails the start" "invalid"

echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
