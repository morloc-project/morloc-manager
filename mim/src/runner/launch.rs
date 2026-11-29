//! RUN-1: what a process launched in an environment's container gets -- its
//! mounts, variables, working directory, lifecycle and flags -- for each
//! purpose it is launched for. Every container launch into an environment is
//! built here, except an Apptainer serve instance (F8): `profile` decides what
//! differs by purpose, and `assemble` applies the rules every purpose shares,
//! in one order.

use std::path::Path;

use crate::arch::Arch;
use crate::bridge::BRIDGE_SOCK_IN_CONTAINER;
use crate::config as cfg;
use crate::container::RunConfig;
use crate::error::Result;
use crate::materialize::require_materialized;
use crate::paths::{self, base_mounts, dev_mounts, CONTAINER_MORLOC_HOME, CONTAINER_MORLOC_STATE, CONTAINER_WORK};
use crate::shellinit::{self, write_shell_rcfile, SHELLRC_NAME};
use crate::types::*;

/// Path under the user's home that mim exports as `MORLOC_BIN_LINK_DIR` to an
/// in-container `morloc init` under Apptainer, which mounts the host home: the
/// compiler links newly installed binaries there so they are on PATH. Relative,
/// since the home is the caller's.
const MORLOC_BIN_LINK_REL: &str = ".local/share/morloc/bin";

/// The environment a launch runs in, as much of it as the launch takes: a
/// launch with no `shm_size` sets none, one with no `mount_home` mounts none,
/// and only a `dev` one mounts the developer's compiler.
pub(crate) struct Target<'a> {
    pub engine: ContainerEngine,
    pub image: &'a str,
    pub data_dir: &'a str,
    pub shm_size: Option<&'a str>,
    pub mount_home: Option<&'a str>,
    pub dev: bool,
    pub platform: Option<Arch>,
    /// The bind-mount relabel suffix of the host's SELinux mode.
    pub selinux_suffix: &'a str,
}

/// What a launch is for, with the inputs only that purpose takes.
pub(crate) enum Purpose<'a> {
    /// `mim run` / `mim shell`. A `morloc init` command is run as an init: in
    /// MORLOC_HOME, without the caller's directory.
    Run {
        env_name: &'a str,
        args: &'a [String],
        shell: bool,
        cwd: &'a str,
        home: &'a str,
        bridge: Option<&'a Path>,
        user_env: &'a [(String, String)],
        flags: &'a [String],
    },
    /// An envspec capture: the compiler's frontend reading a program in the
    /// caller's directory against the installed modules. It needs neither the
    /// toolchain nor the runtime.
    Capture { args: &'a [String], cwd: &'a str, home: &'a str, flags: &'a [String] },
    /// Solving the environment's prefix and building its runtime with `script`.
    Materialize { script: String },
    /// A detached server.
    Serve(Serve<'a>),
    /// A one-shot command checking what the environment holds, such as a
    /// program's `--help`.
    Check { command: Vec<String> },
}

/// The parts of a serve launch no other purpose has.
pub(crate) struct Serve<'a> {
    pub name: &'a str,
    /// SERVE-3: the serve labels: the launch's own mark, so that what it
    /// leaves behind is told from a container someone else gave the same
    /// name, and the scope, environment and uid it serves.
    pub labels: &'a [(String, String)],
    pub ports: &'a [(u16, u16)],
    pub publish_host: Option<&'a str>,
    pub network: Option<&'a str>,
    pub secret_env: &'a [(String, String)],
    pub command: &'a [String],
    pub user_env: &'a [(String, String)],
    pub flags: &'a [String],
}

/// What every serve label's name begins with.
const SERVE_LABELS: &str = "morloc.serve.";

/// RUN-1: whether the caller's directory, mounted under SELinux relabelling
/// `suffix`, is mounted with labelling disabled. The home directory is unsafe
/// to relabel, so it is; any other directory is relabelled, and one unsafe to
/// relabel is refused.
fn work_mount_labels(suffix: &str, cwd: &str, home: &str) -> Result<bool> {
    if suffix.is_empty() {
        return Ok(false);
    }
    let dir = |p: &str| format!("{}/", p.trim_end_matches('/'));
    if dir(cwd) == dir(home) {
        return Ok(true);
    }
    crate::selinux::validate_mount_path(cwd)?;
    Ok(false)
}

