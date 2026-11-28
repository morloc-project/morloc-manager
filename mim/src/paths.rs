//! Paths: what a user's path argument names, and where an environment's
//! files live, in its data directory and inside its container.

use std::path::Path;

use sha2::Digest;

use crate::error::{ManagerError, Result};


// Per-env host-side subdir names shared between the sites that create and
// mount them. `CONTAINER_BUILD_SUBDIR` is the image build context (also the
// release path's context + the materialized-marker dir); `DEV_BIN_SUBDIR` holds
// the compiler the developer builds from source (mounted at run time).
pub(crate) const CONTAINER_BUILD_SUBDIR: &str = "container-build";
pub(crate) const DEV_BIN_SUBDIR: &str = "dev-bin";

/// The mounts every materialize/run of a container env shares, as
/// `(bind mounts, engine volumes)`: the env state dir, its pixi project
/// (`/env`), MORLOC_HOME, and the volumes holding the solved conda prefix and
/// the shared package cache. The dev materialize appends its source/build/dev-bin
/// mounts on top. One source of truth for the base layout, so no run can be
/// given the pixi project without the prefix that belongs to it.
///
/// The prefix is a volume rather than a bind mount because it is a Linux tree
/// that only in-container processes execute, and because a host share need not
/// be able to hold it: conda ships files whose names differ only in case, which
/// a case-folding host filesystem (the macOS default) silently merges. The
/// manifest and lock stay on the bind mount beside it -- the host solves the
/// environment and reads the lock back.
pub(crate) fn base_mounts(v_data_dir: &str) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let binds = vec![
        (v_data_dir.to_string(), CONTAINER_MORLOC_STATE.to_string()),
        (format!("{v_data_dir}/pixi"), CONTAINER_PIXI_DIR.to_string()),
        (format!("{v_data_dir}/runtime"), CONTAINER_MORLOC_HOME.to_string()),
    ];
    let volumes = vec![
        (
            prefix_volume(std::path::Path::new(v_data_dir)),
            format!("{}/.pixi", CONTAINER_PIXI_DIR),
        ),
        (
            PIXI_CACHE_VOLUME.to_string(),
            CONTAINER_PIXI_CACHE.to_string(),
        ),
    ];
    (binds, volumes)
}

/// Extra bind mounts for a dev environment, shared by the run/shell and capture
/// paths so the mount targets live in one place. The source-built compiler
/// (`<env>/dev-bin`) maps to the PATH slot the image expects
/// (`CONTAINER_RUNTIME_BIN`). The morloc source tree itself is NOT mounted: the
/// developer works from the host cwd (mounted at `CONTAINER_WORK`) and points
/// `morloc init`/`make` at it via `MORLOC_RUNTIME_DIR` themselves, so the shell is
/// not tied to a fixed source location or a mandatory `cd`.
pub(crate) fn dev_mounts(v_data_dir: &str) -> Vec<(String, String)> {
    vec![(
        format!("{v_data_dir}/{DEV_BIN_SUBDIR}"),
        CONTAINER_RUNTIME_BIN.to_string(),
    )]
}

/// Expand a bare `~` or a leading `~/` against the home directory; any other path
/// is taken verbatim. Interactive prompts read raw stdin (no shell), so the tilde
/// is expanded here rather than by a shell.
pub(crate) fn expand_tilde(path: &str) -> std::path::PathBuf {
    if let Some(home) = dirs::home_dir() {
        if path == "~" {
            return home;
        }
        if let Some(rest) = path.strip_prefix("~/") {
            return home.join(rest);
        }
    }
    std::path::PathBuf::from(path)
}

/// Anchor a relative path to the current directory. A path a prompt records for
/// later use must not depend on where mim happened to be run from.
pub(crate) fn absolutize(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    }
}

/// In-container MORLOC_HOME: the runtime prefix (bin/lib/include) that
/// `morloc init` builds into the host's `<data>/runtime`, bind-mounted here
/// apart from the state mount so neither shadows the other.
pub const CONTAINER_MORLOC_HOME: &str = "/opt/morloc";

/// In-container MORLOC_STATE: the mutable state root (exe/, fdb/, installed
/// modules, logs), bind-mounted from the host env's data dir.
pub const CONTAINER_MORLOC_STATE: &str = "/opt/morloc-state";

/// In-container HOME for docker/podman: an env-owned, base-independent home so
/// the identity is the same regardless of the base image's /etc/passwd. It is an
/// in-image symlink to the mounted, writable env home under MORLOC_STATE
/// (`/opt/morloc-state/home`), where dotfiles land. Apptainer keeps the host
/// $HOME and does not use this.
pub const CONTAINER_HOME: &str = "/home/morloc";

