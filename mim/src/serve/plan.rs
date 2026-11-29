//! What a serve runs and how it is reached: the served programs, the router
//! command, the port, the network and the authentication gates.

use std::process::Command;

use crate::config as cfg;
use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::paths;

/// What to serve: per-adapter module membership + the eval capability.
pub(crate) struct ServeSpec {
    pub(crate) mcp: Vec<String>,
    pub(crate) api: Vec<String>,
    /// `Some(csv)` enables the sandboxed eval capability with this allow-list.
    pub(crate) eval_allow: Option<String>,
}

impl ServeSpec {
    /// A spec from an exposed set: the modules answering on each adapter, and
    /// the eval allow-list as the comma-separated form the nexus takes.
    pub(crate) fn new(mcp: Vec<String>, api: Vec<String>, eval_allow: Option<String>) -> Self {
        ServeSpec { mcp, api, eval_allow }
    }
}

/// Everything a backend needs to launch a serve, after the neutral orchestration
/// (spec resolution, port pick, env, token) has run in the `start` handler. The
/// backend impl differs only in how it launches + tracks the process.
pub(crate) struct ServeRequest {
    pub spec: ServeSpec,
    /// Serve eval without a bearer token even where this endpoint is reachable
    /// off the host. Eval is otherwise waived only when the endpoint is
    /// host-confined; see `serve_plan`.
    pub eval_allow_no_auth: bool,
    pub host_port: u16,
    pub container_port: u16,
    pub user_env: Vec<(String, String)>,
    pub expose: bool,
    pub allow_plaintext: bool,
    pub allow_no_auth: bool,
    pub unsafe_serve: bool,
    pub engine_args: Vec<String>,
    /// A flag file to use in place of the environment's env.flags.yaml for
    /// this serve (`--flagfile`); the persisted file is untouched.
    pub flagfile: Option<String>,
    pub token: Option<String>,
    pub verbose: bool,
}

/// What a backend's launch produced: the tracking handle, the host used in URLs,
/// and the effective token (a backend may add one, e.g. the container VM-fallback).
pub(crate) struct ServeOutcome {
    pub handle: ServeHandle,
    pub url_host: String,
    pub token: Option<String>,
}

/// A resolved plan for serving one program as MCP over HTTP: the container
/// command, the host publish binding (docker `-p <ip>:H:C`; `None` for
/// apptainer, which has no `-p`), and the token to inject (if any).
pub(crate) struct ServePlan {
    pub(crate) command: Vec<String>,
    /// `Some("host")` => run in the host netns (docker/podman `--network host`)
    /// so a loopback bind lands on the host's loopback. `None` => engine default.
    pub(crate) network: Option<String>,
    pub(crate) publish_host: Option<String>,
    pub(crate) token: Option<String>,
    /// True when serving unauthenticated on an endpoint that is NOT confined to
    /// the host's loopback (the `--unsafe` fallback), so the caller warns loudly.
    pub(crate) unsafe_unconfined: bool,
}

