//! Serving an environment: launching the server, finding it, its logs.

pub mod leader;
pub mod eval;
pub mod plan;
pub mod state;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use crate::container::{
    container_run, container_run_quiet, container_stop, container_remove, engine_executable,
    exit_code_to_int, RunConfig,
};
use crate::arch::Arch;
use crate::paths::{CONTAINER_MORLOC_HOME, CONTAINER_MORLOC_STATE, container_path, oci_base_env};
use crate::error::{ManagerError, Result};
use crate::types::*;


/// Serve an environment by bind-mounting its data directory into the container.
pub fn serve_environment(
    engine: ContainerEngine,
    verbose: bool,
    image: &str,
    data_dir: &str,
    container_name: &str,
    launch: &str,
    ports: &[(u16, u16)],
    publish_host: Option<&str>,
    network: Option<&str>,
    extra_flags: &[String],
    shm_size: &Option<String>,
    user_env: &[(String, String)],
    secret_env: &[(String, String)],
    command: &[String],
    mount_home: Option<&str>,
    platform: Option<Arch>,
) -> Result<()> {
    if matches!(engine, ContainerEngine::Apptainer) {
        // Apptainer already runs in the host netns; `network`/`publish_host`
        // don't apply -- the nexus `--http-host` in `command` is the bind.
        let _ = network;
        // Apptainer shares the host network namespace (no `-p` mapping), so
        // host exposure is decided by the nexus `--http-host` in `command`,
        // not by `publish_host`.
        return serve_apptainer_instance(
            verbose,
            image,
            data_dir,
            container_name,
            ports,
            extra_flags,
            user_env,
            secret_env,
            command,
        );
    }

    // SERVE-3: a container of this name that this start did not make is
    // someone else's, whatever its state.
    match crate::container::inspect_container(engine, container_name) {
        Ok(None) => {}
        Ok(Some(_)) => {
            return Err(ManagerError::EnvError(format!(
                "a {engine} container named {container_name} already exists, and it is not this \
                 environment's recorded server. If it is not in use, remove it with \
                 `{engine} rm -f {container_name}`.",
                engine = engine.name()
            )))
        }
        Err(why) => {
            return Err(ManagerError::EnvError(format!(
                "cannot tell whether a container named {container_name} exists: {why}."
            )))
        }
    }
    // RUN-1: a server holds no capability, so files an earlier docker run
    // wrote as another uid must be the caller's before it can write them.
    if engine == ContainerEngine::Docker {
        crate::container::reclaim_if_foreign(image, std::path::Path::new(data_dir))?;
    }

    if network == Some("host") {
        eprintln!(
            "Starting serve container {container_name} on the host network..."
        );
    } else {
        let port_str: Vec<String> = ports
            .iter()
            .map(|(h, c)| format!("{h}:{c}"))
            .collect();
        eprintln!(
            "Starting serve container {container_name} on ports {}...",
            port_str.join(", ")
        );
    }

    let suffix = crate::selinux::volume_suffix(crate::selinux::detect_selinux());
    let cfg = serve_run_config(
        engine, image, data_dir, container_name, launch, ports, publish_host, network, extra_flags, shm_size,
        user_env, secret_env, command, mount_home, suffix, platform,
    )?;

    if verbose {
        let exe = engine_executable(engine);
        let args = crate::container::run_argv(engine, &cfg)?;
        let quoted: Vec<String> = args.iter().map(|a| {
            if a.contains(' ') { format!("'{a}'") } else { a.clone() }
        }).collect();
        eprintln!("[mim] {exe} {}", quoted.join(" "));
    }

    let (status, stdout, run_err) = container_run(engine, &cfg)?;
    if !status.success() {
        // A run that failed after creating its container (a port conflict)
        // leaves it behind; only a container this launch made is removed.
        if let Some(id) = launched_id(engine, container_name, launch) {
            let _ = crate::container::container_remove_quiet(engine, &id);
        }

        // Detect port conflict and provide a friendlier error message
        let lower = run_err.to_lowercase();
        if lower.contains("address already in use") || lower.contains("port is already allocated")
            || lower.contains("pasta failed")
        {
            // Try to extract the port number from the error
            let port_hint = ports.first()
                .map(|(h, _)| format!(" Port {h} is already in use."))
                .unwrap_or_default();
            return Err(ManagerError::EnvError(format!(
                "{port_hint}\n  \
                 Another container or process is using this port.\n  \
                 Use '-p <other-port>' to choose a different port, or\n  \
                 check running containers with 'mim status'."
            )));
        }

        return Err(ManagerError::EngineError {
            engine,
            code: exit_code_to_int(status),
            stderr: run_err,
        });
    }

    // Verify container reached running state. From here on the container
    // is the one this run made, by the id the engine printed.
    let id = stdout.lines().last().unwrap_or("").trim().to_string();
    if id.is_empty() {
        if let Some(id) = launched_id(engine, container_name, launch) {
            let _ = crate::container::container_remove_quiet(engine, &id);
        }
        return Err(ManagerError::EngineError {
            engine,
            code: 1,
            stderr: format!("{} run printed no container id", engine.name()),
        });
    }
    thread::sleep(Duration::from_secs(1));
    let exe = engine_executable(engine);
    let insp_output = Command::new(exe)
        .args(["inspect", "--format", "{{.State.Status}}", &id])
        .output();
    match insp_output {
        Ok(o) if o.status.success() => {
            let state = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if state == "running" {
                eprintln!("Container {container_name} started");
                eprintln!("  Logs:   mim logs");
                eprintln!("  Stop:   mim stop");
                eprintln!("  Status: mim status");
                Ok(())
            } else {
                let log_output = Command::new(exe).args(["logs", &id]).output();
                let logs = log_output
                    .map(|o| {
                        let stdout = String::from_utf8_lossy(&o.stdout);
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        format!("{stdout}{stderr}")
                    })
                    .unwrap_or_default();
                let _ = container_remove(engine, &id);
                Err(ManagerError::EngineError {
                    engine,
                    code: 1,
                    stderr: format!("Container failed to start (state: {state}):\n{logs}"),
                })
            }
        }
        _ => Err(ManagerError::EngineError {
            engine,
            code: 1,
            stderr: "Failed to inspect container state".to_string(),
        }),
    }
}