/// Bind mount for a host-mounted `$HOME` (`EnvironmentConfig::mount_home`), or
/// no mount when the environment owns its home. The target is the state-relative
/// home (`<state>/home`), NOT `CONTAINER_HOME`: the latter is an image-baked
/// symlink to the former, so binding the resolved target keeps the mount
/// independent of how an engine treats a symlinked mount point. It nests inside
/// the state mount, which docker and podman both apply in destination order.
///
/// Errors (rather than mounting) when the recorded directory has gone: docker
/// and podman silently CREATE a missing bind source as a root-owned empty
/// directory, which would hand the user an empty, unwritable home in place of
/// the one they persisted.
pub fn home_mount(mount_home: Option<&str>) -> Result<Vec<(String, String)>> {
    let Some(src) = mount_home else {
        return Ok(Vec::new());
    };
    if !std::path::Path::new(src).is_dir() {
        return Err(ManagerError::EnvError(format!(
            "the environment's host home '{src}' is missing. Restore that directory, \
             or drop the mount with `mim modify --env <env> --no-mount-home`."
        )));
    }
    Ok(vec![(
        src.to_string(),
        format!("{CONTAINER_MORLOC_STATE}/home"),
    )])
}

/// Fixed in-container mount point + working directory for the host cwd on the
/// run/shell/capture paths. A constant (not the literal host path) so the work
/// dir is deterministic regardless of the host user or path: no host-named tree
/// appears under `/`, and it cannot collide with CONTAINER_HOME when the host
/// user happens to be named `morloc`. Safe now that pool artifacts are
/// path-independent (they resolve relative to the manifest, not a baked cwd).
/// Matches the image WORKDIR.
pub const CONTAINER_WORK: &str = "/work";

/// Fixed in-image path to the `libnss_wrapper.so` interposer. The Dockerfile
/// symlinks the apt-installed library (whose real path is arch-dependent) here,
/// so the entrypoint can LD_PRELOAD a stable, single-quote-free path. Used to
/// synthesize a passwd/group entry for the host UID under `--userns=keep-id`,
/// which otherwise has no /etc/passwd entry.
pub const CONTAINER_NSS_WRAPPER_LIB: &str = "/usr/local/lib/morloc-nss-wrapper.so";

/// Fixed path of the `libnss-extrausers` identity file (the module reads this
/// exact location; it is not configurable). Dev images point `nsswitch.conf` at
/// the `extrausers` NSS source and the entrypoint writes the host UID's
/// passwd/group entry here. Unlike nss_wrapper (an `LD_PRELOAD` interposer that
/// the loader strips from setuid binaries), extrausers is a real NSS module, so
/// setuid `sudo` resolves the entry -- which passwordless `sudo` in the dev
/// container requires. The file is world-writable so the (non-root, host-UID)
/// entrypoint can append to it.
pub const CONTAINER_EXTRAUSERS_DIR: &str = "/var/lib/extrausers";

/// System PATH tail appended after the morloc + toolchain dirs for every
/// in-container invocation (run, serve, apptainer).
pub const CONTAINER_PATH_TAIL: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Where the morloc compiler + the Rust source are COPYed in the
/// requirement-derived image (see dockerfile.rs). Must be on PATH so the
/// `morloc` compiler resolves at build/run time. (morloc-nexus is NOT here: it
/// is built from source by `morloc init` into `$MORLOC_HOME/bin`.)
pub const CONTAINER_RUNTIME_BIN: &str = "/opt/morloc-runtime";

/// The pixi-solved conda environment's bin inside the image (WORKDIR `/env`,
/// pixi's default environment). Provides the language toolchain (python, R,
/// ...); PATH is the load-bearing part of pixi activation.
pub const CONTAINER_PIXI_ENV_BIN: &str = "/env/.pixi/envs/default/bin";

/// The pixi PROJECT dir inside the image (holds `pixi.toml`/`pixi.lock` and the
/// solved prefix). Distinct from the state root, so the in-env agent is told
/// this location explicitly (MORLOC_PIXI_DIR) rather than deriving it.
pub const CONTAINER_PIXI_DIR: &str = "/env";

/// The pixi binary inside the image (PIXI_HOME=/opt/pixi; not on the run PATH).
pub const CONTAINER_PIXI_BIN: &str = "/opt/pixi/bin/pixi";

