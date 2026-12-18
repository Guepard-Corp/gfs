use crate::model::config::{GfsConfig, RepoCredentials};
use crate::ports::compute::ComputeDefinition;
use crate::ports::database_provider::ContainerProvider;

pub fn rebuilt_instance_definition(
    container: &dyn ContainerProvider,
    config: &GfsConfig,
    credentials: &RepoCredentials,
) -> ComputeDefinition {
    let mut definition = container.definition_with_overrides(&config.compute_params());
    definition.image = config.instance_image(&definition.image);
    definition.profile.extension = config.compute_extension();
    credentials.apply_to_env(&mut definition.env);
    // The recorded profile, not the provider default: a rebuild must keep the cap.
    definition.resources = config.compute_resources();
    container.fit_to_resources(&mut definition);
    definition
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::config::{ComputeConfig, EnvironmentConfig};
    use crate::ports::compute::{ComputeResources, EnvVar};
    use crate::ports::database_provider::{
        ConnectionParams, DatabaseProviderArg, Result as RegistryResult, SIGTERM,
    };

    struct PasswordlessEngine;

    impl ContainerProvider for PasswordlessEngine {
        fn definition(&self) -> ComputeDefinition {
            ComputeDefinition {
                profile: Default::default(),
                resources: None,
                labels: Default::default(),
                image: "engine:1".into(),
                env: vec![EnvVar {
                    name: "ENGINE_ROOT_PASSWORD".into(),
                    default: None,
                }],
                ports: vec![],
                data_dir: PathBuf::from("/data"),
                host_data_dir: None,
                user: None,
                logs_dir: None,
                conf_dir: None,
                args: vec![],
            }
        }
        fn default_port(&self) -> u16 {
            7000
        }
        fn default_args(&self) -> Vec<DatabaseProviderArg> {
            vec![]
        }
        fn default_signal(&self) -> u32 {
            SIGTERM
        }
        fn prepare_for_snapshot(&self, _: &ConnectionParams) -> RegistryResult<Vec<String>> {
            Ok(vec![])
        }
    }

    fn config(image: Option<&str>) -> GfsConfig {
        config_with(image, None)
    }

    fn config_with(image: Option<&str>, resources: Option<ComputeResources>) -> GfsConfig {
        GfsConfig {
            mount_point: None,
            version: String::new(),
            description: String::new(),
            user: None,
            environment: Some(EnvironmentConfig {
                database_provider: "engine".into(),
                database_version: "2".into(),
                database_port: None,
                display_name: None,
            }),
            runtime: None,
            storage: None,
            compute: Some(ComputeConfig {
                image: image.map(str::to_string),
                resources,
                ..Default::default()
            }),
            deleted_branch_retention_days: None,
        }
    }

    fn credentials() -> RepoCredentials {
        RepoCredentials {
            user: None,
            password: Some("recorded-at-init".into()),
            name: None,
        }
    }

    #[test]
    fn a_rebuilt_instance_gets_the_password_recorded_at_init() {
        let definition =
            rebuilt_instance_definition(&PasswordlessEngine, &config(None), &credentials());

        assert_eq!(
            definition.env[0].default.as_deref(),
            Some("recorded-at-init")
        );
        assert_eq!(definition.image, "engine:2");
    }

    #[test]
    fn a_rebuilt_instance_runs_on_the_image_recorded_at_init() {
        let definition = rebuilt_instance_definition(
            &PasswordlessEngine,
            &config(Some("mirror.example/engine:1@sha256:00")),
            &credentials(),
        );

        assert_eq!(definition.image, "mirror.example/engine:1@sha256:00");
    }

    #[test]
    fn a_rebuilt_instance_carries_the_extension_recorded_at_init() {
        use crate::ports::instance_extension::{InstanceExtension, SecretFile, SecretMount};
        let extension = InstanceExtension {
            secret: SecretMount {
                volume_name: "guepard-replica-tls".into(),
                secret_name: "guepard-replica-tls-0123".into(),
                mount_path: "/etc/guepard-replica-tls".into(),
                files: vec![SecretFile {
                    key: "tls.crt".into(),
                    mode: 0o444,
                }],
                env: Default::default(),
            },
            init_step: None,
        };
        let mut recorded = config(None);
        recorded.compute.as_mut().unwrap().extension = Some(extension.clone());

        let definition =
            rebuilt_instance_definition(&PasswordlessEngine, &recorded, &credentials());

        assert_eq!(definition.profile.extension, Some(extension));
    }

    #[test]
    fn a_rebuilt_instance_keeps_the_resources_recorded_at_init() {
        let recorded = ComputeResources::try_new(250, 512).unwrap();
        let definition = rebuilt_instance_definition(
            &PasswordlessEngine,
            &config_with(None, Some(recorded)),
            &credentials(),
        );

        assert_eq!(definition.resources, Some(recorded));
    }
}
