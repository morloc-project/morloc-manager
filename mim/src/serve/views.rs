//! Changing what an environment's server serves: its views and its eval
//! capability. The callers say what was done.

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::*;

/// Add the installed module `module` to the views of `protocols`.
pub(crate) fn add(scope: Scope, env: &str, ec: &EnvironmentConfig, module: &str, protocols: &[Protocol]) -> Result<()> {
    let launcher = cfg::env_program_launcher(ec, cfg::env_data_dir(scope, env)?, module);
    if !launcher.exists() {
        return Err(ManagerError::EnvError(format!(
            "Module '{module}' is not installed in environment '{env}' \
             (no launcher at {}).\n  Install it first: mim install <src>.loc",
            launcher.display()
        )));
    }
    let mut views = cfg::read_views(scope, env)?;
    views.add(module, protocols);
    cfg::write_views(scope, env, &views)
}

/// Take `module` out of every view; false when it was in none.
pub(crate) fn remove(scope: Scope, env: &str, module: &str) -> Result<bool> {
    let mut views = cfg::read_views(scope, env)?;
    if !views.remove(module) {
        return Ok(false);
    }
    cfg::write_views(scope, env, &views)?;
    Ok(true)
}

/// Turn eval off with `None`, or on with an allow-list, which may be empty.
pub(crate) fn set_eval(scope: Scope, env: &str, allow: Option<&[String]>) -> Result<()> {
    for m in allow.unwrap_or_default() {
        crate::serve::plan::validate_allow_module(m)?;
    }
    let mut views = cfg::read_views(scope, env)?;
    views.eval = allow.map(|a| EvalCapability { allow: a.to_vec() });
    cfg::write_views(scope, env, &views)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module is viewed only once installed; one in no view is reported.
    #[test]
    fn a_view_names_only_an_installed_module() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let ec = EnvironmentConfig::new_backend(
            "e".to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        crate::test_fixtures::give_id(Scope::Local, "e");
        let err = add(Scope::Local, "e", &ec, "m", &[Protocol::Mcp]).unwrap_err();
        assert!(err.to_string().contains("is not installed"), "{err}");
        assert!(cfg::read_views(Scope::Local, "e").unwrap().protocols_of("m").is_empty(), "nothing written");
        let launcher = cfg::env_program_launcher(&ec, cfg::env_data_dir(Scope::Local, "e").unwrap(), "m");
        std::fs::create_dir_all(launcher.parent().unwrap()).unwrap();
        std::fs::write(&launcher, "").unwrap();
        add(Scope::Local, "e", &ec, "m", &[Protocol::Mcp]).unwrap();
        assert!(cfg::read_views(Scope::Local, "e").unwrap().protocols_of("m").contains(&Protocol::Mcp));
        assert!(remove(Scope::Local, "e", "m").unwrap());
        assert!(!remove(Scope::Local, "e", "m").unwrap());
    }

    /// Eval is off, or on with an allow-list of valid module names.
    #[test]
    fn eval_is_set_with_a_valid_allow_list() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        set_eval(Scope::Local, "e", Some(&["dna".to_string()])).unwrap();
        assert_eq!(cfg::read_views(Scope::Local, "e").unwrap().eval.unwrap().allow, ["dna"]);
        assert!(set_eval(Scope::Local, "e", Some(&["../x".to_string()])).is_err());
        assert_eq!(cfg::read_views(Scope::Local, "e").unwrap().eval.unwrap().allow, ["dna"], "unchanged");
        set_eval(Scope::Local, "e", Some(&[])).unwrap();
        assert!(cfg::read_views(Scope::Local, "e").unwrap().eval.unwrap().allow.is_empty(), "on, allowing nothing");
        set_eval(Scope::Local, "e", None).unwrap();
        assert!(cfg::read_views(Scope::Local, "e").unwrap().eval.is_none());
    }
}
