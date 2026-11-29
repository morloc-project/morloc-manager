//! The environment's requirements store: the specs of what it has installed.

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::envspec;
use crate::envstore;
use crate::localdeps;
use crate::langsupport;

/// The (program key, `envspec.json` path) of every installed program: the
/// compiler writes each program's spec to `exe/<key>/<key>-build/envspec.json`.
/// Nothing else under the env dir is a program of the environment (a scratch
/// build under the env-owned home, a build dir nested in a program's source
/// mirror), so nothing else is enumerated. Sorted by key.
fn installed_build_specs(env_dir: &std::path::Path) -> Vec<(String, std::path::PathBuf)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(env_dir.join("exe")) else { return out };
    for entry in entries.flatten() {
        let key = entry.file_name().to_string_lossy().into_owned();
        let spec = entry.path().join(format!("{key}-build")).join("envspec.json");
        if spec.is_file() {
            out.push((key, spec));
        }
    }
    out.sort();
    out
}

/// An installed program's spec in store form. Read from `spec_json` (the store
/// entry, or the build-dir spec of a program the store does not describe yet),
/// with any Python local the compiler left module-relative -- or an earlier mim
/// left at an absolute path -- snapshotted into the pixi dir
/// (`localdeps::repair_installed_py_locals`). A spec that resolves cleanly is
/// returned unchanged, so the caller can tell whether the store needs rewriting.
fn installed_spec(
    env_dir: &std::path::Path,
    key: &str,
    spec_json: &str,
) -> Result<(envspec::EnvSpec, bool)> {
    let mut spec = envspec::EnvSpec::from_json(spec_json)?;
    if !localdeps::has_py_locals(&spec) {
        return Ok((spec, false));
    }
    localdeps::repair_installed_py_locals(env_dir, key, &mut spec)?;
    Ok((spec, true))
}

/// Bring the requirements store's installed tier in line with the programs
/// under `exe/`: a program the store does not describe is seeded from its
/// build-dir `envspec.json`, and an entry still carrying an unsnapshotted
/// Python local is repaired in place. The in-env agent reads only the store, so
/// this is what keeps its view of the installed baseline complete -- otherwise
/// a scratch sync would solve a world missing the installed programs' deps and
/// uninstall them. A program whose local source the environment no longer
/// holds is an error naming it: a raw module-relative path must never reach a
/// solve.
fn seed_installed_store(lock: &envstore::EnvLock, env_dir: &std::path::Path) -> Result<()> {
    let ctx = envstore::EnvContext::new(env_dir);
    let stored: std::collections::HashSet<String> =
        ctx.installed_program_names().unwrap_or_default().into_iter().collect();
    for (key, path) in installed_build_specs(env_dir) {
        if stored.contains(&key) {
            continue;
        }
        let json = std::fs::read_to_string(&path)
            .map_err(|e| ManagerError::EnvError(format!("cannot read {}: {e}", path.display())))?;
        let (spec, _) = installed_spec(env_dir, &key, &json)?;
        ctx.write_spec(lock, &key, envstore::Provenance::Installed, &spec.to_json()?)?;
        // The install supersedes any scratch build of the same program.
        ctx.remove_named(lock, &key, envstore::Provenance::Scratch)?;
    }
    for key in stored {
        // An entry for a program the environment does not hold (its build
        // failed, it was removed, or it was mirrored from a build dir that was
        // never a program of this environment) describes nothing.
        if !env_dir.join("exe").join(&key).is_dir() {
            eprintln!(
                "Dropping the stored requirements of '{key}': it is not installed in this \
                 environment."
            );
            ctx.remove_named(lock, &key, envstore::Provenance::Installed)?;
            continue;
        }
        let json = ctx.read_installed(&key)?;
        let (spec, repaired) = installed_spec(env_dir, &key, &json)?;
        if repaired {
            ctx.write_spec(lock, &key, envstore::Provenance::Installed, &spec.to_json()?)?;
        }
    }
    Ok(())
}

/// Prime the requirements store BEFORE the solve, identically for both backends:
/// seed the installed baseline from each program's build-dir envspec, and persist
/// the env's --lang pins as its toolchain spec. Without this the in-env agent
/// re-solves a world missing the installed programs' deps or the interpreter pins.
pub(crate) fn prime_requirements_store(
    lock: &envstore::EnvLock,
    env_dir: &std::path::Path,
    lang_spec: Option<&envspec::EnvSpec>,
    conda_extras: &[String],
) -> Result<()> {
    seed_installed_store(lock, env_dir)?;
    let ctx = envstore::EnvContext::new(env_dir);
    if let Some(json) = lang_spec.and_then(|ls| serde_json::to_string(ls).ok()) {
        let _ = ctx.write_toolchain(&json);
    }
    // Persist the env-level conda extras so the in-env agent folds them into its
    // make-time re-solve (it re-renders from the store, not the manager's config);
    // without this the re-solve prunes them from the pixi prefix.
    let _ = ctx.write_conda_extras(conda_extras);
    Ok(())
}

