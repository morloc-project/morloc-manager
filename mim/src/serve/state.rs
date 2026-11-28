//! A recorded serve's state: whether it is still running, and stopping it.

use crate::config as cfg;
use crate::container;
use crate::error::{ManagerError, Result};
use crate::types::*;
use crate::serve;
use crate::serve::leader::native_serve_probe;
use crate::serve::leader::stop_native_serve;
use crate::serve::leader::NativeStop;
use crate::serve::leader::sudo_hint;

/// Find exactly one running morloc-serve-* container across all engines.
/// Returns (container_name, engine). Errors if zero or multiple found.
pub(crate) fn find_running_serve_container() -> Result<(String, ContainerEngine)> {
    let mut found: Vec<(String, ContainerEngine)> = Vec::new();
    for engine in [
        ContainerEngine::Podman,
        ContainerEngine::Docker,
        ContainerEngine::Apptainer,
    ] {
        if container::engine_installed(engine) {
            for name in serve::find_running_serve_containers(engine) {
                found.push((name, engine));
            }
        }
    }
    match found.len() {
        0 => Err(ManagerError::EnvError(
            "No morloc serve containers running".to_string(),
        )),
        1 => Ok(found.into_iter().next().unwrap()),
        _ => {
            let names: Vec<String> = found.iter().map(|(n, _)| n.clone()).collect();
            Err(ManagerError::EnvError(format!(
                "Multiple serve containers running. Specify one explicitly:\n  {}",
                names.join("\n  ")
            )))
        }
    }
}

/// Every server running on this host that mim knows of: the containers each
/// installed engine reports, with what their serve records say they serve,
/// and the serves found only through their records (native ones, and
/// container ones started by someone else, such as root).
pub(crate) fn running_servers(verbose: bool) -> Vec<serve::ServeContainerInfo> {
    let mut all_containers: Vec<serve::ServeContainerInfo> = Vec::new();
    for engine in ContainerEngine::ALL {
        if container::engine_installed(engine) {
            if let Ok(containers) = serve::query_serve_containers(engine, verbose) {
                all_containers.extend(containers);
            }
        }
    }
    for c in all_containers.iter_mut() {
        fill_from_record(c);
    }
    for found in recorded_running_serves() {
        if !all_containers.iter().any(|c| c.name == found.name) {
            all_containers.push(found);
        }
    }
    all_containers
}

/// Fill in a running container's mode, modules and URL from its environment's
/// serve record, which is authoritative for them even under host networking,
/// where the engine shows no port. The environment's name comes from the
/// container's, which is not a path until it is a valid environment name.
fn fill_from_record(c: &mut serve::ServeContainerInfo) {
    let rt = cfg::find_env_scope(&c.env).ok().and_then(|scope| cfg::read_serve_runtime(scope, &c.env));
    if let Some(rt) = rt {
        c.mode = rt.mode();
        c.modules = rt.modules_summary();
        c.url = if rt.token_required { format!("{} (token)", rt.url()) } else { rt.url() };
    }
}

/// Serves currently running according to each environment's serve record: every
/// live native one, and every live container one, including those a name-prefix
/// query of the engine misses because someone else started them.
pub(crate) fn recorded_running_serves() -> Vec<serve::ServeContainerInfo> {
    let mut out = Vec::new();
    for scope in [Scope::Local, Scope::System] {
        for env in cfg::list_env_names(scope) {
            let Some(rt) = cfg::read_serve_runtime(scope, &env) else { continue };
            let (name, status) = match &rt.handle {
                Some(ServeHandle::Native { pid, pgid, start, boot }) => {
                    match native_serve_probe(*pid, *pgid, *start, boot.as_deref()) {
                        container::Probe::Present => {
                            (format!("native:{env}"), format!("running (native, pid {pid})"))
                        }
                        container::Probe::Unknown(_) => {
                            (format!("native:{env}"), format!("unknown (native, pid {pid})"))
                        }
                        container::Probe::Absent => continue,
                    }
                }
                Some(ServeHandle::Container { engine, name }) => match container_serve_probe(*engine, name) {
                    container::Probe::Present => (name.clone(), format!("running ({})", engine.name())),
                    container::Probe::Unknown(_) => (name.clone(), format!("unknown ({})", engine.name())),
                    container::Probe::Absent => continue,
                },
                None => continue,
            };
            out.push(serve::ServeContainerInfo {
                name,
                env: env.clone(),
                ports: rt.port.to_string(),
                status,
                mode: rt.mode(),
                modules: rt.modules_summary(),
                url: if rt.token_required {
                    format!("{} (token)", rt.url())
                } else {
                    rt.url()
                },
            });
        }
    }
    out
}

