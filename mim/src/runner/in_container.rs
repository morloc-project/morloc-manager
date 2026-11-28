//! Running a command or a serve inside the environment's container.

use std::io::IsTerminal;

use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::runner;
use crate::config as cfg;
use crate::envlock::ensure_env_ids;
use crate::bridge::setup_slurm_bridge;
use crate::container::require_docker_socket;
use crate::container;
use crate::container::check_podman_additional_stores;
use crate::selinux::detect_selinux;
use crate::selinux::volume_suffix;
use crate::config::flag_source;
use crate::selinux;
use crate::serve::plan::ServeRequest;
use crate::serve::plan::ServeOutcome;
use crate::serve;
use crate::serve::plan::serve_plan;
use crate::materialize::require_materialized;
use crate::arch;
use std::io;
use crate::paths::base_mounts;
use crate::bridge::BRIDGE_SOCK_IN_CONTAINER;
use crate::paths::dev_mounts;
use crate::shellinit;
use crate::shellinit::write_shell_rcfile;
use crate::shellinit::SHELLRC_NAME;
use crate::container::RunConfig;
use crate::container::container_run_passthrough;
use crate::runner::container_command_status;
use crate::runner::engine_failure_status;
use std::fs;
use crate::paths;

/// Container-backend `run`: execute a command inside the environment's image.
/// Invoked through the `Runner` seam (`ContainerRunner`); the target is already
/// resolved by `runner::run_in_env`.
pub(crate) fn container_run_env(
    env: &runner::ResolvedEnv,
    req: &runner::RunRequest,
) -> Result<()> {
    let env_name = env.name.clone();
    let env_scope = env.scope;
    let ec = &env.ec;
    let verbose = req.verbose;
    let shell = req.shell;
    let args: &[String] = &req.args;
    let user_env: &[(String, String)] = &req.user_env;
    let cli_engine_args: &[String] = &req.engine_args;
    let phase = req.phase;
    let slurm_bridge = req.slurm_bridge;
    let engine = ec.engine()?;
    let image = ec.active_image().to_string();
    let data_dir = cfg::env_data_dir(env_scope, &env_name);
    ensure_env_ids(env_scope, &env_name, &data_dir);
    let v_data_dir = data_dir.to_string_lossy().to_string();

    // Optional SLURM submission bridge. The handle's drop tears the
    // listener down and unlinks the UDS at function exit (which only
    // happens after the container has exited synchronously, so the
    // bridge stays alive for the lifetime of every nested remote
    // call).
    let _bridge_guard = if slurm_bridge {
        Some(setup_slurm_bridge(ec)?)
    } else {
        None
    };
    let bridge_mount = _bridge_guard.as_ref().map(|h| h.sock_path().to_path_buf());

    // Warn if a Dockerfile is configured but the layered image hasn't been built
    if ec.dockerfile.is_some() && ec.built_image.is_none() {
        eprintln!("Warning: Dockerfile is configured but image has not been built. Using base image.");
        eprintln!("  Run 'mim update --env {env_name}' to build the Dockerfile layer.");
    }

    // Fail fast with a clear message if docker socket is unreachable
    require_docker_socket(engine)?;

    // Verify the image is accessible before attempting to run
    if !container::image_exists_locally(engine, &image) {
        // Show the raw container engine error before our hint
        if let Some(raw_err) = container::image_inspect_stderr(engine, &image) {
            let trimmed = raw_err.trim();
            if !trimmed.is_empty() {
                eprintln!("{trimmed}");
            }
        }
        if env_scope == Scope::System && !check_podman_additional_stores(engine) {
            return Err(ManagerError::EnvError(format!(
                "Image '{image}' not found. The environment '{env_name}' is a system environment \
                 but Podman is not configured to see rootful images.\n\
                 Option 1 (recommended): Use Docker for system environments.\n\
                 Option 2: Add to [storage.options] in /etc/containers/storage.conf:\n\n  \
                 additionalimagestores = [\"/var/lib/containers/storage\"]\n\n\
                 Note: Option 2 may cause storage locking conflicts on Fedora and Debian.\n"
            )));
        }
        let hint = if env_scope == Scope::System {
            format!("Ask your administrator to run: sudo mim update --env {env_name}")
        } else {
            format!("Run 'mim update --env {env_name}' to build it.")
        };
        return Err(ManagerError::EnvError(format!(
            "Image '{image}' not found locally. {hint}"
        )));
    }

    let se_mode = detect_selinux();
    let suffix = volume_suffix(se_mode);
    let home = dirs::home_dir()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let cwd = work_mount_dir()?;
    let run_home = run_home_mount(env_scope, &env_name, ec, &data_dir, engine)?;

    // Materialize flags from env.flags.yaml for the active phase + engine,
    // then append CLI one-shot overrides. The flag-file errors out on the
    // legacy flat env.flags format with a migration hint.
    let mut extra_flags = flag_source(env_scope, &env_name, req.flagfile.as_deref())?
        .materialize(phase, engine);
    extra_flags.extend(cli_engine_args.iter().cloned());

    let is_init = matches!(args, [a, b, ..] if a == "morloc" && b == "init");
    let is_home_dir = normalize_trailing(&cwd) == normalize_trailing(&home);
    // A dev env's compiler is host-mounted (dev-bin), not baked into the image.
    let is_dev = ec.dev.is_some();
    let platform = ec.oci_arch()?;

    let label_disable = selinux_disables_labels(is_init, suffix, is_home_dir);
    if !is_init && !suffix.is_empty() && !label_disable {
        selinux::validate_mount_path(&cwd)?;
    }
    run_with_config(
        engine, verbose, &env_name, &image, &v_data_dir, &home, &cwd, suffix, label_disable,
        shell, args, is_init, &ec.shm_size, &extra_flags, user_env,
        bridge_mount.as_deref(), is_dev, run_home.as_deref(), platform,
    )
}

