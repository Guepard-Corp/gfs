#!/bin/sh
# Start Postgres with TLS available, then hand off to the stock entrypoint.
#
# TLS is offered, not forced: pg_hba is node-controlled (the startup seal), and
# kube-proxy SNATs NodePort traffic, so pg_hba cannot tell an internet client
# from an in-cluster one anyway. Encryption is enforced by the client —
# connection strings carry sslmode=require.
#
# Cert: a mounted pair wins (GFS_TLS_CERT_FILE/GFS_TLS_KEY_FILE, e.g. a wildcard
# for verify-full); otherwise a per-container self-signed one, which is what
# sslmode=require needs. Never baked into the image, so no shared private key.
set -eu

case "${1:-}" in
  -*) ;;
  postgres) shift ;;
  *)
    [ "$(id -u)" = 0 ] && [ -n "${GFS_RUN_AS:-}" ] && exec gosu "$GFS_RUN_AS" docker-entrypoint.sh "$@"
    exec docker-entrypoint.sh "$@"
    ;;
esac

if [ -z "${GFS_EXTENSIONS_READY:-}" ]; then
  gfs-unpack-extensions.sh
  if [ "$(id -u)" = 0 ] && [ -n "${GFS_RUN_AS:-}" ]; then
    export GFS_EXTENSIONS_READY=1
    exec gosu "$GFS_RUN_AS" "$0" postgres "$@"
  fi
fi

dir=/var/lib/gfs-tls
[ "$(id -u)" = 0 ] || dir="${TMPDIR:-/tmp}/gfs-tls"
mkdir -p "$dir"

crt="${GFS_TLS_CERT_FILE:-/etc/gfs-tls/tls.crt}"
key="${GFS_TLS_KEY_FILE:-/etc/gfs-tls/tls.key}"
if [ -r "$crt" ] && [ -r "$key" ]; then
  cp "$crt" "$dir/server.crt"
  cp "$key" "$dir/server.key"
else
  openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -subj "/CN=${GFS_TLS_CN:-gfs-postgres}" \
    -keyout "$dir/server.key" -out "$dir/server.crt" >/dev/null 2>&1
fi
chmod 0644 "$dir/server.crt"
chmod 0600 "$dir/server.key"
# Postgres refuses a key not owned by its own user (or root with 0640).
[ "$(id -u)" = 0 ] && chown postgres:postgres "$dir/server.crt" "$dir/server.key"

preload_configured() {
  for arg in "$@"; do
    case "$arg" in shared_preload_libraries=*) return 0 ;; esac
  done
  data="${PGDATA:-/var/lib/postgresql/data}"
  for conf in "$data/postgresql.auto.conf" "$data/postgresql.conf"; do
    [ -r "$conf" ] && grep -Eq '^[[:space:]]*shared_preload_libraries[[:space:]]*=' "$conf" && return 0
  done
  return 1
}

# The default of managed PostgreSQL services, so CREATE EXTENSION pg_stat_statements needs no restart.
# Utility statements stay out of it: before PostgreSQL 16 their literals, passwords included, are kept verbatim.
if ! preload_configured "$@"; then
  set -- "$@" -c shared_preload_libraries=pg_stat_statements -c pg_stat_statements.track_utility=off
fi

exec docker-entrypoint.sh postgres "$@" \
  -c ssl=on \
  -c "ssl_cert_file=$dir/server.crt" \
  -c "ssl_key_file=$dir/server.key"