/// Is the serve behind this handle still live? (dispatches on the stored handle,
/// not the env's current backend).
pub(crate) fn serve_handle_probe(handle: &ServeHandle) -> container::Probe {
    match handle {
        ServeHandle::Native { pid, pgid, start, boot } => {
            native_serve_probe(*pid, *pgid, *start, boot.as_deref())
        }
        ServeHandle::Container { engine, name } => container_serve_probe(*engine, name),
    }
}

/// A container serve's probe; an engine that cannot answer is named as such.
pub(crate) fn container_serve_probe(engine: ContainerEngine, name: &str) -> container::Probe {
    match container::probe(engine, "container", name) {
        container::Probe::Unknown(why) => container::Probe::Unknown(format!(
            "the container engine did not answer ({why}). Retry where the engine is reachable"
        )),
        p => p,
    }
}

/// Whether environment `name` currently has a live server, regardless of
/// backend. Prefers the stored launch handle (native pid or container name); a
/// handle-less legacy record falls back to the container-name probe only for
/// container backends -- native serves always record a handle, so a native env
/// reaching that fallback simply is not serving.
pub(crate) fn env_serve_probe(scope: Scope, name: &str, backend: Backend) -> container::Probe {
    let Some(rt) = cfg::read_serve_runtime(scope, name) else { return container::Probe::Absent };
    if let Some(handle) = &rt.handle {
        return serve_handle_probe(handle);
    }
    match backend.container_engine() {
        Some(engine) => container_serve_probe(engine, &serve::serve_container_name(name)),
        None => container::Probe::Absent,
    }
}

/// SERVE-3: make way for a new server of environment `name`. A server that is
/// running is replaced with `force` and refused without it; one that may be
/// running, because its engine does not answer, is refused either way.
pub(crate) fn clear_for_start(
    scope: Scope,
    name: &str,
    ec: &EnvironmentConfig,
    force: bool,
    verbose: bool,
) -> Result<()> {
    let Some(rt) = cfg::read_serve_runtime(scope, name) else { return Ok(()) };
    match env_serve_probe(scope, name, ec.backend) {
        container::Probe::Absent => Ok(()),
        container::Probe::Unknown(why) => {
            Err(ManagerError::EnvError(format!("cannot tell whether '{name}' is already serving: {why}.")))
        }
        container::Probe::Present if !force => Err(ManagerError::EnvError(format!(
            "'{name}' is already serving on {}:{}. Use --force to replace.",
            rt.host, rt.port
        ))),
        container::Probe::Present => match &rt.handle {
            Some(handle) => stop_by_handle(handle, verbose),
            None => {
                if let Backend::Container(engine) = ec.backend {
                    serve::stop_serve_container(engine, verbose, &serve::serve_container_name(name))?;
                }
                Ok(())
            }
        },
    }
}

/// Fail with `serving` when the env has a live server, and also when the
/// engine cannot say: the callers are about to move or delete what a server
/// would be running from.
pub(crate) fn require_not_serving(scope: Scope, name: &str, backend: Backend, serving: String) -> Result<()> {
    refuse_unless_absent(env_serve_probe(scope, name, backend), serving)
}