/// A mark unique to one launch.
pub(crate) fn launch_mark() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

/// The id of the container named `name` if launch `launch` made it.
fn launched_id(engine: ContainerEngine, name: &str, launch: &str) -> Option<String> {
    match crate::container::inspect_container(engine, name) {
        Ok(Some(c)) if c.launch == launch => Some(c.id),
        _ => None,
    }
}

/// SERVE-3: stop and remove the serve `launch` started under `name` in
/// `store`, by its container's id, never by name.
pub fn stop_serve_container(store: &ContainerStore, name: &str, launch: &str, verbose: bool) -> Result<()> {
    let engine = store.engine;
    let (id, running) = match state::served(store, name, launch) {
        state::Served::Unknown(why) => {
            return Err(ManagerError::EnvError(format!("cannot tell whether '{name}' is running: {why}.")))
        }
        state::Served::Gone => {
            return Err(ManagerError::EnvError(format!("No serve container running for '{name}'")))
        }
        state::Served::Running { id: None } => {
            if verbose {
                eprintln!("[mim] {} instance stop {name}", engine_executable(engine));
            }
            return apptainer_instance_stop(name);
        }
        state::Served::Running { id: Some(id) } => (id, true),
        state::Served::Exited { id } => (id, false),
    };
    if running {
        if verbose {
            eprintln!("[mim] {} stop {id}", engine_executable(engine));
        }
        let (status, err) = container_stop(engine, &id);
        if !status.success() {
            return Err(ManagerError::EngineError { engine, code: exit_code_to_int(status), stderr: err });
        }
    }
    let status = crate::container::container_remove_quiet(engine, &id);
    if !status.success() {
        return Err(ManagerError::EngineError {
            engine,
            code: exit_code_to_int(status),
            stderr: format!("could not remove container {name} ({id})"),
        });
    }
    Ok(())
}

/// Build the serve container name for an environment.
/// Format: morloc-serve-<username>-<envname>
/// The kernel-exported hostname (trimmed), falling back to `localhost`. Read
/// from `/proc/sys/kernel/hostname` -- cheaper than spawning `/bin/hostname`
/// and avoids dragging in a new `nix` feature.
pub fn system_hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

/// The current user's login name, for namespacing serve containers. Under
/// sudo that is the invoking user, so `sudo mim start` names its container
/// after the person who ran it and their own `mim status` finds it.
fn current_user() -> String {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let sudo_user = nix::unistd::geteuid().is_root().then(|| var("SUDO_USER")).flatten();
    serve_user_from(sudo_user, var("USER").or_else(|| var("LOGNAME")))
}

/// The user component of a serve container name: the sudo invoker when there
/// is one, else the login name, with anything a container name cannot hold
/// mapped to `_`.
fn serve_user_from(sudo_user: Option<String>, login: Option<String>) -> String {
    let user = sudo_user.or(login).unwrap_or_else(|| "unknown".to_string());
    user.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '_' })
        .collect()
}

pub fn serve_container_name(env_name: &str) -> String {
    format!("{}{env_name}", serve_container_prefix())
}

/// The prefix used to filter all serve containers for the current user.
pub fn serve_container_prefix() -> String {
    format!("morloc-serve-{}-", current_user())
}