/// In-container mount point for the conda package cache, pointed at by
/// `PIXI_CACHE_DIR` and backed by [`PIXI_CACHE_VOLUME`].
///
/// It is deliberately not under the state mount. Package payloads are unpacked
/// here byte for byte, case-colliding names included, and then copied into the
/// prefix; on a host share that folds letter case one file of every such pair is
/// lost during unpacking, and the copy into the prefix then fails on a source
/// that is no longer there.
pub const CONTAINER_PIXI_CACHE: &str = "/opt/morloc-pixi-cache";

/// The engine volume backing [`CONTAINER_PIXI_CACHE`]. Conda packages are
/// content-addressed, so one cache serves every environment on the machine; it
/// is not per-environment and removing an environment does not remove it.
pub const PIXI_CACHE_VOLUME: &str = "morloc-pixi-cache";

/// The engine volume holding an environment's solved conda prefix, mounted over
/// `<CONTAINER_PIXI_DIR>/.pixi`.
///
/// Only the prefix moves off the host. `pixi.toml` and `pixi.lock` stay on the
/// bind mount beside it, because the host solves the environment (with the
/// host's CA bundle) and reads the lock back; the prefix itself is a Linux tree
/// that only in-container processes ever execute.
///
/// The name carries the environment's directory name so `volume ls` is readable,
/// plus a digest of its full path so two environments cannot share a volume --
/// environment names may contain characters a volume name may not, and are
/// unique only within a scope.
pub fn prefix_volume(env_dir: &Path) -> String {
    let path = env_dir.to_string_lossy();
    let readable: String = env_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect();
    format!("morloc-env-{readable}-{:.8x}-pixi", sha2::Sha256::digest(path.as_bytes()))
}

/// Dev environments only: the ghcup bin dir baked into the dev image
/// (`GHCUP_INSTALL_BASE_PREFIX=/opt`), holding `ghcup`/`stack`. Placed on the run
/// PATH so an interactive dev shell can build the compiler, not just run it. On a
/// release image the dir is absent, so the PATH entry is a harmless no-op.
pub const CONTAINER_GHCUP_BIN: &str = "/opt/.ghcup/bin";


/// The in-container PATH for a requirement-derived image: installed program
/// launchers + shims + the init-built morloc-nexus (`$MORLOC_HOME/bin`), the
/// morloc compiler, the pixi toolchain, then the system tail. Single source of
/// truth for every in-container PATH.
pub fn container_path(mh: &str) -> String {
    // CONTAINER_GHCUP_BIN exists only in a dev image (a harmless no-op otherwise),
    // so an interactive dev shell has `stack`/`ghc` on PATH.
    format!("{mh}/bin:{CONTAINER_RUNTIME_BIN}:{CONTAINER_PIXI_ENV_BIN}:{CONTAINER_GHCUP_BIN}:{CONTAINER_PATH_TAIL}")
}

/// Base env for a docker/podman in-container process. MORLOC_HOME is the baked
/// runtime prefix; MORLOC_STATE is the mounted, writable state root; HOME is the
/// env-owned CONTAINER_HOME (an in-image symlink to the mounted env home under
/// state), so pool daemons/tools have a writable home. `morloc-nexus` finds
/// `libmorloc.so` via its own baked `bin/../lib` RUNPATH (the runtime is no
/// longer shadowed), so no `LD_LIBRARY_PATH` override is needed. Callers extend
/// this with phase-specific vars (CARGO_HOME/MORLOC_BIN_LINK_DIR, user_env).
/// Apptainer mounts the host $HOME and uses its own env, so it does not use this.
pub fn oci_base_env(mh: &str) -> Vec<(String, String)> {
    vec![
        ("MORLOC_HOME".to_string(), mh.to_string()),
        ("MORLOC_STATE".to_string(), CONTAINER_MORLOC_STATE.to_string()),
        ("HOME".to_string(), CONTAINER_HOME.to_string()),
        ("PATH".to_string(), container_path(mh)),
        // Off the state mount: see CONTAINER_PIXI_CACHE.
        ("PIXI_CACHE_DIR".to_string(), CONTAINER_PIXI_CACHE.to_string()),
        // A UTF-8 locale (C.UTF-8 is built into the base image's glibc) so the
        // compiler and programs can emit non-ASCII to stdout; under the default C
        // locale that fails with "commitBuffer: invalid argument".
        ("LANG".to_string(), "C.UTF-8".to_string()),
        ("LC_ALL".to_string(), "C.UTF-8".to_string()),
    ]
}

