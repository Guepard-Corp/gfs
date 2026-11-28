#!/usr/bin/env bash
set -uo pipefail
PG_MAJOR="${1:-17}"
GFS_BIN="${GFS_BIN:-gfs}"
GFS_IMAGE="gfs-postgres:$PG_MAJOR"
EXT_DIR=/var/lib/postgresql/data/.guepard_extensions
RUN="gfs-extbranch-$$"
REPO="$(mktemp -d)"
WORK="$(mktemp -d)"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){
  docker rm -f "$RUN-build" >/dev/null 2>&1
  docker ps -a --format '{{.ID}}' | while read -r id; do
    docker inspect -f '{{range .Mounts}}{{.Source}} {{end}}' "$id" | grep -q "$REPO_REAL" && docker rm -f -v "$id" >/dev/null 2>&1
  done
  chmod -R u+w "$REPO" 2>/dev/null; rm -rf "$REPO" "$WORK"
}
trap cleanup EXIT
REPO_REAL="$(cd "$REPO" && pwd -P)"

gfs(){ (cd "$REPO" && "$GFS_BIN" "$@"); }
container(){ sed -n 's/^container_name *= *"\(.*\)"/\1/p' "$REPO/.gfs/config.toml"; }
ready(){ for _ in $(seq 1 90); do docker exec "$(container)" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
super(){ docker exec -i "$(container)" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
postgres_uid(){ docker exec "$(container)" sh -c 'stat -c %u "/proc/$(head -1 "$PGDATA/postmaster.pid")"'; }
put(){ docker exec -i -u "$RUN_AS" "$(container)" sh -c "mkdir -p $EXT_DIR && cat > $EXT_DIR/$1"; }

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

echo "== a repository runs postgres as the host user in a container started as root"
gfs init --database-provider postgres --database-version "$PG_MAJOR" . >"$WORK/init.log" 2>&1 \
  || { echo "gfs init failed"; tail -5 "$WORK/init.log"; exit 1; }
ready || { echo "database not ready"; docker inspect -f "{{.State.Status}} {{.State.ExitCode}}" "$(container)"; docker logs "$(container)" 2>&1 | tail -5; exit 1; }
RUN_AS="$(docker inspect -f '{{range .Config.Env}}{{println .}}{{end}}' "$(container)" | sed -n 's/^GFS_RUN_AS=//p')"
[ "$RUN_AS" = "$(id -u):$(id -g)" ] && ok "the container is handed the host user" || bad "the container is handed the host user ($RUN_AS)"
[ "$(postgres_uid)" = "$(id -u)" ] && ok "postgres runs as the host user" || bad "postgres runs as the host user"

echo "== vector is installed on the running database"
put "$ARCHIVE" <"$WORK/$ARCHIVE"
put installed.json <<JSON
{"version":1,"extensions":[{"name":"vector","version":"$VERSION","archive":"$ARCHIVE","sha256":"$SHA256"}]}
JSON
docker exec -u root "$(container)" gfs-unpack-extensions.sh || bad "the archive is unpacked in the running container"
super >/dev/null 2>"$WORK/err" <<SQL || { bad "vector is created and indexed"; tail -3 "$WORK/err"; }
CREATE EXTENSION vector;
CREATE TABLE items (id int PRIMARY KEY, embedding vector(3));
INSERT INTO items VALUES (1, '[1,2,3]'), (2, '[4,5,6]');
CREATE INDEX items_hnsw ON items USING hnsw (embedding vector_l2_ops);
SQL
gfs commit -m "vector installed" >"$WORK/commit.log" 2>&1 && ok "the database is committed" || { bad "the database is committed"; tail -5 "$WORK/commit.log"; }

echo "== a branch starts with the extension"
MAIN="$(container)"
gfs checkout -b feature >"$WORK/checkout.log" 2>&1 || { bad "the branch is checked out"; tail -5 "$WORK/checkout.log"; }
[ "$(container)" != "$MAIN" ] && ok "the branch runs in a new container" || bad "the branch runs in a new container"
ready && ok "the branch database starts" || { bad "the branch database starts"; docker logs "$(container)" 2>&1 | tail -5; }
[ "$(super -c "SET enable_seqscan = off; SELECT id FROM items ORDER BY embedding <-> '[1,2,3]' LIMIT 1")" = 1 ] \
  && ok "the branch answers a vector query" || bad "the branch answers a vector query"
[ "$(postgres_uid)" = "$(id -u)" ] && ok "postgres runs as the host user on the branch" || bad "postgres runs as the host user on the branch"
[ -z "$(find "$REPO" ! -user "$(id -u)" | head -1)" ] && ok "every file of the repository belongs to the host user" || bad "every file of the repository belongs to the host user"

echo "== $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
