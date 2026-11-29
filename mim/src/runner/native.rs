//! Running a command or a serve on the host, against the provisioned toolchain.

use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::config as cfg;
use crate::runner;
use std::io;
use crate::envlock::ensure_env_ids;
use crate::shellinit::shell_prompt_setup;
use crate::provision;
use crate::runner::command_exit_code;
use crate::serve::plan::ServeRequest;
use crate::serve::plan::ServeOutcome;
use crate::serve::plan::check_port_unmapped;
use crate::serve::plan::ServeSpec;
use crate::serve::plan::check_expose_gates;
use crate::serve::plan::scrub_serve_auth;
use crate::serve;
use crate::serve::leader::native_serve_handle;
use crate::serve::plan::build_router_command;
use crate::refusal::{refuse, Setting, Substrate};

/// The `PATH` entry of an activation env-map, if present. Passed to
/// `native_command` so the sandbox re-exports it and the launcher's own FHS
/// `/usr/bin` ordering cannot shadow the conda toolchain.
pub(crate) fn activation_path(env: &[(String, String)]) -> Option<&str> {
    env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_str())
}

/// Build a `Command` that runs `program args...`, transparently wrapped in the
/// env's FHS sandbox when one is provisioned (NixOS). The caller applies the
/// activation env-map and any per-invocation overrides to the returned `Command`
/// afterward; bubblewrap inherits the environment (no `--clearenv`), so those
/// vars reach the inner process. When `fhs_wrapper` is `None` the `Command` is
/// the bare program (with `cwd` applied) -- byte-identical to the pre-FHS native
/// path. Delegates to `morloc_deps::sandbox::command` so the quoting/PATH/cwd
/// discipline is shared with this crate's pixi solve.
///
/// `force_path` (the activation `PATH`) is re-exported inside the sandbox before
/// the `cd`/`exec`, so the toolchain is found conda-first regardless of how the
/// launcher orders its own FHS bin dirs.
pub(crate) fn native_command(
    fhs_wrapper: Option<&str>,
    program: &std::path::Path,
    args: &[std::ffi::OsString],
    cwd: &std::path::Path,
    force_path: Option<&str>,
) -> Command {
    let mut cmd = morloc_deps::sandbox::command(
        fhs_wrapper.map(std::path::Path::new),
        program,
        args,
        Some(cwd),
        force_path,
    );
    clear_managed(&mut cmd, std::env::vars_os().map(|(k, _)| k));
    cmd
}

/// RUN-8: a variable mim manages in a native launch, which is set or removed
/// for it and never taken from the caller.
fn is_managed(name: &str) -> bool {
    name.starts_with("_MORLOC_")
        || [crate::envvars::HOME, crate::envvars::STATE, crate::envvars::BIN_LINK, crate::envvars::BIN_LINK_DIR]
            .contains(&name)
}

/// Remove from what `cmd` inherits, of the `inherited` names, those mim
/// manages.
fn clear_managed(cmd: &mut Command, inherited: impl IntoIterator<Item = std::ffi::OsString>) {
    for name in inherited {
        if name.to_str().is_some_and(is_managed) {
            cmd.env_remove(name);
        }
    }
}

/// RUN-8: a native launch's home and state are both the environment's data dir.
pub(crate) fn set_env_home(cmd: &mut Command, data_dir: &std::path::Path) {
    cmd.env(crate::envvars::HOME, data_dir);
    cmd.env(crate::envvars::STATE, data_dir);
}

/// Apply a captured activation env-map to a `Command`, over the inherited
/// environ less its per-target tool and flag overrides that the map does not
/// set (callers add their own overrides afterwards). Callers pair
/// this with `morloc_deps::ambient::scrub` -- via `native_command`, or directly
/// -- so the map is applied over an environment with no other conda activation
/// in it, matching the clean-shell case the map was captured for.
pub(crate) fn apply_activation(cmd: &mut Command, env: &[(String, String)]) {
    // RUN-6: the caller's per-target overrides would replace the map's tools.
    morloc_deps::ambient::scrub_unrecorded_tools(cmd, env);
    for (k, v) in env {
        cmd.env(k, v);
    }
}

