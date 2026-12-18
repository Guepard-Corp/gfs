//! Shared code for integration tests.
//!
//! See: https://doc.rust-lang.org/rust-by-example/testing/integration_testing.html

pub mod cli_runner;
pub mod clickhouse;
pub mod container_runtime;
pub mod mysql;
pub mod postgres;
pub mod shared_tempdir;
