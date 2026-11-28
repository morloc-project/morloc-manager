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
        cfg::write_env_config(Scope::System, "sys", &ec).unwrap();
        fs::create_dir_all(cfg::env_data_dir(Scope::System, "sys")).unwrap();
        let f = ScopeFixture { tmp };
        if locked {
            f.chmod_system(0o555);
        }
        f
    }

    fn chmod_system(&self, mode: u32) {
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
    let cfg_data = Config { default_env: name.map(str::to_string), ..Config::default() };
    cfg::write_config(&cfg::config_path(scope), &cfg_data).unwrap();
}

pub(crate) fn add_env(scope: Scope, name: &str) {
    let ec = EnvironmentConfig::new_backend(
        name.to_string(), Backend::Container(ContainerEngine::Podman),
        CONTAINER_BASE_IMAGE.to_string(), None, None, Vec::new(), Vec::new(),
    );
    cfg::write_env_config(scope, name, &ec).unwrap();
}