/// Locate pixi WITHOUT provisioning it (never downloads): the `_MORLOC_PIXI`
/// override if it names a file, else the provisioned `<data_dir>/bin/pixi`.
/// `None` if it isn't provisioned yet. Used by `info` and by doctor so neither
/// triggers a download (unlike `provision::provision_pixi`).
pub(crate) fn locate_pixi(scope: Scope) -> Option<std::path::PathBuf> {
    std::env::var(crate::envvars::PIXI)
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = cfg::data_dir(scope).join("bin").join("pixi");
            p.is_file().then_some(p)
        })
}

/// The managed-environment marker trio the compiler's build hook depends on,
/// ALWAYS produced together so they cannot drift apart: _MORLOC_ENV (the gate
/// `morloc make`'s dependency callback checks), _MORLOC_BUILD_HOOK (the mim agent it
/// runs as `mim sync ...` to provision dependencies), and _MORLOC_BIN (the env's
/// compiler, so the agent's reverse `morloc lang-support` resolves without PATH).
/// Every site that marks a process as running inside a managed environment uses
/// this, so the invariant "_MORLOC_ENV set => hook and bin set" holds by
/// construction rather than by remembering three vars at each call site.
pub(crate) fn managed_env_vars(
    env_name: &str,
    store: &std::path::Path,
    morloc_bin: &std::path::Path,
    build_hook: &std::path::Path,
) -> Vec<(String, String)> {
    vec![
        (crate::envvars::ENV.to_string(), env_name.to_string()),
        // DEP-11: the store the build hook syncs into, whatever MORLOC_STATE is.
        (crate::envvars::ENV_STORE.to_string(), store.display().to_string()),
        (crate::envvars::BUILD_HOOK.to_string(), build_hook.display().to_string()),
        (crate::envvars::BIN.to_string(), morloc_bin.display().to_string()),
        (crate::envvars::ENV_CONTRACT.to_string(), morloc_deps::version::ENV_MAJOR.to_string()),
    ]
}

/// Native-backend `run`: execute a command directly on the host against the
/// environment's own MORLOC_HOME, reconstructing the provisioned toolchain
/// environment from the materialization record. Invoked through the `Runner`
/// seam (`NativeRunner`).
pub(crate) fn native_run_env(
    env: &runner::ResolvedEnv,
    req: &runner::RunRequest,
) -> Result<()> {
    // Container-only inputs have no meaning on the host; reject rather than
    // silently drop them.
    if !req.engine_args.is_empty() {
        refuse(Substrate::Native, Setting::EngineArgs)?;
    }
    if req.flagfile.is_some() {
        refuse(Substrate::Native, Setting::Flagfile)?;
    }
    if req.slurm_bridge {
        refuse(Substrate::Native, Setting::SlurmBridge)?;
    }

    // The toolchain env-map is captured when the environment is materialized.
    // Its absence means the environment was never provisioned.
    let runtime = cfg::read_native_runtime(env.scope, &env.name).map_err(|_| {
        ManagerError::EnvError(format!(
            "native environment '{}' has not been materialized. \
             Run 'mim update --env {}' to provision its toolchain.",
            env.name, env.name
        ))
    })?;

    if req.shell || io::stderr().is_terminal() {
        let outside = morloc_deps::pixi::compilers_outside_prefix(&runtime.activation_env);
        let problem = if !outside.is_empty() {
            Some(format!("records {}, which is not a program in its conda prefix", outside.join(" and ")))
        } else if runtime.stale_capture {
            Some("was captured with its activation scripts run twice".to_string())
        } else {
            None
        };
        if let Some(problem) = problem {
            let fix = format!("mim update --env {}", env.name);
            let fix = match env.scope {
                Scope::System => format!("ask your administrator to run 'sudo {fix}'"),
                Scope::Local => format!("capture its toolchain again with '{fix}'"),
            };
            eprintln!("mim: warning: environment '{}' {problem}; {fix}.", env.name);
        }
    }

    let data_dir = cfg::env_data_dir(env.scope, &env.name)?;
    ensure_env_ids(env.scope, &env.name, &data_dir);
    let cwd = std::env::current_dir().unwrap_or_else(|_| data_dir.clone());
    let shell_exe = if req.shell {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(ManagerError::NoTerminal);
        }
        Some(std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string()))
    } else {
        None
    };
    let hook = provision::mim_agent_for_host(env.scope)?;
    // The pixi binary, so the in-env agent re-solves without rediscovering it.
    // Best-effort: pixi was already provisioned at materialize.
    let pixi = provision::provision_pixi(&provision::Trust::for_env(env.scope, &env.name), env.scope).ok();
    let mut cmd = native_run_command(
        &env.name, &data_dir, &runtime, shell_exe.as_deref(), &req.args, &req.user_env, &cwd, &hook,
        pixi.as_deref(),
    )?;

    let status = cmd.status().map_err(|e| {
        ManagerError::EnvError(format!("failed to launch command on host: {e}"))
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(ManagerError::ChildExited(command_exit_code(status)))
    }
}