/// Extract the environment name from a serve container name.
pub fn env_name_from_container(container_name: &str) -> &str {
    let prefix = serve_container_prefix();
    container_name.strip_prefix(&prefix).unwrap_or(container_name)
}

#[derive(serde::Serialize)]
pub struct ServeContainerInfo {
    pub name: String,
    pub env: String,
    pub ports: String,
    pub status: String,
    /// Adapter/mode label from the runtime serve-record ("mcp+api", "mcp",
    /// "api", "mcp+eval", ...); "-" when no record is found. Filled by `status`.
    #[serde(default)]
    pub mode: String,
    /// Served-module summary from the runtime serve-record; "-" when unknown.
    #[serde(default)]
    pub modules: String,
    /// Base URL from the runtime serve-record (MCP at /mcp, API at /call/...);
    /// "-" when unknown. Fixes host-net port-blindness (comes from the record,
    /// not `docker ps`).
    #[serde(default)]
    pub url: String,
}

/// Query running serve containers and return structured info.
pub fn query_serve_containers(engine: ContainerEngine, verbose: bool) -> Result<Vec<ServeContainerInfo>> {
    if matches!(engine, ContainerEngine::Apptainer) {
        if verbose {
            let exe = engine_executable(engine);
            eprintln!("[mim] {exe} instance list --json");
        }
        return Ok(apptainer_list_serve_instances());
    }
    let exe = engine_executable(engine);
    let fmt = "{{.Names}}\t{{.Status}}\t{{.Ports}}";
    let prefix = serve_container_prefix();
    let filter = format!("name={prefix}");
    if verbose {
        eprintln!("[mim] {exe} ps -a --filter {filter} --format '{fmt}'");
    }
    let output = Command::new(exe)
        .args([
            "ps", "-a", "--filter", &filter, "--format", fmt,
        ])
        // Use /tmp as cwd to avoid podman "cannot chdir" failures when the
        // current directory is inaccessible (e.g. another user's home).
        .current_dir("/tmp")
        .output()
        .map_err(|e| ManagerError::EngineError {
            engine,
            code: 1,
            stderr: format!("Failed to list containers: {e}"),
        })?;
    if !output.status.success() {
        return Err(ManagerError::EngineError {
            engine,
            code: exit_code_to_int(output.status),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ps_serve_lines(&text))
}

/// Parse the tab-separated `Names\tStatus\tPorts` output of `docker/podman ps`
/// into serve-container records.
///
/// Ports is optional: host-network containers have no port mapping, so podman
/// emits an empty final field, and trimming the whole blob strips the last
/// line's trailing tab. Requiring only Names+Status keeps such containers (any
/// line's, not just the first) from being silently dropped.
fn parse_ps_serve_lines(text: &str) -> Vec<ServeContainerInfo> {
    let mut result = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 2 {
            let name = parts[0];
            let status = parts[1];
            let ports = parts.get(2).copied().unwrap_or("");
            let env = env_name_from_container(name);
            result.push(ServeContainerInfo {
                name: name.to_string(),
                env: env.to_string(),
                ports: if ports.is_empty() { "-".to_string() } else { ports.to_string() },
                status: status.to_string(),
                mode: "-".to_string(),
                modules: "-".to_string(),
                url: "-".to_string(),
            });
        }
    }
    result
}

/// The container a served environment runs in.
///
/// A served pliable environment needs the same three-way mount the run path
/// uses. The image carries neither the morloc runtime nor the conda toolchain
/// -- `morloc init` builds the runtime into `<env>/runtime` and pixi solves the
/// toolchain into its own volume, both after the image is built -- so serving
/// with only the state mount leaves the container without `morloc-nexus` on
/// PATH and without an interpreter for any pool.
#[allow(clippy::too_many_arguments)]
fn serve_run_config(
    engine: ContainerEngine,
    image: &str,
    data_dir: &str,
    container_name: &str,
    launch: &str,
    ports: &[(u16, u16)],
    publish_host: Option<&str>,
    network: Option<&str>,
    extra_flags: &[String],
    shm_size: &Option<String>,
    user_env: &[(String, String)],
    secret_env: &[(String, String)],
    command: &[String],
    mount_home: Option<&str>,
    selinux_suffix: &str,
    platform: Option<Arch>,
) -> Result<RunConfig> {
    let target = crate::runner::launch::Target {
        engine,
        image,
        data_dir,
        shm_size: shm_size.as_deref(),
        mount_home,
        dev: false,
        platform,
        selinux_suffix,
    };
    let serve = crate::runner::launch::Serve {
        name: container_name,
        launch,
        ports,
        publish_host,
        network,
        secret_env,
        command,
        user_env,
        flags: extra_flags,
    };
    crate::runner::launch::container_config(&target, crate::runner::launch::Purpose::Serve(serve))
}

// ======================================================================
// Program validation
// ======================================================================

/// Run `--help` for each installed program inside a container image to
/// verify that pool processes start correctly (e.g. all imports resolve).
pub fn validate_programs(
    engine: ContainerEngine,
    image: &str,
    platform: Option<Arch>,
    programs: &[ProgramEntry],
    data_dir: Option<&str>,
    verbose: bool,
) -> Result<()> {
    if programs.is_empty() {
        return Ok(());
    }
    eprintln!("Validating installed programs...");
    let suffix = crate::selinux::volume_suffix(crate::selinux::detect_selinux());
    let mut any_failed = false;
    for prog in programs {
        let cfg = program_help_config(engine, image, &prog.name, data_dir, suffix, platform)?;
        if verbose {
            let exe = engine_executable(engine);
            let args = crate::container::run_argv(engine, &cfg)?;
            eprintln!("[mim] {exe} {}", args.join(" "));
        }
        let (status, _stdout, stderr) = container_run_quiet(engine, &cfg)?;
        if status.success() {
            let n = prog.commands.len();
            eprintln!("  [ok] {} ({} commands)", prog.name, n);
        } else {
            let snippet: String = stderr.lines().take(5).collect::<Vec<_>>().join("\n    ");
            eprintln!("  [FAIL] {}: {}", prog.name, snippet);
            any_failed = true;
        }
    }
    if any_failed {
        return Err(ManagerError::FreezeError(
            "Some programs failed validation (see errors above)".to_string(),
        ));
    }
    Ok(())
}

/// A one-shot container in the environment, running `command` with its
/// installation mounted, the base variables and the image's entrypoint.
/// `selinux_suffix` is the caller's relabel decision for the bind mounts.
pub(crate) fn env_run_config(
    engine: ContainerEngine,
    image: &str,
    data_dir: &str,
    command: Vec<String>,
    selinux_suffix: &str,
    platform: Option<Arch>,
) -> Result<RunConfig> {
    let target = crate::runner::launch::Target {
        engine,
        image,
        data_dir,
        shm_size: None,
        mount_home: None,
        dev: false,
        platform,
        selinux_suffix,
    };
    crate::runner::launch::container_config(&target, crate::runner::launch::Purpose::Check { command })
}

/// The container a program is validated in: in the environment at `data_dir`,
/// or, with none, in a frozen image that must stand alone (FRZ-1). A launcher
/// is `exec morloc-nexus ...`, found through PATH, and MORLOC_HOME/bin is on
/// PATH only because `oci_base_env` puts it there -- the base image cannot
/// bake it, since in a pliable environment it is a run-time mount.
pub(crate) fn program_help_config(
    engine: ContainerEngine,
    image: &str,
    program: &str,
    data_dir: Option<&str>,
    selinux_suffix: &str,
    platform: Option<Arch>,
) -> Result<RunConfig> {
    let command = vec![format!("{CONTAINER_MORLOC_HOME}/bin/{program}"), "--help".to_string()];
    match data_dir {
        Some(d) => env_run_config(engine, image, d, command, selinux_suffix, platform),
        None => Ok(RunConfig {
            command: Some(command),
            env: oci_base_env(CONTAINER_MORLOC_HOME),
            selinux_suffix: selinux_suffix.to_string(),
            platform,
            ..RunConfig::new(image)
        }),
    }
}

// ======================================================================
// Apptainer instance backend
// ======================================================================

/// Start a long-running morloc serve instance under Apptainer.
///
/// Apptainer has no NAT; host_port and container_port must match. If they
/// differ, return a clear error rather than silently rewriting either side.
/// All other RunConfig flags translate per the table in build_apptainer_args.
fn serve_apptainer_instance(
    verbose: bool,
    image: &str,
    data_dir: &str,
    instance_name: &str,
    ports: &[(u16, u16)],
    extra_flags: &[String],
    user_env: &[(String, String)],
    secret_env: &[(String, String)],
    command: &[String],
) -> Result<()> {
    for (h, c) in ports {
        if h != c {
            return Err(ManagerError::EnvError(format!(
                "Apptainer uses host networking; port mapping -p {h}:{c} cannot be \
                 rewritten. Either configure the nexus to bind to port {h} directly, \
                 or use -p {c}:{c} (matching host:container)."
            )));
        }
    }

    let port_str: Vec<String> = ports
        .iter()
        .map(|(h, c)| format!("{h}:{c}"))
        .collect();
    eprintln!(
        "Starting serve instance {instance_name} on ports {}...",
        port_str.join(", ")
    );
    eprintln!(
        "[mim] note: apptainer uses host networking; nexus binds directly \
         to host:{}",
        ports.first().map(|(h, _)| *h).unwrap_or(8080)
    );

    let exe = engine_executable(ContainerEngine::Apptainer);
    let argv = apptainer_serve_argv(image, data_dir, instance_name, extra_flags, user_env, command);

    if verbose {
        let quoted: Vec<String> = argv
            .iter()
            .map(|a| if a.contains(' ') { format!("'{a}'") } else { a.clone() })
            .collect();
        eprintln!("[mim] {exe} {}", quoted.join(" "));
    }

    let status = Command::new(exe)
        .args(&argv)
        .envs(crate::container::apptainer_forwarded(secret_env))
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|e| ManagerError::EnvError(format!("Failed to spawn apptainer: {e}")))?;
    if !status.success() {
        return Err(ManagerError::EngineError {
            engine: ContainerEngine::Apptainer,
            code: exit_code_to_int(status),
            stderr: "apptainer instance start failed (see output above)".to_string(),
        });
    }

    eprintln!("Instance {instance_name} started");
    eprintln!("  Logs:   mim logs");
    eprintln!("  Stop:   mim stop");
    eprintln!("  Status: mim status");
    Ok(())
}