pub(crate) fn refuse_unless_absent(probe: container::Probe, present: String) -> Result<()> {
    match probe {
        container::Probe::Absent => Ok(()),
        container::Probe::Present => Err(ManagerError::EnvError(present)),
        container::Probe::Unknown(why) => {
            Err(ManagerError::EnvError(format!("cannot tell whether a server is running: {why}.")))
        }
    }
}

/// `mim stop`. The stored launch handle names the target (a native process
/// group or a container) regardless of the env's current backend, so
/// migration or a dual-backend serve never strands a server. `forget` drops
/// the record and signals nothing.
pub(crate) fn stop_serve(scope: Scope, env_name: &str, ec: &EnvironmentConfig, forget: bool, verbose: bool) -> Result<()> {
    let record = cfg::read_serve_runtime(scope, env_name);
    if forget {
        if record.is_none() {
            return Err(ManagerError::EnvError(format!("'{env_name}' has no serve record")));
        }
        cfg::remove_serve_runtime(scope, env_name);
        eprintln!("Removed the serve record of '{env_name}'; nothing was signalled.");
        return Ok(());
    }
    if let Some(handle) = record.and_then(|rt| rt.handle) {
        // SERVE-3: a stale record is dropped, and an engine that cannot answer
        // is not a "gone", so that case falls through to the stop, which fails.
        let stale = match &handle {
            ServeHandle::Native { pid, pgid, start, boot } => {
                match stop_native_serve(*pid, *pgid, *start, boot.as_deref())? {
                    NativeStop::Stopped => None,
                    NativeStop::Stale(why) => Some(why),
                }
            }
            ServeHandle::Container { engine, name }
                if engine.is_oci()
                    && container::probe(*engine, "container", name) == container::Probe::Absent =>
            {
                Some("its container is gone".to_string())
            }
            ServeHandle::Container { engine, name } => {
                serve::stop_serve_container(*engine, verbose, name)?;
                None
            }
        };
        cfg::remove_serve_runtime(scope, env_name);
        match stale {
            Some(why) => eprintln!("'{env_name}' was not serving: {why}. Removed its stale serve record."),
            None => eprintln!("Stopped serving environment: {env_name}"),
        }
        return Ok(());
    }
    // No stored handle: fall back to the container-name probe, but only for
    // container backends. A native env always records a handle when it
    // serves, so one reaching here simply is not serving.
    if let Some(engine) = ec.backend.container_engine() {
        let container_name = serve::serve_container_name(env_name);
        match container_serve_probe(engine, &container_name) {
            container::Probe::Present => {
                serve::stop_serve_container(engine, verbose, &container_name)?;
                cfg::remove_serve_runtime(scope, env_name);
                eprintln!("Stopped serving environment: {env_name}");
                return Ok(());
            }
            container::Probe::Unknown(why) => {
                return Err(ManagerError::EnvError(format!(
                    "cannot tell whether '{env_name}' is serving: {why}."
                )))
            }
            container::Probe::Absent => {}
        }
    }
    Err(ManagerError::EnvError(format!(
        "No serve running for environment '{env_name}'{}",
        sudo_hint()
    )))
}

