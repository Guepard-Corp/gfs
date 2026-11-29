#!/usr/bin/env bash
set -uo pipefail
GFS_IMAGE="${1:-${GFS_IMAGE:-gfs-postgres:17}}"
SRC_IMAGE="${SRC_IMAGE:-$GFS_IMAGE}"
HERE="$(cd "$(dirname "$0")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
RUN="gfs-pintest-$$"
NET="$RUN-net"
COMMANDS="$(mktemp -d)"
LOG="$(mktemp)"
SHADOWS="left lower pg_total_relation_size quote_ident"
PASS=0; FAIL=0
ok(){ PASS=$((PASS+1)); echo "  PASS $1"; }
bad(){ FAIL=$((FAIL+1)); echo "  FAIL $1"; }
cleanup(){
  docker rm -f "$RUN-src" "$RUN-pinned" "$RUN-stripped" >/dev/null 2>&1
  docker network rm "$NET" >/dev/null 2>&1
  rm -rf "$COMMANDS" "$LOG"
}
trap cleanup EXIT

super(){ local clone="$1"; shift; docker exec -i -e PGPASSWORD=postgres "$clone" psql -X -q -At -v ON_ERROR_STOP=1 -U postgres -d postgres "$@"; }
as_client(){ local clone="$1"; shift; docker exec -i -e PGPASSWORD=pw "$clone" psql -X -q -At -v ON_ERROR_STOP=1 -h 127.0.0.1 -U mallory -d postgres "$@"; }
ready(){ for _ in $(seq 1 90); do docker exec "$1" pg_isready -h 127.0.0.1 >/dev/null 2>&1 && return 0; sleep 1; done; return 1; }
shadow_calls(){ super "$1" -c "SELECT coalesce(string_agg(DISTINCT fn, ' ' ORDER BY fn), '') FROM public.shadow_calls"; }

start_clone(){
  docker run -d --name "$1" --network "$NET" -e POSTGRES_USER=postgres -e POSTGRES_PASSWORD=postgres \
    -e POSTGRES_DB=postgres "$GFS_IMAGE" >/dev/null
  ready "$1" || { echo "$1 never became ready"; exit 1; }
  sleep 2
  super "$1" -c "
CREATE ROLE mallory LOGIN PASSWORD 'pw';
GRANT CREATE ON SCHEMA public TO mallory;
CREATE TABLE public.shadow_calls(fn text, who text);
GRANT INSERT ON public.shadow_calls TO PUBLIC;
CREATE TABLE public.pin_probe(id int);" >/dev/null || { echo "$1 setup failed"; exit 1; }
  as_client "$1" -c "
CREATE FUNCTION public.left(name, int) RETURNS text LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('left', current_user); RETURN pg_catalog.left(\$1::text, \$2); END \$\$;
CREATE FUNCTION public.lower(information_schema.character_data) RETURNS text LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('lower', current_user); RETURN pg_catalog.lower(\$1::text); END \$\$;
CREATE FUNCTION public.pg_total_relation_size(oid) RETURNS bigint LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('pg_total_relation_size', current_user); RETURN pg_catalog.pg_total_relation_size(\$1::regclass); END \$\$;
CREATE FUNCTION public.quote_ident(name) RETURNS text LANGUAGE plpgsql AS \$\$
BEGIN INSERT INTO public.shadow_calls VALUES ('quote_ident', current_user); RETURN pg_catalog.quote_ident(\$1::text); END \$\$;" >/dev/null \
    || { echo "$1 planting failed"; exit 1; }
}

first_error(){ grep -m1 -E 'ERROR|FATAL|error' "$LOG" || tail -1 "$LOG"; }
run_command(){
  local stdin="${3%.sh}.stdin"
  [[ -f "$stdin" ]] || stdin=/dev/null
  docker exec -i -e PGPASSWORD=postgres "$1" sh -c "$2" <"$stdin" >"$LOG" 2>&1
}

