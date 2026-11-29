//! ENV-6: a rebuild of an environment marks it until a rebuild finishes, so
//! one that fails or is interrupted leaves a mark that every later command
//! reports, with the repair. ENV-8: every change holds the mark's lock.

use std::fs;
use std::io::{Seek, Write};
use std::path::PathBuf;

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::Scope;

const MARK: &str = ".changing";

fn mark_path(scope: Scope, name: &str) -> PathBuf {
    cfg::env_config_dir(scope, name).join(MARK)
}

/// A change of an environment in progress (ENV-6, ENV-8).
pub(crate) struct Change {
    path: PathBuf,
    /// A mark an earlier rebuild left.
    inherited: bool,
    marked: bool,
    lock: nix::fcntl::Flock<fs::File>,
}

/// Begin a change of environment `name` of `scope`. ENV-8: a change already
/// running refuses this one.
pub(crate) fn begin(scope: Scope, name: &str) -> Result<Change> {
    use std::os::unix::fs::MetadataExt;
    let path = mark_path(scope, name);
    // A command that only looks for the mark holds it for a moment; a change
    // that finished as this one opened the mark leaves it holding a deleted
    // file, so the lock must be on the file still at the path.
    for _ in 0..20 {
        if let Some(lock) = crate::creating::try_lock(&path, true)? {
            let held = lock.metadata().ok();
            if held.is_some() && held.as_ref().map(|m| m.ino()) == fs::metadata(&path).map(|m| m.ino()).ok() {
                let inherited = held.is_some_and(|m| m.len() > 0);
                return Ok(Change { path, inherited, marked: false, lock });
            }
            continue;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(ManagerError::EnvError(format!("'{name}' is being changed by another mim now; wait for it to finish.")))
}

impl Change {
    /// Whether an earlier rebuild left the environment marked.
    pub(crate) fn inherited(&self) -> bool {
        self.inherited
    }

    /// A rebuild by `mim <command>` starts. A mark an earlier one left keeps
    /// naming that one.
    pub(crate) fn rebuilding(&mut self, command: &str) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if !self.inherited && !self.marked {
            let mut file = &*self.lock;
            file.seek(std::io::SeekFrom::Start(0))
                .and_then(|_| file.write_all(command.as_bytes()))
                .and_then(|()| file.set_len(command.len() as u64))
                .map_err(|e| ManagerError::EnvError(format!("cannot write {}: {e}", self.path.display())))?;
            // Readable by everyone who can use the environment.
            let _ = file.set_permissions(fs::Permissions::from_mode(0o644));
            self.marked = true;
        }
        Ok(())
    }

    /// The environment was renamed to `name`, its mark with it.
    pub(crate) fn renamed(&mut self, scope: Scope, name: &str) {
        self.path = mark_path(scope, name);
    }

    /// A rebuild from the recorded settings finished: no mark is left. The
    /// change goes on.
    pub(crate) fn rebuilt(&mut self) {
        if (self.inherited || self.marked) && self.lock.set_len(0).is_err() {
            return;
        }
        self.inherited = false;
        self.marked = false;
    }

    /// The rebuild failed having changed nothing: the environment is as it
    /// was, marked or not.
    pub(crate) fn unchanged(mut self) {
        self.marked = false;
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        if !self.inherited && !self.marked {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The command whose rebuild of `name` failed or was interrupted, if one did.
/// A rebuild still running is not one. Needs only read access.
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

/// What a build in environment `name` left unfinished in its dependencies
/// (ENV-6), and how to finish it.
pub(crate) fn solve_warning(scope: Scope, name: &str) -> Option<String> {
    use morloc_deps::envstore::{EnvContext, SolveMark};
    let mark = EnvContext::new(cfg::env_data_dir(scope, name).ok()?).interrupted_solve()?;
    Some(match mark {
        SolveMark::Interrupted => format!(
            "Warning: installing dependencies inside '{name}' (by a `morloc` build or \
             `mim clean`) failed or was interrupted, so it may be part-built. Run that \
             command again to finish it, or rebuild '{name}' from its recorded settings \
             with `mim update --env {name}`."
        ),
        SolveMark::Unrepresentable => format!(
            "Warning: packages installed inside '{name}' have files this filesystem cannot \
             keep apart, so it is part-built. Uninstall the program that needs them \
             (`morloc uninstall` inside it), then rebuild it from scratch with \
             `mim update --env {name} --reinit`, or remove it with `mim rm {name}`."
        ),
    })
}

/// What a command using a marked environment says.
pub(crate) fn interrupted_warning(name: &str, command: &str) -> String {
    let unrecorded = if command.starts_with("modify") {
        " The settings that `mim modify` was changing were not recorded; run it again to apply them."
    } else {
        ""
    };
    format!(
        "Warning: a rebuild of '{name}' by `mim {command}` failed or was interrupted, so it \
         may be part-built. Rebuild it from its recorded settings with `mim update --env \
         {name}`, from scratch with `mim update --env {name} --reinit`, or remove it with \
         `mim rm {name}`.{unrecorded}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ENV-6: only a rebuild marks the environment, and only a rebuild that
    /// finishes clears the mark; a change that does not rebuild leaves it.
    /// ENV-8: a second change refuses while the first runs, and an
    /// unfinished rebuild is not reported as interrupted until it has stopped.
    #[test]
    fn a_rebuild_marks_the_environment_until_one_finishes() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        fs::create_dir_all(cfg::env_config_dir(Scope::Local, "e")).unwrap();
        drop(begin(Scope::Local, "e").unwrap());
        assert_eq!(interrupted(Scope::Local, "e"), None, "a change that does not rebuild sets no mark");
        assert!(!mark_path(Scope::Local, "e").exists());

        let mut running = begin(Scope::Local, "e").unwrap();
        running.rebuilding("modify").unwrap();
        assert_eq!(interrupted(Scope::Local, "e"), None, "still running");
        let err = begin(Scope::Local, "e").err().unwrap().to_string();
        assert!(err.contains("being changed by another mim"), "{err}");
        drop(running);
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"));

        let next = begin(Scope::Local, "e").unwrap();
        assert!(next.inherited());
        drop(next);
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"), "a change that does not rebuild leaves it");
        let mut failed = begin(Scope::Local, "e").unwrap();
        failed.rebuilding("install").unwrap();
        failed.unchanged();
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"), "an earlier mark is kept, and named");
        let mut update = begin(Scope::Local, "e").unwrap();
        update.rebuilding("update").unwrap();
        update.rebuilt();
        drop(update);
        assert_eq!(interrupted(Scope::Local, "e"), None, "a finished rebuild clears the mark");
        let mut failed = begin(Scope::Local, "e").unwrap();
        failed.rebuilding("modify").unwrap();
        failed.unchanged();
        assert_eq!(interrupted(Scope::Local, "e"), None, "a failure that changed nothing leaves no mark");

        // Read access is enough to see a mark.
        let mut left = begin(Scope::Local, "e").unwrap();
        left.rebuilding("modify").unwrap();
        drop(left);
        let path = mark_path(Scope::Local, "e");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("modify"));
        let warning = interrupted_warning("e", "modify");
        for repair in ["mim update --env e`", "mim update --env e --reinit", "mim rm e", "run it again"] {
            assert!(warning.contains(repair), "{warning}");
        }
        assert!(!interrupted_warning("e", "update").contains("run it again"));
    }

    /// ENV-6: a change that rebuilds twice is marked only while each rebuild
    /// runs, and by the one that did not finish.
    #[test]
    fn a_change_goes_on_unmarked_after_its_rebuild_finishes() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        fs::create_dir_all(cfg::env_config_dir(Scope::Local, "e")).unwrap();
        let mut change = begin(Scope::Local, "e").unwrap();
        change.rebuilding("modify").unwrap();
        change.rebuilt();
        assert_eq!(fs::read_to_string(mark_path(Scope::Local, "e")).unwrap(), "");
        change.rebuilding("install").unwrap();
        drop(change);
        assert_eq!(interrupted(Scope::Local, "e").as_deref(), Some("install"));
    }

    /// ENV-6: a build's dependency install that did not finish is reported,
    /// with its repair.
    #[test]
    fn an_unfinished_build_install_is_reported() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        crate::test_fixtures::add_env(Scope::Local, "e");
        assert_eq!(solve_warning(Scope::Local, "e"), None);
        let pixi = cfg::env_data_dir(Scope::Local, "e").unwrap().join("pixi");
        fs::create_dir_all(&pixi).unwrap();
        fs::write(pixi.join(".morloc-solving"), "install").unwrap();
        let notes = crate::environment::part_way(Scope::Local, "e");
        assert!(notes.iter().any(|n| n.contains("Run that command") && n.contains("mim update --env e")), "{notes:?}");
        fs::write(pixi.join(".morloc-solving"), "casefold").unwrap();
        let warning = solve_warning(Scope::Local, "e").unwrap();
        assert!(warning.contains("--reinit") && !warning.contains("Run that command"), "{warning}");
    }
}