/// The `apptainer` argv that starts a serve instance.
fn apptainer_serve_argv(
    image: &str,
    data_dir: &str,
    instance_name: &str,
    extra_flags: &[String],
    user_env: &[(String, String)],
    command: &[String],
) -> Vec<String> {
    let mh = CONTAINER_MORLOC_HOME;
    let mut argv: Vec<String> = vec!["instance".to_string(), "start".to_string()];
    // The same three-way mount the OCI path uses. Apptainer has no volumes, so
    // the conda prefix comes straight from the host dir under `<env>/pixi`, which
    // is where it lives on the Linux-only filesystems Apptainer runs on.
    let (binds, _volumes) = crate::paths::base_mounts(data_dir);
    for (src, dest) in binds {
        argv.push("--bind".to_string());
        argv.push(format!("{src}:{dest}"));
    }
    argv.push("--env".to_string());
    argv.push(format!("PATH={}", container_path(mh)));
    argv.push("--env".to_string());
    argv.push(format!("{}={mh}", crate::envvars::HOME));
    argv.push("--env".to_string());
    argv.push(format!("{}={CONTAINER_MORLOC_STATE}", crate::envvars::STATE));
    for (k, v) in user_env {
        argv.push("--env".to_string());
        argv.push(format!("{k}={v}"));
    }
    for f in extra_flags {
        argv.push(f.clone());
    }
    argv.push(image.to_string());
    argv.push(instance_name.to_string());
    // After the instance name, args are forwarded to the image's startscript,
    // which dispatches on them (a router serve, an `mcp --http-port` serve, or
    // a user's custom %startscript). The caller supplies the full command.
    argv.extend(command.iter().cloned());
    argv
}

