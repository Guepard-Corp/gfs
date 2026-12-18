use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::compute::{ComputeError, Result};

const RESERVED_VOLUMES: [&str; 4] = ["data", "gfs-hba", "gfs-pgpass", "gfs-tls"];
const RESERVED_INIT_CONTAINERS: [&str; 1] = ["gfs-seal-hba"];
const ENV_PREFIX: &str = "GFS_";
const MAX_FILE_MODE: u32 = 0o777;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceExtension {
    pub secret: SecretMount,
    #[serde(default)]
    pub init_step: Option<InitStep>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretMount {
    pub volume_name: String,
    pub secret_name: String,
    pub mount_path: String,
    pub files: Vec<SecretFile>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretFile {
    pub key: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitStep {
    pub name: String,
    pub command: String,
    pub volumes: Vec<String>,
}

fn invalid(reason: impl Into<String>) -> ComputeError {
    ComputeError::Internal(format!("invalid instance extension: {}", reason.into()))
}

pub fn is_dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}

fn is_dns_subdomain(value: &str) -> bool {
    value.len() <= 253 && value.split('.').all(is_dns_label)
}

/// The components of a path inside the Linux container, by POSIX rules on every host: Windows'
/// `Path` calls `/etc/x` relative and joins with `\`. Empty and `.` parts drop out, as `Path`
/// drops them.
fn container_path(path: &str) -> Vec<&str> {
    let root = path.starts_with('/').then_some("/");
    root.into_iter()
        .chain(
            path.split('/')
                .filter(|part| !part.is_empty() && *part != "."),
        )
        .collect()
}

fn is_plain_absolute(path: &[&str]) -> bool {
    path.first() == Some(&"/") && path.len() > 1 && !path.contains(&"..")
}

fn is_file_name(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

impl InstanceExtension {
    pub fn validate(&self, data_dir: &Path) -> Result<()> {
        self.secret.validate(data_dir)?;
        if let Some(step) = &self.init_step {
            step.validate()?;
        }
        Ok(())
    }
}

impl SecretMount {
    fn validate(&self, data_dir: &Path) -> Result<()> {
        if !is_dns_label(&self.volume_name) || RESERVED_VOLUMES.contains(&self.volume_name.as_str())
        {
            return Err(invalid(format!("volume name '{}'", self.volume_name)));
        }
        if !is_dns_subdomain(&self.secret_name) {
            return Err(invalid(format!("secret name '{}'", self.secret_name)));
        }
        let mount_path = container_path(&self.mount_path);
        let data_dir = data_dir.to_string_lossy();
        let data_dir = container_path(&data_dir);
        if !is_plain_absolute(&mount_path)
            || mount_path.starts_with(&data_dir)
            || data_dir.starts_with(&mount_path)
        {
            return Err(invalid(format!("mount path '{}'", self.mount_path)));
        }
        if self.files.is_empty() {
            return Err(invalid("a secret mount names at least one file"));
        }
        for file in &self.files {
            if !is_file_name(&file.key) || file.mode > MAX_FILE_MODE {
                return Err(invalid(format!("secret file '{}'", file.key)));
            }
        }
        for (name, value) in &self.env {
            let is_mounted_file = self.files.iter().any(|file| {
                container_path(value) == [&mount_path[..], &[file.key.as_str()]].concat()
            });
            if !name.starts_with(ENV_PREFIX) || !is_mounted_file {
                return Err(invalid(format!("environment variable '{name}'")));
            }
        }
        Ok(())
    }
}

impl InitStep {
    fn validate(&self) -> Result<()> {
        if !is_dns_label(&self.name) || RESERVED_INIT_CONTAINERS.contains(&self.name.as_str()) {
            return Err(invalid(format!("init step name '{}'", self.name)));
        }
        if self.command.trim().is_empty() {
            return Err(invalid("an init step runs a command"));
        }
        if self.volumes.iter().any(|volume| !is_dns_label(volume)) {
            return Err(invalid("an init step mounts volumes by name"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA_DIR: &str = "/var/lib/postgresql/data";

    fn extension() -> InstanceExtension {
        InstanceExtension {
            secret: SecretMount {
                volume_name: "guepard-replica-tls".into(),
                secret_name: "guepard-replica-tls-0123".into(),
                mount_path: "/etc/guepard-replica-tls".into(),
                files: vec![
                    SecretFile {
                        key: "tls.crt".into(),
                        mode: 0o444,
                    },
                    SecretFile {
                        key: "tls.key".into(),
                        mode: 0o400,
                    },
                ],
                env: BTreeMap::from([(
                    "GFS_TLS_CERT_FILE".into(),
                    "/etc/guepard-replica-tls/tls.crt".into(),
                )]),
            },
            init_step: Some(InitStep {
                name: "guepard-replica-tls-only-hba".into(),
                command: "true".into(),
                volumes: vec!["gfs-hba".into()],
            }),
        }
    }

    fn refused(change: impl FnOnce(&mut InstanceExtension)) -> bool {
        let mut extension = extension();
        change(&mut extension);
        extension.validate(Path::new(DATA_DIR)).is_err()
    }

    #[test]
    fn a_container_path_reads_the_same_on_every_host() {
        assert_eq!(
            container_path("/etc//guepard/./tls.crt"),
            ["/", "etc", "guepard", "tls.crt"]
        );
        assert!(!is_plain_absolute(&container_path(r"C:\etc\tls")));
    }

    #[test]
    fn a_named_secret_mount_with_an_init_step_is_accepted() {
        assert!(extension().validate(Path::new(DATA_DIR)).is_ok());
    }

    #[test]
    fn a_secret_mount_cannot_take_a_volume_name_gfs_owns() {
        for reserved in RESERVED_VOLUMES {
            assert!(
                refused(|e| e.secret.volume_name = reserved.into()),
                "{reserved}"
            );
        }
        assert!(refused(|e| e.secret.volume_name = "Not_A_Label".into()));
    }

    #[test]
    fn a_secret_mount_never_lands_on_or_around_the_data_directory() {
        assert!(refused(|e| e.secret.mount_path = DATA_DIR.into()));
        assert!(refused(|e| e.secret.mount_path = format!("{DATA_DIR}/tls")));
        assert!(refused(|e| e.secret.mount_path = "/var/lib".into()));
        assert!(refused(|e| e.secret.mount_path = "/".into()));
        assert!(refused(|e| e.secret.mount_path = "relative/tls".into()));
        assert!(refused(|e| e.secret.mount_path = "/etc/../var/lib".into()));
    }

    #[test]
    fn a_secret_file_is_a_plain_name_with_a_file_mode() {
        assert!(refused(|e| e.secret.files[0].key = "../tls.crt".into()));
        assert!(refused(|e| e.secret.files[0].mode = 0o4755));
        assert!(refused(|e| e.secret.files.clear()));
        assert!(refused(|e| e.secret.secret_name = "UPPER".into()));
    }

    #[test]
    fn the_environment_only_points_gfs_variables_at_mounted_files() {
        assert!(refused(|e| {
            e.secret.env.insert(
                "LD_PRELOAD".into(),
                "/etc/guepard-replica-tls/tls.crt".into(),
            );
        }));
        assert!(refused(|e| {
            e.secret
                .env
                .insert("GFS_TLS_KEY_FILE".into(), "/etc/passwd".into());
        }));
    }

    #[test]
    fn an_init_step_cannot_replace_the_hba_seal_or_run_nothing() {
        assert!(refused(
            |e| e.init_step.as_mut().unwrap().name = "gfs-seal-hba".into()
        ));
        assert!(refused(
            |e| e.init_step.as_mut().unwrap().command = " ".into()
        ));
        assert!(refused(
            |e| e.init_step.as_mut().unwrap().volumes = vec!["/data".into()]
        ));
    }
}