/// Whether a run's command is an in-environment `morloc init`.
pub(crate) fn is_init(args: &[String]) -> bool {
    matches!(args, [a, b, ..] if a == "morloc" && b == "init")
}

/// Which of the environment's directories a launch mounts. The order of the
/// fields is the order of the mounts.
struct Mounts<'a> {
    /// The toolchain, the runtime and their volumes, besides the state.
    installation: bool,
    /// The caller's directory, at /work.
    work: Option<&'a str>,
    bridge: Option<&'a Path>,
}

/// What a launch gets that depends on its purpose.
struct Profile<'a> {
    mounts: Mounts<'a>,
    /// Every variable, the caller's last.
    env: Vec<(String, String)>,
    work_dir: Option<String>,
    command: Option<Vec<String>>,
    /// Flags after every option mim sets: the flag file's, then the
    /// command line's.
    flags: Vec<String>,
    interactive: bool,
    label_disable: bool,
    /// Create `<data_dir>/home`, which HOME names, on the host side.
    make_home: bool,
    serve: Option<ServeShape<'a>>,
}

struct ServeShape<'a> {
    name: &'a str,
    ports: &'a [(u16, u16)],
    publish_host: Option<&'a str>,
    network: Option<&'a str>,
    secret_env: &'a [(String, String)],
}

/// The container a launch for `purpose` starts in `target`.
pub(crate) fn container_config(target: &Target, purpose: Purpose) -> Result<RunConfig> {
    let profile = profile(target, purpose)?;
    assemble(target, profile)
}

/// What `purpose` gets. A run checks that the environment is built, and a
/// shell's rcfile is written here.
fn profile<'a>(target: &Target, purpose: Purpose<'a>) -> Result<Profile<'a>> {
    let engine = target.engine;
    let d = target.data_dir;
    let mh = CONTAINER_MORLOC_HOME;
    Ok(match purpose {
        Purpose::Run { env_name, args, shell, cwd, home, bridge, user_env, flags } => {
            let init = is_init(args);
            let label_disable = if init { false } else { work_mount_labels(target.selinux_suffix, cwd, home)? };
            require_materialized(d, init || target.dev)?;
            let mut env = run_env(engine, home);
            if bridge.is_some() {
                env.push((crate::envvars::BRIDGE_SOCKET.to_string(), BRIDGE_SOCK_IN_CONTAINER.to_string()));
            }
            env.extend(user_env.iter().cloned());
            Profile {
                mounts: Mounts { installation: true, work: (!init).then_some(cwd), bridge },
                env,
                work_dir: Some(if init { mh.to_string() } else { CONTAINER_WORK.to_string() }),
                command: if shell {
                    Some(shell_command(d, env_name))
                } else if args.is_empty() {
                    None
                } else {
                    Some(args.to_vec())
                },
                flags: flags.to_vec(),
                interactive: shell,
                label_disable,
                make_home: engine.is_oci(),
                serve: None,
            }
        }
        Purpose::Capture { args, cwd, home, flags } => Profile {
            mounts: Mounts { installation: false, work: Some(cwd), bridge: None },
            env: paths::oci_base_env(mh),
            work_dir: Some(CONTAINER_WORK.to_string()),
            command: Some(args.to_vec()),
            flags: flags.to_vec(),
            interactive: false,
            label_disable: work_mount_labels(target.selinux_suffix, cwd, home)?,
            make_home: true,
            serve: None,
        },
        Purpose::Materialize { script } => Profile {
            mounts: Mounts { installation: true, work: None, bridge: None },
            env: paths::oci_base_env(mh),
            work_dir: Some(paths::CONTAINER_PIXI_DIR.to_string()),
            command: Some(vec!["bash".to_string(), "-c".to_string(), script]),
            flags: Vec::new(),
            interactive: false,
            label_disable: false,
            make_home: false,
            serve: None,
        },
        Purpose::Serve(serve) => {
            if serve.flags.iter().any(|f| f.contains(SERVE_LABELS)) {
                return Err(crate::error::ManagerError::EnvError(format!(
                    "labels {SERVE_LABELS}* are mim's own; a serve's engine flags cannot set them"
                )));
            }
            let mut env = paths::oci_base_env(mh);
            // SERVE-6: the in-environment build hook refuses to provision into
            // a served environment.
            env.push((crate::envvars::IMMUTABLE.to_string(), crate::envvars::ON.to_string()));
            env.extend(serve.user_env.iter().cloned());
            Profile {
                mounts: Mounts { installation: true, work: None, bridge: None },
                env,
                work_dir: None,
                command: Some(serve.command.to_vec()),
                flags: serve
                    .labels
                    .iter()
                    .flat_map(|(k, v)| ["--label".to_string(), format!("{k}={v}")])
                    .chain(serve.flags.iter().cloned())
                    .collect(),
                interactive: false,
                label_disable: false,
                make_home: true,
                serve: Some(ServeShape {
                    name: serve.name,
                    ports: serve.ports,
                    publish_host: serve.publish_host,
                    network: serve.network,
                    secret_env: serve.secret_env,
                }),
            }
        }
        Purpose::Check { command } => Profile {
            mounts: Mounts { installation: true, work: None, bridge: None },
            env: paths::oci_base_env(mh),
            work_dir: None,
            command: Some(command),
            flags: Vec::new(),
            interactive: false,
            label_disable: false,
            make_home: false,
            serve: None,
        },
    })
}

