# CLI: list providers (`gfs providers`)

List database providers and their supported versions in a scrollable table. The user exits the view with **Escape** or **q**.

## Table content

| database_provider | version | features |
|-------------------|---------|----------|
| postgres | 13, 14, 15, 16, 17, 18 | tls, schema, masking, auto-scaling, performance-profile, backup, import, replication, ai-agents |
| mysql | 8.0, 8.1 | tls, schema, masking, backup, import |
| mariadb | 10.6, 10.11, 11.x | tls, schema, masking, backup, import |
| clickhouse | 24.8.14.39 | schema, import |
| sqlite | 3 | schema, export, import |
| duckdb | 1.5, 2.0 | schema |
| duckdb-server | 2.0 | schema |

- **database_provider**: Identifier used in repo config (`environment.database_provider`).
- **version**: Supported major/minor versions; the CLI and compute adapter use these when resolving the image tag (e.g. `postgres:16`).
- **features**: Capabilities supported for that provider (e.g. TLS, schema handling, backup/restore). Exact support may depend on the compute adapter and runtime.

SQLite and DuckDB are the exception to everything below: each is an embedded engine linked into the binary, so it has no image, no container and no port, and `gfs init --database-provider sqlite|duckdb` needs no container runtime. The linked DuckDB is 2.0; it reads files of both 1.x and 2.0 and never upgrades a 1.x file, so a 1.x application keeps working on the database GFS versions. `duckdb-server` is DuckDB 2.0 serving one database over Quack (stable from 2.0; earlier Quack builds are not wire-compatible), run from a local `gfs-duckdb-server:2.0` image (built from `crates/extensions/duckdb-server`) when there is one, else from the published `ghcr.io/guepard-corp/gfs-duckdb-server:2.0-<gfs version>`.

By default, container images for the other providers are pulled from **Docker Hub** (e.g. `postgres:16`, `mysql:8.0`). Configuration may allow overriding the image registry or full image name for air-gapped or private-registry setups.

## Interaction

- Table is scrollable (vertical and horizontal if needed).
- Exit: **Escape** or **q**.
- Optional: column sorting or filter by provider/version (future enhancement).
