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
                Some(ServeHandle::Container { engine, name })
                    if container::container_exists(*engine, name) =>
                {
                    (name.clone(), format!("running ({})", engine.name()))
                }
                _ => continue,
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
fn container_serve_probe(engine: ContainerEngine, name: &str) -> container::Probe {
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
pub(crate) fn env_serve_probe(scope: Scope, name: &str, ec: &EnvironmentConfig) -> container::Probe {
    let Some(rt) = cfg::read_serve_runtime(scope, name) else { return container::Probe::Absent };
    if let Some(handle) = &rt.handle {
        return serve_handle_probe(handle);
    }
    match ec.backend.container_engine() {
        Some(engine) => container_serve_probe(engine, &serve::serve_container_name(name)),
        None => container::Probe::Absent,
    }
}

/// Fail with `serving` when the env has a live server, and also when the
/// engine cannot say: the callers are about to move or delete what a server
/// would be running from.
pub(crate) fn require_not_serving(scope: Scope, name: &str, ec: &EnvironmentConfig, serving: String) -> Result<()> {
    refuse_unless_absent(env_serve_probe(scope, name, ec), serving)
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
        if container::container_exists(engine, &container_name) {
            serve::stop_serve_container(engine, verbose, &container_name)?;
            cfg::remove_serve_runtime(scope, env_name);
            eprintln!("Stopped serving environment: {env_name}");
            return Ok(());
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
}