/// Container-backend serve launch (behind `ContainerRunner::serve`). Builds the
/// serve plan (security tiers + netns), launches the container, and prints
/// container-specific status; shared orchestration runs in the `start` handler.
pub(crate) fn container_serve(
    env: &runner::ResolvedEnv,
    req: &ServeRequest,
) -> Result<ServeOutcome> {
    let ec = &env.ec;
    let env_name = &env.name;
    let engine = ec.engine()?;
    let image = ec.active_image().to_string();
    let data_dir = cfg::env_data_dir(env.scope, env_name);
    let container_name = serve::serve_container_name(env_name);
    if ec.dockerfile.is_some() && ec.built_image.is_none() {
        eprintln!("Warning: Dockerfile is configured but image has not been built. Using base image.");
        eprintln!("  Run 'mim update --env {env_name}' to build the Dockerfile layer.");
    }

    let plan = serve_plan(
        engine, &req.spec, req.container_port, req.host_port,
        req.expose, req.allow_plaintext, req.allow_no_auth, req.unsafe_serve,
        req.eval_allow_no_auth, cfg!(target_os = "linux"), req.token.clone(),
    )?;
    let user_env = req.user_env.clone();
    let mut mcp_token: Option<String> = None;
    let mut secret_env = Vec::new();
    if let Some(t) = plan.token {
        mcp_token = Some(t.clone());
        secret_env.push(("MORLOC_MCP_TOKEN".to_string(), t));
    }
    let mut extra_flags = flag_source(env.scope, env_name, req.flagfile.as_deref())?
        .materialize(Phase::Start, engine);
    extra_flags.extend(req.engine_args.iter().cloned());

    // Serving mounts the runtime and the toolchain, so a half-provisioned
    // environment must be refused here rather than starting a container that
    // shadows the image with empty directories.
    require_materialized(&data_dir.to_string_lossy(), false)?;

    let platform = ec.oci_arch()?;
    serve::serve_environment(
        engine, req.verbose, &image, &data_dir.to_string_lossy(), &container_name,
        &[(req.host_port, req.container_port)], plan.publish_host.as_deref(), plan.network.as_deref(),
        &extra_flags, &Some(ec.shm_size.clone()), &user_env, &secret_env, &plan.command,
        ec.mount_home.as_deref(), platform,
    )?;

    let url_host = if req.expose {
        eprintln!("Serving '{env_name}' on 0.0.0.0:{} (EXPOSED, plaintext).", req.host_port);
        eprintln!("  A bearer token over plaintext stops scanners, not eavesdroppers.");
        eprintln!("  Do not commit the printed token into a project-scoped .mcp.json.");
        serve::system_hostname()
    } else if plan.unsafe_unconfined {
        eprintln!("DANGER: serving '{env_name}' on 127.0.0.1:{} UNAUTHENTICATED (--unsafe).", req.host_port);
        eprintln!("  Reachable by any container co-resident on the engine's network. Trusted hosts only.");
        "127.0.0.1".to_string()
    } else if mcp_token.is_some() {
        eprintln!("Serving '{env_name}' on 127.0.0.1:{} (loopback; token required on this engine).", req.host_port);
        "127.0.0.1".to_string()
    } else {
        eprintln!("Serving '{env_name}' on 127.0.0.1:{} (host-local; no token needed).", req.host_port);
        "127.0.0.1".to_string()
    };

    Ok(ServeOutcome {
        handle: ServeHandle::Container { engine, name: container_name },
        url_host,
        token: mcp_token,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_with_config(
    engine: ContainerEngine,
    verbose: bool,
    env_name: &str,
    image: &str,
    v_data_dir: &str,
    home: &str,
    cwd: &str,
    suffix: &str,
    label_disable: bool,
    shell: bool,
    args: &[String],
    is_init: bool,
    shm_size: &str,
    extra_flags: &[String],
    user_env: &[(String, String)],
    bridge_socket: Option<&std::path::Path>,
    is_dev: bool,
    mount_home: Option<&str>,
    platform: Option<arch::Arch>,
) -> Result<()> {
    if shell {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            eprintln!("Error: an interactive shell requires a terminal (TTY).");
            eprintln!("If connecting over SSH, use: ssh -t <host> mim shell");
            std::process::exit(1);
        }
    }
    let cfg = run_config(
        engine, env_name, image, v_data_dir, home, cwd, suffix, label_disable, shell, args, is_init,
        shm_size, extra_flags, user_env, bridge_socket, is_dev, mount_home, platform,
    )?;
    let status = container_run_passthrough(engine, verbose, shell, &cfg)?;
    if status.success() {
        return Ok(());
    }
    match container_command_status(engine, status) {
        Some(code) => std::process::exit(code),
        None => Err(ManagerError::EngineError {
            engine,
            code: engine_failure_status(engine),
            stderr: "Container engine error".to_string(),
        }),
    }
}

/// The container a `run`, `shell` or in-environment `morloc init` launches.
#[allow(clippy::too_many_arguments)]
fn run_config(
    engine: ContainerEngine,
    env_name: &str,
    image: &str,
    v_data_dir: &str,
    home: &str,
    cwd: &str,
    suffix: &str,
    label_disable: bool,
    shell: bool,
    args: &[String],
    is_init: bool,
    shm_size: &str,
    extra_flags: &[String],
    user_env: &[(String, String)],
    bridge_socket: Option<&std::path::Path>,
    is_dev: bool,
    mount_home: Option<&str>,
    platform: Option<arch::Arch>,
) -> Result<RunConfig> {
    require_materialized(v_data_dir, is_init || is_dev)?;

    let mh = paths::CONTAINER_MORLOC_HOME;
    let (base_binds, base_volumes) = base_mounts(v_data_dir);
    let work_mount = if is_init {
        Vec::new()
    } else {
        vec![(cwd.to_string(), paths::CONTAINER_WORK.to_string())]
    };
    // Bridge socket bind-mount goes into a fixed in-container path so
    // libmorloc.so finds it via MORLOC_BRIDGE_SOCKET (set below).
    let bridge_mount: Vec<(String, String)> = match bridge_socket {
        Some(host) => vec![(
            host.to_string_lossy().to_string(),
            BRIDGE_SOCK_IN_CONTAINER.to_string(),
        )],
        None => Vec::new(),
    };
    // Dev envs additionally mount the source-built compiler (dev-bin). The
    // source tree itself is not mounted; the developer works from the cwd mount.
    let dev_mount: Vec<(String, String)> = if is_dev {
        dev_mounts(v_data_dir)
    } else {
        Vec::new()
    };
    // A configured host home shadows the env-owned `<data_dir>/home` for this run.
    let home_mount = paths::home_mount(mount_home)?;
    let all_mounts: Vec<(String, String)> = base_binds
        .into_iter()
        .chain(work_mount)
        .chain(bridge_mount)
        .chain(dev_mount)
        .chain(home_mount)
        .collect();
    let work_dir = if is_init {
        mh.to_string()
    } else {
        paths::CONTAINER_WORK.to_string()
    };
    // The container runs as the invoking host user (container::identity_flags),
    // so the in-container environment must not assume a real, writable $HOME.
    // The two engine families differ in one decisive way: Apptainer mounts the
    // host $HOME by default, docker/podman do NOT.
    //
    // Apptainer: the host $HOME is present and writable, so `morloc init` can
    // symlink the freshly installed nexus/manager binaries into a morloc-owned
    // subdir of it (`~/.local/share/morloc/bin/`) -- morloc-owned space that
    // avoids clobbering the user's general-purpose `~/.local/bin/` -- and we add
    // that dir to PATH so the symlinks are findable.
    //
    // Docker/Podman: the host $HOME is NOT mounted, so anything HOME-relative
    // (cargo's default CARGO_HOME, `morloc init`'s bin-link mkdir) would target
    // an unwritable path and fail. HOME is the env-owned CONTAINER_HOME (an
    // in-image symlink to the mounted state home) and CARGO_HOME is pinned under
    // the mounted state; the convenience bin-link is skipped
    // (`MORLOC_BIN_LINK_DIR=""`) since the binaries are already on PATH via
    // `$MORLOC_HOME/bin`. RUSTUP_HOME is intentionally NOT set here so the image's
    // read-only toolchain ENV (/opt/rust/rustup) stays authoritative.
    //
    // Either way `user_env` is appended last, so `-x --env ...` overrides win.
    // CONTAINER_HOME resolves to `<state>/home`; create that dir on the host
    // bind-mount side so pool daemons/tools that touch $HOME do not hit ENOENT --
    // the env-create loop does not make it, and existing environments predate it.
    // Best-effort: a failure here means the data dir is unwritable, which fails
    // loudly downstream.
    if engine.is_oci() {
        let _ = cfg::ensure_env_home(&v_data_dir);
    }
    let mut env_vars = match engine {
        ContainerEngine::Apptainer => {
            let link_dir = format!("{home}/{MORLOC_BIN_LINK_REL}");
            vec![
                ("HOME".to_string(), home.to_string()),
                ("MORLOC_HOME".to_string(), mh.to_string()),
                (
                    "MORLOC_STATE".to_string(),
                    paths::CONTAINER_MORLOC_STATE.to_string(),
                ),
                ("MORLOC_BIN_LINK_DIR".to_string(), link_dir.clone()),
                (
                    "PATH".to_string(),
                    format!("{link_dir}:{}", paths::container_path(mh)),
                ),
            ]
        }
        ContainerEngine::Docker | ContainerEngine::Podman => {
            // Shared docker/podman base (HOME/MORLOC_HOME/PATH); add the
            // build-phase-only vars this call site owns.
            let mut v = paths::oci_base_env(mh);
            // Explicit skip: SystemConfig.hs treats "" as "do not link".
            v.push(("MORLOC_BIN_LINK_DIR".to_string(), String::new()));
            // Writable, mounted, persisted cargo cache for Rust pool builds
            // (under the mounted state root, not the baked runtime).
            v.push((
                "CARGO_HOME".to_string(),
                format!("{}/.cargo", paths::CONTAINER_MORLOC_STATE),
            ));
            // Managed-env marker + pixi location, so an in-container `morloc make`
            // provisions its package.yaml deps via `morloc-env` (the compiler's
            // callback gates on MORLOC_ENV). Shared with `info` via oci_managed_markers.
            v.extend(paths::oci_managed_markers());
            v
        }
    };
    if bridge_socket.is_some() {
        env_vars.push((
            "MORLOC_BRIDGE_SOCKET".to_string(),
            BRIDGE_SOCK_IN_CONTAINER.to_string(),
        ));
    }
    // Conda CLI tools added as extras (e.g. `nvim`) resolve their shared libraries
    // via their own `$ORIGIN/../lib` conda-forge RUNPATH, and the image ENTRYPOINT
    // (`morloc-activate`) already sets CONDA_PREFIX + sources activate.d for every
    // run. We deliberately do NOT put the conda lib dir on `LD_LIBRARY_PATH`: it
    // would shadow the SYSTEM libgmp/libffi/libtinfo/libz the source-built morloc
    // compiler and stack/ghc link against (the dev image apt-installs those), which
    // would break `morloc`/`stack` invoked from the dev shell. A conda tool whose
    // own RUNPATH is broken is a packaging bug to pin/fix, not to paper over here.
    // MORLOC_RUNTIME_DIR is intentionally NOT set for a dev env: the source tree is
    // not mounted at a fixed path, so the developer points `morloc init`/`make`
    // at their working copy (e.g. `MORLOC_RUNTIME_DIR=$PWD/runtime`) themselves.
    env_vars.extend(user_env.iter().cloned());
    let cmd = if shell {
        // The image ships bash; tag its prompt with the env name. The rcfile is
        // written into the state dir (v_data_dir), which is bind-mounted at
        // CONTAINER_MORLOC_STATE, so bash reads it from that in-container path.
        // It sources the container's real bash init, so no image file is edited.
        let mut c = vec!["/bin/bash".to_string()];
        let bashrc = shellinit::default_bashrc(&cfg::config_dir(Scope::Local));
        if write_shell_rcfile(std::path::Path::new(v_data_dir), env_name, &bashrc).is_some() {
            c.push("--rcfile".to_string());
            c.push(format!("{}/{}", paths::CONTAINER_MORLOC_STATE, SHELLRC_NAME));
        }
        Some(c)
    } else if args.is_empty() {
        None
    } else {
        Some(args.to_vec())
    };

    let cfg = RunConfig {
        image: image.to_string(),
        bind_mounts: all_mounts,
        volumes: base_volumes,
        env: env_vars,
        interactive: shell,
        shm_size: Some(shm_size.to_string()),
        work_dir: Some(work_dir),
        selinux_suffix: suffix.to_string(),
        label_disable,
        command: cmd,
        extra_flags: extra_flags.to_vec(),
        platform,
        ..RunConfig::new(image)
    };
    Ok(cfg)
}

fn normalize_trailing(p: &str) -> String {
    let mut s = p.to_string();
    if !s.ends_with('/') {
        s.push('/');
    }
    s
}

/// RUN-1: the home directory is unsafe to relabel, so a run from it under
/// SELinux mounts it with labelling disabled for that container.
fn selinux_disables_labels(is_init: bool, suffix: &str, is_home_dir: bool) -> bool {
    !is_init && !suffix.is_empty() && is_home_dir
}

/// The host directory a run mounts as the container's `$HOME`, `None` for the
/// env-owned `<data_dir>/home`. A configured `mount_home` wins. A user who
/// cannot write the environment (anyone but root, for a system one) gets a
/// home of their own instead, so tools that write `$HOME` work and nothing
/// lands in the shared environment. Apptainer mounts the host home itself.
fn run_home_mount(
    scope: Scope,
    name: &str,
    ec: &EnvironmentConfig,
    data_dir: &std::path::Path,
    engine: ContainerEngine,
) -> Result<Option<String>> {
    if ec.mount_home.is_some() || !engine.is_oci() || scope == Scope::Local {
        return Ok(ec.mount_home.clone());
    }
    if cfg::dir_writable(data_dir) {
        return Ok(None);
    }
    let home = cfg::system_env_user_home(name);
    fs::create_dir_all(&home).map_err(|e| {
        ManagerError::EnvError(format!("cannot create {}: {e}", home.display()))
    })?;
    Ok(Some(home.to_string_lossy().to_string()))
}

/// The current directory, as the host path mounted read-write at the
/// container's work directory, after [`check_work_dir`].
pub(crate) fn work_mount_dir() -> Result<String> {
    let cwd = std::env::current_dir().map_err(|e| {
        ManagerError::EnvError(format!("cannot resolve the current directory: {e}"))
    })?;
    check_work_dir(&cwd)?;
    Ok(cwd.to_string_lossy().to_string())
}

/// Refuse a working directory that resolves to `/`: mounting it read-write
/// would hand the container the whole host filesystem.
fn check_work_dir(cwd: &std::path::Path) -> Result<()> {
    let real = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    if real == std::path::Path::new("/") {
        return Err(ManagerError::EnvError(
            "cannot run from the root directory (/): the working directory is mounted \
             read-write into the environment, and mounting / would expose the whole \
             host. Change to a project directory first."
                .to_string(),
        ));
    }
    Ok(())
}

/// Path under the user's home that mim exports as
/// `MORLOC_BIN_LINK_DIR` to the in-container `morloc init`. The Haskell side
/// (SystemConfig.hs) symlinks newly installed nexus/manager binaries here so
/// they end up on PATH (see the comment in `run_config`). Kept as a
/// relative path because the absolute form depends on the in-container $HOME,
/// which mim computes per-invocation.
const MORLOC_BIN_LINK_REL: &str = ".local/share/morloc/bin";

#[cfg(test)]
mod tests {
    use super::*;

    /// A data dir that passes `require_materialized`.
    fn materialized_data_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mirror = dir.path().join("pixi").join(morloc_deps::abi::CONDA_META_MIRROR);
        std::fs::create_dir_all(&mirror).unwrap();
        std::fs::write(mirror.join("x"), "").unwrap();
        std::fs::create_dir_all(dir.path().join("runtime/bin")).unwrap();
        std::fs::write(dir.path().join("runtime/bin/x"), "").unwrap();
        dir
    }

    /// RUN-1: the container each kind of `run` launches, per engine, as argv.
    /// The same variable is set by the user and by the flags, so the golden
    /// also pins which wins.
    #[test]
    fn run_launches_are_unchanged() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let data = materialized_data_dir();
        let d = data.path().to_string_lossy().to_string();
        let volume = paths::prefix_volume(data.path());
        let user = vec![("A".to_string(), "user".to_string())];
        let flags: Vec<String> = ["-e", "A=flag", "--gpus=all"].iter().map(|s| s.to_string()).collect();
        let make: Vec<String> = ["morloc", "make", "x.loc"].iter().map(|s| s.to_string()).collect();
        let init: Vec<String> = ["morloc", "init", "-f"].iter().map(|s| s.to_string()).collect();
        let bridge = std::path::PathBuf::from("/run/user/1/mim-bridge.sock");
        let mounted_home = format!("{d}/mounted-home");
        std::fs::create_dir_all(&mounted_home).unwrap();
        let mut out = String::new();
        let mut case = |title: &str, engine: ContainerEngine, cfg: RunConfig| {
            out.push_str(&format!("== {title} ({})\n", engine.name()));
            for a in crate::container::build_run_args(engine, &[], &cfg) {
                out.push_str(&a.replace(&volume, "$PREFIX_VOLUME").replace(&d, "$DATA"));
                out.push('\n');
            }
            out.push('\n');
        };
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker, ContainerEngine::Apptainer] {
            let cfg = run_config(
                engine, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &make, false,
                "2g", &flags, &user, None, false, None, None,
            )
            .unwrap();
            case("run", engine, cfg);
        }
        let shell = run_config(
            ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, true, &[],
            false, "2g", &[], &[], None, false, None, None,
        )
        .unwrap();
        case("shell", ContainerEngine::Podman, shell);
        let init_cfg = run_config(
            ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &init,
            true, "2g", &[], &[], None, false, None, None,
        )
        .unwrap();
        case("init", ContainerEngine::Podman, init_cfg);
        let dev = run_config(
            ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &make,
            false, "2g", &[], &user, Some(&bridge), true, Some(&mounted_home), Some(arch::Arch::Arm64),
        )
        .unwrap();
        case("dev, bridge, mounted home, platform", ContainerEngine::Podman, dev);
        let docker_platform = run_config(
            ContainerEngine::Docker, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &make,
            false, "2g", &flags, &[], None, false, None, Some(arch::Arch::X86_64),
        )
        .unwrap();
        case("platform", ContainerEngine::Docker, docker_platform);
        let bare = run_config(
            ContainerEngine::Apptainer, "e", "img.sif", &d, "/home/u", "/home/u/proj", "", false, false, &[],
            false, "2g", &[], &[], None, false, None, None,
        )
        .unwrap();
        case("no command", ContainerEngine::Apptainer, bare);
        for (label_disable, title) in [(false, "selinux relabel"), (true, "selinux labels disabled")] {
            let cfg = run_config(
                ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", ":z", label_disable,
                false, &make, false, "2g", &[], &[], None, false, None, None,
            )
            .unwrap();
            case(title, ContainerEngine::Podman, cfg);
        }
        crate::testsupport::golden("launch/run.txt", &out);
    }
    use crate::test_fixtures::ScopeFixture;
    use crate::test_fixtures::running_as_root;

    /// RUN-1: under SELinux a run from the home directory mounts it with
    /// labelling disabled, never dropping the mount; elsewhere it relabels.
    #[test]
    fn a_selinux_run_from_home_disables_labels() {
        assert!(selinux_disables_labels(false, ":z", true));
        assert!(!selinux_disables_labels(false, ":z", false));
        assert!(!selinux_disables_labels(false, "", true));
        assert!(!selinux_disables_labels(true, ":z", true));
    }

    #[test]
    fn the_root_directory_is_never_mounted_as_the_work_dir() {
        assert!(check_work_dir(std::path::Path::new("/")).is_err());
        assert!(check_work_dir(std::path::Path::new("//")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("root");
        std::os::unix::fs::symlink("/", &link).unwrap();
        assert!(check_work_dir(&link).is_err());
        assert!(check_work_dir(tmp.path()).is_ok());
    }

    /// A user who may run a system environment but not write it gets a home
    /// of their own; the owner keeps the environment's.
    #[test]
    fn a_run_in_a_read_only_system_environment_gets_a_private_home() {
        if running_as_root() {
            return;
        }
        let _f = ScopeFixture::new(true);
        let ec = cfg::read_env_config(Scope::System, "sys").unwrap();
        let data = cfg::env_data_dir(Scope::System, "sys");
        let home = run_home_mount(Scope::System, "sys", &ec, &data, ContainerEngine::Podman)
            .unwrap()
            .expect("a private home");
        assert_eq!(std::path::PathBuf::from(&home), cfg::system_env_user_home("sys"));
        assert!(std::path::Path::new(&home).is_dir());
        // Apptainer mounts the host home itself.
        let none = run_home_mount(Scope::System, "sys", &ec, &data, ContainerEngine::Apptainer)
            .unwrap();
        assert!(none.is_none());
    }

    #[test]
    fn the_owner_of_an_environment_runs_with_its_own_home() {
        let _f = ScopeFixture::new(false);
        let ec = cfg::read_env_config(Scope::System, "sys").unwrap();
        let data = cfg::env_data_dir(Scope::System, "sys");
        let home = run_home_mount(Scope::System, "sys", &ec, &data, ContainerEngine::Podman).unwrap();
        assert!(home.is_none());
    }
}
