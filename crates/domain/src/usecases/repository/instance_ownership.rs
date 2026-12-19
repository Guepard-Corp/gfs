use std::path::Path;

use crate::model::config::GfsConfig;
use crate::ports::compute::{Compute, ComputeError, InstanceId, Result};

fn recorded_instance(repo: &Path) -> Option<InstanceId> {
    let runtime = GfsConfig::load(repo).ok()?.runtime?;
    let name = runtime.container_name.trim();
    (!name.is_empty()).then(|| InstanceId(name.to_string()))
}

fn serves_another_repo(id: &InstanceId, owner: &Path, repo: &Path) -> bool {
    let (Ok(owner), Ok(repo)) = (owner.canonicalize(), repo.canonicalize()) else {
        return false;
    };
    owner != repo && recorded_instance(&owner).as_ref() == Some(id)
}

pub async fn refuse_instance_of_another_repo(compute: &dyn Compute, repo: &Path) -> Result<()> {
    let Some(id) = recorded_instance(repo) else {
        return Ok(());
    };
    let candidates = compute.repos_using_instance(&id).await.unwrap_or_default();
    let Some(owner) = candidates
        .into_iter()
        .find(|owner| serves_another_repo(&id, owner, repo))
    else {
        return Ok(());
    };
    Err(ComputeError::NotAvailable(format!(
        "the database instance '{id}' belongs to the repository at '{}'; to copy a repository, \
         use `gfs clone`",
        owner.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::config::RuntimeConfig;
    use crate::repo_utils::repo_layout;

    fn repo_naming(dir: &Path, container: &str) {
        repo_layout::init_repo_layout(dir, None).unwrap();
        let mut config = GfsConfig::load(dir).unwrap();
        config.runtime = Some(RuntimeConfig {
            runtime_provider: "docker".into(),
            runtime_version: "24".into(),
            container_name: container.into(),
        });
        config.save(dir).unwrap();
    }

    #[test]
    fn an_instance_serves_another_repo_only_while_that_repo_still_names_it() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        let copy = root.path().join("copy");
        let id = InstanceId("gfs-postgres-1".into());
        repo_naming(&original, "gfs-postgres-1");
        repo_naming(&copy, "gfs-postgres-1");

        assert!(serves_another_repo(&id, &original, &copy));
        assert!(!serves_another_repo(&id, &original, &original));
        assert!(!serves_another_repo(&id, &root.path().join("moved"), &copy));

        repo_naming(&root.path().join("rebuilt"), "gfs-postgres-2");
        assert!(!serves_another_repo(
            &id,
            &root.path().join("rebuilt"),
            &copy
        ));
    }
}
