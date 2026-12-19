//! Database provider catalogue.
//!
//! A provider describes how GFS talks to one database engine: how to reach it,
//! what versions and features it supports, how to read its schema, and — for
//! engines that run as a server — how to provision and drive an instance of it.
//!
//! Providers are deliberately independent of any compute runtime. The same
//! catalogue serves the Docker and Kubernetes adapters, and the SQLite and DuckDB
//! providers serve no runtime at all: each is an embedded engine linked into
//! this binary, with no container to provision.

pub mod clickhouse;
pub mod duckdb;
mod duckdb_schema;
pub mod duckdb_server;
pub mod elasticsearch;
mod embedded_file;
pub mod mongodb;
pub mod mysql;
mod pg_page;
pub mod postgresql;
pub mod sqlite;
mod uri;

use gfs_domain::ports::database_provider::{DatabaseProviderRegistry, Result};

pub(crate) fn published_image(
    local_image: &str,
    registry_repository: &str,
) -> gfs_domain::ports::compute::PublishedImage {
    gfs_domain::ports::compute::PublishedImage {
        local_repository: local_image
            .split_once(':')
            .map_or(local_image, |(repository, _)| repository)
            .to_string(),
        registry_repository: registry_repository.to_string(),
        tag_suffix: format!("-{}", env!("CARGO_PKG_VERSION")),
    }
}

/// Registers every built-in database provider into `registry`.
///
/// Call this before looking a provider up by name.
pub fn register_all(registry: &impl DatabaseProviderRegistry) -> Result<()> {
    postgresql::register(registry)?;
    mysql::register(registry)?;
    clickhouse::register(registry)?;
    mongodb::register(registry)?;
    elasticsearch::register(registry)?;
    sqlite::register(registry)?;
    duckdb::register(registry)?;
    duckdb_server::register(registry)?;
    Ok(())
}

#[cfg(all(test, unix))]
mod client_stdin_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gfs_domain::ports::database_provider::InMemoryDatabaseProviderRegistry;

    /// Every registered provider is either a server GFS provisions or a file it
    /// opens — exactly one, never both and never neither.
    ///
    /// The trait documents this ("Exactly one of this and `local_engine`
    /// returns `Some`") and nothing enforced it. Both accessors default to
    /// `None`, so a provider that implements neither gets
    /// `requires_compute() == false` — `init` takes the embedded path — while
    /// every embedded operation finds no engine and falls through to a
    /// container it does not have. That is the advertised-but-does-not-work
    /// shape this catalogue has produced before, and here it would be in the
    /// mechanism rather than in one provider.
    ///
    /// Asserted over the registry rather than per provider so a NEW provider is
    /// covered the day it is added, which is the only moment this can go wrong.
    #[test]
    fn every_provider_is_exactly_one_of_container_backed_or_embedded() {
        let registry = InMemoryDatabaseProviderRegistry::new();
        register_all(&registry).expect("register every built-in provider");

        let names = registry.list();
        assert!(!names.is_empty(), "the catalogue must not be empty");

        for name in names {
            let provider = registry.get(&name).expect("registered provider");
            let container = provider.container().is_some();
            let embedded = provider.local_engine().is_some();
            assert!(
                container ^ embedded,
                "provider '{name}' must be exactly one of container-backed or embedded, \
                 but container()={container} and local_engine()={embedded}"
            );
            assert_eq!(
                provider.requires_compute(),
                container,
                "provider '{name}' derives requires_compute() from container(); \
                 an override would let it claim to need no compute while offering \
                 no way to run without one"
            );
        }
    }

    /// Runs `provider`'s schema extraction script under `sh`, with each client
    /// it calls replaced by a stub that answers `[]` (or a version line) and
    /// fails, with `error` on stderr, on the query containing `failing`.
    #[cfg(unix)]
    fn run_extraction_with_stub_clients(
        provider: &str,
        clients: &[&str],
        failing: Option<&str>,
        error: &str,
    ) -> std::process::Output {
        use gfs_domain::ports::database_provider::{
            ConnectionParams, InMemoryDatabaseProviderRegistry,
        };
        use std::os::unix::fs::PermissionsExt;

        let registry = InMemoryDatabaseProviderRegistry::new();
        register_all(&registry).unwrap();
        let spec = registry
            .get(provider)
            .unwrap()
            .container()
            .unwrap()
            .schema_extraction_spec(&ConnectionParams {
                host: "127.0.0.1".into(),
                port: 1,
                env: vec![("POSTGRES_PASSWORD".into(), "secret".into())],
            })
            .unwrap()
            .unwrap();

        let bin = tempfile::tempdir().unwrap();
        let stub = format!(
            "#!/bin/sh\n\
             case \"$*\" in *'{}'*) echo \"{error}\" >&2; exit 1;; esac\n\
             case \"$*\" in *'version()'*) echo 'v1';; *) echo '[]';; esac\n",
            failing.unwrap_or("no query matches this")
        );
        for client in clients {
            let path = bin.path().join(client);
            std::fs::write(&path, &stub).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::process::Command::new("sh")
            .arg("-c")
            .arg(&spec.command)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin.path().display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .output()
            .unwrap()
    }

    /// A metadata query that fails must fail the extraction with the server's
    /// error. The scripts used to carry on to the next section and exit 0, so
    /// a failed query read as a database with no tables.
    #[cfg(unix)]
    #[test]
    fn a_failed_schema_query_fails_the_extraction_with_the_server_error() {
        for (provider, clients, tables_query) in [
            (
                "mysql",
                &["mysql", "mysqldump"][..],
                "information_schema.TABLES",
            ),
            (
                "postgres",
                &["psql", "pg_dump"][..],
                "pg_total_relation_size",
            ),
        ] {
            let error = "ERROR 1049 (42000): Unknown database 'app'";
            let out =
                run_extraction_with_stub_clients(provider, clients, Some(tables_query), error);
            assert!(
                !out.status.success(),
                "{provider}: a failed tables query must exit non-zero; stdout: {}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains(error),
                "{provider}: the server's error must reach stderr; got: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// An empty database is not a failure: every query answers `[]` and the
    /// script exits 0 with every section present.
    #[cfg(unix)]
    #[test]
    fn an_empty_schema_still_extracts() {
        for (provider, clients) in [
            ("mysql", &["mysql", "mysqldump"][..]),
            ("postgres", &["psql", "pg_dump"][..]),
        ] {
            let out = run_extraction_with_stub_clients(provider, clients, None, "");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{provider}: {out:?}");
            assert!(
                stdout.contains("GFS_SCHEMA_TABLES\n[]\nGFS_SCHEMA_COLUMNS\n[]"),
                "{provider}: {stdout}"
            );
        }
    }
}