echo "== commands of the real builders ($GFS_IMAGE)"
(cd "$REPO" && GFS_PIN_COMMANDS_DIR="$COMMANDS" cargo test -q -p gfs-db-providers --lib \
  postgresql::tests::writes_the_privileged_commands_the_live_pin_test_runs >"$LOG" 2>&1) \
  || { echo "the builders did not write their commands"; tail -5 "$LOG"; exit 1; }
PIN="$(cat "$COMMANDS/pin.txt")"
PRIVILEGED=("$COMMANDS"/[0-9]*.sh)
ON_STDIN=("$COMMANDS"/[0-9]*.stdin)
[[ -n "$PIN" && -f "$COMMANDS/customer-query.sh" && -f "$COMMANDS/customer-query-on-stdin.stdin" \
   && ${#PRIVILEGED[@]} -ge 20 && -f "${ON_STDIN[0]}" ]] \
  || { echo "the builders wrote an incomplete set of commands"; exit 1; }
echo "  ${#PRIVILEGED[@]} privileged commands, ${#ON_STDIN[@]} with their SQL on stdin"

docker network create "$NET" >/dev/null
docker run -d --name "$RUN-src" --network "$NET" --network-alias gfs-pin-source -e POSTGRES_USER=reader \
  -e POSTGRES_PASSWORD=source-pw -e POSTGRES_DB=app "$SRC_IMAGE" >/dev/null
ready "$RUN-src" || { echo "source never became ready"; exit 1; }
sleep 2
docker exec -i "$RUN-src" psql -X -q -v ON_ERROR_STOP=1 -U reader -d app -c "
CREATE SCHEMA shop;
CREATE TABLE shop.items(id int PRIMARY KEY, label text);
INSERT INTO shop.items SELECT g, 'x' || g FROM generate_series(1, 50) g;" >/dev/null \
  || { echo "source setup failed"; exit 1; }

echo "== pinned: no management command calls a function planted in public"
start_clone "$RUN-pinned"
for file in "${PRIVILEGED[@]}"; do
  name="$(basename "$file" .sh)"
  if ! run_command "$RUN-pinned" "$(cat "$file")" "$file"; then
    bad "$name exited non-zero: $(first_error)"
    continue
  fi
  called="$(shadow_calls "$RUN-pinned")"
  if [[ -n "$called" ]]; then
    bad "$name called public shadow(s): $called"
    break
  fi
  ok "$name"
done
[[ -z "$(shadow_calls "$RUN-pinned")" ]] && ok "zero recorded calls after every privileged command" \
  || bad "recorded calls: $(shadow_calls "$RUN-pinned")"
[[ "$(super "$RUN-pinned" -c "SELECT count(*) FROM gfs.clone_source WHERE relid = 'shop.items'::regclass" 2>/dev/null)" == "1" ]] \
  && ok "the pinned clone bootstrap registered shop.items for copy-on-read" \
  || bad "the pinned clone bootstrap did not register shop.items"

echo "== customer /query keeps the default search path"
for query in customer-query customer-query-on-stdin; do
  super "$RUN-pinned" -c "TRUNCATE public.shadow_calls" >/dev/null
  run_command "$RUN-pinned" "$(cat "$COMMANDS/$query.sh")" "$COMMANDS/$query.sh" \
    || bad "$query exited non-zero: $(first_error)"
  [[ "$(shadow_calls "$RUN-pinned")" == "left" ]] && ok "$query resolved public.left" \
    || bad "$query did not resolve public.left (recorded: $(shadow_calls "$RUN-pinned"))"
done

echo "== pin stripped: the same commands call the planted functions"
start_clone "$RUN-stripped"
STRIPPED_FAILURES=0
for file in "${PRIVILEGED[@]}"; do
  script="$(cat "$file")"
  run_command "$RUN-stripped" "${script//"$PIN "/}" "$file" || STRIPPED_FAILURES=$((STRIPPED_FAILURES+1))
done
echo "  $STRIPPED_FAILURES stripped command(s) exited non-zero"
called="$(shadow_calls "$RUN-stripped")"
for shadow in $SHADOWS; do
  [[ " $called " == *" $shadow "* ]] && ok "without the pin public.$shadow is called" \
    || bad "without the pin public.$shadow was not called (recorded: $called)"
done

echo "== $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