/// IFC-5: the conda extras a dev environment stores. The in-env agent reads
/// the compiler's lang-support table, which never names the source tree's
/// dev-conda packages, so they ride the stored extras into its solves.
pub(crate) fn dev_store_extras(conda_packages: &[String], support: &langsupport::LangSupport) -> Vec<String> {
    let mut extras = conda_packages.to_vec();
    extras.extend(support.dev_conda.iter().filter(|p| !conda_packages.contains(p)).cloned());
    extras
}

/// Record the shim-ABI pin AFTER the solve (see `envstore::record_abi_lock`),
/// identically for both backends; a failure is a warning, not fatal. The env's
/// pixi dir is the `EnvContext` default (`<env_dir>/pixi`) for both.
pub(crate) fn record_abi_lock_or_warn(
    env_dir: &std::path::Path,
    name: &str,
    version: &str,
    support: &langsupport::LangSupport,
) {
    if let Err(e) = envstore::EnvContext::new(env_dir).record_abi_lock(version, support) {
        eprintln!("Warning: could not record the ABI lock for '{name}': {e}");
    }
}

/// The world the manager solves for an environment: the requirements store
/// (installed baseline + scratch builds), brought up to date first
/// (`seed_installed_store`). A scratch build's Python locals are held back:
/// their live path is valid only where the build ran (a container's `/work`
/// mount is not a host path), and the in-env agent re-adds them on the next
/// `morloc make`.
pub(crate) fn gather_env_specs(lock: &envstore::EnvLock, scope: Scope, name: &str) -> Result<Vec<envspec::EnvSpec>> {
    let env_dir = cfg::env_data_dir(scope, name)?;
    seed_installed_store(lock, &env_dir)?;
    let ctx = envstore::EnvContext::new(&env_dir);
    let mut specs = ctx.gather_installed()?;
    let mut scratch = ctx.gather_scratch()?;
    for spec in scratch.iter_mut() {
        localdeps::strip_py_locals(spec);
    }
    specs.extend(scratch);
    Ok(specs)
}

#[cfg(test)]
mod tests {
    use super::*;
    const NO_LOCAL: &str = r#"{"envspec_version":2,"morloc_version":"0","packages":{"py":[{"name":"numpy","source":"pypi","constraint":"*"}]}}"#;
    const RAW_LOCAL: &str = r#"{"envspec_version":2,"morloc_version":"0","packages":{"py":[{"name":"mylib","source":"local","path":"./src/mylib","editable":true}]}}"#;
    use crate::envlock::env_lock;