fn assemble(target: &Target, p: Profile) -> Result<RunConfig> {
    let d = target.data_dir;
    let mut cfg = RunConfig::new(target.image);
    let (binds, volumes) = base_mounts(d);
    if p.mounts.installation {
        cfg.bind_mounts = binds;
        cfg.volumes = volumes;
    } else {
        cfg.bind_mounts = vec![(d.to_string(), CONTAINER_MORLOC_STATE.to_string())];
    }
    if let Some(cwd) = p.mounts.work {
        cfg.bind_mounts.push((cwd.to_string(), CONTAINER_WORK.to_string()));
    }
    if let Some(sock) = p.mounts.bridge {
        cfg.bind_mounts.push((sock.to_string_lossy().to_string(), BRIDGE_SOCK_IN_CONTAINER.to_string()));
    }
    if target.dev {
        cfg.bind_mounts.extend(dev_mounts(d));
    }
    cfg.bind_mounts.extend(paths::home_mount(target.mount_home)?);
    if p.make_home {
        let _ = cfg::ensure_env_home(d);
    }
    cfg.env = p.env;
    cfg.work_dir = p.work_dir;
    cfg.command = p.command;
    cfg.interactive = p.interactive;
    cfg.selinux_suffix = target.selinux_suffix.to_string();
    cfg.label_disable = p.label_disable;
    cfg.platform = target.platform;
    cfg.shm_size = target.shm_size.map(str::to_string);
    cfg.extra_flags = p.flags;
    if let Some(serve) = p.serve {
        cfg.extra_flags.insert(0, "-d".to_string());
        cfg.secret_env = serve.secret_env.to_vec();
        cfg.read_only = true;
        cfg.remove_after = false;
        // RUN-1: a server runs as container root under rootless docker, so it
        // holds no capability.
        cfg.hardened = true;
        cfg.name = Some(serve.name.to_string());
        cfg.ports = serve.ports.to_vec();
        cfg.publish_host = serve.publish_host.map(str::to_string);
        cfg.network = serve.network.map(str::to_string);
    }
    Ok(cfg)
}

/// The variables a run sets before the caller's own. Docker and Podman do not
/// mount the host home, so HOME is the environment's own and the compiler
/// links no binaries; Apptainer mounts it, so it is the caller's and the
/// compiler links into it. The conda lib directory is not put on
/// LD_LIBRARY_PATH: it would shadow the system libraries a source-built
/// compiler links against. A dev environment gets no MORLOC_RUNTIME_DIR: its
/// source tree is the developer's working copy, not a fixed mount. RUSTUP_HOME
/// is left to the image, whose toolchain is read-only.
pub(crate) fn run_env(engine: ContainerEngine, home: &str) -> Vec<(String, String)> {
    let mh = CONTAINER_MORLOC_HOME;
    match engine {
        ContainerEngine::Apptainer => {
            let link_dir = format!("{home}/{MORLOC_BIN_LINK_REL}");
            vec![
                ("HOME".to_string(), home.to_string()),
                (crate::envvars::HOME.to_string(), mh.to_string()),
                (crate::envvars::STATE.to_string(), CONTAINER_MORLOC_STATE.to_string()),
                (crate::envvars::BIN_LINK_DIR.to_string(), link_dir.clone()),
                ("PATH".to_string(), format!("{link_dir}:{}", paths::container_path(mh))),
            ]
        }
        ContainerEngine::Docker | ContainerEngine::Podman => {
            let mut v = paths::oci_base_env(mh);
            v.push((crate::envvars::BIN_LINK.to_string(), crate::envvars::OFF.to_string()));
            v.push(("CARGO_HOME".to_string(), format!("{CONTAINER_MORLOC_STATE}/.cargo")));
            v.extend(paths::oci_managed_markers());
            v
        }
    }
}

