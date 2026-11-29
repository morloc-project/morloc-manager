//! Fixtures shared by tests in several modules.

use std::fs;

use crate::config as cfg;
use crate::types::*;
use crate::types::CONTAINER_BASE_IMAGE;

/// Roots every scope of this thread under a fresh tempdir holding one
/// container environment, `sys`, in the system scope. With `locked`, the
/// system trees are made read-only, as they are for a non-root user.
pub(crate) struct ScopeFixture {
    pub(crate) tmp: tempfile::TempDir,
}

impl ScopeFixture {
    pub(crate) fn new(locked: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        cfg::test_roots::set(tmp.path());
        let ec = EnvironmentConfig::new_backend(
            "sys".to_string(),
            Backend::Container(ContainerEngine::Podman),
            CONTAINER_BASE_IMAGE.to_string(),
            Some("localhost/morloc-env:sys".to_string()),
            Some(Version::new(0, 98, 1)),
            Vec::new(),
            Vec::new(),
        );
        write_env(Scope::System, "sys", &ec).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::System, "sys").unwrap()).unwrap();
        let f = ScopeFixture { tmp };
        if locked {
            f.chmod_system(0o555);
        }
        f
    }

    pub(crate) fn chmod_system(&self, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fn walk(p: &std::path::Path, mode: u32) {
            if p.is_dir() {
                for e in fs::read_dir(p).unwrap() {
                    walk(&e.unwrap().path(), mode);
                }
                fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
            }
        }
        walk(&self.tmp.path().join("system"), mode);
    }
}

impl Drop for ScopeFixture {
    fn drop(&mut self) {
        self.chmod_system(0o755);
    }
}

pub(crate) fn running_as_root() -> bool {
    nix::unistd::getuid().is_root()
}

pub(crate) fn write_default(scope: Scope, name: Option<&str>) {
    // A name of no environment records an id of none.
    let id = name.map(|n| match cfg::find_env_scope(n) {
        Ok(scope) => cfg::env_id(scope, n).unwrap(),
        Err(_) => cfg::new_env_id().unwrap(),
    });
    let cfg_data = Config { default_id: id, ..Config::default() };
    cfg::write_config(&cfg::config_path(scope), &cfg_data).unwrap();
}

/// Give environment `name` an id, as `new` does before anything else.
pub(crate) fn give_id(scope: Scope, name: &str) {
    let path = cfg::env_id_path(scope, name);
    if !path.exists() {
        cfg::write_env_id(scope, name, &cfg::new_env_id().unwrap()).unwrap();
    }
}

/// Record environment `name`, giving it an id first if it has none.
pub(crate) fn write_env(scope: Scope, name: &str, ec: &EnvironmentConfig) -> crate::error::Result<()> {
    give_id(scope, name);
    cfg::write_env_config(scope, name, ec)
}

pub(crate) fn add_env(scope: Scope, name: &str) {
    let ec = EnvironmentConfig::new_backend(
        name.to_string(), Backend::Container(ContainerEngine::Podman),
        CONTAINER_BASE_IMAGE.to_string(), None, None, Vec::new(), Vec::new(),
    );
    write_env(scope, name, &ec).unwrap();
}

/// A host command as text: its program, arguments, working directory and the
/// variables mim sets on it, sorted, with `data` shown as `$DATA`. What the
/// ambient scrub sets or removes on its own depends on the environment the
/// tests run in, so it is left out.
pub(crate) fn command_text(cmd: &std::process::Command, data: &std::path::Path) -> String {
    let mut scrubbed = std::process::Command::new("x");
    morloc_deps::ambient::scrub(&mut scrubbed);
    let ambient: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)> = scrubbed
        .get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(|v| v.to_os_string())))
        .collect();
    let d = data.to_string_lossy().to_string();
    let show = |s: &std::ffi::OsStr| s.to_string_lossy().replace(&d, "$DATA");
    let mut out = format!("program {}\n", show(cmd.get_program()));
    for a in cmd.get_args() {
        out.push_str(&format!("arg {}\n", show(a)));
    }
    if let Some(dir) = cmd.get_current_dir() {
        out.push_str(&format!("cwd {}\n", show(dir.as_os_str())));
    }
    let mut set: Vec<(String, String)> = cmd
        .get_envs()
        .filter(|(k, v)| !ambient.iter().any(|(ak, av)| ak == k && av.as_deref() == *v))
        .filter_map(|(k, v)| v.map(|v| (show(k), show(v))))
        .collect();
    set.sort();
    for (k, v) in set {
        out.push_str(&format!("env {k}={v}\n"));
    }
    out
}

/// A native environment's toolchain record whose activation sets the
/// variables mim also sets, so a golden shows which one wins.
pub(crate) fn native_runtime(fhs_wrapper: Option<&str>) -> NativeRuntime {
    NativeRuntime {
        activation_env: vec![
            ("PATH".to_string(), "/prefix/bin:/usr/bin".to_string()),
            ("CONDA_PREFIX".to_string(), "/prefix".to_string()),
            ("CC".to_string(), "/prefix/bin/cc".to_string()),
            (crate::envvars::HOME.to_string(), "/from/activation".to_string()),
            ("A".to_string(), "activation".to_string()),
        ],
        manager_version: None,
        morloc_bin: Some(std::path::PathBuf::from("/prefix/bin/morloc")),
        fhs_wrapper: fhs_wrapper.map(str::to_string),
        stale_capture: false,
    }
}

/// A container launch as text, one argument per line, with the data dir and
/// its prefix volume shown as `$DATA` and `$PREFIX_VOLUME`.
pub(crate) fn argv_text(engine: ContainerEngine, cfg: &crate::container::RunConfig, data: &std::path::Path) -> String {
    let d = data.to_string_lossy().to_string();
    let volume = crate::paths::prefix_volume(data);
    crate::container::build_run_args(engine, &[], cfg)
        .iter()
        .map(|a| a.replace(&volume, "$PREFIX_VOLUME").replace(&d, "$DATA"))
        .collect::<Vec<_>>()
        .join("\n")
}

