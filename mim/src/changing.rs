//! ENV-6: a change of an environment marks it until the change finishes, so
//! one that fails or is interrupted leaves a mark that every later command
//! reports, with the repair.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::Scope;

const MARK: &str = ".changing";

fn mark_path(scope: Scope, name: &str) -> PathBuf {
    cfg::env_config_dir(scope, name).join(MARK)
}

/// A change of an environment in progress. Dropped unfinished, it leaves the
/// mark; `finish` clears it.
pub(crate) struct Change {
    path: PathBuf,
    /// A mark an earlier change left, which this one keeps until it finishes.
    inherited: bool,
    _lock: nix::fcntl::Flock<fs::File>,
}

/// Mark environment `name` of `scope` as being changed by `mim <command>`.
/// A mark an earlier change left keeps naming that change. ENV-8: a change
/// already running refuses this one.
pub(crate) fn begin(scope: Scope, name: &str, command: &str) -> Result<Change> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let path = mark_path(scope, name);
    // A command that only looks for the mark holds it for a moment; a change
    // that finished as this one opened the mark leaves it holding a deleted
    // file, so the lock must be on the file still at the path.
    for _ in 0..20 {
        if let Some(mut lock) = crate::creating::try_lock(&path, true)? {
            let held = lock.metadata().map(|m| m.ino()).ok();
            if held.is_some() && held == fs::metadata(&path).map(|m| m.ino()).ok() {
                let inherited = lock.metadata().map(|m| m.len() > 0).unwrap_or(false);
                if !inherited {
                    lock.write_all(command.as_bytes())
                        .map_err(|e| ManagerError::EnvError(format!("cannot write {}: {e}", path.display())))?;
                }
                // Readable by everyone who can use the environment.
                let _ = lock.set_permissions(fs::Permissions::from_mode(0o644));
                return Ok(Change { path, inherited, _lock: lock });
            }
            continue;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(ManagerError::EnvError(format!("'{name}' is being changed by another mim now; wait for it to finish.")))
}

impl Change {
    /// The environment was renamed to `name`, its mark with it.
    pub(crate) fn renamed(&mut self, scope: Scope, name: &str) {
        self.path = mark_path(scope, name);
    }

    /// The change finished.
    pub(crate) fn finish(self) {
        let _ = fs::remove_file(&self.path);
    }

    /// The change failed having changed nothing: the environment is as it
    /// was, marked or not.
    pub(crate) fn unchanged(self) {
        if !self.inherited {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The command whose change of `name` failed or was interrupted, if one did.
/// A change still running is not one. Needs only read access.
pub(crate) fn interrupted(scope: Scope, name: &str) -> Option<String> {
    use nix::fcntl::{Flock, FlockArg};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let file = fs::File::open(mark_path(scope, name)).ok()?;
    // Busy is a change running; any other failure to lock tells nothing.
    let mut held = Flock::lock(file, FlockArg::LockSharedNonblock).ok()?;
    // A mark being created holds nothing yet, and one deleted as it was
    // opened is gone.
    let mut command = String::new();
    held.read_to_string(&mut command).ok()?;
    let live = held.metadata().map(|m| m.nlink() > 0).unwrap_or(false);
    (live && !command.is_empty()).then_some(command)
}

/// What a command using a marked environment says.
pub(crate) fn interrupted_warning(name: &str, command: &str) -> String {
    format!(
        "Warning: '{name}' was left part-way through `mim {command}`, which failed or was \
         interrupted. Run it again to finish it, repair the environment with \
         `mim update --env {name} --reinit`, or remove it with `mim rm {name}`."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ENV-6: a change that finishes leaves no mark; one dropped unfinished,
    /// as on a failure, leaves one naming its command. ENV-8: a second change
    /// refuses while the first runs, and an unfinished one is not reported
    /// as interrupted until it has stopped.
    #[test]
    fn an_unfinished_change_is_marked_until_one_finishes() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        fs::create_dir_all(cfg::env_config_dir(Scope::Local, "e")).unwrap();
        begin(Scope::Local, "e", "modify").unwrap().finish();
        assert_eq!(interrupted(Scope::Local, "e"), None);

        let running = begin(Scope::Local, "e", "modify").unwrap();
        assert_eq!(interrupted(Scope::Local, "e"), None, "still running");
        let err = begin(Scope::Local, "e", "update").err().unwrap().to_string();
        assert!(err.contains("being changed by another mim"), "{err}");
        drop(running);
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"));

        begin(Scope::Local, "e", "install").unwrap().unchanged();
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"), "an earlier mark is kept, and named");
        begin(Scope::Local, "e", "update").unwrap().finish();
        assert_eq!(interrupted(Scope::Local, "e"), None, "a change that finishes clears the mark");
        begin(Scope::Local, "e", "modify").unwrap().unchanged();
        assert_eq!(interrupted(Scope::Local, "e"), None, "a failure that changed nothing leaves no mark");

        // Read access is enough to see a mark.
        drop(begin(Scope::Local, "e", "modify").unwrap());
        let path = mark_path(Scope::Local, "e");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"));
        let warning = interrupted_warning("e", "modify");
        assert!(warning.contains("mim update --env e --reinit") && warning.contains("mim rm e"), "{warning}");
    }
}
