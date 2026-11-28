//! Running a command or a serve inside the environment's container.

use std::io::IsTerminal;

use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::runner::{self, launch};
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
use std::io;
use crate::container::container_run_passthrough;
use crate::runner::container_command_status;
use crate::runner::engine_failure_status;
use std::fs;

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

    let is_init = launch::is_init(args);
    let is_home_dir = normalize_trailing(&cwd) == normalize_trailing(&home);
    let platform = ec.oci_arch()?;

    let label_disable = selinux_disables_labels(is_init, suffix, is_home_dir);
    if !is_init && !suffix.is_empty() && !label_disable {
        selinux::validate_mount_path(&cwd)?;
    }
    if shell && (!io::stdin().is_terminal() || !io::stdout().is_terminal()) {
        eprintln!("Error: an interactive shell requires a terminal (TTY).");
        eprintln!("If connecting over SSH, use: ssh -t <host> mim shell");
        std::process::exit(1);
    }
    let target = launch::Target {
        engine,
        image: &image,
        data_dir: &v_data_dir,
        shm_size: Some(&ec.shm_size),
        mount_home: run_home.as_deref(),
        // A dev env's compiler is host-mounted (dev-bin), not baked into the image.
        dev: ec.dev.is_some(),
        platform,
        selinux_suffix: suffix,
    };
    let purpose = launch::Purpose::Run {
        env_name: &env_name,
        args,
        shell,
        cwd: &cwd,
        home: &home,
        bridge: bridge_mount.as_deref(),
        label_disable,
        user_env,
        flags: &extra_flags,
    };
    let cfg = launch::container_config(&target, purpose)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths;
    use crate::container::RunConfig;
    use crate::arch;

    #[allow(clippy::too_many_arguments)]
    fn run_config(
        engine: ContainerEngine,
        env_name: &str,
        image: &str,
        data_dir: &str,
        home: &str,
        cwd: &str,
        suffix: &str,
        label_disable: bool,
        shell: bool,
        args: &[String],
        shm_size: &str,
        flags: &[String],
        user_env: &[(String, String)],
        bridge: Option<&std::path::Path>,
        dev: bool,
        mount_home: Option<&str>,
        platform: Option<arch::Arch>,
    ) -> Result<RunConfig> {
        let target = launch::Target {
            engine,
            image,
            data_dir,
            shm_size: Some(shm_size),
            mount_home,
            dev,
            platform,
            selinux_suffix: suffix,
        };
        let purpose = launch::Purpose::Run { env_name, args, shell, cwd, home, bridge, label_disable, user_env, flags };
        launch::container_config(&target, purpose)
    }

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
                engine, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &make,
                "2g", &flags, &user, None, false, None, None,
            )
            .unwrap();
            case("run", engine, cfg);
        }
        let shell = run_config(
            ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, true, &[],
            "2g", &[], &[], None, false, None, None,
        )
        .unwrap();
        case("shell", ContainerEngine::Podman, shell);
        let init_cfg = run_config(
            ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &init,
            "2g", &[], &[], None, false, None, None,
        )
        .unwrap();
        case("init", ContainerEngine::Podman, init_cfg);
        let dev = run_config(
            ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &make,
            "2g", &[], &user, Some(&bridge), true, Some(&mounted_home), Some(arch::Arch::Arm64),
        )
        .unwrap();
        case("dev, bridge, mounted home, platform", ContainerEngine::Podman, dev);
        let docker_platform = run_config(
            ContainerEngine::Docker, "e", "img:1", &d, "/home/u", "/home/u/proj", "", false, false, &make,
            "2g", &flags, &[], None, false, None, Some(arch::Arch::X86_64),
        )
        .unwrap();
        case("platform", ContainerEngine::Docker, docker_platform);
        let bare = run_config(
            ContainerEngine::Apptainer, "e", "img.sif", &d, "/home/u", "/home/u/proj", "", false, false, &[],
            "2g", &[], &[], None, false, None, None,
        )
        .unwrap();
        case("no command", ContainerEngine::Apptainer, bare);
        for (label_disable, title) in [(false, "selinux relabel"), (true, "selinux labels disabled")] {
            let cfg = run_config(
                ContainerEngine::Podman, "e", "img:1", &d, "/home/u", "/home/u/proj", ":z", label_disable,
                false, &make, "2g", &[], &[], None, false, None, None,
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