    #[test]
    fn installed_build_specs_enumerates_only_exe_program_build_dirs() {
        let env = tempfile::tempdir().unwrap();
        let root = env.path();
        write_program(root, "alpha", "{}");
        // A build dir nested in a program's source mirror is not a program.
        std::fs::create_dir_all(root.join("exe/alpha/examples/demo-build")).unwrap();
        std::fs::write(root.join("exe/alpha/examples/demo-build/envspec.json"), "{}").unwrap();
        // Neither is a scratch build under the env-owned home, nor anything in pixi.
        std::fs::create_dir_all(root.join("home/work/scratch-build")).unwrap();
        std::fs::write(root.join("home/work/scratch-build/envspec.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("pixi/.pixi/envs")).unwrap();
        std::fs::write(root.join("pixi/.pixi/envs/envspec.json"), "{}").unwrap();
        // An exe entry with no build dir is skipped.
        std::fs::create_dir_all(root.join("exe/stub")).unwrap();
        let found = installed_build_specs(root);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "alpha");
        assert!(found[0].1.ends_with("exe/alpha/alpha-build/envspec.json"));
    }

    #[test]
    fn seed_installed_store_snapshots_a_raw_local_from_the_source_mirror() {
        // A program the store does not describe yet whose build-dir spec carries
        // the compiler's module-relative local path: the store entry it seeds
        // must reference a snapshot under the pixi dir, never the raw path.
        let env = tempfile::tempdir().unwrap();
        write_program(env.path(), "prog", RAW_LOCAL);
        write_py_pkg(&env.path().join("exe/prog/src/mylib"), "V=1\n");
        write_program(env.path(), "plain", NO_LOCAL);
        let ctx = envstore::EnvContext::new(env.path());
        ctx.write_spec(&env_lock(ctx.env_home()).unwrap(), "prog", envstore::Provenance::Scratch, NO_LOCAL).unwrap();
        seed_installed_store(&env_lock(env.path()).unwrap(), env.path()).unwrap();

        let ctx = envstore::EnvContext::new(env.path());
        assert_eq!(ctx.installed_program_names().unwrap(), vec!["plain", "prog"]);
        // A scratch build of the installed program is superseded.
        assert_eq!(ctx.program_names().unwrap(), vec!["plain", "prog"]);
        let stored = envspec::EnvSpec::from_json(&ctx.read_installed("prog").unwrap()).unwrap();
        let rel = vendored_path(&stored);
        assert!(rel.starts_with("local/mylib/"), "{rel}");
        assert!(env.path().join("pixi").join(&rel).join("v.py").exists());
        assert!(!localdeps::has_py_locals(&stored));
        // Idempotent: a second pass rewrites nothing.
        seed_installed_store(&env_lock(env.path()).unwrap(), env.path()).unwrap();
        assert_eq!(ctx.read_installed("prog").unwrap(), stored.to_json().unwrap());
    }

    #[test]
    fn seed_installed_store_repairs_a_stored_entry_with_an_absolute_path() {
        // An earlier mim stored the program with its local dep copied under
        // <env_dir>/local/<key>/<name> and referenced by an absolute path that
        // only exists inside a container. The copy is what the snapshot is
        // taken from; the store entry is rewritten.
        let env = tempfile::tempdir().unwrap();
        write_program(env.path(), "prog", RAW_LOCAL);
        write_py_pkg(&env.path().join("local/prog/mylib"), "LEGACY\n");
        let ctx = envstore::EnvContext::new(env.path());
        let legacy = r#"{"envspec_version":2,"morloc_version":"0","packages":{"py":[{"name":"mylib","source":"local","path":"/opt/morloc-state/local/prog/mylib","editable":false}]}}"#;
        ctx.write_spec(&env_lock(ctx.env_home()).unwrap(), "prog", envstore::Provenance::Installed, legacy).unwrap();
        seed_installed_store(&env_lock(env.path()).unwrap(), env.path()).unwrap();
        let stored = envspec::EnvSpec::from_json(&ctx.read_installed("prog").unwrap()).unwrap();
        let rel = vendored_path(&stored);
        assert_eq!(
            std::fs::read_to_string(env.path().join("pixi").join(&rel).join("v.py")).unwrap(),
            "LEGACY\n"
        );
    }

    #[test]
    fn seed_installed_store_drops_an_entry_for_a_program_the_env_does_not_hold() {
        // A raw spec an earlier mim mirrored from a scratch build dir into the
        // installed tier: nothing under exe/ is that program, so the entry goes
        // rather than blocking the solve on a source that was never installed.
        let env = tempfile::tempdir().unwrap();
        write_program(env.path(), "prog", NO_LOCAL);
        let ctx = envstore::EnvContext::new(env.path());
        ctx.write_spec(&env_lock(ctx.env_home()).unwrap(), "stray", envstore::Provenance::Installed, RAW_LOCAL).unwrap();
        seed_installed_store(&env_lock(env.path()).unwrap(), env.path()).unwrap();
        assert_eq!(ctx.installed_program_names().unwrap(), vec!["prog"]);
    }

    #[test]
    fn seed_installed_store_refuses_a_local_whose_source_is_gone() {
        // Neither a legacy copy nor the mirror holds the source: the raw path
        // must not be stored, and the error names the program.
        let env = tempfile::tempdir().unwrap();
        write_program(env.path(), "prog", RAW_LOCAL);
        let err = seed_installed_store(&env_lock(env.path()).unwrap(), env.path()).unwrap_err().to_string();
        assert!(err.contains("'prog'") && err.contains("mylib"), "{err}");
        let ctx = envstore::EnvContext::new(env.path());
        assert!(ctx.installed_program_names().unwrap().is_empty());
    }

    /// IFC-5: a dev environment's in-env solves, which read the compiler's
    /// table, keep the dev-conda packages only the source tree names.
    #[test]
    fn a_dev_environment_stores_its_dev_conda_packages() {
        let support = langsupport::LangSupport::from_json(
            r#"{"schema_version":"1.0","morloc_version":"0","dev-conda":["gmp","zlib"]}"#,
        )
        .unwrap();
        assert_eq!(
            dev_store_extras(&["jq".to_string()], &support),
            vec!["jq".to_string(), "gmp".to_string(), "zlib".to_string()]
        );
    }

    fn write_program(env: &std::path::Path, key: &str, spec: &str) {
        let build = env.join("exe").join(key).join(format!("{key}-build"));
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("envspec.json"), spec).unwrap();
    }

    fn write_py_pkg(dir: &std::path::Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("pyproject.toml"), "[project]\nname='mylib'\n").unwrap();
        std::fs::write(dir.join("v.py"), body).unwrap();
    }

    fn vendored_path(spec: &envspec::EnvSpec) -> String {
        match &spec.packages["py"][0] {
            envspec::PackageReq::Vendored { path, .. } => path.clone(),
            other => panic!("expected Vendored, got {other:?}"),
        }
    }
}
