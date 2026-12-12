# DuckDB 2.0 served over Quack, for GFS's `duckdb-server` provider.
#
#   docker build -t gfs-duckdb-server:2.0 crates/extensions/duckdb-server
#
# Why not run the official `duckdb/duckdb` image directly:
#   * it is distroless, and GFS runs every in-instance command through `sh -c`
#     (schema capture, the pre-snapshot CHECKPOINT, `gfs query` in-instance);
#   * it does not ship the `quack` extension, which would otherwise be
#     downloaded on first use -- a database server should not need the
#     internet to start, and should start the same way every time.
# So this copies the official 2.0.0 binary (pinned by index digest) onto a
# small image with a shell, and installs quack + httpfs (the Quack client's
# transport) at build time into a fixed directory any uid can read.
#
# Quack became stable in DuckDB 2.0. Earlier quack builds either lack the
# protocol (<= 1.5.1) or speak a protocol 2.0 cannot read (1.5.2-1.5.6), so
# this image is 2.0-only on purpose.
FROM duckdb/duckdb:2.0.0@sha256:453caf4f1c445ee8363acaa6cd383751396d2eae0d02f362ada64d87267a4221 AS duckdb

FROM debian:12-slim
COPY --from=duckdb /duckdb /usr/local/bin/duckdb
# The official image's CA bundle path; quack's client side uses it for TLS.
COPY --from=duckdb /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
ENV SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt

ENV GFS_DUCKDB_EXTENSIONS=/opt/duckdb/extensions
RUN set -eux; \
    duckdb -c "SET extension_directories=['${GFS_DUCKDB_EXTENSIONS}']; INSTALL quack; INSTALL httpfs; LOAD quack; LOAD httpfs;"; \
    chmod -R a+rX /opt/duckdb; \
    mkdir -p /var/lib/duckdb

COPY gfs-duckdb-serve gfs-duckdb-sql /usr/local/bin/
RUN chmod 0755 /usr/local/bin/gfs-duckdb-serve /usr/local/bin/gfs-duckdb-sql

EXPOSE 9494
VOLUME /var/lib/duckdb
CMD ["gfs-duckdb-serve"]