/// Stop the running Apptainer instance `name`.
pub fn apptainer_instance_stop(name: &str) -> Result<()> {
    let exe = engine_executable(ContainerEngine::Apptainer);
    let out = Command::new(exe)
        .args(["instance", "stop", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .map_err(|e| ManagerError::EnvError(format!("cannot run apptainer: {e}")))?;
    if !out.status.success() {
        return Err(ManagerError::EngineError {
            engine: ContainerEngine::Apptainer,
            code: exit_code_to_int(out.status),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        });
    }
    Ok(())
}

/// Whether apptainer runs an instance named `name`; Err when it cannot say.
pub fn apptainer_instance_running(name: &str) -> std::result::Result<bool, String> {
    let exe = engine_executable(ContainerEngine::Apptainer);
    let o = Command::new(exe)
        .args(["instance", "list", "--json"])
        .current_dir("/tmp")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run apptainer: {e}"))?;
    if !o.status.success() {
        return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&o.stdout).map_err(|e| format!("unreadable `apptainer instance list`: {e}"))?;
    let instances = parsed
        .get("instances")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "`apptainer instance list` named no instances".to_string())?;
    Ok(instances.iter().any(|i| i.get("instance").and_then(|v| v.as_str()) == Some(name)))
}

/// List Apptainer instances whose names begin with the morloc serve prefix.
/// Parses `apptainer instance list --json`.
pub fn apptainer_list_serve_instances() -> Vec<ServeContainerInfo> {
    let exe = engine_executable(ContainerEngine::Apptainer);
    let output = Command::new(exe)
        .args(["instance", "list", "--json"])
        .current_dir("/tmp")
        .output();
    let Ok(o) = output else {
        return Vec::new();
    };
    if !o.status.success() {
        return Vec::new();
    }
    // Apptainer's JSON is `{"instances": [{"instance": "name", ...}, ...]}`.
    let text = String::from_utf8_lossy(&o.stdout);
    let parsed: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let prefix = serve_container_prefix();
    let mut result = Vec::new();
    if let Some(arr) = parsed.get("instances").and_then(|v| v.as_array()) {
        for entry in arr {
            let name = entry
                .get("instance")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !name.starts_with(&prefix) {
                continue;
            }
            let env = env_name_from_container(&name).to_string();
            result.push(ServeContainerInfo {
                name,
                env,
                ports: "-".to_string(),
                status: "Up".to_string(),
                mode: "-".to_string(),
                modules: "-".to_string(),
                url: "-".to_string(),
            });
        }
    }
    result
}

/// Read the Apptainer per-instance log file. Apptainer has no `logs`
/// subcommand; logs live at
/// `~/.apptainer/instances/logs/<host>/<user>/<instance>/<instance>.{out,err}`.
///
/// `follow` is honored on a best-effort basis: if true, we tail -f the .out
/// file (mirroring the OCI path which interleaves stdout/stderr to stdout).
pub fn apptainer_logs(instance_name: &str, follow: bool) -> Result<()> {
    let host = system_hostname();
    let user = current_user();
    let home = dirs::home_dir().ok_or_else(|| {
        ManagerError::EnvError("Cannot determine home directory".to_string())
    })?;
    let log_dir = home
        .join(".apptainer/instances/logs")
        .join(host)
        .join(&user)
        .join(instance_name);
    let out_path = log_dir.join(format!("{instance_name}.out"));
    let err_path = log_dir.join(format!("{instance_name}.err"));

    if !out_path.exists() && !err_path.exists() {
        return Err(ManagerError::EnvError(format!(
            "No log files found for instance '{instance_name}'. \
             Expected under {}",
            log_dir.display()
        )));
    }

    if follow {
        // Use `tail -F` for follow mode; works regardless of file rotation.
        let mut argv = vec!["-F".to_string()];
        if out_path.exists() {
            argv.push(out_path.to_string_lossy().to_string());
        }
        if err_path.exists() {
            argv.push(err_path.to_string_lossy().to_string());
        }
        let status = Command::new("tail")
            .args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|e| ManagerError::EnvError(format!("Failed to spawn tail: {e}")))?;
        if !status.success() {
            return Err(ManagerError::EngineError {
                engine: ContainerEngine::Apptainer,
                code: exit_code_to_int(status),
                stderr: "tail failed".to_string(),
            });
        }
        return Ok(());
    }

    // Non-follow: dump out then err to stdout (stderr-as-stdout merge mirrors
    // what the OCI path does via stderr-as-stdout redirection).
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    if let Ok(buf) = fs::read(&out_path) {
        let _ = lock.write_all(&buf);
    }
    if let Ok(buf) = fs::read(&err_path) {
        let _ = lock.write_all(&buf);
    }
    Ok(())
}