/// The host command a native `run` or `shell` launches: the program (or the
/// shell, with its prompt wiring) under the environment's activation.
#[allow(clippy::too_many_arguments)]
fn native_run_command(
    env_name: &str,
    data_dir: &std::path::Path,
    runtime: &NativeRuntime,
    shell_exe: Option<&str>,
    args: &[String],
    user_env: &[(String, String)],
    cwd: &std::path::Path,
    hook: &std::path::Path,
    pixi: Option<&std::path::Path>,
) -> Result<Command> {

    // On NixOS every conda/glibc binary runs inside the env's FHS sandbox; the
    // whole process subtree (the nexus and the pools it forks) shares one sandbox
    // launched by this single wrap. `None` on glibc-FHS Linux / macOS. Preserve
    // the caller's cwd so compiler-emitted absolute paths + cwd-relative file
    // packets resolve identically inside the sandbox (the host fs is bound there).
    let fhs_w = runtime.fhs_wrapper.as_deref();
    let fhs_path = activation_path(&runtime.activation_env);

    let mut cmd = if let Some(shell_exe) = shell_exe {
        // Tag the prompt with the env name so it is clear the shell runs inside
        // the environment. The wiring is per-shell (bash `--rcfile`, zsh
        // `ZDOTDIR`); each wrapper sources the user's real init, so nothing on
        // disk is touched. Other shells launch untagged.
        let (shell_args, shell_env) = shell_prompt_setup(shell_exe, data_dir, env_name);
        let args: Vec<std::ffi::OsString> =
            shell_args.iter().map(|s| std::ffi::OsString::from(s)).collect();
        let mut c = native_command(fhs_w, std::path::Path::new(shell_exe), &args, cwd, fhs_path);
        for (k, v) in &shell_env {
            c.env(k, v);
        }
        c
    } else {
        let (program, rest) = args
            .split_first()
            .ok_or(ManagerError::NoCommand)?;
        let rest_os: Vec<std::ffi::OsString> =
            rest.iter().map(std::ffi::OsString::from).collect();
        native_command(fhs_w, std::path::Path::new(program), &rest_os, cwd, fhs_path)
    };

    // Inherited environ + captured toolchain activation + mim's exports, then the
    // caller's `--env` overrides last so `-e KEY=VAL` always wins.
    apply_activation(&mut cmd, &runtime.activation_env);
    for (k, v) in native_exports(env_name, data_dir, runtime, hook, pixi) {
        cmd.env(k, v);
    }
    for (k, v) in user_env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

/// RUN-8: what a native serve's process sees: the activation, the native
/// exports, SERVE-6's immutability, then the caller's `-e`, less any serve
/// credential.
fn serve_env(
    cmd: &mut Command,
    scope: Scope,
    env_name: &str,
    data_dir: &std::path::Path,
    runtime: &NativeRuntime,
    user_env: &[(String, String)],
) -> Result<()> {
    apply_activation(cmd, &runtime.activation_env);
    let hook = provision::mim_agent_for_host(scope)?;
    for (k, v) in native_exports(env_name, data_dir, runtime, &hook, locate_pixi(scope).as_deref()) {
        cmd.env(k, v);
    }
    // SERVE-6: the build hook refuses to provision into a served environment.
    cmd.env(crate::envvars::IMMUTABLE, crate::envvars::ON);
    for (k, v) in user_env {
        cmd.env(k, v);
    }
    scrub_serve_auth(cmd);
    Ok(())
}

/// What a native launch exports, besides the activation and the caller's
/// `-e` (RUN-8): MORLOC_HOME and MORLOC_STATE, the managed-env markers as a unit (the
/// compiler never sees _MORLOC_ENV without a hook), RUN-6's strict conda and
/// the pixi binary.
pub(crate) fn native_exports(
    env_name: &str,
    data_dir: &std::path::Path,
    runtime: &NativeRuntime,
    hook: &std::path::Path,
    pixi: Option<&std::path::Path>,
) -> Vec<(String, String)> {
    let morloc_bin = runtime.morloc_bin.clone().unwrap_or_else(|| std::path::PathBuf::from("morloc"));
    let dir = data_dir.display().to_string();
    let mut v = vec![(crate::envvars::HOME.to_string(), dir.clone()), (crate::envvars::STATE.to_string(), dir)];
    v.extend(managed_env_vars(env_name, data_dir, &morloc_bin, hook));
    v.push((crate::envvars::STRICT_CONDA.to_string(), crate::envvars::ON.to_string()));
    if let Some(pixi) = pixi {
        v.push((crate::envvars::PIXI.to_string(), pixi.display().to_string()));
    }
    v
}

/// Native-backend serve launch (behind `NativeRunner::serve`). Spawns the
/// detached host nexus + prints native-specific status; the shared orchestration
/// (spec/port/token/record/MCP-config) runs in the `start` handler.
pub(crate) fn native_serve_launch(
    env: &runner::ResolvedEnv,
    req: &ServeRequest,
) -> Result<ServeOutcome> {
    // Container-only inputs are refused, as `run` refuses them, not dropped.
    if !req.engine_args.is_empty() {
        refuse(Substrate::Native, Setting::EngineArgs)?;
    }
    if req.flagfile.is_some() {
        refuse(Substrate::Native, Setting::Flagfile)?;
    }
    check_port_unmapped(req.host_port, req.container_port, "a native serve")?;
    let (handle, url_host) = native_serve(
        env.scope, &env.name, &req.spec, req.host_port, &req.user_env,
        req.expose, req.allow_plaintext, req.allow_no_auth, req.eval_allow_no_auth,
        req.token.clone(),
    )?;
    if req.expose {
        eprintln!(
            "Serving '{}' on {url_host}:{} (EXPOSED, plaintext; native host process).",
            env.name, req.host_port
        );
    } else {
        eprintln!("Serving '{}' on 127.0.0.1:{} (native, host-local).", env.name, req.host_port);
    }
    eprintln!("  Logs:   mim logs");
    eprintln!("  Stop:   mim stop");
    eprintln!("  Note:   native serve is unsupervised (no restart; does not survive reboot).");
    Ok(ServeOutcome { handle, url_host, token: req.token.clone() })
}

/// Spawn `morloc-nexus router ...` as a detached host process group serving the
/// native environment, logging to `<env>/logs/serve.log`. Returns the launch
/// handle and the host used in URLs.
fn native_serve(
    scope: Scope,
    env_name: &str,
    spec: &ServeSpec,
    host_port: u16,
    user_env: &[(String, String)],
    expose: bool,
    allow_plaintext: bool,
    allow_no_auth: bool,
    eval_allow_no_auth: bool,
    token: Option<String>,
) -> Result<(ServeHandle, String)> {
    // Exposing an UNSANDBOXED host process off-loopback passes the container
    // path's gates (plaintext ack + a token) so it can't happen by accident.
    check_expose_gates(expose, allow_plaintext, allow_no_auth, token.is_some(), host_port)?;
    let data_dir = cfg::env_data_dir(scope, env_name)?;
    let mh = data_dir.to_string_lossy().to_string();
    let command = native_router_command(
        &mh, host_port, spec, expose, token.is_some(), eval_allow_no_auth,
    );

    // The stored activation env-map puts the env's bin (morloc-nexus) + conda
    // toolchain on PATH; its absence means the env was never materialized.
    let runtime = cfg::read_native_runtime(scope, env_name).map_err(|_| {
        ManagerError::EnvError(format!(
            "native environment '{env_name}' is not materialized; \
             run 'mim update --env {env_name}' first"
        ))
    })?;

    // Persistent logfile so `logs` can read it after the manager exits.
    let logs_dir = data_dir.join("logs");
    std::fs::create_dir_all(&logs_dir)
        .map_err(|e| ManagerError::EnvError(format!("cannot create {}: {e}", logs_dir.display())))?;
    let log_path = logs_dir.join("serve.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| ManagerError::EnvError(format!("cannot open {}: {e}", log_path.display())))?;
    let log_err = log
        .try_clone()
        .map_err(|e| ManagerError::EnvError(format!("duplicate log fd: {e}")))?;

    // Resolve the nexus binary explicitly (env bin), else rely on the activation PATH.
    let nexus = data_dir.join("bin").join("morloc-nexus");
    let program: std::path::PathBuf = if nexus.is_file() {
        nexus
    } else {
        command[0].clone().into()
    };

    // On NixOS the nexus runs inside the env's FHS sandbox. The launcher is what
    // gets setsid-detached and tracked as the serve handle; it `exec`s the nexus,
    // so its lifetime is coupled to the nexus (the immediate-exit probe below still
    // catches a failed start) and `stop` (SIGTERM->SIGKILL to the launcher) tears
    // down the whole sandbox. The served TCP port binds on the host loopback
    // because buildFHSEnv does not unshare the network namespace.
    let fhs_w = runtime.fhs_wrapper.as_deref();
    let args_os: Vec<std::ffi::OsString> =
        command[1..].iter().map(std::ffi::OsString::from).collect();
    let mut cmd = native_command(
        fhs_w, &program, &args_os, &data_dir, activation_path(&runtime.activation_env),
    );
    serve_env(&mut cmd, scope, env_name, &data_dir, &runtime, user_env)?;
    if let Some(t) = &token {
        cmd.env(crate::envvars::MCP_TOKEN, t);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    // Detach into a new session + process group: survives the terminal, and lets
    // stop kill the whole group (the launcher, nexus, and pool daemons -- all in
    // this group since none call setsid). setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(|e| std::io::Error::from_raw_os_error(e as i32))
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| ManagerError::EnvError(format!("failed to launch morloc-nexus: {e}")))?;
    let pid = child.id();

    // A moment to catch an immediate failure (e.g. port already in use).
    std::thread::sleep(std::time::Duration::from_millis(700));
    if let Ok(Some(status)) = child.try_wait() {
        let logs = std::fs::read_to_string(&log_path).unwrap_or_default();
        let tail: Vec<&str> = logs.lines().rev().take(20).collect();
        let tail: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        return Err(ManagerError::EnvError(format!(
            "native serve exited immediately ({status}). Last log lines:\n{tail}"
        )));
    }
    // setsid made the child its own session + group leader, so pgid == pid.
    let url_host = if expose {
        serve::system_hostname()
    } else {
        "127.0.0.1".to_string()
    };
    Ok((native_serve_handle(pid), url_host))
}

/// The router argv of a native serve. It shares the host's network namespace,
/// so the bind address really does say who can reach it: loopback is
/// host-confined and eval needs no token there.
fn native_router_command(
    state_dir: &str,
    port: u16,
    spec: &ServeSpec,
    expose: bool,
    has_token: bool,
    eval_allow_no_auth: bool,
) -> Vec<String> {
    let http_host = if expose { "0.0.0.0" } else { "127.0.0.1" };
    build_router_command(
        state_dir, port, http_host, spec, expose && !has_token, eval_allow_no_auth || !expose,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RUN-8, SERVE-6: a native serve sees the env's home and state, mim's
    /// markers and immutability, and the caller's `-e` last.
    #[test]
    fn a_native_serve_sees_its_environment_and_the_callers_overrides() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let runtime = NativeRuntime {
            activation_env: vec![("PATH".to_string(), "/env/bin".to_string())],
            manager_version: None,
            morloc_bin: None,
            fhs_wrapper: None,
            stale_capture: false,
        };
        let mut cmd = Command::new("/bin/true");
        let user = [("MORLOC_STATE".to_string(), "/mine".to_string()), ("X".to_string(), "1".to_string())];
        serve_env(&mut cmd, Scope::Local, "e", std::path::Path::new("/env"), &runtime, &user).unwrap();
        let get = |k: &str| {
            cmd.get_envs().find(|(n, _)| *n == k).and_then(|(_, v)| v).map(|v| v.to_string_lossy().into_owned())
        };
        assert_eq!(get("MORLOC_HOME").as_deref(), Some("/env"));
        assert_eq!(get("MORLOC_STATE").as_deref(), Some("/mine"), "-e wins");
        assert_eq!(get("_MORLOC_ENV").as_deref(), Some("e"));
        assert_eq!(get("_MORLOC_IMMUTABLE").as_deref(), Some("on"));
        assert_eq!(get("PATH").as_deref(), Some("/env/bin"));
        assert_eq!(get("X").as_deref(), Some("1"));
    }

    /// RUN-8: a native launch takes none of mim's variables from its caller:
    /// its home and state are the environment's, and the rest are its own or
    /// absent. A user's tuning variable passes through.
    #[test]
    fn a_native_launch_takes_none_of_mims_variables_from_its_caller() {
        let inherited = [
            "MORLOC_STATE", "MORLOC_HOME", "MORLOC_BIN_LINK", "MORLOC_BIN_LINK_DIR", "_MORLOC_ENV", "_MORLOC_X",
            "MORLOC_TRACE", "PATH",
        ];
        let mut cmd = Command::new("/bin/true");
        clear_managed(&mut cmd, inherited.iter().map(std::ffi::OsString::from));
        set_env_home(&mut cmd, std::path::Path::new("/env"));
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned())))
            .collect();
        let get = |k: &str| envs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("MORLOC_STATE"), Some(Some("/env".to_string())));
        assert_eq!(get("MORLOC_HOME"), Some(Some("/env".to_string())));
        for removed in ["MORLOC_BIN_LINK", "MORLOC_BIN_LINK_DIR", "_MORLOC_ENV", "_MORLOC_X"] {
            assert_eq!(get(removed), Some(None), "{removed}");
        }
        assert_eq!(get("MORLOC_TRACE"), None, "a user's variable is left as it is");
        assert_eq!(get("PATH"), None);
    }

    /// RUN-3: a native command that fails is an error carrying its status,
    /// a signal's as 128 plus its number; the run does not end the process.
    #[test]
    fn a_failed_native_command_is_an_error_carrying_its_status() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let ec = EnvironmentConfig::new_backend(
            "n".to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
        );
        crate::test_fixtures::write_env(Scope::Local, "n", &ec).unwrap();
        std::fs::create_dir_all(cfg::env_data_dir(Scope::Local, "n").unwrap()).unwrap();
        let bin = cfg::data_dir(Scope::Local).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("pixi"), "").unwrap();
        std::fs::write(bin.join(".pixi-version"), crate::provision::PIXI_VERSION).unwrap();
        let runtime = NativeRuntime {
            activation_env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
            manager_version: None,
            morloc_bin: None,
            fhs_wrapper: None,
            stale_capture: false,
        };
        cfg::write_native_runtime(Scope::Local, "n", &runtime).unwrap();
        let env = runner::ResolvedEnv { name: "n".to_string(), scope: Scope::Local, ec };
        for (script, code) in [("exit 3", 3), ("kill -9 $$", 137)] {
            let req = runner::RunRequest {
                verbose: false,
                shell: false,
                args: ["sh", "-c", script].iter().map(|s| s.to_string()).collect(),
                user_env: Vec::new(),
                engine_args: Vec::new(),
                flagfile: None,
                phase: Phase::Run,
                slurm_bridge: false,
            };
            assert_eq!(native_run_env(&env, &req).unwrap_err(), ManagerError::ChildExited(code), "{script}");
        }
    }

    /// RUN-1, RUN-6: the host command a native `run` and `shell` launch. The
    /// activation, mim and the user all set `A`/`MORLOC_HOME`, so the golden
    /// pins which wins.
    #[test]
    fn native_run_launches_are_unchanged() {
        use crate::test_fixtures::{command_text, native_runtime};
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let data = tempfile::tempdir().unwrap();
        let cwd = std::path::Path::new("/home/u/proj");
        let hook = std::path::Path::new("/opt/mim/mim");
        let pixi = std::path::Path::new("/opt/pixi");
        let user = vec![("A".to_string(), "user".to_string())];
        let make: Vec<String> = ["morloc", "make", "x.loc"].iter().map(|s| s.to_string()).collect();
        let mut out = String::new();
        for (title, rt) in [("run", native_runtime(None)), ("run in an FHS sandbox", native_runtime(Some("/nix/fhs")))] {
            let cmd = native_run_command("e", data.path(), &rt, None, &make, &user, cwd, hook, Some(pixi)).unwrap();
            out.push_str(&format!("== {title}\n{}\n", command_text(&cmd, data.path())));
        }
        let cmd = native_run_command("e", data.path(), &native_runtime(None), Some("/bin/bash"), &[], &[], cwd, hook, None)
            .unwrap();
        out.push_str(&format!("== shell (bash, no pixi)\n{}\n", command_text(&cmd, data.path())));
        crate::testsupport::golden("launch/native-run.txt", &out);
    }

    use crate::paths;
    use crate::paths::base_mounts;

    fn native_test_env(name: &str) -> runner::ResolvedEnv {
        runner::ResolvedEnv {
            name: name.to_string(),
            scope: Scope::Local,
            ec: EnvironmentConfig {
                schema_version: crate::types::CURRENT_ENV_SCHEMA,
                name: name.to_string(),
                base_image: String::new(),
                original_image: None,
                dockerfile: None,
                content_hash: None,
                built_image: None,
                singularity_def: None,
                def_content_hash: None,
                base_sif: None,
                layered_sif: None,
                backend: Backend::Native,
                shm_size: "512m".to_string(),
                morloc_version: None,
                system_packages: Vec::new(),
                conda_packages: Vec::new(),
                dev: None,
                local_runtime: None,
                cert_bundle: None,
                cert_fingerprints: Vec::new(),
                mount_home: None,
                arch: None,
                rebuild_required: None,
            },
        }
    }

    fn native_req(engine_args: Vec<String>, slurm_bridge: bool) -> runner::RunRequest {
        runner::RunRequest {
            verbose: false,
            shell: false,
            args: vec!["morloc".to_string(), "--version".to_string()],
            user_env: Vec::new(),
            engine_args,
            flagfile: None,
            phase: Phase::Run,
            slurm_bridge,
        }
    }

    fn native_request(engine_args: Vec<String>, flagfile: Option<String>, ports: (u16, u16)) -> ServeRequest {
        ServeRequest {
            spec: ServeSpec { mcp: vec!["dna".to_string()], api: Vec::new(), eval_allow: None },
            eval_allow_no_auth: false,
            host_port: ports.0,
            container_port: ports.1,
            user_env: Vec::new(),
            expose: false,
            allow_plaintext: false,
            allow_no_auth: false,
            unsafe_serve: false,
            engine_args,
            flagfile,
            token: None,
            verbose: false,
        }
    }

    #[test]
    fn native_run_rejects_engine_args() {
        let env = native_test_env("nat-engine-args");
        let err = native_run_env(&env, &native_req(vec!["--privileged".to_string()], false))
            .unwrap_err();
        assert!(err.to_string().contains("container-only"), "{err}");
    }

    #[test]
    fn native_run_rejects_slurm_bridge() {
        let env = native_test_env("nat-slurm");
        let err = native_run_env(&env, &native_req(Vec::new(), true)).unwrap_err();
        assert!(err.to_string().contains("container backend"), "{err}");
    }

    #[test]
    fn native_run_requires_materialization() {
        // A native env with no materialization record must fail loudly rather
        // than spawn against an unprovisioned toolchain.
        let env = native_test_env("nat-unmaterialized-zzqx");
        let err = native_run_env(&env, &native_req(Vec::new(), false)).unwrap_err();
        assert!(err.to_string().contains("not been materialized"), "{err}");
    }

    /// Container-only serve inputs are refused by a native serve, as by a
    /// native run, before anything launches.
    #[test]
    fn a_native_serve_refuses_container_only_inputs() {
        let env = runner::ResolvedEnv {
            name: "n".to_string(),
            scope: Scope::Local,
            ec: EnvironmentConfig::new_backend(
                "n".to_string(), Backend::Native, String::new(), None, None, Vec::new(), Vec::new(),
            ),
        };
        let x = native_request(vec!["--gpus".to_string()], None, (8080, 8080));
        assert!(native_serve_launch(&env, &x).err().unwrap().to_string().contains("engine"));
        let f = native_request(Vec::new(), Some("f.yaml".to_string()), (8080, 8080));
        assert!(native_serve_launch(&env, &f).err().unwrap().to_string().contains("flagfile"));
        let p = native_request(Vec::new(), None, (9090, 8080));
        assert!(native_serve_launch(&env, &p).err().unwrap().to_string().contains("-p 9090:8080"));
    }

    /// `--eval-allow-no-auth` reaches the router of an exposed native serve, as
    /// it does a container one.
    #[test]
    fn a_native_exposed_serve_honors_eval_allow_no_auth() {
        let spec = ServeSpec { mcp: Vec::new(), api: Vec::new(), eval_allow: Some("math".to_string()) };
        let waived = native_router_command("/s", 9000, &spec, true, true, true);
        assert!(waived.contains(&"--eval-allow-no-auth".to_string()), "{waived:?}");
        let kept = native_router_command("/s", 9000, &spec, true, true, false);
        assert!(!kept.contains(&"--eval-allow-no-auth".to_string()), "{kept:?}");
        let local = native_router_command("/s", 9000, &spec, false, false, false);
        assert!(local.contains(&"--eval-allow-no-auth".to_string()), "{local:?}");
        assert!(local.windows(2).any(|w| w == ["--http-host", "127.0.0.1"]), "{local:?}");
    }

    /// DEP-11: every managed launch names the environment's store as the
    /// launched process sees it.
    #[test]
    fn managed_launches_name_the_environments_store() {
        let data_dir = std::path::Path::new("/data/environments/e");
        let native = managed_env_vars("e", data_dir, std::path::Path::new("morloc"), std::path::Path::new("mim"));
        assert!(native.contains(&(crate::envvars::ENV_STORE.to_string(), data_dir.display().to_string())), "{native:?}");

        let oci = paths::oci_managed_markers();
        assert!(
            oci.contains(&(crate::envvars::ENV_STORE.to_string(), paths::CONTAINER_MORLOC_STATE.to_string())),
            "{oci:?}"
        );
        // The container's store is the data dir mounted there.
        let (binds, _) = base_mounts(&data_dir.display().to_string());
        assert!(binds.contains(&(data_dir.display().to_string(), paths::CONTAINER_MORLOC_STATE.to_string())));
    }
}
