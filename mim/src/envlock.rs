//! DEP-4: the environment lock the manager holds around its own changes.

use crate::types::*;
use crate::envstore;
use crate::error::{ManagerError, Result};

/// DEP-4: the environment's lock, held by the manager around its own solves.
pub(crate) fn env_lock(data_dir: &std::path::Path) -> Result<envstore::EnvLock> {
    Ok(envstore::EnvContext::new(data_dir).lock_env_creating()?)
}

/// DEP-4 and DEP-12: the environment's lock, with the store and the pixi
/// project given the environment's id under it.
pub(crate) fn adopted_env_lock(data_dir: &std::path::Path) -> Result<envstore::EnvLock> {
    let lock = env_lock(data_dir)?;
    envstore::EnvContext::new(data_dir).adopt_env_ids(&lock)?;
    Ok(lock)
}

/// DEP-12: give the store and the pixi project the environment's id before a
/// build in it syncs. A failure leaves the hook refusing, so it is reported
/// with the command that records the id.
pub(crate) fn ensure_env_ids(scope: Scope, name: &str, data_dir: &std::path::Path) {
    if envstore::EnvContext::new(data_dir).check_env_ids().is_ok() {
        return;
    }
    if let Err(e) = adopted_env_lock(data_dir) {
        eprintln!("{}", env_id_warning(scope, name, data_dir, &e));
    }
}

fn env_id_warning(scope: Scope, name: &str, data_dir: &std::path::Path, e: &ManagerError) -> String {
    let fix = format!("mim update --env {name}");
    let fix = match scope {
        Scope::System => format!("ask your administrator to run 'sudo {fix}'"),
        Scope::Local => format!("run '{fix}'"),
    };
    format!(
        "mim: warning: could not record the environment id under {} ({e}); builds in \
         '{name}' refuse until it is recorded. To record it, {fix}.",
        data_dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_environment_id_names_the_command_that_records_it() {
        let dir = std::path::Path::new("/data/e");
        let e = ManagerError::EnvError("denied".to_string());
        let system = env_id_warning(Scope::System, "sys", dir, &e);
        assert!(system.contains("'sudo mim update --env sys'"), "{system}");
        let local = env_id_warning(Scope::Local, "loc", dir, &e);
        assert!(local.contains("'mim update --env loc'") && !local.contains("sudo"), "{local}");
    }
}