/// Decide how to serve the exposure `spec` (MCP + API adapters) over HTTP via the
/// front-end, enforcing the security tiers.
///
/// The loopback default must be reachable only by host processes. How that is
/// achieved is engine- and platform-specific:
///
/// * apptainer already runs in the host netns, so binding `--http-host
///   127.0.0.1` IS the host loopback (no `-p`).
/// * docker/podman on Linux share the host kernel, so `--network host` +
///   `--http-host 127.0.0.1` binds the host's loopback directly -- sibling
///   containers have their own loopback and cannot reach it.
/// * docker/podman on a VM-backed engine (Docker Desktop / podman machine, i.e.
///   a non-Linux manager) cannot bind the host loopback through the VM. There we
///   fall back to a bridge published on `127.0.0.1` and REQUIRE a token, because
///   co-resident VM containers can reach the bridge IP.
///
/// `--allow-no-auth` is added exactly when the nexus binds a non-loopback
/// address with no token (an exposed endpoint the operator explicitly waived).
pub(crate) fn serve_plan(
    engine: ContainerEngine,
    spec: &ServeSpec,
    container_port: u16,
    host_port: u16,
    expose: bool,
    allow_plaintext: bool,
    allow_no_auth: bool,
    unsafe_serve: bool,
    eval_allow_no_auth: bool,
    // Whether docker/podman can bind the host's loopback via the shared netns
    // (true on a Linux manager; false on a VM-backed engine). The production
    // caller passes `cfg!(target_os = "linux")`; kept a parameter so both the
    // native and VM-backed paths are unit-testable on any CI.
    host_net_usable: bool,
    token: Option<String>,
) -> Result<ServePlan> {
    check_expose_gates(expose, allow_plaintext, allow_no_auth, token.is_some(), host_port)?;

    let is_apptainer = matches!(engine, ContainerEngine::Apptainer);

    // (http_host bound by the nexus, publish_host for `-p`, network mode,
    //  whether the endpoint is served unauthenticated but NOT host-confined).
    let (http_host, publish_host, network, unsafe_unconfined) = if expose {
        let pub_ip = if is_apptainer { None } else { Some("0.0.0.0".to_string()) };
        ("0.0.0.0".to_string(), pub_ip, None, false)
    } else if is_apptainer {
        ("127.0.0.1".to_string(), None, None, false)
    } else if host_net_usable {
        // Bind the host's loopback directly via the shared netns.
        ("127.0.0.1".to_string(), None, Some("host".to_string()), false)
    } else {
        // Docker Desktop / podman machine fallback: a bridge on 127.0.0.1 still
        // exposes the bridge IP to co-resident VM containers, so require a token
        // unless the operator explicitly waives it with --unsafe.
        if token.is_none() && !unsafe_serve {
            return Err(ManagerError::EnvError(
                "On this container engine (Docker Desktop / podman machine) a loopback \
                 MCP server cannot bind the host's loopback directly, so it is published \
                 on a bridge that co-resident containers can reach.\n  Provide a token:\n    \
                 MORLOC_MCP_TOKEN=$(openssl rand -hex 16) mim start\n  \
                 (Or serve off-box with --expose, run on a Linux engine for tokenless loopback, \
                 or pass --unsafe to serve it unauthenticated anyway.)"
                    .to_string(),
            ));
        }
        // Unconfined-and-unauthenticated only when there is no token (the
        // --unsafe waiver); a token still confines access to holders of it.
        ("0.0.0.0".to_string(), Some("127.0.0.1".to_string()), None, token.is_none())
    };

    // In a shared host netns there is no port mapping; the nexus binds the port
    // the client reaches (host_port). On a bridge, it binds the in-container port
    // and `-p` maps host_port -> container_port.
    let host_netns = is_apptainer || network.as_deref() == Some("host");
    if host_netns {
        let why = if is_apptainer { "an Apptainer serve" } else { "a loopback serve on Linux" };
        check_port_unmapped(host_port, container_port, why)?;
    }
    let bind_port = if host_netns { host_port } else { container_port };

    // The nexus refuses a non-loopback bind with no token unless --allow-no-auth.
    let need_allow_no_auth = http_host == "0.0.0.0" && token.is_none();
    // Eval's token requirement is waived where this endpoint cannot be reached
    // from off the host: local development is the case eval exists for, and a
    // token there is ceremony against a caller who is already the operator.
    // Exposing off-box keeps the requirement, since that is the case where an
    // expensive, caller-written computation is reachable by someone else.
    let waive_eval_auth = eval_allow_no_auth || !expose;
    // Container: programs are installed under the mounted MORLOC_STATE, not the
    // baked MORLOC_HOME (mh), so point the router's --fdb at the state root.
    let command = build_router_command(
        paths::CONTAINER_MORLOC_STATE,
        bind_port,
        &http_host,
        spec,
        need_allow_no_auth,
        waive_eval_auth,
    );
    Ok(ServePlan { command, network, publish_host, token, unsafe_unconfined })
}