/// Tear down a running serve by its stored launch handle (backend-independent).
pub(crate) fn stop_by_handle(handle: &ServeHandle, verbose: bool) -> Result<()> {
    match handle {
        ServeHandle::Native { pid, pgid, start, boot } => {
            stop_native_serve(*pid, *pgid, *start, boot.as_deref()).map(|_| ())
        }
        ServeHandle::Container { engine, name } => {
            serve::stop_serve_container(*engine, verbose, name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A container's name, from an engine listing, is not read as a path: a
    /// name that is no environment's reads no record.
    #[test]
    fn a_container_name_that_is_no_environment_reads_no_record() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let rt = ServeRuntime {
            mcp: Vec::new(),
            api: Vec::new(),
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 8080,
            token_required: false,
            handle: None,
        };
        // `<config>/environments/../serve-runtime.json` is the scope's own dir.
        let outside = cfg::config_dir(Scope::Local).join("serve-runtime.json");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, serde_json::to_string(&rt).unwrap()).unwrap();
        std::fs::create_dir_all(cfg::config_dir(Scope::Local).join("environments")).unwrap();
        let mut c = serve::ServeContainerInfo {
            name: "morloc-serve-u-..".to_string(),
            env: "..".to_string(),
            ports: String::new(),
            status: String::new(),
            mode: "-".to_string(),
            modules: "-".to_string(),
            url: "-".to_string(),
        };
        fill_from_record(&mut c);
        assert_eq!(c.url, "-");
    }

    /// A guard before moving or deleting an env refuses when the engine
    /// cannot say whether a server is running.
    #[test]
    fn an_unanswered_serve_probe_is_not_taken_for_no_server() {
        use container::Probe;
        assert!(refuse_unless_absent(Probe::Absent, "x".into()).is_ok());
        assert!(refuse_unless_absent(Probe::Present, "x".into()).is_err());
        let err = refuse_unless_absent(Probe::Unknown("down".into()), "x".into()).unwrap_err();
        assert!(err.to_string().contains("down"), "{err}");
    }

    fn record_without_handle(scope: Scope, name: &str) {
        let rt = ServeRuntime {
            mcp: Vec::new(),
            api: Vec::new(),
            eval: false,
            host: "127.0.0.1".to_string(),
            port: 8080,
            token_required: false,
            handle: None,
        };
        cfg::write_serve_runtime(scope, name, &rt).unwrap();
    }

    fn podman_env(name: &str) -> EnvironmentConfig {
        let ec = EnvironmentConfig::new_backend(
            name.to_string(), Backend::Container(ContainerEngine::Podman), "base:1".to_string(), None, None,
            Vec::new(), Vec::new(),
        );
        cfg::write_env_config(Scope::Local, name, &ec).unwrap();
        ec
    }

    /// SERVE-7: a container server the engine cannot vouch for is listed as
    /// unknown, as a native one is, not left out.
    #[test]
    fn status_lists_a_server_its_engine_cannot_vouch_for() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        podman_env("e");
        record_without_handle(Scope::Local, "e");
        let mut rt = cfg::read_serve_runtime(Scope::Local, "e").unwrap();
        rt.handle = Some(ServeHandle::Container { engine: ContainerEngine::Podman, name: "morloc-serve-u-e".to_string() });
        cfg::write_serve_runtime(Scope::Local, "e", &rt).unwrap();
        let _engine = container::test_engine::use_program(container::test_engine::UNANSWERING);
        let listed = recorded_running_serves();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, "unknown (podman)");
    }

    /// SERVE-3: `stop` of a record that names no launch handle does not take an
    /// engine that cannot answer for one with nothing running.
    #[test]
    fn stop_refuses_while_the_engine_cannot_say_whether_a_legacy_server_runs() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let ec = podman_env("e");
        record_without_handle(Scope::Local, "e");
        let _engine = container::test_engine::use_program(container::test_engine::UNANSWERING);
        let err = stop_serve(Scope::Local, "e", &ec, false, false).unwrap_err();
        assert!(err.to_string().contains("cannot tell whether 'e' is serving"), "{err}");
        assert!(cfg::read_serve_runtime(Scope::Local, "e").is_some(), "the record is kept");
    }

    /// SERVE-3: a server that may be running is never joined by a second,
    /// whether or not its record names how it was launched.
    #[test]
    fn start_refuses_while_the_engine_cannot_say_whether_a_legacy_server_runs() {
        let roots = tempfile::tempdir().unwrap();
        cfg::test_roots::set(roots.path());
        let ec = podman_env("e");
        record_without_handle(Scope::Local, "e");
        let _engine = container::test_engine::use_program(container::test_engine::UNANSWERING);
        for force in [false, true] {
            let err = clear_for_start(Scope::Local, "e", &ec, force, false).unwrap_err();
            assert!(err.to_string().contains("cannot tell whether 'e' is already serving"), "{err}");
        }
    }

}