/// An interactive bash whose prompt names the environment. The rcfile is
/// written into the state dir and read from the state mount.
fn shell_command(data_dir: &str, env_name: &str) -> Vec<String> {
    let mut c = vec!["/bin/bash".to_string()];
    let bashrc = shellinit::default_bashrc(&cfg::config_dir(Scope::Local));
    if write_shell_rcfile(Path::new(data_dir), env_name, &bashrc).is_some() {
        c.push("--rcfile".to_string());
        c.push(format!("{CONTAINER_MORLOC_STATE}/{SHELLRC_NAME}"));
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture_from(cwd: &str, suffix: &str) -> Result<RunConfig> {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let target = Target {
            engine: ContainerEngine::Podman,
            image: "img:1",
            data_dir: &d,
            shm_size: None,
            mount_home: None,
            dev: false,
            platform: None,
            selinux_suffix: suffix,
        };
        container_config(&target, Purpose::Capture { args: &[], cwd, home: "/home/u", flags: &[] })
    }

    /// RUN-1: under SELinux an envspec capture from the home directory mounts
    /// it with labelling disabled, as a run does, rather than relabelling it.
    #[test]
    fn a_selinux_capture_from_home_disables_labels() {
        assert!(capture_from("/home/u", ":z").unwrap().label_disable);
        assert!(!capture_from("/home/u/proj", ":z").unwrap().label_disable);
        assert!(!capture_from("/home/u", "").unwrap().label_disable);
    }

    fn run_from(cwd: &str, suffix: &str, args: &[String]) -> Result<RunConfig> {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let mirror = data.path().join("pixi").join(morloc_deps::abi::CONDA_META_MIRROR);
        std::fs::create_dir_all(&mirror).unwrap();
        std::fs::write(mirror.join("x"), "").unwrap();
        std::fs::create_dir_all(data.path().join("runtime")).unwrap();
        std::fs::write(data.path().join("runtime/x"), "").unwrap();
        let target = Target {
            engine: ContainerEngine::Podman,
            image: "img:1",
            data_dir: &d,
            shm_size: None,
            mount_home: None,
            dev: false,
            platform: None,
            selinux_suffix: suffix,
        };
        let purpose =
            Purpose::Run { env_name: "e", args, shell: false, cwd, home: "/home/u", bridge: None, user_env: &[], flags: &[] };
        container_config(&target, purpose)
    }

    /// RUN-1: under SELinux a run from the home directory mounts it with
    /// labelling disabled, never dropping the mount; elsewhere it relabels.
    /// An init mounts no caller's directory.
    #[test]
    fn a_selinux_run_from_home_disables_labels() {
        let make: Vec<String> = ["morloc", "make", "x.loc"].iter().map(|s| s.to_string()).collect();
        let init: Vec<String> = ["morloc", "init"].iter().map(|s| s.to_string()).collect();
        assert!(run_from("/home/u", ":z", &make).unwrap().label_disable);
        assert!(!run_from("/home/u/proj", ":z", &make).unwrap().label_disable);
        assert!(!run_from("/home/u", "", &make).unwrap().label_disable);
        assert!(!run_from("/home/u", ":z", &init).unwrap().label_disable);
        assert!(run_from("/", ":z", &make).is_err());
        assert!(run_from("/", ":z", &init).is_ok());
    }

    /// RUN-1: under SELinux a capture refuses a directory unsafe to relabel.
    #[test]
    fn a_selinux_capture_refuses_a_path_unsafe_to_relabel() {
        assert!(capture_from("/", ":z").is_err());
        assert!(capture_from("/", "").is_ok());
    }
}