/// Resolve WHAT to serve: a `--mcp <program>` one-off, or the environment's
/// exposed set (expose.yaml). Ensures each program is installed. Shared by the
/// container and native start paths.
pub(crate) fn resolve_serve_spec(
    ec: &EnvironmentConfig,
    scope: Scope,
    name: &str,
    mcp: &Option<String>,
) -> Result<ServeSpec> {
    if let Some(program) = mcp {
        ensure_program_installed(ec, scope, name, program)?;
        Ok(ServeSpec { mcp: vec![program.clone()], api: Vec::new(), eval_allow: None })
    } else {
        let ex = cfg::read_views(scope, name)?;
        if ex.is_empty() {
            // Name what could be exposed. A program is named after its module
            // declaration rather than its source file, so the reader of this
            // message does not necessarily know what to type.
            let installed = crate::environment::installed_program_names(&cfg::env_data_dir(scope, name)?);
            let candidates = if installed.is_empty() {
                "  Nothing is installed yet either: mim install <src>.loc".to_string()
            } else {
                installed
                    .iter()
                    .map(|p| format!("    mim view add {p} --as mcp,api"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return Err(ManagerError::EnvError(format!(
                "'{name}' presents no views, so there is nothing to serve. \
                 Add a module to one:\n{candidates}\n  \
                 (or 'start --mcp <module>' for a one-off)."
            )));
        }
        for m in ex.viewed_modules() {
            ensure_program_installed(ec, scope, name, &m)?;
        }
        check_eval_allow(&ex)?;
        let eval_allow = ex.eval.as_ref().map(|e| e.allow.join(","));
        Ok(ServeSpec { mcp: ex.mcp.clone(), api: ex.api.clone(), eval_allow })
    }
}

/// Refuse a stored allow-list entry that is not one module name, as a views
/// file written by hand or by an older mim may hold.
pub(crate) fn check_eval_allow(views: &ViewSet) -> Result<()> {
    for m in views.eval.iter().flat_map(|e| &e.allow) {
        validate_allow_module(m)?;
    }
    Ok(())
}

/// A module name as the eval allow-list holds it: the list reaches the nexus
/// comma-joined, and the Dockerfile command of a frozen image.
pub(crate) fn validate_allow_module(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(())
    } else {
        Err(ManagerError::EnvError(format!(
            "'{name}' is not a module name (letters, digits, '-', '_' and '.', \
             starting with a letter or digit)"
        )))
    }
}

/// Build the `morloc-nexus router ...` argv shared by the container and native
/// serve paths. `state_dir` is the in-context MORLOC_STATE (its `exe/` holds the
/// installed programs); the nexus listens on `http_host:bind_port`.
/// `need_allow_no_auth` is set when a non-loopback bind has no token (the nexus
/// otherwise refuses it).
pub(crate) fn build_router_command(
    // The exe/fdb tree lives under MORLOC_STATE, not MORLOC_HOME. Native: state
    // == home == data_dir. Container: state is the mounted /opt/morloc-state,
    // NOT the baked /opt/morloc, so the router must scan the mounted dir or it
    // sees an empty program set.
    state_dir: &str,
    bind_port: u16,
    http_host: &str,
    spec: &ServeSpec,
    need_allow_no_auth: bool,
    eval_allow_no_auth: bool,
) -> Vec<String> {
    let mut command = vec![
        "morloc-nexus".to_string(),
        "router".to_string(),
        "--fdb".to_string(), format!("{state_dir}/exe"),
        "--http-port".to_string(), bind_port.to_string(),
        "--http-host".to_string(), http_host.to_string(),
    ];
    for m in &spec.mcp {
        command.push("--mcp".to_string());
        command.push(m.clone());
    }
    for m in &spec.api {
        command.push("--api".to_string());
        command.push(m.clone());
    }
    if let Some(allow) = &spec.eval_allow {
        command.push("--eval".to_string());
        command.push("--eval-allowed-modules".to_string());
        command.push(allow.clone());
    }
    if need_allow_no_auth {
        command.push("--allow-no-auth".to_string());
    }
    // Eval asks for a bearer token even where the rest of the endpoint does not:
    // it runs expressions the caller writes rather than the functions the author
    // declared, and rebuilding a pool for one costs seconds to tens of seconds.
    // Waived only where the endpoint is host-confined, or where the operator
    // asked for it.
    if eval_allow_no_auth {
        command.push("--eval-allow-no-auth".to_string());
    }
    command
}

/// The gates an off-loopback serve must pass, on every backend: an explicit
/// acknowledgement of plaintext, and a token unless that too is waived.
pub(crate) fn check_expose_gates(
    expose: bool,
    allow_plaintext: bool,
    allow_no_auth: bool,
    has_token: bool,
    host_port: u16,
) -> Result<()> {
    if !expose {
        return Ok(());
    }
    if !allow_plaintext {
        return Err(ManagerError::EnvError(format!(
            "Refusing to expose off-loopback over plaintext HTTP without \
             --allow-plaintext.\n  A bearer token over plaintext protects against \
             scanners, not eavesdroppers. Prefer the default (loopback) and reach \
             it over an SSH tunnel:\n    ssh -N -L {host_port}:127.0.0.1:{host_port} <host>"
        )));
    }
    if !has_token && !allow_no_auth {
        return Err(ManagerError::EnvError(
            "An exposed endpoint requires a token: set MORLOC_MCP_TOKEN or \
             --auth-token (or --allow-no-auth to serve it unauthenticated, \
             strongly discouraged)."
                .to_string(),
        ));
    }
    Ok(())
}

/// Refuse `-p HOST:CONTAINER` with differing ports on a serve that shares the
/// host's network namespace: nothing maps one port to the other there, so the
/// container port would be dropped without a word.
pub(crate) fn check_port_unmapped(host_port: u16, container_port: u16, why: &str) -> Result<()> {
    if host_port == container_port {
        return Ok(());
    }
    Err(ManagerError::EnvError(format!(
        "-p {host_port}:{container_port} maps two ports, but {why} shares the host's \
         network and maps none. Use -p {host_port}."
    )))
}

/// Confirm an MCP-servable program is installed in the environment. `morloc
/// make -o <program> --install` installs the CLI launcher at `bin/<program>`
/// (the `-o` name); the launcher's exec line carries the real manifest path,
/// so the nexus resolves it. (The build dir under exe/ is keyed on the source
/// basename, not the program name, so it is not a reliable lookup key.)
fn ensure_program_installed(
    ec: &EnvironmentConfig,
    env_scope: Scope,
    env_name: &str,
    program: &str,
) -> Result<()> {
    let launcher =
        cfg::env_program_launcher(ec, cfg::env_data_dir(env_scope, env_name)?, program);
    if !launcher.exists() {
        return Err(ManagerError::EnvError(format!(
            "Program '{program}' is not installed in environment '{env_name}' \
             (looked for {}).\n  Install it with: \
             mim install <file>.loc  (the program is named after its \
             module, so serve it as '{program}' only if that is the module name).",
            launcher.display()
        )));
    }
    Ok(())
}

/// The variables the nexus reads its auth from. mim sets them from its own
/// flags only (SERVE-4, SERVE-5).
const SERVE_AUTH_VARS: [&str; 2] = [crate::envvars::MCP_TOKEN, crate::envvars::EVAL_AUTH];

pub(crate) fn refuse_serve_auth_vars(user_env: &[(String, String)]) -> Result<()> {
    match user_env.iter().find(|(k, _)| SERVE_AUTH_VARS.contains(&k.as_str())) {
        Some((k, _)) => Err(ManagerError::EnvError(format!(
            "{k} cannot be given with --env-var or --env-file; pass the token with \
             --auth-token or MORLOC_MCP_TOKEN in mim's environment, and the eval \
             waiver with --eval-allow-no-auth"
        ))),
        None => Ok(()),
    }
}

pub(crate) fn scrub_serve_auth(cmd: &mut Command) {
    for k in SERVE_AUTH_VARS {
        cmd.env_remove(k);
    }
}

/// Resolve the MCP bearer token: an explicit `--auth-token` wins, else the
/// `MORLOC_MCP_TOKEN` environment variable (which keeps the token off argv).
pub(crate) fn resolve_mcp_token(explicit: Option<String>) -> Option<String> {
    explicit.or_else(|| std::env::var(crate::envvars::MCP_TOKEN).ok().filter(|s| !s.is_empty()))
}

/// Pick a free host port for a serve: try `preferred`, then scan up to `range`
/// ports above it, returning the first that binds on 127.0.0.1. Falls back to
/// `preferred` if none is free (the engine then reports the real conflict). This
/// is a best-effort predictor -- both host-networking (nexus binds the host
/// port) and bridge publishing (`-p`) contend for the same host port.
/// The first port from `preferred` up to `preferred + range` that `bind_ip`
/// can bind: the address the serve will bind, since a port free on loopback
/// may be taken on another interface.
pub(crate) fn find_free_host_port(preferred: u16, range: u16, bind_ip: &str) -> Result<u16> {
    let last = preferred.saturating_add(range);
    (preferred..=last)
        .find(|&p| std::net::TcpListener::bind((bind_ip, p)).is_ok())
        .ok_or_else(|| {
            ManagerError::EnvError(format!(
                "no free port on {bind_ip} from {preferred} to {last}; choose one with -p"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn plan(
        engine: ContainerEngine,
        expose: bool,
        plaintext: bool,
        noauth: bool,
        unsafe_serve: bool,
        host_net: bool,
        tok: Option<&str>,
    ) -> Result<ServePlan> {
        let spec = ServeSpec {
            mcp: vec!["dna".to_string()],
            api: Vec::new(),
            eval_allow: None,
        };
        serve_plan(
            engine, &spec, 9000, 9000,
            expose, plaintext, noauth, unsafe_serve, false, host_net, tok.map(str::to_string),
        )
    }

    #[test]
    fn eval_needs_no_token_on_a_host_confined_endpoint() {
        // Local development is what eval exists for, and the caller there is
        // already the operator, so a token would be ceremony.
        let p = plan(ContainerEngine::Docker, false, false, false, false, true, None).unwrap();
        assert!(p.command.iter().any(|a| a == "--eval-allow-no-auth"), "{:?}", p.command);
    }

    #[test]
    fn eval_keeps_its_token_off_box() {
        // Reachable by someone else, and one call can rebuild a pool: this is the
        // case the requirement exists for.
        let p = plan(ContainerEngine::Docker, true, true, false, false, true, Some("t")).unwrap();
        assert!(!p.command.iter().any(|a| a == "--eval-allow-no-auth"), "{:?}", p.command);
    }

    #[test]
    fn mcp_plan_docker_loopback_linux_uses_host_net_no_token() {
        // Option A: on a Linux engine the loopback default shares the host netns
        // and binds the host's 127.0.0.1 directly -- no -p, no token, no
        // --allow-no-auth, and unreachable by sibling containers.
        let p = plan(ContainerEngine::Docker, false, false, false, false, true, None).unwrap();
        assert!(p.command.windows(2).any(|w| w == ["--http-host", "127.0.0.1"]));
        assert_eq!(p.network.as_deref(), Some("host"));
        assert!(p.publish_host.is_none());
        assert!(!p.command.iter().any(|a| a == "--allow-no-auth"));
        assert!(p.token.is_none());
        assert!(!p.unsafe_unconfined);
    }

    #[test]
    fn mcp_plan_apptainer_loopback_binds_loopback_without_allow_no_auth() {
        // On apptainer (no -p) a loopback default must bind 127.0.0.1 directly
        // and NOT pass --allow-no-auth (which would open an unauthenticated
        // 0.0.0.0 endpoint on the host). Its host netns is intrinsic, so no
        // --network flag is emitted.
        let p = plan(ContainerEngine::Apptainer, false, false, false, false, true, None).unwrap();
        assert!(p.command.windows(2).any(|w| w == ["--http-host", "127.0.0.1"]));
        assert!(p.network.is_none());
        assert!(p.publish_host.is_none());
        assert!(!p.command.iter().any(|a| a == "--allow-no-auth"));
    }

    #[test]
    fn mcp_plan_desktop_fallback_requires_token() {
        // VM-backed engine (host_net=false): loopback cannot be host-confined, so
        // no token is refused unless --unsafe.
        assert!(plan(ContainerEngine::Docker, false, false, false, false, false, None).is_err());
        // With a token it serves on a bridge published to loopback, token-guarded.
        let p = plan(ContainerEngine::Docker, false, false, false, false, false, Some("t")).unwrap();
        assert!(p.command.windows(2).any(|w| w == ["--http-host", "0.0.0.0"]));
        assert_eq!(p.publish_host.as_deref(), Some("127.0.0.1"));
        assert!(p.network.is_none());
        assert!(!p.command.iter().any(|a| a == "--allow-no-auth")); // token present
        assert_eq!(p.token.as_deref(), Some("t"));
        assert!(!p.unsafe_unconfined);
    }

    #[test]
    fn mcp_plan_desktop_fallback_unsafe_serves_unauthenticated() {
        // --unsafe waives the token on the VM-backed fallback: unauthenticated on
        // a bridge reachable by co-resident containers -> --allow-no-auth + the
        // unconfined warning flag.
        let p = plan(ContainerEngine::Docker, false, false, false, true, false, None).unwrap();
        assert!(p.command.windows(2).any(|w| w == ["--http-host", "0.0.0.0"]));
        assert_eq!(p.publish_host.as_deref(), Some("127.0.0.1"));
        assert!(p.command.iter().any(|a| a == "--allow-no-auth"));
        assert!(p.token.is_none());
        assert!(p.unsafe_unconfined);
    }

    #[test]
    fn mcp_plan_expose_requires_plaintext_and_token() {
        assert!(plan(ContainerEngine::Docker, true, false, false, false, true, Some("t")).is_err()); // no --allow-plaintext
        assert!(plan(ContainerEngine::Docker, true, true, false, false, true, None).is_err());       // no token, no --allow-no-auth
        let p = plan(ContainerEngine::Docker, true, true, false, false, true, Some("t")).unwrap();
        assert_eq!(p.publish_host.as_deref(), Some("0.0.0.0"));
        assert!(p.network.is_none());
        assert!(!p.command.iter().any(|a| a == "--allow-no-auth")); // token present
        assert_eq!(p.token.as_deref(), Some("t"));
    }

    #[test]
    fn an_operator_can_waive_eval_auth_off_box() {
        // The documented way out, for someone whose gateway already gates it.
        let spec = ServeSpec {
            mcp: vec!["dna".to_string()],
            api: Vec::new(),
            eval_allow: Some("dna".to_string()),
        };
        let p = serve_plan(
            ContainerEngine::Docker, &spec, 9000, 9000,
            true, true, false, false, true, true, Some("t".to_string()),
        )
        .unwrap();
        assert!(p.command.iter().any(|a| a == "--eval-allow-no-auth"), "{:?}", p.command);
    }

    #[test]
    fn serve_plan_builds_router_frontend_command() {
        let spec = ServeSpec {
            mcp: vec!["dna".to_string()],
            api: vec!["align".to_string()],
            eval_allow: Some("dna,stats".to_string()),
        };
        let p = serve_plan(
            ContainerEngine::Docker, &spec, 9000, 9000,
            false, false, false, false, false, true, None,
        ).unwrap();
        // The front-end is the `router` mode, not the single-program `mcp` mode.
        assert_eq!(p.command.first().map(String::as_str), Some("morloc-nexus"));
        assert_eq!(p.command.get(1).map(String::as_str), Some("router"));
        // Programs install under the mounted MORLOC_STATE, so the router scans
        // /opt/morloc-state/exe -- NOT the baked runtime /opt/morloc/exe.
        assert!(p.command.windows(2).any(|w| w == ["--fdb", "/opt/morloc-state/exe"]));
        assert!(p.command.windows(2).any(|w| w == ["--mcp", "dna"]));
        assert!(p.command.windows(2).any(|w| w == ["--api", "align"]));
        assert!(p.command.iter().any(|a| a == "--eval"));
        assert!(p.command.windows(2).any(|w| w == ["--eval-allowed-modules", "dna,stats"]));
        assert!(!p.command.iter().any(|a| a == "--all"));
    }

    #[test]
    fn find_free_host_port_skips_taken() {
        // Bind a port, then confirm the picker avoids it and stays in range.
        // (Whether the picked port is still free afterwards is a race with
        // every other process, so it is not asserted.)
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let taken = l.local_addr().unwrap().port();
        let picked = find_free_host_port(taken, 50, "127.0.0.1").unwrap();
        assert_ne!(picked, taken, "should skip the bound port");
        assert!((taken..=taken.saturating_add(50)).contains(&picked));
    }

    #[test]
    fn a_full_port_range_is_an_error_not_the_taken_port() {
        let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let taken = l.local_addr().unwrap().port();
        let err = find_free_host_port(taken, 0, "127.0.0.1").unwrap_err().to_string();
        assert!(err.contains("no free port"), "{err}");
    }

    /// Where the serve shares the host network nothing maps ports, so a
    /// mapping is refused rather than its container half dropped.
    #[test]
    fn a_port_mapping_is_refused_where_nothing_maps_ports() {
        let spec = ServeSpec { mcp: vec!["dna".to_string()], api: Vec::new(), eval_allow: None };
        let mapped = |engine, expose, host_net| {
            serve_plan(engine, &spec, 8080, 9090, expose, true, true, false, false, host_net, None)
        };
        let err = mapped(ContainerEngine::Docker, false, true).err().unwrap().to_string();
        assert!(err.contains("-p 9090:8080") && err.contains("Use -p 9090"), "{err}");
        assert!(mapped(ContainerEngine::Apptainer, false, false).is_err());
        // An exposed container serve publishes through a bridge, which maps.
        let ok = mapped(ContainerEngine::Docker, true, true).unwrap();
        assert!(ok.command.windows(2).any(|w| w == ["--http-port", "8080"]), "{:?}", ok.command);
    }

    /// An eval allow-list entry is one module name: it can neither carry a
    /// second name (the list reaches the nexus comma-joined) nor a flag.
    #[test]
    fn an_eval_allow_entry_is_one_module_name() {
        for ok in ["bio", "bio-rust", "bio.seq", "root_py2"] {
            assert!(validate_allow_module(ok).is_ok(), "{ok}");
        }
        for bad in ["", "a,b", "x\", \"--eval-allow-no-auth", "-x", "a b", "a\nb", "../x"] {
            assert!(validate_allow_module(bad).is_err(), "{bad:?}");
        }
    }

    /// SERVE-5: a native nexus learns its auth only from mim's own flags; the
    /// caller's shell values of the variables the nexus reads are removed.
    #[test]
    fn a_native_serve_drops_the_callers_auth_variables() {
        let mut cmd = Command::new("true");
        scrub_serve_auth(&mut cmd);
        let removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().to_string())
            .collect();
        for k in SERVE_AUTH_VARS {
            assert!(removed.iter().any(|r| r == k), "{k} not removed: {removed:?}");
        }
    }

    /// The serve auth variables cannot be smuggled in with --env-var, where
    /// the expose gate and the serve record would not see them.
    #[test]
    fn serve_auth_variables_are_refused_as_user_variables() {
        for k in SERVE_AUTH_VARS {
            let err = refuse_serve_auth_vars(&[(k.to_string(), "x".to_string())]).unwrap_err();
            assert!(err.to_string().contains(k), "{err}");
        }
        assert!(refuse_serve_auth_vars(&[("FOO".to_string(), "x".to_string())]).is_ok());
    }
}