/// Dump the router-captured per-daemon stderr logs to stdout as a snapshot.
/// These live at `$MORLOC_HOME/logs/*.err` in the container, which is the host
/// path `<env_data_dir>/logs/*.err` via the bind mount. The runtime router
/// writes them when it spawns pool daemons, so they carry startup crashes that
/// the engine's own container logs may not surface. Best-effort and
/// engine-independent: silently does nothing when the dir is absent or empty.
pub fn dump_err_files(logs_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(logs_dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    let mut err_files: Vec<_> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "err").unwrap_or(false))
        .collect();
    err_files.sort();
    if err_files.is_empty() {
        return Ok(());
    }
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    for p in &err_files {
        // Header so multiple daemons' logs stay distinguishable.
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let _ = writeln!(lock, "==> {name} <==");
        if let Ok(buf) = fs::read(p) {
            let _ = lock.write_all(&buf);
        }
    }
    Ok(())
}

/// Print (and optionally follow) a native serve's logfile via `tail`.
pub(crate) fn tail_file(path: &std::path::Path, follow: bool) -> Result<()> {
    if !path.exists() {
        return Err(ManagerError::EnvError(format!(
            "no serve log at {} (is it serving?)",
            path.display()
        )));
    }
    let mut args = vec!["-n".to_string(), "200".to_string()];
    if follow {
        args.push("-f".to_string());
    }
    args.push(path.to_string_lossy().to_string());
    let status = Command::new("tail")
        .args(&args)
        .status()
        .map_err(|e| ManagerError::EnvError(format!("could not run tail: {e}")))?;
    if !status.success() {
        return Err(ManagerError::EnvError("tail failed".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    

    #[test]
    fn a_serve_container_is_named_after_the_sudo_invoker() {
        let some = |v: &str| Some(v.to_string());
        assert_eq!(serve_user_from(some("alice"), some("root")), "alice");
        assert_eq!(serve_user_from(None, some("bob")), "bob");
        assert_eq!(serve_user_from(None, None), "unknown");
        // A container name holds only [a-zA-Z0-9_.-].
        assert_eq!(serve_user_from(None, some("DOMAIN\\j doe")), "DOMAIN_j_doe");
    }
    use super::*;
    use crate::test_fixtures::argv_text;

    /// SERVE-3: `start` never replaces a container it did not make; it
    /// names the container instead.
    #[test]
    fn start_refuses_a_name_another_container_holds() {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let cmd = vec!["morloc-nexus".to_string()];
        let start = || {
            serve_environment(
                ContainerEngine::Docker, false, "img", &d, "morloc-serve-u-e", "L", &[(8080, 8080)], None, None, &[],
                &None, &[], &[], &cmd, None, None,
            )
            .unwrap_err()
            .to_string()
        };
        let held = {
            let _answer = crate::container::test_engine::answer_inspect(Ok("id\tfalse\t<no value>"));
            start()
        };
        assert!(held.contains("`docker rm -f morloc-serve-u-e`"), "{held}");
        let _engine = crate::container::test_engine::use_program(crate::container::test_engine::UNANSWERING);
        assert!(start().contains("cannot tell whether a container named morloc-serve-u-e exists"));
    }

    /// A serve's launch mark is mim's: engine flags cannot set it.
    #[test]
    fn engine_flags_cannot_set_the_launch_mark() {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let flags = vec!["--label".to_string(), "morloc.serve.launch=X".to_string()];
        let err = serve_run_config(
            ContainerEngine::Docker, "img", &d, "n", "L", &[(8080, 8080)], None, None, &flags, &None, &[], &[],
            &["morloc-nexus".to_string()], None, "", None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("is mim's own"), "{err}");
    }

    /// SERVE-6: the container a serve launches, and the Apptainer instance.
    #[test]
    fn serve_launches_are_unchanged() {
        let data = tempfile::tempdir().unwrap();
        let d = data.path().to_string_lossy().to_string();
        let user = vec![("A".to_string(), "user".to_string())];
        let secret = vec![(crate::envvars::MCP_TOKEN.to_string(), "s3cret".to_string())];
        let flags: Vec<String> = ["-e", "A=flag"].iter().map(|s| s.to_string()).collect();
        let command: Vec<String> = ["morloc-nexus", "--router"].iter().map(|s| s.to_string()).collect();
        let mut out = String::new();
        for engine in [ContainerEngine::Podman, ContainerEngine::Docker] {
            let cfg = serve_run_config(
                engine, "img:1", &d, "morloc-serve-u-e", "L", &[(8080, 8080)], Some("127.0.0.1"), None, &flags,
                &Some("2g".to_string()), &user, &secret, &command, None, ":z", Some(Arch::X86_64),
            )
            .unwrap();
            out.push_str(&format!("== serve ({})\n{}\n\n", engine.name(), argv_text(engine, &cfg, data.path())));
        }
        let mounted_home = format!("{d}/mounted-home");
        std::fs::create_dir_all(&mounted_home).unwrap();
        let cfg = serve_run_config(
            ContainerEngine::Podman, "img:1", &d, "morloc-serve-u-e", "L", &[(8080, 8080)], None, Some("host"), &[], &None, &[], &[], &command,
            Some(&mounted_home), "", None,
        )
        .unwrap();
        out.push_str(&format!(
            "== serve, host network, mounted home (podman)\n{}\n\n",
            argv_text(ContainerEngine::Podman, &cfg, data.path())
        ));
        let cfg = program_help_config(ContainerEngine::Podman, "img:1", "dna", Some(&d), ":z", Some(Arch::X86_64)).unwrap();
        out.push_str(&format!(
            "== a program's --help, as freeze and doctor check it (podman)\n{}\n\n",
            argv_text(ContainerEngine::Podman, &cfg, data.path())
        ));
        let cfg = program_help_config(ContainerEngine::Podman, "frozen:1", "dna", None, "", None).unwrap();
        out.push_str(&format!(
            "== a program's --help in a frozen image (podman)\n{}\n\n",
            argv_text(ContainerEngine::Podman, &cfg, data.path())
        ));
        let argv = apptainer_serve_argv("img.sif", &d, "morloc-serve-u-e", &flags, &user, &command);
        out.push_str(&format!("== serve instance (apptainer)\n{}\n", argv.join("\n").replace(&d, "$DATA")));
        crate::testsupport::golden("launch/serve.txt", &out);
    }

    /// Every bind in a served container is a host directory the run path also
    /// mounts, and on an SELinux host each is readable only once relabelled.
    /// The suffix the caller decides on must land on every bind mount and on
    /// no engine volume, which is engine storage and cannot be relabelled.
    /// SERVE-4: the token of a served container is named on the engine's
    /// command line and valued only in the engine process's environment.
    #[test]
    fn a_served_containers_token_is_off_the_command_line() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_string_lossy().to_string();
        let secret = vec![(crate::envvars::MCP_TOKEN.to_string(), "tok-123".to_string())];
        let cmd = vec!["morloc-nexus".to_string()];
        let cfg = serve_run_config(
            ContainerEngine::Podman, "img", &data_dir, "n", "L", &[(8080, 8080)], None, None, &[], &None, &[], &secret, &cmd,
            None, "", None,
        )
        .unwrap();
        let args = crate::container::build_run_args(ContainerEngine::Podman, &[], &cfg);
        assert!(!args.iter().any(|a| a.contains("tok-123")), "{args:?}");
        assert_eq!(crate::container::engine_process_env(ContainerEngine::Podman, &cfg), secret);
    }

    #[test]
    fn a_served_container_relabels_every_bind_mount_and_no_volume() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().to_string_lossy().to_string();
        let cmd = vec!["morloc-nexus".to_string(), "router".to_string()];
        let cfg = serve_run_config(
            ContainerEngine::Podman, "img", &data_dir, "morloc-serve-dev", "L", &[(8080, 8080)], None, None, &[], &None, &[],
            &[], &cmd, None, ":z", None,
        )
        .unwrap();
        let args = crate::container::build_run_args(
            ContainerEngine::Docker,
            &crate::container::engine_specific_run_flags(ContainerEngine::Docker),
            &cfg,
        );
        let mounts: Vec<&String> = args
            .windows(2)
            .filter(|w| w[0] == "-v")
            .map(|w| &w[1])
            .collect();
        assert_eq!(mounts.len(), cfg.bind_mounts.len() + cfg.volumes.len(), "{args:?}");
        for (host, container) in &cfg.bind_mounts {
            let want = match container.strip_suffix(":ro") {
                Some(target) => format!("{host}:{target}:ro,z"),
                None => format!("{host}:{container}:z"),
            };
            assert!(mounts.contains(&&want), "{want} missing from {mounts:?}");
        }
        for (volume, container) in &cfg.volumes {
            let want = format!("{volume}:{container}");
            assert!(mounts.contains(&&want), "{want} missing from {mounts:?}");
        }
        // RUN-1: the server holds no capability.
        assert!(args.iter().any(|a| a == "--cap-drop=ALL"), "{args:?}");
        assert!(args.windows(2).any(|w| w[0] == "--security-opt" && w[1] == "no-new-privileges"));

        // The same env every container process gets, plus the immutability mark.
        let path = cfg.env.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.clone()).unwrap();
        assert!(path.split(':').any(|d| d == format!("{CONTAINER_MORLOC_HOME}/bin")), "{path}");
        assert!(cfg.env.contains(&(crate::envvars::IMMUTABLE.to_string(), crate::envvars::ON.to_string())));
        assert!(cfg.read_only);
        assert_eq!(cfg.command.as_deref(), Some(&cmd[..]));
    }

    /// A launcher is `exec morloc-nexus ...`, resolved through PATH, and the
    /// base image does not bake MORLOC_HOME/bin onto PATH: that directory is a
    /// mount that exists only at run time. The env every other container
    /// process gets supplies it; a validation run without it reports
    /// `morloc-nexus: not found` for a program that works everywhere else.
    #[test]
    fn validation_runs_a_program_with_the_runtime_on_path() {
        let cfg = program_help_config(ContainerEngine::Podman, "img", "dna", Some("/host/env"), ":z", None).unwrap();
        let path = cfg
            .env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
            .expect("validation sets PATH");
        assert!(
            path.split(':').any(|d| d == format!("{CONTAINER_MORLOC_HOME}/bin")),
            "{path}"
        );
        assert_eq!(
            cfg.command.as_deref(),
            Some(&[format!("{CONTAINER_MORLOC_HOME}/bin/dna"), "--help".to_string()][..])
        );
        assert_eq!(cfg.selinux_suffix, ":z");
        // The image's entrypoint is the activation wrapper every process goes
        // through; bypassing it validates a container nothing else runs in.
        assert!(!cfg.extra_flags.iter().any(|f| f == "--entrypoint"), "{:?}", cfg.extra_flags);
    }

    // A previous whole-output `.trim()` stripped the trailing tab from the last
    // `ps` line, so the last host-network container (empty Ports) split into two
    // fields and was dropped by a `parts.len() >= 3` guard. Both containers here
    // have empty Ports; both must survive regardless of position.
    #[test]
    fn empty_ports_container_not_dropped_by_trailing_tab() {
        // Exactly what `podman ps --format '{{.Names}}\t{{.Status}}\t{{.Ports}}'`
        // emits for two host-network serve containers (trailing tab per line).
        let raw = "morloc-serve-z-dev\tUp 36 hours\t\nmorloc-serve-z-latest\tUp 22 minutes\t\n";
        let got = parse_ps_serve_lines(raw);
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["morloc-serve-z-dev", "morloc-serve-z-latest"]);
        assert_eq!(got[1].status, "Up 22 minutes");
        assert_eq!(got[1].ports, "-"); // empty Ports rendered as "-"
    }

}