/// The OCI managed-environment markers appended for an in-container `morloc make`:
/// the `MORLOC_ENV` gate the compiler's dependency callback checks; the build hook
/// (`MORLOC_BUILD_HOOK` = the staged mim agent, run as `mim sync ...`) and
/// `MORLOC_BIN` (the staged compiler) it needs to provision, both under
/// `CONTAINER_RUNTIME_BIN`; plus the baked pixi location (`/env`, distinct from the
/// state root). Shared so `mim info` reports exactly the markers a run
/// exports.
pub fn oci_managed_markers() -> Vec<(String, String)> {
    vec![
        ("MORLOC_ENV".to_string(), "container".to_string()),
        // DEP-11: the environment's store, mounted from its data dir.
        ("MORLOC_ENV_STORE".to_string(), CONTAINER_MORLOC_STATE.to_string()),
        ("MORLOC_BUILD_HOOK".to_string(), format!("{CONTAINER_RUNTIME_BIN}/mim")),
        ("MORLOC_BIN".to_string(), format!("{CONTAINER_RUNTIME_BIN}/morloc")),
        ("MORLOC_PIXI".to_string(), CONTAINER_PIXI_BIN.to_string()),
        ("MORLOC_PIXI_DIR".to_string(), CONTAINER_PIXI_DIR.to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container;
    use crate::types::ContainerEngine;
    use crate::container::build_run_args;
    use crate::container::RunConfig;

    #[test]
    fn the_prefix_volume_covers_the_pixi_project_it_belongs_to() {
        let (binds, volumes) = base_mounts("/data/environments/latest");
        // The project dir is a bind mount, so the host keeps writing pixi.toml
        // and reading pixi.lock.
        assert!(binds
            .iter()
            .any(|(h, c)| h == "/data/environments/latest/pixi" && c == CONTAINER_PIXI_DIR));
        // The solved prefix is a volume mounted over `.pixi` inside it, so the
        // manifest stays on the host and the prefix does not.
        let prefix_target = format!("{}/.pixi", CONTAINER_PIXI_DIR);
        let (vol, _) = volumes
            .iter()
            .find(|(_, c)| *c == prefix_target)
            .expect("the prefix volume must cover the project's .pixi");
        assert_eq!(*vol, prefix_volume(std::path::Path::new("/data/environments/latest")));
        // No bind mount may cover the same place, or it would shadow the volume.
        assert!(!binds.iter().any(|(_, c)| *c == prefix_target));
    }

    #[test]
    fn volumes_render_for_the_oci_engines_and_are_dropped_by_apptainer() {
        let (bind_mounts, volumes) = base_mounts("/data/environments/latest");
        let cfg = RunConfig {
            bind_mounts,
            volumes,
            command: Some(vec!["true".to_string()]),
            ..RunConfig::new("img:1")
        };
        let docker = build_run_args(ContainerEngine::Docker, &[], &cfg).join(" ");
        let vol = prefix_volume(std::path::Path::new("/data/environments/latest"));
        assert!(docker.contains(&format!("{vol}:{}/.pixi", CONTAINER_PIXI_DIR)), "{docker}");
        assert!(
            docker.contains(&format!(
                "{}:{}",
                PIXI_CACHE_VOLUME,
                CONTAINER_PIXI_CACHE
            )),
            "{docker}"
        );
        // Apptainer has no volumes; the bind mount underneath shows through, which
        // is correct on the Linux-only filesystems it runs on.
        let apptainer = build_run_args(ContainerEngine::Apptainer, &[], &cfg).join(" ");
        assert!(!apptainer.contains(&vol), "{apptainer}");
        assert!(apptainer.contains("/data/environments/latest/pixi"), "{apptainer}");
    }

    #[test]
    fn every_mounted_path_entry_is_actually_mounted() {
        // `container_path` advertises where the runtime and the conda toolchain
        // live. Neither is in the image -- `morloc init` writes the runtime after
        // the image is built, and pixi solves the toolchain into its own volume --
        // so a launch path that omits either mount leaves a dead PATH entry and a
        // container with no `morloc-nexus` and no interpreter. Serving did exactly
        // that.
        let (binds, volumes) = base_mounts("/data/environments/latest");
        let path = container_path(CONTAINER_MORLOC_HOME);
        let provided: Vec<&str> = binds
            .iter()
            .chain(volumes.iter())
            .map(|(_, dest)| dest.as_str())
            .collect();
        for root in [CONTAINER_MORLOC_HOME, CONTAINER_PIXI_DIR] {
            assert!(path.contains(root), "{root} is not on PATH: {path}");
            assert!(
                provided.iter().any(|dest| *dest == root),
                "{root} is on PATH but nothing mounts it: {provided:?}"
            );
        }
    }

    #[test]
    fn the_package_cache_is_shared_and_off_the_state_mount() {
        let (_, a) = base_mounts("/data/environments/latest");
        let (_, b) = base_mounts("/data/environments/other");
        let cache_of = |v: &Vec<(String, String)>| {
            v.iter()
                .find(|(_, c)| c == CONTAINER_PIXI_CACHE)
                .expect("a cache volume")
                .0
                .clone()
        };
        // Conda packages are content-addressed, so environments share one cache.
        assert_eq!(cache_of(&a), cache_of(&b));
        // And it must not sit under the state mount, which is host-backed.
        assert!(!CONTAINER_PIXI_CACHE.starts_with(CONTAINER_MORLOC_STATE));
        assert!(oci_base_env(CONTAINER_MORLOC_HOME)
            .contains(&("PIXI_CACHE_DIR".to_string(), CONTAINER_PIXI_CACHE.to_string())));
    }

    #[test]
    fn absolutize_anchors_a_relative_path_to_the_cwd() {
        // A prompt answer like `z/` is recorded in the setup file and resolved
        // later, possibly from another directory, so it cannot stay relative.
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolutize(std::path::Path::new("z/")), cwd.join("z/"));
        assert_eq!(
            absolutize(std::path::Path::new("/host/homes/dev")),
            std::path::PathBuf::from("/host/homes/dev")
        );
    }

    #[test]
    fn missing_host_home_advises_no_mount_home() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("vanished").to_string_lossy().into_owned();
        let err = home_mount(Some(&gone)).unwrap_err().to_string();
        assert!(err.contains("--no-mount-home"), "{err}");
        assert!(!err.contains("--mount-home none"), "{err}");
    }

    #[test]
    fn prefix_volume_names_are_engine_legal_and_readable() {
        let name = prefix_volume(Path::new("/home/z/.local/share/morloc/environments/latest"));
        assert!(name.starts_with("morloc-env-latest-"), "{name}");
        assert!(name.ends_with("-pixi"), "{name}");
        // docker/podman accept [a-zA-Z0-9][a-zA-Z0-9_.-]*
        let mut chars = name.chars();
        assert!(chars.next().unwrap().is_ascii_alphanumeric());
        assert!(chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-'));
    }

    #[test]
    fn prefix_volume_is_stable_and_per_environment() {
        let a = Path::new("/data/environments/latest");
        let b = Path::new("/data/other-scope/environments/latest");
        assert_eq!(prefix_volume(a), prefix_volume(a));
        // Same directory name under a different root: the digest keeps the two
        // environments from sharing one prefix.
        assert_ne!(prefix_volume(a), prefix_volume(b));
    }

    #[test]
    fn a_volume_name_survives_a_data_dir_a_volume_may_not_hold() {
        // The data dir path, unlike the environment name, may hold anything.
        let name = prefix_volume(Path::new("/home/ni\u{f1}o/data/environments/pruebas"));
        assert!(name.is_ascii(), "{name}");
    }

    #[test]
    fn home_mount_errors_when_the_host_home_is_gone() {
        // Docker/podman would create a missing bind source as a root-owned empty
        // directory, silently replacing the home the user persisted.
        assert!(home_mount(Some("/nonexistent/home")).is_err());
    }

    #[test]
    fn home_mount_targets_the_state_home_not_the_symlink() {
        assert!(home_mount(None).unwrap().is_empty());
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().to_str().unwrap();
        let m = home_mount(Some(src)).unwrap();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].0, src);
        // CONTAINER_HOME is an image-baked symlink; binding its resolved target
        // keeps the mount independent of how an engine treats a symlinked target.
        assert_eq!(m[0].1, format!("{}/home", CONTAINER_MORLOC_STATE));
        assert_ne!(m[0].1, CONTAINER_HOME);
    }

    #[test]
    fn mounted_home_nests_inside_the_state_mount_in_run_args() {
        let mut cfg = container::RunConfig::new("img");
        cfg.bind_mounts = vec![(
            "/host/env".to_string(),
            CONTAINER_MORLOC_STATE.to_string(),
        )];
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().to_str().unwrap().to_string();
        cfg.bind_mounts.extend(home_mount(Some(&src)).unwrap());
        let args = container::build_run_args(ContainerEngine::Podman, &[], &cfg);
        let state = format!("/host/env:{}", CONTAINER_MORLOC_STATE);
        let home = format!("{src}:{}/home", CONTAINER_MORLOC_STATE);
        assert!(args.contains(&state));
        assert!(args.contains(&home));
        // The state mount is declared first; engines apply nested mounts in
        // destination order, so the home lands on top of it.
        assert!(
            args.iter().position(|a| *a == state) < args.iter().position(|a| *a == home)
        );
    }
}
