//! Shared helper for resolving sidecar-task container images.

use crate::model::config::GfsConfig;

/// Re-tag a provider's default sidecar-task image with the repository's
/// configured `database_version`, so schema/commit/export/import/clone task
/// pods run the same database version as the deployed instance instead of the
/// provider's hardcoded default tag (e.g. `gfs-postgres:16`). Mirrors the
/// deploy/checkout image-versioning logic.
///
/// Falls back to `"17"` (the supported default) when the config carries no
/// version, so the result never silently depends on the provider's default tag.
pub(crate) fn task_image_for_version(default_image: &str, config: &GfsConfig) -> String {
    if let Some(image) = config.compute_image() {
        return image;
    }
    let version = config
        .environment
        .as_ref()
        .map(|e| e.database_version.clone())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "17".to_string());
    let base = default_image.split(':').next().unwrap_or(default_image);
    format!("{base}:{version}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::{ComputeConfig, EnvironmentConfig};

    fn config(version: &str, image: Option<&str>) -> GfsConfig {
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: "mongodb".into(),
                database_version: version.into(),
                database_port: None,
                display_name: None,
            }),
            runtime: None,
            storage: None,
            compute: Some(ComputeConfig {
                image: image.map(str::to_string),
                ..Default::default()
            }),
            deleted_branch_retention_days: None,
        }
    }

    #[test]
    fn a_task_runs_on_the_image_the_repository_was_created_with() {
        let mirrored = "ghcr.io/guepard-corp/mongodb:7.0@sha256:41e8195b2791692695e1dc9bd21cd51d0a3af05fff8ace9304a5c1acf94f1ae1";

        assert_eq!(
            task_image_for_version("mongo:7.0", &config("7.0", Some(mirrored))),
            mirrored
        );
    }

    #[test]
    fn without_a_recorded_image_a_task_retags_the_provider_image() {
        assert_eq!(
            task_image_for_version("mongo:7.0", &config("6.0", None)),
            "mongo:6.0"
        );
    }
}
